//! One reusable Cast connection per receiver (#84).
//!
//! Every control used to open a fresh TLS connection, reconnect the virtual
//! channels and close again. The pool keeps one connection per receiver
//! endpoint, reuses it for LOAD, controls and status polls, reconnects once when
//! a reused connection turns out to be broken, backs off after failed connects,
//! sends heartbeats while idle, and releases connections nobody has used for a
//! while. The receiver protocol lives behind [`CastLink`], so tests drive the
//! pool with synthetic receivers and count connections.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use rust_cast::CastDevice as RustCastDevice;
use rust_cast::ChannelMessage;
use rust_cast::channels::connection::ConnectionResponse;
use rust_cast::channels::heartbeat::HeartbeatResponse;
use rust_cast::channels::media::{
    GenericMediaMetadata, Image, LoadOptions, Media, Metadata, MovieMediaMetadata,
    MusicTrackMediaMetadata, StreamType, Track, TrackType, TvShowMediaMetadata,
};
use rust_cast::channels::receiver::CastDeviceApp;

use super::error::{CastError, CastFailure};
use super::service::{CastLaunchResult, CastRemoteStatus};

const CAST_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CAST_IO_TIMEOUT: Duration = Duration::from_secs(10);
const RECEIVER_DESTINATION: &str = "receiver-0";

/// What the receiver shows while playing (#85).
#[derive(Clone, Debug, PartialEq)]
pub enum CastMetadata {
    Movie {
        title: String,
        subtitle: Option<String>,
        release_date: Option<String>,
        images: Vec<String>,
    },
    Episode {
        series_title: Option<String>,
        episode_title: Option<String>,
        season: Option<u32>,
        episode: Option<u32>,
        images: Vec<String>,
    },
    Track {
        title: String,
        artist: Option<String>,
        album: Option<String>,
        images: Vec<String>,
    },
    Generic {
        title: String,
        subtitle: Option<String>,
        images: Vec<String>,
    },
}

/// A WebVTT subtitle the receiver can switch on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CastTextTrack {
    pub track_id: u32,
    pub url: String,
    pub name: Option<String>,
    pub language: Option<String>,
}

/// Everything LOAD sends.
#[derive(Clone, Debug, PartialEq)]
pub struct CastLoadRequest {
    pub stream_url: String,
    pub content_type: String,
    pub start_position: f64,
    /// Known length in seconds; `None` leaves it to the receiver.
    pub duration: Option<f64>,
    pub metadata: Option<CastMetadata>,
    pub text_tracks: Vec<CastTextTrack>,
    pub active_text_track: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MediaCommand {
    Play,
    Pause,
    Stop,
    Seek(f64),
}

/// One open connection to a receiver. Implementations need not be `Sync`: the
/// pool hands a link to one caller at a time.
pub trait CastLink: Send {
    fn launch(&mut self, request: &CastLoadRequest) -> Result<CastLaunchResult, CastError>;
    fn media(
        &mut self,
        transport_id: &str,
        media_session_id: i32,
        command: MediaCommand,
    ) -> Result<(), CastError>;
    fn set_text_track(
        &mut self,
        transport_id: &str,
        media_session_id: i32,
        track_id: Option<u32>,
    ) -> Result<(), CastError>;
    fn set_volume(&mut self, level: f32) -> Result<(), CastError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), CastError>;
    fn status(
        &mut self,
        transport_id: &str,
        media_session_id: i32,
    ) -> Result<CastRemoteStatus, CastError>;
    /// Keep an idle connection alive; an error means it is gone.
    fn heartbeat(&mut self) -> Result<(), CastError>;
}

/// Opens connections. Blocking; called on the command worker thread.
pub trait CastConnector: Send + Sync {
    fn connect(&self, endpoint: SocketAddr) -> Result<Box<dyn CastLink>, CastError>;
}

#[derive(Clone, Copy, Debug)]
pub struct PoolSettings {
    /// A connection unused this long is closed.
    pub idle_release: Duration,
    /// An idle connection is pinged this often.
    pub heartbeat_every: Duration,
    /// First wait after a failed connect; doubles per failure.
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// Receivers with a pooled connection at once.
    pub max_receivers: usize,
}

impl Default for PoolSettings {
    fn default() -> Self {
        Self {
            idle_release: Duration::from_secs(30),
            heartbeat_every: Duration::from_secs(5),
            backoff_base: Duration::from_millis(500),
            backoff_max: Duration::from_secs(15),
            max_receivers: 8,
        }
    }
}

struct Slot {
    link: Option<Box<dyn CastLink>>,
    last_used: Instant,
    last_beat: Instant,
    failures: u32,
    retry_at: Option<Instant>,
}

impl Slot {
    fn new(now: Instant) -> Self {
        Self {
            link: None,
            last_used: now,
            last_beat: now,
            failures: 0,
            retry_at: None,
        }
    }
}

/// What one sweep did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SweepReport {
    pub released: usize,
    pub heartbeats: usize,
    pub lost: usize,
}

pub struct CastConnectionPool {
    connector: RwLock<Arc<dyn CastConnector>>,
    settings: PoolSettings,
    slots: Mutex<HashMap<SocketAddr, Arc<Mutex<Slot>>>>,
    opened: AtomicUsize,
}

impl CastConnectionPool {
    pub fn new(connector: Arc<dyn CastConnector>, settings: PoolSettings) -> Self {
        Self {
            connector: RwLock::new(connector),
            settings,
            slots: Mutex::new(HashMap::new()),
            opened: AtomicUsize::new(0),
        }
    }

    pub fn set_connector(&self, connector: Arc<dyn CastConnector>) {
        *self.connector.write() = connector;
        self.release_all();
    }

    /// Connections opened since the pool was made.
    pub fn connections_opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }

    /// Connections open now.
    pub fn open_connections(&self) -> usize {
        let slots: Vec<_> = self.slots.lock().values().cloned().collect();
        slots
            .iter()
            .filter(|slot| slot.try_lock().is_none_or(|slot| slot.link.is_some()))
            .count()
    }

    fn backoff(&self, failures: u32) -> Duration {
        let factor = 2u32.saturating_pow(failures.saturating_sub(1).min(16));
        self.settings
            .backoff_base
            .saturating_mul(factor)
            .min(self.settings.backoff_max)
    }

    fn slot(&self, endpoint: SocketAddr) -> Result<Arc<Mutex<Slot>>, CastError> {
        let mut slots = self.slots.lock();
        if let Some(slot) = slots.get(&endpoint) {
            return Ok(Arc::clone(slot));
        }
        if slots.len() >= self.settings.max_receivers {
            // Evict the longest-idle receiver nobody is using right now.
            let victim = slots
                .iter()
                .filter_map(|(key, slot)| slot.try_lock().map(|guard| (*key, guard.last_used)))
                .min_by_key(|(_, last_used)| *last_used)
                .map(|(key, _)| key);
            match victim {
                Some(key) => {
                    slots.remove(&key);
                }
                None => {
                    return Err(CastError::new(
                        CastFailure::Busy,
                        "every pooled receiver connection is in use",
                    ));
                }
            }
        }
        let slot = Arc::new(Mutex::new(Slot::new(Instant::now())));
        slots.insert(endpoint, Arc::clone(&slot));
        Ok(slot)
    }

    fn open(&self, slot: &mut Slot, endpoint: SocketAddr) -> Result<(), CastError> {
        let now = Instant::now();
        if let Some(retry_at) = slot.retry_at
            && now < retry_at
        {
            return Err(CastError::retry_later(retry_at - now));
        }
        let connector = Arc::clone(&self.connector.read());
        match connector.connect(endpoint) {
            Ok(link) => {
                self.opened.fetch_add(1, Ordering::SeqCst);
                slot.link = Some(link);
                slot.failures = 0;
                slot.retry_at = None;
                slot.last_used = now;
                slot.last_beat = now;
                Ok(())
            }
            Err(error) => {
                slot.failures = slot.failures.saturating_add(1);
                slot.retry_at = Some(Instant::now() + self.backoff(slot.failures));
                Err(error)
            }
        }
    }

    /// Run `op` on the receiver's connection, opening one if needed. A reused
    /// connection that turns out to be broken is replaced once and `op` retried,
    /// so it must be safe to repeat (every receiver request here is).
    pub fn run<T>(
        &self,
        endpoint: SocketAddr,
        mut op: impl FnMut(&mut dyn CastLink) -> Result<T, CastError>,
    ) -> Result<T, CastError> {
        let slot = self.slot(endpoint)?;
        let mut slot = slot.lock();
        if slot.link.is_some() && slot.last_used.elapsed() >= self.settings.idle_release {
            slot.link = None;
        }
        let reused = slot.link.is_some();
        if !reused {
            self.open(&mut slot, endpoint)?;
        }
        let mut result = op(slot
            .link
            .as_deref_mut()
            .expect("connection was just opened"));
        if let Err(error) = &result
            && error.failure.drops_connection()
        {
            slot.link = None;
            // A stale socket fails fast; a timeout has already spent the deadline.
            if reused && error.failure == CastFailure::ConnectionLost {
                tracing::debug!(
                    failure = error.failure.code(),
                    "Reconnecting to the Cast receiver after a broken connection"
                );
                self.open(&mut slot, endpoint)?;
                result = op(slot
                    .link
                    .as_deref_mut()
                    .expect("connection was just opened"));
                if let Err(error) = &result
                    && error.failure.drops_connection()
                {
                    slot.link = None;
                }
            }
        }
        // A request is as good as a heartbeat.
        let now = Instant::now();
        slot.last_used = now;
        slot.last_beat = now;
        result
    }

    /// Close idle connections and ping the rest. Never waits for a connection
    /// in use. `now` is a parameter so tests can move time forward.
    pub fn sweep(&self, now: Instant) -> SweepReport {
        let mut report = SweepReport::default();
        let entries: Vec<_> = self
            .slots
            .lock()
            .iter()
            .map(|(key, slot)| (*key, Arc::clone(slot)))
            .collect();
        for (_, slot) in &entries {
            let Some(mut slot) = slot.try_lock() else {
                continue;
            };
            if slot.link.is_none() {
                continue;
            }
            if now.saturating_duration_since(slot.last_used) >= self.settings.idle_release {
                slot.link = None;
                report.released += 1;
            } else if now.saturating_duration_since(slot.last_beat) >= self.settings.heartbeat_every
            {
                slot.last_beat = now;
                report.heartbeats += 1;
                if let Some(link) = slot.link.as_deref_mut()
                    && link.heartbeat().is_err()
                {
                    slot.link = None;
                    report.lost += 1;
                }
            }
        }
        drop(entries);
        // Forget receivers with nothing open and no backoff to remember.
        let mut slots = self.slots.lock();
        slots.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot.try_lock().is_none_or(|slot| {
                    slot.link.is_some() || slot.retry_at.is_some_and(|retry| retry > now)
                })
        });
        report
    }

    /// Close every pooled connection.
    pub fn release_all(&self) {
        let slots: Vec<_> = self.slots.lock().drain().map(|(_, slot)| slot).collect();
        for slot in slots {
            if let Some(mut slot) = slot.try_lock() {
                slot.link = None;
            }
        }
    }
}

/// The real receiver protocol, through the vendored `rust_cast` SDK.
pub struct RustCastConnector;

impl CastConnector for RustCastConnector {
    fn connect(&self, endpoint: SocketAddr) -> Result<Box<dyn CastLink>, CastError> {
        let device = RustCastDevice::connect_without_host_verification_with_timeouts(
            endpoint.ip().to_string(),
            endpoint.port(),
            CAST_CONNECT_TIMEOUT,
            CAST_IO_TIMEOUT,
        )
        .map_err(|error| CastError::connect(&error))?;
        let mut link = RustCastLink {
            device,
            receiver_connected: false,
            transports: HashSet::new(),
        };
        link.ensure_receiver()
            .map_err(|error| CastError::new(CastFailure::Unreachable, error.detail()))?;
        Ok(Box::new(link))
    }
}

struct RustCastLink {
    device: RustCastDevice<'static>,
    receiver_connected: bool,
    /// Virtual connections already opened on this socket.
    transports: HashSet<String>,
}

impl RustCastLink {
    fn ensure_receiver(&mut self) -> Result<(), CastError> {
        if !self.receiver_connected {
            self.device
                .connection
                .connect(RECEIVER_DESTINATION)
                .map_err(|error| CastError::request(&error))?;
            self.receiver_connected = true;
        }
        Ok(())
    }

    fn ensure_transport(&mut self, transport_id: &str) -> Result<(), CastError> {
        self.ensure_receiver()?;
        if !self.transports.contains(transport_id) {
            self.device
                .connection
                .connect(transport_id.to_string())
                .map_err(|error| CastError::request(&error))?;
            self.transports.insert(transport_id.to_string());
        }
        Ok(())
    }

    /// Answer heartbeats and drop broadcasts that arrived while waiting for
    /// replies, so a long-lived connection does not accumulate them. A CLOSE
    /// means a virtual connection is gone; reopen them on next use.
    fn settle(&mut self) {
        for message in self.device.take_buffered() {
            match message {
                ChannelMessage::Heartbeat(HeartbeatResponse::Ping) => {
                    let _ = self.device.heartbeat.pong();
                }
                ChannelMessage::Connection(ConnectionResponse::Close) => {
                    self.receiver_connected = false;
                    self.transports.clear();
                }
                _ => {}
            }
        }
    }

    fn with_settle<T>(
        &mut self,
        op: impl FnOnce(&mut Self) -> Result<T, CastError>,
    ) -> Result<T, CastError> {
        let result = op(self);
        self.settle();
        result
    }
}

fn sdk_metadata(metadata: &CastMetadata) -> Metadata {
    let images = |urls: &[String]| urls.iter().cloned().map(Image::new).collect();
    match metadata {
        CastMetadata::Movie {
            title,
            subtitle,
            release_date,
            images: urls,
        } => Metadata::Movie(MovieMediaMetadata {
            title: Some(title.clone()),
            subtitle: subtitle.clone(),
            studio: None,
            images: images(urls),
            release_date: release_date.clone(),
        }),
        CastMetadata::Episode {
            series_title,
            episode_title,
            season,
            episode,
            images: urls,
        } => Metadata::TvShow(TvShowMediaMetadata {
            series_title: series_title.clone(),
            episode_title: episode_title.clone(),
            season: *season,
            episode: *episode,
            images: images(urls),
            original_air_date: None,
        }),
        CastMetadata::Track {
            title,
            artist,
            album,
            images: urls,
        } => Metadata::MusicTrack(MusicTrackMediaMetadata {
            album_name: album.clone(),
            title: Some(title.clone()),
            album_artist: None,
            artist: artist.clone(),
            composer: None,
            track_number: None,
            disc_number: None,
            images: images(urls),
            release_date: None,
        }),
        CastMetadata::Generic {
            title,
            subtitle,
            images: urls,
        } => Metadata::Generic(GenericMediaMetadata {
            title: Some(title.clone()),
            subtitle: subtitle.clone(),
            images: images(urls),
            release_date: None,
        }),
    }
}

/// The SDK's LOAD payload pieces for a request.
pub fn sdk_load(request: &CastLoadRequest) -> (Media, Vec<Track>, Vec<u32>) {
    let media = Media {
        content_id: request.stream_url.clone(),
        stream_type: StreamType::Buffered,
        content_type: request.content_type.clone(),
        metadata: request.metadata.as_ref().map(sdk_metadata),
        duration: request
            .duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .map(|duration| duration as f32),
    };
    let tracks = request
        .text_tracks
        .iter()
        .map(|track| Track {
            track_id: track.track_id,
            track_type: TrackType::Text,
            subtype: Some("SUBTITLES".to_string()),
            content_id: Some(track.url.clone()),
            content_type: Some("text/vtt".to_string()),
            name: track.name.clone(),
            language: track.language.clone(),
        })
        .collect();
    let active = request
        .active_text_track
        .filter(|id| {
            request
                .text_tracks
                .iter()
                .any(|track| track.track_id == *id)
        })
        .into_iter()
        .collect();
    (media, tracks, active)
}

impl CastLink for RustCastLink {
    fn launch(&mut self, request: &CastLoadRequest) -> Result<CastLaunchResult, CastError> {
        self.with_settle(|link| {
            link.ensure_receiver()?;
            let app = link
                .device
                .receiver
                .launch_app(&CastDeviceApp::DefaultMediaReceiver)
                .map_err(|error| CastError::launch(&error))?;
            link.ensure_transport(&app.transport_id)?;
            let (media, tracks, active) = sdk_load(request);
            let status = link
                .device
                .media
                .load_with_tracks(
                    app.transport_id.clone(),
                    app.session_id.clone(),
                    &media,
                    &tracks,
                    &active,
                    LoadOptions {
                        current_time: request.start_position,
                        autoplay: true,
                    },
                )
                .map_err(|error| {
                    let mut error = CastError::request(&error);
                    if matches!(error.failure, CastFailure::Protocol) {
                        error.failure = CastFailure::LoadFailed;
                    }
                    error
                })?;
            let entry = status.entries.first().ok_or_else(|| {
                CastError::new(
                    CastFailure::Protocol,
                    "receiver did not return a media session identifier",
                )
            })?;
            let media_session_id = entry.media_session_id;
            let duration = entry
                .media
                .as_ref()
                .and_then(|media| media.duration)
                .map(f64::from)
                .or_else(|| {
                    link.device
                        .media
                        .get_status(app.transport_id.clone(), Some(media_session_id))
                        .ok()
                        .and_then(|status| {
                            status
                                .entries
                                .first()
                                .and_then(|entry| entry.media.as_ref())
                                .and_then(|media| media.duration)
                                .map(f64::from)
                        })
                })
                .or(request.duration);
            Ok(CastLaunchResult {
                duration,
                receiver_transport_id: app.transport_id,
                receiver_session_id: app.session_id,
                media_session_id,
            })
        })
    }

    fn media(
        &mut self,
        transport_id: &str,
        media_session_id: i32,
        command: MediaCommand,
    ) -> Result<(), CastError> {
        self.with_settle(|link| {
            link.ensure_transport(transport_id)?;
            let media = &link.device.media;
            let destination = transport_id.to_string();
            let result = match command {
                MediaCommand::Play => media.play(destination, media_session_id),
                MediaCommand::Pause => media.pause(destination, media_session_id),
                MediaCommand::Stop => media.stop(destination, media_session_id),
                MediaCommand::Seek(position) => {
                    media.seek(destination, media_session_id, Some(position as f32), None)
                }
            };
            match result.map_err(|error| CastError::request(&error)) {
                Ok(_) => Ok(()),
                // Stopping a session the receiver already dropped has done its job.
                Err(error)
                    if command == MediaCommand::Stop
                        && error.failure == CastFailure::SessionEnded =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })
    }

    fn set_text_track(
        &mut self,
        transport_id: &str,
        media_session_id: i32,
        track_id: Option<u32>,
    ) -> Result<(), CastError> {
        self.with_settle(|link| {
            link.ensure_transport(transport_id)?;
            let active: Vec<u32> = track_id.into_iter().collect();
            link.device
                .media
                .edit_tracks_info(transport_id.to_string(), media_session_id, &active)
                .map(drop)
                .map_err(|error| CastError::request(&error))
        })
    }

    fn set_volume(&mut self, level: f32) -> Result<(), CastError> {
        self.with_settle(|link| {
            link.ensure_receiver()?;
            link.device
                .receiver
                .set_volume(level)
                .map(drop)
                .map_err(|error| CastError::request(&error))
        })
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), CastError> {
        self.with_settle(|link| {
            link.ensure_receiver()?;
            // Send both level and muted state; some receivers ignore muted-only updates.
            let level = link
                .device
                .receiver
                .get_status()
                .map_err(|error| CastError::request(&error))?
                .volume
                .level
                .unwrap_or(1.0);
            link.device
                .receiver
                .set_volume((level, muted))
                .map(drop)
                .map_err(|error| CastError::request(&error))
        })
    }

    fn status(
        &mut self,
        transport_id: &str,
        media_session_id: i32,
    ) -> Result<CastRemoteStatus, CastError> {
        self.with_settle(|link| {
            link.ensure_transport(transport_id)?;
            let media = link
                .device
                .media
                .get_status(transport_id.to_string(), Some(media_session_id))
                .map_err(|error| CastError::request(&error))?;
            let entry = media
                .entries
                .iter()
                .find(|entry| entry.media_session_id == media_session_id)
                .ok_or_else(|| {
                    CastError::new(
                        CastFailure::SessionEnded,
                        "receiver no longer has this media session",
                    )
                })?;
            let receiver = link
                .device
                .receiver
                .get_status()
                .map_err(|error| CastError::request(&error))?;
            Ok(CastRemoteStatus {
                player_state: entry.player_state.to_string(),
                finished: entry.idle_reason
                    == Some(rust_cast::channels::media::IdleReason::Finished),
                current_position: entry.current_time.map(f64::from).unwrap_or(0.0),
                duration: entry
                    .media
                    .as_ref()
                    .and_then(|media| media.duration)
                    .map(f64::from),
                volume: receiver.volume.level.map(f64::from).unwrap_or(1.0),
                is_muted: receiver.volume.muted.unwrap_or(false),
            })
        })
    }

    fn heartbeat(&mut self) -> Result<(), CastError> {
        self.with_settle(|link| {
            link.device
                .heartbeat
                .ping()
                .map_err(|error| CastError::request(&error))
        })
    }
}

/// A synthetic receiver for tests: counts connections, records requests and
/// fails on cue. No network.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;

    use super::*;

    pub(crate) struct FakeReceiver {
        pub connects: AtomicUsize,
        pub refuse_connect: AtomicBool,
        pub heartbeat_fails: AtomicBool,
        pub calls: Mutex<Vec<String>>,
        pub loads: Mutex<Vec<CastLoadRequest>>,
        /// Failures the next requests return, in order.
        pub fail_next: Mutex<VecDeque<CastFailure>>,
        pub status: Mutex<CastRemoteStatus>,
        /// What LOAD reports as the length; `None` mimics a receiver that does not say.
        pub reported_duration: Mutex<Option<f64>>,
    }

    impl Default for FakeReceiver {
        fn default() -> Self {
            Self {
                connects: AtomicUsize::new(0),
                refuse_connect: AtomicBool::new(false),
                heartbeat_fails: AtomicBool::new(false),
                calls: Mutex::new(Vec::new()),
                loads: Mutex::new(Vec::new()),
                fail_next: Mutex::new(VecDeque::new()),
                status: Mutex::new(CastRemoteStatus {
                    player_state: "PLAYING".into(),
                    finished: false,
                    current_position: 0.0,
                    duration: None,
                    volume: 0.5,
                    is_muted: false,
                }),
                reported_duration: Mutex::new(None),
            }
        }
    }

    impl FakeReceiver {
        /// Requests in order, without the background sweeper's heartbeats.
        pub fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .iter()
                .filter(|call| !call.starts_with("ping@"))
                .cloned()
                .collect()
        }

        pub fn pings(&self) -> usize {
            self.calls
                .lock()
                .iter()
                .filter(|call| call.starts_with("ping@"))
                .count()
        }

        pub fn fail_with(&self, failure: CastFailure) {
            self.fail_next.lock().push_back(failure);
        }
    }

    pub(crate) struct FakeConnector(pub Arc<FakeReceiver>);

    impl CastConnector for FakeConnector {
        fn connect(&self, _endpoint: SocketAddr) -> Result<Box<dyn CastLink>, CastError> {
            if self.0.refuse_connect.load(Ordering::SeqCst) {
                return Err(CastError::new(
                    CastFailure::Unreachable,
                    "synthetic: connection refused by 192.168.1.50:8009",
                ));
            }
            let number = self.0.connects.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Box::new(FakeLink {
                receiver: Arc::clone(&self.0),
                number,
            }))
        }
    }

    struct FakeLink {
        receiver: Arc<FakeReceiver>,
        number: usize,
    }

    impl FakeLink {
        fn request(&self, what: impl Into<String>) -> Result<(), CastError> {
            if let Some(failure) = self.receiver.fail_next.lock().pop_front() {
                return Err(CastError::new(failure, "synthetic receiver failure"));
            }
            self.receiver
                .calls
                .lock()
                .push(format!("{}@{}", what.into(), self.number));
            Ok(())
        }
    }

    impl CastLink for FakeLink {
        fn launch(&mut self, request: &CastLoadRequest) -> Result<CastLaunchResult, CastError> {
            self.request("launch")?;
            self.receiver.loads.lock().push(request.clone());
            Ok(CastLaunchResult {
                duration: (*self.receiver.reported_duration.lock()).or(request.duration),
                receiver_transport_id: "transport-1".into(),
                receiver_session_id: "receiver-session-1".into(),
                media_session_id: 7,
            })
        }
        fn media(
            &mut self,
            _transport_id: &str,
            _media_session_id: i32,
            command: MediaCommand,
        ) -> Result<(), CastError> {
            self.request(match command {
                MediaCommand::Play => "play".to_string(),
                MediaCommand::Pause => "pause".to_string(),
                MediaCommand::Stop => "stop".to_string(),
                MediaCommand::Seek(position) => format!("seek:{position}"),
            })
        }
        fn set_text_track(
            &mut self,
            _transport_id: &str,
            _media_session_id: i32,
            track_id: Option<u32>,
        ) -> Result<(), CastError> {
            self.request(format!("text:{track_id:?}"))
        }
        fn set_volume(&mut self, level: f32) -> Result<(), CastError> {
            self.request(format!("volume:{level}"))
        }
        fn set_muted(&mut self, muted: bool) -> Result<(), CastError> {
            self.request(format!("muted:{muted}"))
        }
        fn status(
            &mut self,
            _transport_id: &str,
            _media_session_id: i32,
        ) -> Result<CastRemoteStatus, CastError> {
            self.request("status")?;
            Ok(self.receiver.status.lock().clone())
        }
        fn heartbeat(&mut self) -> Result<(), CastError> {
            if self.receiver.heartbeat_fails.load(Ordering::SeqCst) {
                return Err(CastError::new(CastFailure::ConnectionLost, "synthetic"));
            }
            self.request("ping")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeConnector, FakeReceiver};
    use super::*;

    fn endpoint(last: u8) -> SocketAddr {
        SocketAddr::new(std::net::IpAddr::from([192, 168, 1, last]), 8009)
    }

    fn pool(receiver: &Arc<FakeReceiver>, settings: PoolSettings) -> CastConnectionPool {
        CastConnectionPool::new(Arc::new(FakeConnector(Arc::clone(receiver))), settings)
    }

    fn play(link: &mut dyn CastLink) -> Result<(), CastError> {
        link.media("transport-1", 7, MediaCommand::Play)
    }

    #[test]
    fn one_connection_serves_launch_controls_and_status() {
        let receiver = Arc::new(FakeReceiver::default());
        let pool = pool(&receiver, PoolSettings::default());
        let request = CastLoadRequest {
            stream_url: "http://media.test/stream".into(),
            content_type: "video/mp4".into(),
            start_position: 0.0,
            duration: Some(60.0),
            metadata: None,
            text_tracks: Vec::new(),
            active_text_track: None,
        };
        pool.run(endpoint(50), |link| link.launch(&request))
            .unwrap();
        for command in [
            MediaCommand::Play,
            MediaCommand::Pause,
            MediaCommand::Seek(12.5),
            MediaCommand::Play,
            MediaCommand::Stop,
        ] {
            pool.run(endpoint(50), |link| link.media("transport-1", 7, command))
                .unwrap();
            pool.run(endpoint(50), |link| link.status("transport-1", 7))
                .unwrap();
        }
        pool.run(endpoint(50), |link| link.set_volume(0.3)).unwrap();
        assert_eq!(receiver.connects.load(Ordering::SeqCst), 1);
        assert_eq!(pool.connections_opened(), 1);
        assert_eq!(pool.open_connections(), 1);
        assert!(receiver.calls().iter().all(|call| call.ends_with("@1")));
        // A second receiver gets its own connection.
        pool.run(endpoint(51), play).unwrap();
        assert_eq!(pool.connections_opened(), 2);
        assert_eq!(pool.open_connections(), 2);
    }

    #[test]
    fn a_broken_reused_connection_is_replaced_once_and_the_request_retried() {
        let receiver = Arc::new(FakeReceiver::default());
        let pool = pool(&receiver, PoolSettings::default());
        pool.run(endpoint(50), play).unwrap();
        receiver.fail_with(CastFailure::ConnectionLost);
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 2);
        assert_eq!(receiver.calls(), vec!["play@1", "play@2"]);

        // A fresh connection that breaks is not retried: the receiver is gone.
        receiver.fail_with(CastFailure::ConnectionLost);
        receiver.fail_with(CastFailure::ConnectionLost);
        let error = pool.run(endpoint(50), play).unwrap_err();
        assert_eq!(error.failure, CastFailure::ConnectionLost);
        assert_eq!(pool.connections_opened(), 3);
        assert_eq!(pool.open_connections(), 0);

        // A timeout is not retried either (the deadline is spent), but the
        // connection is dropped and the next request reconnects.
        pool.run(endpoint(50), play).unwrap();
        receiver.fail_with(CastFailure::Timeout);
        assert_eq!(
            pool.run(endpoint(50), play).unwrap_err().failure,
            CastFailure::Timeout
        );
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 5);

        // A receiver refusal keeps the connection.
        receiver.fail_with(CastFailure::Rejected);
        assert_eq!(
            pool.run(endpoint(50), play).unwrap_err().failure,
            CastFailure::Rejected
        );
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 5);
    }

    #[test]
    fn failed_connects_back_off_before_trying_again() {
        let receiver = Arc::new(FakeReceiver::default());
        let pool = pool(
            &receiver,
            PoolSettings {
                backoff_base: Duration::from_millis(40),
                backoff_max: Duration::from_millis(80),
                ..PoolSettings::default()
            },
        );
        receiver.refuse_connect.store(true, Ordering::SeqCst);
        let first = pool.run(endpoint(50), play).unwrap_err();
        assert_eq!(first.failure, CastFailure::Unreachable);
        assert!(!first.to_string().contains("192.168"), "{first}");
        assert!(!first.detail().contains("192.168"), "{}", first.detail());
        let waiting = pool.run(endpoint(50), play).unwrap_err();
        assert_eq!(waiting.failure, CastFailure::RetryLater);
        assert!(
            waiting
                .retry_after
                .is_some_and(|after| after <= Duration::from_millis(40))
        );

        std::thread::sleep(Duration::from_millis(50));
        // The second failure doubles the wait; the cap holds after that.
        assert_eq!(
            pool.run(endpoint(50), play).unwrap_err().failure,
            CastFailure::Unreachable
        );
        let waiting = pool.run(endpoint(50), play).unwrap_err();
        assert!(waiting.retry_after.is_some_and(
            |after| after > Duration::from_millis(40) && after <= Duration::from_millis(80)
        ));
        assert_eq!(pool.backoff(10), Duration::from_millis(80));

        receiver.refuse_connect.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(90));
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 1);
        // Success resets the backoff.
        receiver.fail_with(CastFailure::ConnectionLost);
        receiver.fail_with(CastFailure::ConnectionLost);
        let _ = pool.run(endpoint(50), play);
        pool.run(endpoint(50), play).unwrap();
    }

    #[test]
    fn sweeps_ping_idle_connections_and_release_unused_ones() {
        let receiver = Arc::new(FakeReceiver::default());
        let settings = PoolSettings::default();
        let pool = pool(&receiver, settings);
        pool.run(endpoint(50), play).unwrap();
        let now = Instant::now();
        assert_eq!(pool.sweep(now), SweepReport::default());

        let report = pool.sweep(now + settings.heartbeat_every);
        assert_eq!(report.heartbeats, 1);
        assert_eq!(pool.open_connections(), 1);
        assert_eq!(receiver.pings(), 1);

        let report = pool.sweep(now + settings.idle_release);
        assert_eq!(report.released, 1);
        assert_eq!(pool.open_connections(), 0);
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 2);

        // A heartbeat that fails means the receiver went away.
        receiver.heartbeat_fails.store(true, Ordering::SeqCst);
        let report = pool.sweep(Instant::now() + settings.heartbeat_every);
        assert_eq!(report.lost, 1);
        assert_eq!(pool.open_connections(), 0);
        receiver.heartbeat_fails.store(false, Ordering::SeqCst);
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 3);
    }

    #[test]
    fn a_connection_idle_past_the_limit_is_not_reused() {
        let receiver = Arc::new(FakeReceiver::default());
        let pool = pool(
            &receiver,
            PoolSettings {
                idle_release: Duration::from_millis(20),
                ..PoolSettings::default()
            },
        );
        pool.run(endpoint(50), play).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 2);
    }

    #[test]
    fn the_pool_is_bounded_and_evicts_the_longest_idle_receiver() {
        let receiver = Arc::new(FakeReceiver::default());
        let pool = pool(
            &receiver,
            PoolSettings {
                max_receivers: 2,
                ..PoolSettings::default()
            },
        );
        pool.run(endpoint(50), play).unwrap();
        pool.run(endpoint(51), play).unwrap();
        pool.run(endpoint(50), play).unwrap();
        pool.run(endpoint(52), play).unwrap();
        assert_eq!(pool.open_connections(), 2);
        // 51 was evicted; 50 was kept.
        pool.run(endpoint(50), play).unwrap();
        assert_eq!(pool.connections_opened(), 3);
        pool.run(endpoint(51), play).unwrap();
        assert_eq!(pool.connections_opened(), 4);
        pool.release_all();
        assert_eq!(pool.open_connections(), 0);
    }

    #[test]
    fn busy_pool_refuses_new_receivers_with_actionable_error() {
        let receiver = Arc::new(FakeReceiver::default());
        let pool = pool(
            &receiver,
            PoolSettings {
                max_receivers: 0,
                ..PoolSettings::default()
            },
        );
        let error = pool.run(endpoint(50), play).unwrap_err();
        assert_eq!(error.failure, CastFailure::Busy);
        assert_eq!(error.to_string(), CastFailure::Busy.message());
    }

    /// The bytes on the wire, through the vendored SDK's real channels.
    mod protocol {
        use std::io::{Cursor, Read, Write};

        use rust_cast::channels::media::MediaChannel;
        use rust_cast::message_manager::{
            CastMessage, CastMessagePayload, MessageManager, decode_frames, encode_frame,
        };

        use super::*;

        const MEDIA_NAMESPACE: &str = "urn:x-cast:com.google.cast.media";

        struct WireStream {
            input: Cursor<Vec<u8>>,
            output: Arc<Mutex<Vec<u8>>>,
        }

        impl Read for WireStream {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.input.read(buffer)
            }
        }

        impl Write for WireStream {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                self.output.lock().extend_from_slice(buffer);
                Ok(buffer.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// A media channel whose receiver answers with `replies`; returns
        /// what the sender wrote.
        fn channel(replies: &[&str]) -> (MediaChannel<'static, WireStream>, Arc<Mutex<Vec<u8>>>) {
            let mut input = Vec::new();
            for reply in replies {
                input.extend(
                    encode_frame(CastMessage {
                        namespace: MEDIA_NAMESPACE.into(),
                        source: "web-1".into(),
                        destination: "sender-0".into(),
                        payload: CastMessagePayload::String((*reply).into()),
                    })
                    .unwrap(),
                );
            }
            let output = Arc::new(Mutex::new(Vec::new()));
            let stream = WireStream {
                input: Cursor::new(input),
                output: Arc::clone(&output),
            };
            (
                MediaChannel::new("sender-0", Arc::new(MessageManager::new(stream))),
                output,
            )
        }

        fn sent(output: &Arc<Mutex<Vec<u8>>>) -> Vec<serde_json::Value> {
            decode_frames(&output.lock())
                .unwrap()
                .into_iter()
                .map(|message| match message.payload {
                    CastMessagePayload::String(text) => serde_json::from_str(&text).unwrap(),
                    CastMessagePayload::Binary(_) => panic!("binary payload"),
                })
                .collect()
        }

        const STATUS_7: &str = r#"{"type":"MEDIA_STATUS","requestId":1,"status":[{"mediaSessionId":7,"playbackRate":1,"playerState":"BUFFERING","currentTime":90,"supportedMediaCommands":15}]}"#;

        fn request(duration: Option<f64>, tracks: usize, active: Option<u32>) -> CastLoadRequest {
            CastLoadRequest {
                stream_url: "http://media.test/api/media/f/stream?castGrant=g".into(),
                content_type: "video/mp4".into(),
                start_position: 90.0,
                duration,
                metadata: Some(CastMetadata::Movie {
                    title: "Synthetic Film".into(),
                    subtitle: None,
                    release_date: Some("2001".into()),
                    images: vec!["http://media.test/api/media/f/cast/artwork?castGrant=g".into()],
                }),
                text_tracks: (1..=tracks as u32)
                    .map(|id| CastTextTrack {
                        track_id: id,
                        url: format!(
                            "http://media.test/api/media/f/subtitles/s{id}.vtt?castGrant=g"
                        ),
                        name: Some(format!("Track {id}")),
                        language: Some("en".into()),
                    })
                    .collect(),
                active_text_track: active,
            }
        }

        fn load(request: &CastLoadRequest) -> serde_json::Value {
            let (media, tracks, active) = sdk_load(request);
            let (channel, output) = channel(&[STATUS_7]);
            let status = channel
                .load_with_tracks(
                    "web-1".to_string(),
                    "session-1".to_string(),
                    &media,
                    &tracks,
                    &active,
                    LoadOptions {
                        current_time: request.start_position,
                        autoplay: true,
                    },
                )
                .unwrap();
            assert_eq!(status.entries[0].media_session_id, 7);
            let mut sent = sent(&output);
            assert_eq!(sent.len(), 1);
            sent.remove(0)
        }

        #[test]
        fn load_carries_metadata_duration_position_and_text_tracks() {
            let load = load(&request(Some(5400.0), 2, Some(2)));
            assert_eq!(load["type"], "LOAD");
            assert_eq!(load["currentTime"], 90.0);
            assert_eq!(load["autoplay"], true);
            assert_eq!(load["activeTrackIds"], serde_json::json!([2]));
            let media = &load["media"];
            assert_eq!(media["streamType"], "BUFFERED");
            assert_eq!(media["contentType"], "video/mp4");
            assert_eq!(media["duration"], 5400.0);
            assert_eq!(media["metadata"]["metadataType"], 1);
            assert_eq!(media["metadata"]["title"], "Synthetic Film");
            assert_eq!(
                media["metadata"]["images"][0]["url"],
                "http://media.test/api/media/f/cast/artwork?castGrant=g"
            );
            let tracks = media["tracks"].as_array().unwrap();
            assert_eq!(tracks.len(), 2);
            assert_eq!(tracks[1]["trackId"], 2);
            assert_eq!(tracks[1]["type"], "TEXT");
            assert_eq!(tracks[1]["subtype"], "SUBTITLES");
            assert_eq!(tracks[1]["trackContentType"], "text/vtt");
            assert_eq!(tracks[1]["language"], "en");
            assert_eq!(tracks[1]["name"], "Track 2");
            assert!(
                tracks[1]["trackContentId"]
                    .as_str()
                    .unwrap()
                    .ends_with("/subtitles/s2.vtt?castGrant=g")
            );
        }

        #[test]
        fn unknown_durations_and_unoffered_tracks_are_left_out() {
            for duration in [None, Some(0.0), Some(f64::NAN), Some(-3.0)] {
                let load = load(&request(duration, 0, Some(4)));
                assert!(load["media"].get("duration").is_none(), "{load}");
                assert!(load["media"].get("tracks").is_none(), "{load}");
                // A track that was not offered is never switched on.
                assert_eq!(load["activeTrackIds"], serde_json::json!([]));
            }
        }

        #[test]
        fn edit_tracks_info_switches_and_clears_subtitles() {
            for (active, expected) in [
                (vec![3u32], serde_json::json!([3])),
                (vec![], serde_json::json!([])),
            ] {
                let (channel, output) = channel(&[STATUS_7]);
                channel
                    .edit_tracks_info("web-1".to_string(), 7, &active)
                    .unwrap();
                let sent = sent(&output);
                assert_eq!(sent[0]["type"], "EDIT_TRACKS_INFO");
                assert_eq!(sent[0]["mediaSessionId"], 7);
                assert_eq!(sent[0]["activeTrackIds"], expected);
            }
        }

        #[test]
        fn receiver_refusals_become_actionable_failures() {
            let (media, tracks, active) = sdk_load(&request(None, 0, None));
            let (media_channel, _) = channel(&[r#"{"type":"LOAD_FAILED","requestId":1}"#]);
            let error = media_channel
                .load_with_tracks(
                    "web-1".to_string(),
                    "session-1".to_string(),
                    &media,
                    &tracks,
                    &active,
                    LoadOptions::default(),
                )
                .unwrap_err();
            assert_eq!(CastError::request(&error).failure, CastFailure::LoadFailed);

            // A reply that no longer lists the session ends it at once.
            let (media_channel, _) =
                channel(&[r#"{"type":"MEDIA_STATUS","requestId":1,"status":[]}"#]);
            let error = media_channel.play("web-1".to_string(), 7).unwrap_err();
            assert_eq!(
                CastError::request(&error).failure,
                CastFailure::SessionEnded
            );

            let (media_channel, _) = channel(&[
                r#"{"type":"INVALID_REQUEST","requestId":1,"reason":"INVALID_MEDIA_SESSION_ID"}"#,
            ]);
            let error = media_channel.pause("web-1".to_string(), 7).unwrap_err();
            assert_eq!(
                CastError::request(&error).failure,
                CastFailure::SessionEnded
            );

            // A receiver that hangs up mid-request.
            let (media_channel, _) = channel(&[]);
            let error = media_channel
                .seek("web-1".to_string(), 7, Some(5.0), None)
                .unwrap_err();
            assert_eq!(
                CastError::request(&error).failure,
                CastFailure::ConnectionLost
            );
        }

        #[test]
        fn load_encodes_episode_track_and_generic_metadata_types() {
            let mut ep = request(Some(2700.0), 0, None);
            ep.metadata = Some(CastMetadata::Episode {
                series_title: Some("Synthetic Series".into()),
                episode_title: Some("Pilot".into()),
                season: Some(1),
                episode: Some(2),
                images: vec!["https://image.example.test/show.jpg".into()],
            });
            let wire = load(&ep);
            assert_eq!(wire["media"]["metadata"]["metadataType"], 2);
            assert_eq!(wire["media"]["metadata"]["seriesTitle"], "Synthetic Series");
            assert_eq!(wire["media"]["metadata"]["title"], "Pilot");
            assert_eq!(wire["media"]["metadata"]["season"], 1);
            assert_eq!(wire["media"]["metadata"]["episode"], 2);
            assert_eq!(
                wire["media"]["metadata"]["images"][0]["url"],
                "https://image.example.test/show.jpg"
            );

            let mut track = request(Some(210.0), 0, None);
            track.content_type = "audio/flac".into();
            track.metadata = Some(CastMetadata::Track {
                title: "Synthetic Song".into(),
                artist: Some("Synthetic Band".into()),
                album: Some("Synthetic Album".into()),
                images: vec![],
            });
            let wire = load(&track);
            assert_eq!(wire["media"]["metadata"]["metadataType"], 3);
            assert_eq!(wire["media"]["metadata"]["title"], "Synthetic Song");
            assert_eq!(wire["media"]["metadata"]["artist"], "Synthetic Band");
            assert_eq!(wire["media"]["metadata"]["albumName"], "Synthetic Album");

            let mut book = request(Some(3600.0), 0, None);
            book.metadata = Some(CastMetadata::Generic {
                title: "Synthetic Book".into(),
                subtitle: Some("Chapter 1".into()),
                images: vec![],
            });
            let wire = load(&book);
            assert_eq!(wire["media"]["metadata"]["metadataType"], 0);
            assert_eq!(wire["media"]["metadata"]["title"], "Synthetic Book");
            assert_eq!(wire["media"]["metadata"]["subtitle"], "Chapter 1");
        }

        #[test]
        fn tv_show_metadata_decodes_title_and_legacy_subtitle_fallback() {
            for (metadata_json, expected_title) in [
                (
                    r#"{"metadataType":2,"seriesTitle":"Synthetic Series","title":"Pilot","season":1,"episode":2,"images":[]}"#,
                    "Pilot",
                ),
                (
                    r#"{"metadataType":2,"seriesTitle":"Synthetic Series","subtitle":"Legacy Pilot","season":1,"episode":2,"images":[]}"#,
                    "Legacy Pilot",
                ),
                (
                    r#"{"metadataType":2,"seriesTitle":"Synthetic Series","title":"Preferred Pilot","subtitle":"Legacy Pilot","season":1,"episode":2,"images":[]}"#,
                    "Preferred Pilot",
                ),
            ] {
                let reply = format!(
                    r#"{{"type":"MEDIA_STATUS","requestId":1,"status":[{{"mediaSessionId":7,"playbackRate":1,"playerState":"PLAYING","currentTime":10,"supportedMediaCommands":15,"media":{{"contentId":"http://media.test/s","streamType":"BUFFERED","contentType":"video/mp4","metadata":{metadata_json}}}}}]}}"#
                );
                let (media_channel, _) = channel(&[&reply]);
                let status = media_channel
                    .get_status("web-1".to_string(), Some(7))
                    .unwrap();
                match status.entries[0]
                    .media
                    .as_ref()
                    .and_then(|media| media.metadata.as_ref())
                {
                    Some(Metadata::TvShow(tv)) => {
                        assert_eq!(tv.series_title.as_deref(), Some("Synthetic Series"));
                        assert_eq!(tv.episode_title.as_deref(), Some(expected_title));
                        assert_eq!(tv.season, Some(1));
                        assert_eq!(tv.episode, Some(2));
                    }
                    other => panic!("expected TvShow metadata, got {other:?}"),
                }
            }
        }

        #[test]
        fn receiver_load_cancelled_and_invalid_player_state_map_to_actionable_failures() {
            let (media, tracks, active) = sdk_load(&request(None, 0, None));
            let (media_channel, _) = channel(&[r#"{"type":"LOAD_CANCELLED","requestId":1}"#]);
            let error = media_channel
                .load_with_tracks(
                    "web-1".to_string(),
                    "session-1".to_string(),
                    &media,
                    &tracks,
                    &active,
                    LoadOptions::default(),
                )
                .unwrap_err();
            assert_eq!(CastError::request(&error).failure, CastFailure::LoadFailed);

            let (media_channel, _) = channel(&[r#"{"type":"INVALID_PLAYER_STATE","requestId":1}"#]);
            let error = media_channel.pause("web-1".to_string(), 7).unwrap_err();
            assert_eq!(CastError::request(&error).failure, CastFailure::Rejected);
        }
    }
}
