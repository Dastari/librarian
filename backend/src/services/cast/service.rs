use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use mdns_sd::{DaemonStatus, ServiceDaemon, ServiceEvent};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use url::Host;

use super::connection::{
    CastConnectionPool, CastConnector, CastLink, CastLoadRequest, MediaCommand, PoolSettings,
    RustCastConnector,
};
use super::error::{CastError, CastFailure};
use super::media_origin::{
    self, MediaOrigin, MediaOriginConfig, MediaOriginError, select_media_origin,
};
use super::{CastGrantClaims, CastGrantSigner, describe};
use crate::services::manager::{Service, ServiceHealth, ServicesManager};
use crate::services::transcode::ffmpeg::OutputLimit;

const CHROMECAST_SERVICE_TYPE: &str = "_googlecast._tcp.local.";
const DLNA_MULTICAST_ADDR: &str = "239.255.255.250:1900";
const CAST_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// How often idle pooled connections are pinged or released.
const POOL_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CastDeviceType {
    Chromecast,
    ChromecastAudio,
    DlnaRenderer,
    Unknown,
}

impl CastDeviceType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Chromecast => "CHROMECAST",
            Self::ChromecastAudio => "CHROMECAST_AUDIO",
            Self::DlnaRenderer => "DLNA_RENDERER",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredCastDevice {
    pub name: String,
    pub address: String,
    pub port: i32,
    pub model: Option<String>,
    pub device_type: CastDeviceType,
    pub last_seen_at: String,
    /// The maker, when the receiver says (UPnP descriptions do; Google Cast does not).
    #[serde(default)]
    pub manufacturer: Option<String>,
    /// A stable identifier that survives an address change: the Cast `id` or the UPnP UDN.
    #[serde(default)]
    pub receiver_id: Option<String>,
    /// What discovery learned, kept as `CastDevice.discoveryDetails` (JSON).
    #[serde(default)]
    pub details: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CastLaunchResult {
    pub duration: Option<f64>,
    pub receiver_transport_id: String,
    pub receiver_session_id: String,
    pub media_session_id: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CastPlaybackMode {
    Direct,
    Remux,
    Transcode,
    Unsupported,
}

impl CastPlaybackMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "DIRECT",
            Self::Remux => "REMUX",
            Self::Transcode => "TRANSCODE",
            Self::Unsupported => "UNSUPPORTED",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CastPlaybackDecision {
    pub mode: CastPlaybackMode,
    pub reason: &'static str,
    /// The ceiling a converted video keeps to (#85); only for `Transcode`.
    pub limit: Option<OutputLimit>,
}

impl CastPlaybackDecision {
    fn new(mode: CastPlaybackMode, reason: &'static str) -> Self {
        Self {
            mode,
            reason,
            limit: None,
        }
    }
}

/// What the playback decision needs to know about a file.
#[derive(Clone, Copy, Debug, Default)]
pub struct CastMediaProfile<'a> {
    pub container: Option<&'a str>,
    pub video_codec: Option<&'a str>,
    pub audio_codec: Option<&'a str>,
    pub height: Option<i32>,
    /// Overall bitrate in bits per second, as analysis records it.
    pub bitrate: Option<i32>,
    pub is_hdr: bool,
}

#[derive(Clone, Debug)]
pub struct CastRemoteStatus {
    pub player_state: String,
    /// Only an explicit receiver FINISHED marks a title complete.
    pub finished: bool,
    pub current_position: f64,
    pub duration: Option<f64>,
    pub volume: f64,
    pub is_muted: bool,
}

#[derive(Clone)]
pub struct CastServiceConfig {
    /// How the address receivers fetch media from is chosen (Q157).
    pub media_origin: MediaOriginConfig,
    pub auto_discovery: bool,
    pub discovery_interval_secs: u64,
    pub discovery_timeout_ms: u64,
    pub discovery_retention_days: u64,
    /// Let the saved Cast settings (auto-discovery and interval) override
    /// `auto_discovery` and `discovery_interval_secs` when the service starts.
    /// The fields above are then the defaults for a database with no saved row.
    pub use_persisted_settings: bool,
    pub grant_secret: Vec<u8>,
}

impl std::fmt::Debug for CastServiceConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CastServiceConfig")
            .field(
                "advertised_media_url",
                &self.media_origin.advertised_media_url.is_some(),
            )
            .field("auto_discovery", &self.auto_discovery)
            .field("discovery_interval_secs", &self.discovery_interval_secs)
            .field("discovery_timeout_ms", &self.discovery_timeout_ms)
            .field("discovery_retention_days", &self.discovery_retention_days)
            .field("use_persisted_settings", &self.use_persisted_settings)
            .field("grant_secret", &"[REDACTED]")
            .finish()
    }
}

impl Default for CastServiceConfig {
    fn default() -> Self {
        Self {
            media_origin: MediaOriginConfig {
                advertised_media_url: None,
                listen_host: None,
                port: 3001,
            },
            auto_discovery: true,
            discovery_interval_secs: 30,
            discovery_timeout_ms: 1500,
            discovery_retention_days: 30,
            // The default is hermetic: tests choose their own discovery settings.
            use_persisted_settings: false,
            grant_secret: b"test-only-cast-grant-secret".to_vec(),
        }
    }
}

/// Original server-issued authority and the receiver IDs returned by LOAD.
/// This state is deliberately not reconstructed from a historical database row.
#[derive(Clone)]
pub(crate) struct ManagedCastSession {
    pub claims: CastGrantClaims,
    pub transport_id: String,
    pub receiver_session_id: String,
    pub media_session_id: i32,
    /// Subtitle id to receiver track id, as offered in LOAD (#85).
    pub text_tracks: Vec<(String, u32)>,
    pub active_subtitle_id: Option<String>,
}

/// Receiver-scoped admission retained through I/O and checkpoint commit.
/// Workers keep a clone until the SDK call actually exits, even after timeout.
pub struct CastSessionOperation {
    endpoint: SocketAddr,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

#[cfg(test)]
type TestRoute = dyn Fn(IpAddr) -> std::io::Result<IpAddr> + Send + Sync;

#[cfg(test)]
type TestControlTransport = dyn Fn(&str, u16, &str) -> Result<()> + Send + Sync;

pub struct CastService {
    manager: Weak<ServicesManager>,
    config: CastServiceConfig,
    runtime_settings: TokioRwLock<CastRuntimeSettings>,
    discovered_devices: Arc<RwLock<HashMap<String, DiscoveredCastDevice>>>,
    discovery_task: TokioRwLock<Option<JoinHandle<()>>>,
    mdns_daemon: Arc<TokioRwLock<Option<ServiceDaemon>>>,
    mdns_discovery_lock: Arc<TokioMutex<()>>,
    grant_signer: CastGrantSigner,
    command_slots: Arc<Semaphore>,
    device_command_locks: Arc<TokioRwLock<HashMap<String, Arc<TokioMutex<()>>>>>,
    discovery_status: Arc<RwLock<DiscoveryStatus>>,
    session_monitors: TokioMutex<HashMap<String, JoinHandle<()>>>,
    // Separate from the socket executor lock: admission, I/O and checkpoint
    // commit are one ordered operation, including LOAD and monitor retirement.
    session_operations: RwLock<HashMap<SocketAddr, Arc<TokioMutex<()>>>>,
    managed_sessions: RwLock<HashMap<String, ManagedCastSession>>,
    /// One reusable connection per receiver (#84).
    pool: Arc<CastConnectionPool>,
    pool_sweeper: TokioMutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    test_control_transport: RwLock<Option<Arc<TestControlTransport>>>,
    #[cfg(test)]
    test_route: RwLock<Option<Arc<TestRoute>>>,
    #[cfg(test)]
    runtime_settings_applied: std::sync::atomic::AtomicUsize,
}

#[derive(Clone, Copy, Debug)]
struct CastRuntimeSettings {
    auto_discovery: bool,
    discovery_interval_secs: u64,
    discovery_timeout_ms: u64,
}

#[derive(Clone, Debug, Default)]
struct DiscoveryStatus {
    last_success_at: Option<String>,
    last_error: Option<String>,
}

impl CastService {
    pub fn new(manager: Weak<ServicesManager>, config: CastServiceConfig) -> Self {
        let grant_signer = CastGrantSigner::derive(&config.grant_secret);
        let runtime_settings = CastRuntimeSettings {
            auto_discovery: config.auto_discovery,
            discovery_interval_secs: config.discovery_interval_secs,
            discovery_timeout_ms: config.discovery_timeout_ms,
        };
        Self {
            manager,
            config,
            runtime_settings: TokioRwLock::new(runtime_settings),
            discovered_devices: Arc::new(RwLock::new(HashMap::new())),
            discovery_task: TokioRwLock::new(None),
            mdns_daemon: Arc::new(TokioRwLock::new(None)),
            mdns_discovery_lock: Arc::new(TokioMutex::new(())),
            grant_signer,
            command_slots: Arc::new(Semaphore::new(4)),
            device_command_locks: Arc::new(TokioRwLock::new(HashMap::new())),
            discovery_status: Arc::new(RwLock::new(DiscoveryStatus::default())),
            session_monitors: TokioMutex::new(HashMap::new()),
            session_operations: RwLock::new(HashMap::new()),
            managed_sessions: RwLock::new(HashMap::new()),
            pool: Arc::new(CastConnectionPool::new(
                Arc::new(RustCastConnector),
                PoolSettings::default(),
            )),
            pool_sweeper: TokioMutex::new(None),
            #[cfg(test)]
            test_control_transport: RwLock::new(None),
            #[cfg(test)]
            test_route: RwLock::new(None),
            #[cfg(test)]
            runtime_settings_applied: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(crate) async fn lock_session_operations(
        &self,
        address: &str,
        port: u16,
    ) -> Result<Arc<CastSessionOperation>> {
        let (address, port) = Self::validate_target(address, i32::from(port))?;
        let endpoint = SocketAddr::new(address, port);
        let lock = {
            let mut locks = self.session_operations.write();
            Arc::clone(
                locks
                    .entry(endpoint)
                    .or_insert_with(|| Arc::new(TokioMutex::new(()))),
            )
        };
        Ok(Arc::new(CastSessionOperation {
            endpoint,
            _guard: lock.lock_owned().await,
        }))
    }

    pub(crate) fn managed_session(&self, id: &str) -> Option<ManagedCastSession> {
        self.managed_sessions.read().get(id).cloned()
    }

    /// Call under session_operations before LOAD, so old controls/monitors can
    /// never operate on replacement playback, including receiver-global volume.
    #[cfg(test)]
    pub(crate) fn release_receiver(
        &self,
        device_id: &str,
        address: &str,
        port: u16,
    ) -> Vec<CastGrantClaims> {
        self.take_receiver_sessions(device_id, address, port)
            .into_iter()
            .map(|session| session.claims)
            .collect()
    }

    fn take_receiver_sessions(
        &self,
        device_id: &str,
        address: &str,
        port: u16,
    ) -> Vec<ManagedCastSession> {
        let endpoint = Self::validate_target(address, i32::from(port)).ok();
        let mut sessions = self.managed_sessions.write();
        let mut retired = Vec::new();
        let ids = sessions
            .iter()
            .filter(|(_, session)| {
                session.claims.receiver_device_id == device_id
                    || endpoint.is_some_and(|endpoint| {
                        Self::validate_target(
                            &session.claims.receiver_address,
                            i32::from(session.claims.receiver_port),
                        )
                        .ok()
                            == Some(endpoint)
                    })
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            retired.extend(sessions.remove(&id));
        }
        retired
    }

    /// Replacement playback on a receiver: forget the managed sessions and stop
    /// their monitors, which would otherwise race the replacement to the
    /// session rows. The rows themselves are ended by the `CastSession` create
    /// hook (`end_other_active_cast_sessions`), the single owner of that outcome.
    /// Call under `lock_session_operations`, which the monitors also take.
    pub(crate) async fn retire_receiver_sessions(
        &self,
        device_id: &str,
        address: &str,
        port: u16,
    ) -> usize {
        let released = self.take_receiver_sessions(device_id, address, port);
        let mut monitors = self.session_monitors.lock().await;
        for session in &released {
            if let Some(monitor) = monitors.remove(&session.claims.session_id) {
                monitor.abort();
            }
        }
        released.len()
    }

    /// A deleted device must not keep playing: stop every managed session on
    /// it, then forget them. The rows are ended by the `CastDevice` delete hook
    /// in the deleting transaction; this is the hardware half, run after commit.
    pub(crate) async fn stop_device_sessions(&self, device_id: &str) -> Result<usize> {
        let mut endpoints = self
            .managed_sessions
            .read()
            .values()
            .filter(|session| session.claims.receiver_device_id == device_id)
            .map(|session| {
                (
                    session.claims.receiver_address.clone(),
                    session.claims.receiver_port,
                )
            })
            .collect::<Vec<_>>();
        endpoints.sort();
        endpoints.dedup();
        let mut stopped = 0;
        let mut first_error = None;
        for (address, port) in endpoints {
            let operation = self.lock_session_operations(&address, port).await?;
            // Taken under the guard so a concurrent control or monitor tick
            // either finished before this or finds the session gone.
            let released = self.take_receiver_sessions(device_id, &address, port);
            {
                let mut monitors = self.session_monitors.lock().await;
                for session in &released {
                    if let Some(monitor) = monitors.remove(&session.claims.session_id) {
                        monitor.abort();
                    }
                }
            }
            for session in released {
                match self
                    .stop(
                        &operation,
                        &session.claims.receiver_address,
                        session.claims.receiver_port,
                        &session.transport_id,
                        session.media_session_id,
                    )
                    .await
                {
                    Ok(()) => stopped += 1,
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(stopped),
        }
    }

    pub(crate) fn manage_session(
        &self,
        claims: CastGrantClaims,
        transport_id: String,
        receiver_session_id: String,
        media_session_id: i32,
    ) {
        self.managed_sessions.write().insert(
            claims.session_id.clone(),
            ManagedCastSession {
                claims,
                transport_id,
                receiver_session_id,
                media_session_id,
                text_tracks: Vec::new(),
                active_subtitle_id: None,
            },
        );
    }

    /// Record the text tracks LOAD offered and the one switched on.
    pub(crate) fn set_session_text_tracks(
        &self,
        id: &str,
        text_tracks: Vec<(String, u32)>,
        active_subtitle_id: Option<String>,
    ) {
        if let Some(session) = self.managed_sessions.write().get_mut(id) {
            session.text_tracks = text_tracks;
            session.active_subtitle_id = active_subtitle_id;
        }
    }

    pub(crate) fn set_active_subtitle(&self, id: &str, subtitle_id: Option<String>) {
        if let Some(session) = self.managed_sessions.write().get_mut(id) {
            session.active_subtitle_id = subtitle_id;
        }
    }

    /// The receiver connection pool, for diagnostics and tests.
    pub fn connection_pool(&self) -> &Arc<CastConnectionPool> {
        &self.pool
    }

    #[cfg(test)]
    pub(crate) fn set_test_connector(&self, connector: Arc<dyn CastConnector>) {
        self.pool.set_connector(connector);
    }

    pub(crate) fn forget_session(&self, id: &str) {
        self.managed_sessions.write().remove(id);
    }

    #[cfg(test)]
    pub(crate) fn set_test_control_transport(&self, transport: Arc<TestControlTransport>) {
        *self.test_control_transport.write() = Some(transport);
    }

    /// The origin this receiver should fetch media from, or why none works.
    pub fn media_origin_for(&self, receiver: IpAddr) -> Result<MediaOrigin, MediaOriginError> {
        #[cfg(test)]
        if let Some(route) = self.test_route.read().clone() {
            return select_media_origin(&self.config.media_origin, receiver, |ip| route(ip));
        }
        select_media_origin(
            &self.config.media_origin,
            receiver,
            media_origin::route_local_address,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_test_route(&self, route: Arc<TestRoute>) {
        *self.test_route.write() = Some(route);
    }

    pub fn mint_grant(&self, claims: &CastGrantClaims) -> Result<String> {
        self.grant_signer.sign(claims)
    }

    pub fn verify_grant(&self, grant: &str, now_unix: i64) -> Result<CastGrantClaims> {
        self.grant_signer.verify(grant, now_unix)
    }

    pub fn validate_target(address: &str, port: i32) -> Result<(IpAddr, u16)> {
        let port = u16::try_from(port)
            .ok()
            .filter(|port| *port > 0)
            .context("Cast port must be between 1 and 65535")?;
        let address: IpAddr = address
            .trim()
            .parse()
            .context("Cast address must be a literal LAN IP address")?;
        let allowed = match address {
            IpAddr::V4(address) => address.is_private() || address.is_link_local(),
            IpAddr::V6(address) => {
                address.is_unicast_link_local() || (address.segments()[0] & 0xfe00) == 0xfc00
            }
        };
        if !allowed || address.is_loopback() || address.is_unspecified() || address.is_multicast() {
            anyhow::bail!("Cast destination is outside the allowed LAN address ranges");
        }
        Ok((address, port))
    }

    pub fn validate_position(position: f64) -> Result<f64> {
        if !position.is_finite() || position < 0.0 {
            anyhow::bail!("Cast playback position must be a finite non-negative number");
        }
        Ok(position)
    }

    pub fn validate_volume(volume: f64) -> Result<f32> {
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            anyhow::bail!("Cast volume must be a finite number between 0 and 1");
        }
        Ok(volume as f32)
    }

    /// The quality ceiling for a receiver: its own capability, lowered by the
    /// chosen Cast quality. `None` for audio receivers, which get no video.
    pub fn quality_limit(
        device_type: CastDeviceType,
        model: Option<&str>,
        preferred_quality: Option<&str>,
    ) -> Option<OutputLimit> {
        if device_type == CastDeviceType::ChromecastAudio {
            return None;
        }
        let model = model.map(str::to_ascii_lowercase).unwrap_or_default();
        // Ultra and the 4K Google TV decode 2160p; the rest stop at 1080p.
        let uhd = model.contains("ultra") || (model.contains("google tv") && !model.contains("hd"));
        let (device_height, device_kbps) = if uhd { (2160, 40_000) } else { (1080, 20_000) };
        let (chosen_height, chosen_kbps) = match preferred_quality
            .map(|quality| quality.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("2160p") => (2160, 40_000),
            Some("1080p") => (1080, 12_000),
            Some("720p") => (720, 6_000),
            Some("480p") => (480, 3_000),
            _ => (u32::MAX, u32::MAX),
        };
        Some(OutputLimit {
            max_height: device_height.min(chosen_height),
            max_video_kbps: device_kbps.min(chosen_kbps),
        })
    }

    /// Direct, remux, transcode or unsupported for this receiver and file,
    /// with the receiver's profile, resolution and bitrate limits applied:
    /// a source over a limit is converted within it, never sent as is.
    pub fn decide_playback(
        device_type: CastDeviceType,
        model: Option<&str>,
        media: &CastMediaProfile<'_>,
        transcode_incompatible: bool,
        preferred_quality: Option<&str>,
    ) -> CastPlaybackDecision {
        let video_codec = media.video_codec;
        if device_type == CastDeviceType::ChromecastAudio && video_codec.is_some() {
            return CastPlaybackDecision::new(
                CastPlaybackMode::Unsupported,
                "audio-only receiver cannot play a video stream",
            );
        }
        // Apply a video ceiling unless analysis proved the file is audio-only.
        let may_have_video = video_codec.is_some() || media.audio_codec.is_none();
        let limit = may_have_video
            .then(|| Self::quality_limit(device_type, model, preferred_quality))
            .flatten();
        let transcode = |reason| {
            if transcode_incompatible {
                CastPlaybackDecision {
                    mode: CastPlaybackMode::Transcode,
                    reason,
                    limit,
                }
            } else {
                CastPlaybackDecision::new(
                    CastPlaybackMode::Unsupported,
                    "quality reduction requires Cast transcoding, which is disabled",
                )
            }
        };
        if let Some(limit) = limit {
            if media
                .height
                .is_some_and(|height| height > 0 && height.unsigned_abs() > limit.max_height)
            {
                return transcode("source resolution exceeds the receiver or Cast quality limit");
            }
            if media.bitrate.is_some_and(|bitrate| {
                bitrate > 0
                    && u64::from(bitrate.unsigned_abs())
                        > u64::from(limit.max_video_kbps).saturating_mul(1000)
            }) {
                return transcode("source bitrate exceeds the receiver or Cast quality limit");
            }
        }

        let container = media.container.map(str::to_ascii_lowercase);
        let video = video_codec.map(str::to_ascii_lowercase);
        let audio = media.audio_codec.map(str::to_ascii_lowercase);
        let is_hdr = media.is_hdr;
        let enhanced_model = model.is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("ultra")
                || value.contains("google tv")
                || value.contains("chromecast hd")
        });
        let video_direct = match video.as_deref() {
            None => true,
            Some(value)
                if value.contains("h264")
                    || value.contains("avc")
                    || value.contains("vp8")
                    || value.contains("vp9") =>
            {
                true
            }
            Some(value) if value.contains("hevc") || value.contains("h265") => {
                enhanced_model && !is_hdr
            }
            Some(_) => false,
        };
        let audio_direct = match audio.as_deref() {
            None => true,
            Some(value)
                if ["aac", "mp3", "opus", "vorbis", "flac"]
                    .iter()
                    .any(|codec| value.contains(codec)) =>
            {
                true
            }
            Some(_) => false,
        };
        // FFmpeg reports WebM as the shared `matroska,webm` demuxer. Treating
        // the mere presence of `webm` as direct-play capable would therefore
        // incorrectly direct-play H.264/AAC MKV files. The WebM family is
        // direct only when its codecs also conform to WebM.
        let container_direct = container.as_deref().is_some_and(|value| {
            let has = |expected: &str| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(expected))
            };
            let mp4_family = ["mp4", "mov", "m4a"].iter().any(|name| has(name));
            let audio_family = ["mp3", "flac", "wav", "ogg"].iter().any(|name| has(name));
            let webm_video = video.as_deref().is_none_or(|codec| {
                codec.contains("vp8") || codec.contains("vp9") || codec.contains("av1")
            });
            let webm_audio = audio
                .as_deref()
                .is_none_or(|codec| codec.contains("opus") || codec.contains("vorbis"));
            mp4_family || audio_family || (has("webm") && webm_video && webm_audio)
        });
        let analysis_known = container.is_some() && (video.is_some() || audio.is_some());

        if analysis_known && container_direct && video_direct && audio_direct {
            CastPlaybackDecision::new(
                CastPlaybackMode::Direct,
                "container and codecs match the receiver capability profile",
            )
        } else if analysis_known && video_direct && audio_direct {
            CastPlaybackDecision::new(
                CastPlaybackMode::Remux,
                "codecs are compatible but the container requires HLS remuxing",
            )
        } else if transcode_incompatible {
            CastPlaybackDecision {
                mode: CastPlaybackMode::Transcode,
                reason: if analysis_known {
                    "one or more codecs require a conservative HLS transcode"
                } else {
                    "media analysis is incomplete; conservative Cast transcode selected"
                },
                limit,
            }
        } else {
            CastPlaybackDecision::new(
                CastPlaybackMode::Unsupported,
                if analysis_known {
                    "receiver compatibility requires transcoding, which is disabled"
                } else {
                    "media analysis is incomplete and Cast transcoding is disabled"
                },
            )
        }
    }

    pub async fn discover_now(&self) -> Result<Vec<DiscoveredCastDevice>> {
        let timeout_ms = self.runtime_settings.read().await.discovery_timeout_ms;
        let devices = match self.discover_once(timeout_ms).await {
            Ok(devices) => {
                let mut status = self.discovery_status.write();
                status.last_success_at = Some(chrono::Utc::now().to_rfc3339());
                status.last_error = None;
                devices
            }
            Err(error) => {
                self.discovery_status.write().last_error =
                    Some("Cast discovery scan failed".to_string());
                return Err(error);
            }
        };
        {
            let mut guard = self.discovered_devices.write();
            for device in &devices {
                let key = format!("{}:{}", device.address, device.port);
                guard.insert(key, device.clone());
            }
        }
        Ok(devices)
    }

    pub async fn apply_runtime_settings(
        &self,
        auto_discovery: bool,
        discovery_interval_secs: u64,
    ) -> Result<()> {
        if !(5..=86_400).contains(&discovery_interval_secs) {
            anyhow::bail!("Cast discovery interval must be between 5 and 86400 seconds");
        }
        #[cfg(test)]
        self.runtime_settings_applied
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        {
            let mut settings = self.runtime_settings.write().await;
            settings.auto_discovery = auto_discovery;
            settings.discovery_interval_secs = discovery_interval_secs;
        }
        if let Some(handle) = self.discovery_task.write().await.take() {
            handle.abort();
        }
        if auto_discovery {
            self.start_discovery_loop().await;
        }
        Ok(())
    }

    /// The auto-discovery switch and interval currently in force.
    pub async fn discovery_settings(&self) -> (bool, u64) {
        let settings = *self.runtime_settings.read().await;
        (settings.auto_discovery, settings.discovery_interval_secs)
    }

    #[cfg(test)]
    pub(crate) fn runtime_settings_applied(&self) -> usize {
        self.runtime_settings_applied
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) async fn discovery_loop_running(&self) -> bool {
        self.discovery_task
            .read()
            .await
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    /// Persisted settings take precedence over the environment defaults the
    /// service was built with; see `CastSetting` in the Settings screen.
    async fn load_persisted_settings(&self) {
        let Some(manager) = self.manager.upgrade() else {
            return;
        };
        let Some((auto_discovery, interval)) =
            crate::graphql::entities::cast::persisted_discovery_settings(&manager).await
        else {
            return;
        };
        let mut settings = self.runtime_settings.write().await;
        settings.auto_discovery = auto_discovery;
        settings.discovery_interval_secs = interval;
        info!(
            auto_discovery,
            discovery_interval_secs = interval,
            "Applied persisted Cast discovery settings"
        );
    }

    async fn start_discovery_loop(&self) {
        let settings = *self.runtime_settings.read().await;
        if !settings.auto_discovery {
            return;
        }
        let mut guard = self.discovery_task.write().await;
        if guard.is_some() {
            return;
        }
        let discovered_devices = Arc::clone(&self.discovered_devices);
        let mdns_daemon = Arc::clone(&self.mdns_daemon);
        let mdns_discovery_lock = Arc::clone(&self.mdns_discovery_lock);
        let discovery_status = Arc::clone(&self.discovery_status);
        let manager = self.manager.clone();
        let discovery_retention_days = self.config.discovery_retention_days;
        *guard = Some(tokio::spawn(async move {
            let mut ticker =
                tokio::time::interval(Duration::from_secs(settings.discovery_interval_secs.max(5)));
            loop {
                ticker.tick().await;
                match CastService::discover_once_with(
                    Arc::clone(&mdns_daemon),
                    Arc::clone(&mdns_discovery_lock),
                    settings.discovery_timeout_ms.max(250),
                )
                .await
                {
                    Ok(found) => {
                        {
                            let mut status = discovery_status.write();
                            status.last_success_at = Some(chrono::Utc::now().to_rfc3339());
                            status.last_error = None;
                        }
                        persist_discovered_devices(&manager, &found, discovery_retention_days)
                            .await;
                        let mut map = discovered_devices.write();
                        for device in found {
                            let key = format!("{}:{}", device.address, device.port);
                            map.insert(key, device);
                        }
                    }
                    Err(err) => {
                        discovery_status.write().last_error =
                            Some("Cast auto-discovery scan failed".to_string());
                        warn!(error = %err, "Cast auto-discovery scan failed");
                    }
                }
            }
        }));
    }

    pub async fn discovered_devices(&self) -> Vec<DiscoveredCastDevice> {
        self.discovered_devices.read().values().cloned().collect()
    }

    /// The MIME type sent in the receiver's LOAD request for a direct stream:
    /// the same answer `/stream` serves (`services::media_type`).
    pub fn infer_content_type(
        path: &str,
        content_type: Option<&str>,
        container: Option<&str>,
        video_codec: Option<&str>,
        audio_codec: Option<&str>,
    ) -> String {
        crate::services::media_type::media_content_type(
            path,
            content_type,
            container,
            video_codec,
            audio_codec,
        )
    }

    /// Launch the Default Media Receiver and LOAD `request` (with its metadata,
    /// duration and text tracks) on the receiver's pooled connection.
    pub async fn cast_media(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        request: CastLoadRequest,
    ) -> Result<CastLaunchResult> {
        Self::validate_position(request.start_position)?;
        self.run_pooled(operation, address, port, move |link| link.launch(&request))
            .await
    }

    /// Run a media command, then read the receiver's status on the same
    /// connection so the session reflects what the receiver actually did
    /// (#84). `None` when the receiver had nothing to report (after STOP, or
    /// under the test transport).
    #[allow(clippy::too_many_arguments)]
    async fn media_command(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        transport_id: &str,
        media_session_id: i32,
        command: MediaCommand,
        #[cfg_attr(not(test), allow(unused_variables))] action: &'static str,
    ) -> Result<Option<CastRemoteStatus>> {
        // Bound first: a guard in the `if let` would be held across `.await`.
        #[cfg(test)]
        let test_transport = self.test_control_transport.read().clone();
        #[cfg(test)]
        if let Some(transport) = test_transport {
            return self
                .run_device_command(operation, address, port, move |address, port| {
                    transport(&address, port, action).map(|()| None)
                })
                .await;
        }
        let transport_id = transport_id.to_string();
        self.run_pooled(operation, address, port, move |link| {
            link.media(&transport_id, media_session_id, command)?;
            if command == MediaCommand::Stop {
                return Ok(None);
            }
            // The command took effect; a failed read-back only loses the sync.
            Ok(link.status(&transport_id, media_session_id).ok())
        })
        .await
    }

    pub async fn play(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        transport_id: &str,
        media_session_id: i32,
    ) -> Result<Option<CastRemoteStatus>> {
        self.media_command(
            operation,
            address,
            port,
            transport_id,
            media_session_id,
            MediaCommand::Play,
            "play",
        )
        .await
    }

    pub async fn pause(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        transport_id: &str,
        media_session_id: i32,
    ) -> Result<Option<CastRemoteStatus>> {
        self.media_command(
            operation,
            address,
            port,
            transport_id,
            media_session_id,
            MediaCommand::Pause,
            "pause",
        )
        .await
    }

    pub async fn stop(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        transport_id: &str,
        media_session_id: i32,
    ) -> Result<()> {
        self.media_command(
            operation,
            address,
            port,
            transport_id,
            media_session_id,
            MediaCommand::Stop,
            "stop",
        )
        .await
        .map(drop)
    }

    pub async fn seek(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        transport_id: &str,
        media_session_id: i32,
        position: f64,
    ) -> Result<Option<CastRemoteStatus>> {
        Self::validate_position(position)?;
        self.media_command(
            operation,
            address,
            port,
            transport_id,
            media_session_id,
            MediaCommand::Seek(position),
            "seek",
        )
        .await
    }

    /// Switch the receiver's subtitle to `track_id`, or off (#85).
    pub async fn set_text_track(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        transport_id: &str,
        media_session_id: i32,
        track_id: Option<u32>,
    ) -> Result<()> {
        // Bound first: a guard in the `if let` would be held across `.await`.
        #[cfg(test)]
        let test_transport = self.test_control_transport.read().clone();
        #[cfg(test)]
        if let Some(transport) = test_transport {
            return self
                .run_device_command(operation, address, port, move |address, port| {
                    transport(&address, port, "set_text_track")
                })
                .await;
        }
        let transport_id = transport_id.to_string();
        self.run_pooled(operation, address, port, move |link| {
            link.set_text_track(&transport_id, media_session_id, track_id)
        })
        .await
    }

    pub async fn set_volume(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        volume: f32,
    ) -> Result<()> {
        let volume = Self::validate_volume(volume as f64)?;
        // Bound first: a guard in the `if let` would be held across `.await`.
        #[cfg(test)]
        let test_transport = self.test_control_transport.read().clone();
        #[cfg(test)]
        if let Some(transport) = test_transport {
            return self
                .run_device_command(operation, address, port, move |address, port| {
                    transport(&address, port, "set_volume")
                })
                .await;
        }
        self.run_pooled(operation, address, port, move |link| {
            link.set_volume(volume)
        })
        .await
    }

    pub async fn set_muted(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        muted: bool,
    ) -> Result<()> {
        // Bound first: a guard in the `if let` would be held across `.await`.
        #[cfg(test)]
        let test_transport = self.test_control_transport.read().clone();
        #[cfg(test)]
        if let Some(transport) = test_transport {
            return self
                .run_device_command(operation, address, port, move |address, port| {
                    transport(&address, port, "set_muted")
                })
                .await;
        }
        self.run_pooled(operation, address, port, move |link| link.set_muted(muted))
            .await
    }

    pub async fn session_status(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        transport_id: &str,
        media_session_id: i32,
    ) -> Result<CastRemoteStatus> {
        let transport_id = transport_id.to_string();
        self.run_pooled(operation, address, port, move |link| {
            link.status(&transport_id, media_session_id)
        })
        .await
    }

    /// Run `op` on the receiver's pooled connection inside the command
    /// executor (global slots, per-receiver lock, deadline).
    async fn run_pooled<T>(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        op: impl FnMut(&mut dyn CastLink) -> Result<T, CastError> + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        let pool = Arc::clone(&self.pool);
        self.run_device_command(operation, address, port, move |address, port| {
            let address: IpAddr = address
                .parse()
                .context("Cast address must be a literal LAN IP address")?;
            pool.run(SocketAddr::new(address, port), op)
                .map_err(anyhow::Error::new)
        })
        .await
    }

    pub async fn install_session_monitor(
        &self,
        session_id: String,
        monitor: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let mut monitors = self.session_monitors.lock().await;
        monitors.retain(|_, handle| !handle.is_finished());
        if let Some(existing) = monitors.remove(&session_id) {
            existing.abort();
        }
        monitors.insert(session_id, tokio::spawn(monitor));
    }

    async fn run_device_command<T, F>(
        &self,
        operation: &Arc<CastSessionOperation>,
        address: &str,
        port: u16,
        command: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(String, u16) -> Result<T> + Send + 'static,
    {
        let (address, port) = Self::validate_target(address, i32::from(port))?;
        if operation.endpoint != SocketAddr::new(address, port) {
            anyhow::bail!("Cast operation guard does not match the receiver endpoint");
        }
        let address = address.to_string();
        let key = format!("{address}:{port}");
        let device_lock = {
            let locks = self.device_command_locks.read().await;
            locks.get(&key).cloned()
        };
        let device_lock = match device_lock {
            Some(lock) => lock,
            None => {
                let mut locks = self.device_command_locks.write().await;
                Arc::clone(
                    locks
                        .entry(key)
                        .or_insert_with(|| Arc::new(TokioMutex::new(()))),
                )
            }
        };

        let permit = Arc::clone(&self.command_slots)
            .acquire_owned()
            .await
            .context("Cast command executor is unavailable")?;
        let device_guard = device_lock.lock_owned().await;
        let operation = Arc::clone(operation);
        let task = tokio::task::spawn_blocking(move || {
            // These guards intentionally live inside the blocking task. If the
            // async wait times out, the detached operation continues to consume
            // its global slot and per-device lock until it really exits.
            let _permit = permit;
            let _device_guard = device_guard;
            // Keep admission held after timeout/request cancellation until
            // this SDK call can no longer affect replacement playback.
            let _operation = operation;
            command(address, port)
        });

        match tokio::time::timeout(CAST_COMMAND_TIMEOUT, task).await {
            Ok(joined) => joined.context("Cast command worker failed")?,
            Err(_) => Err(anyhow::Error::new(CastError::new(
                CastFailure::Timeout,
                format!(
                    "command exceeded the {} second deadline",
                    CAST_COMMAND_TIMEOUT.as_secs()
                ),
            ))),
        }
    }

    /// Ping idle receiver connections and close those unused for a while
    /// (#84). Runs on the blocking pool: a ping is socket I/O.
    async fn start_pool_sweeper(&self) {
        let mut sweeper = self.pool_sweeper.lock().await;
        if sweeper.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
        let pool = Arc::clone(&self.pool);
        *sweeper = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(POOL_SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let pool = Arc::clone(&pool);
                if let Ok(report) =
                    tokio::task::spawn_blocking(move || pool.sweep(Instant::now())).await
                    && (report.released > 0 || report.lost > 0)
                {
                    debug!(
                        released = report.released,
                        lost = report.lost,
                        "Released idle or lost Cast receiver connections"
                    );
                }
            }
        }));
    }

    async fn discover_once(&self, timeout_ms: u64) -> Result<Vec<DiscoveredCastDevice>> {
        Self::discover_once_with(
            Arc::clone(&self.mdns_daemon),
            Arc::clone(&self.mdns_discovery_lock),
            timeout_ms,
        )
        .await
    }

    async fn discover_once_with(
        mdns_daemon: Arc<TokioRwLock<Option<ServiceDaemon>>>,
        mdns_discovery_lock: Arc<TokioMutex<()>>,
        timeout_ms: u64,
    ) -> Result<Vec<DiscoveredCastDevice>> {
        let mut out = Vec::new();
        let mdns =
            Self::discover_chromecast_mdns(mdns_daemon, mdns_discovery_lock, timeout_ms).await?;
        out.extend(mdns);
        let dlna = Self::discover_dlna_ssdp(timeout_ms).await?;
        out.extend(dlna);
        Ok(out)
    }

    async fn discover_chromecast_mdns(
        mdns_daemon: Arc<TokioRwLock<Option<ServiceDaemon>>>,
        mdns_discovery_lock: Arc<TokioMutex<()>>,
        timeout_ms: u64,
    ) -> Result<Vec<DiscoveredCastDevice>> {
        let _discovery_guard = mdns_discovery_lock.lock().await;
        let daemon = Self::get_or_create_mdns_daemon(&mdns_daemon).await?;
        let result = Self::browse_chromecast_mdns(daemon, timeout_ms).await;
        if result.is_err() {
            Self::reset_mdns_daemon(&mdns_daemon).await;
        }
        result
    }

    async fn get_or_create_mdns_daemon(
        mdns_daemon: &Arc<TokioRwLock<Option<ServiceDaemon>>>,
    ) -> Result<ServiceDaemon> {
        if let Some(daemon) = mdns_daemon.read().await.as_ref().cloned() {
            return Ok(daemon);
        }

        let mut guard = mdns_daemon.write().await;
        if let Some(daemon) = guard.as_ref().cloned() {
            return Ok(daemon);
        }

        let daemon =
            ServiceDaemon::new().context("Failed to create Chromecast mDNS discovery daemon")?;
        *guard = Some(daemon.clone());
        debug!(
            service_type = CHROMECAST_SERVICE_TYPE,
            "Created Chromecast mDNS discovery daemon"
        );
        Ok(daemon)
    }

    async fn browse_chromecast_mdns(
        daemon: ServiceDaemon,
        timeout_ms: u64,
    ) -> Result<Vec<DiscoveredCastDevice>> {
        tokio::task::spawn_blocking(move || -> Result<Vec<DiscoveredCastDevice>> {
            let mut devices = Vec::new();
            let receiver = daemon
                .browse(CHROMECAST_SERVICE_TYPE)
                .context("Failed to browse Chromecast mDNS service")?;

            let until = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < until {
                let remaining = until.saturating_duration_since(Instant::now());
                let wait = remaining.min(Duration::from_millis(250));
                match receiver.recv_timeout(wait) {
                    Ok(ServiceEvent::ServiceResolved(info)) => {
                        let txt: std::collections::BTreeMap<String, String> = info
                            .get_properties()
                            .iter()
                            .map(|property| {
                                (property.key().to_string(), property.val_str().to_string())
                            })
                            .collect();
                        let model = txt.get("md").cloned().filter(|value| !value.is_empty());
                        let reported_name = txt
                            .get("fn")
                            .cloned()
                            .filter(|value| !value.trim().is_empty());
                        let name = reported_name.clone().map_or_else(
                            || describe::name_from_service_instance(info.get_fullname()),
                            |name| name.trim().to_string(),
                        );
                        let ca = txt.get("ca").map(String::as_str);
                        let device_type = describe::google_cast_device_type(model.as_deref(), ca);
                        // One row per receiver: an IPv4 address when it has one,
                        // otherwise every address (link-local IPv6 included).
                        let mut addresses: Vec<String> = info
                            .get_addresses()
                            .iter()
                            .map(|address| address.to_string())
                            .collect();
                        addresses.sort();
                        let v4: Vec<String> = addresses
                            .iter()
                            .filter(|address| address.parse::<std::net::Ipv4Addr>().is_ok())
                            .cloned()
                            .collect();
                        let targets = if v4.is_empty() {
                            addresses.clone()
                        } else {
                            v4.into_iter().take(1).collect()
                        };
                        let details = describe::DiscoveryDetails {
                            protocol: describe::PROTOCOL_GOOGLE_CAST,
                            reported_name,
                            service_name: Some(info.get_fullname().to_string()),
                            hostname: Some(info.get_hostname().to_string()),
                            addresses: addresses.clone(),
                            capabilities: describe::cast_capabilities(ca),
                            running_app: txt.get("rs").cloned().filter(|value| !value.is_empty()),
                            txt: txt.clone(),
                            ..Default::default()
                        };
                        for address in targets {
                            devices.push(DiscoveredCastDevice {
                                name: name.clone(),
                                address,
                                port: info.get_port() as i32,
                                model: model.clone(),
                                device_type,
                                last_seen_at: chrono::Utc::now().to_rfc3339(),
                                manufacturer: None,
                                receiver_id: txt
                                    .get("id")
                                    .cloned()
                                    .filter(|value| !value.is_empty()),
                                details: details.to_json(),
                            });
                        }
                    }
                    Ok(_) => {}
                    Err(flume::RecvTimeoutError::Timeout) => {}
                    Err(flume::RecvTimeoutError::Disconnected) => break,
                }
            }

            if let Err(err) = daemon.stop_browse(CHROMECAST_SERVICE_TYPE) {
                warn!(
                    service_type = CHROMECAST_SERVICE_TYPE,
                    error = %err,
                    "Failed to stop Chromecast mDNS browse after discovery scan"
                );
            }

            Ok(devices)
        })
        .await?
    }

    async fn reset_mdns_daemon(mdns_daemon: &Arc<TokioRwLock<Option<ServiceDaemon>>>) {
        let daemon = {
            let mut guard = mdns_daemon.write().await;
            guard.take()
        };
        if let Some(daemon) = daemon {
            Self::shutdown_mdns_daemon(daemon).await;
        }
    }

    async fn shutdown_mdns_daemon(daemon: ServiceDaemon) {
        match tokio::task::spawn_blocking(move || -> Result<()> {
            let receiver = daemon
                .shutdown()
                .context("Failed to request Chromecast mDNS daemon shutdown")?;
            match receiver.recv_timeout(Duration::from_secs(2)) {
                Ok(DaemonStatus::Shutdown) => {
                    debug!("Chromecast mDNS discovery daemon shut down");
                }
                Ok(status) => {
                    warn!(
                        status = ?status,
                        "Chromecast mDNS daemon returned unexpected shutdown status"
                    );
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "Timed out waiting for Chromecast mDNS daemon shutdown"
                    );
                }
            }
            Ok(())
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    error = %err,
                    "Failed to shut down Chromecast mDNS discovery daemon"
                );
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "Failed to join Chromecast mDNS daemon shutdown task"
                );
            }
        }
    }

    async fn discover_dlna_ssdp(timeout_ms: u64) -> Result<Vec<DiscoveredCastDevice>> {
        let answers = tokio::task::spawn_blocking(move || -> Result<Vec<SsdpAnswer>> {
            let mut answers: Vec<SsdpAnswer> = Vec::new();
            let sockets = ssdp_sockets()?;

            let search = concat!(
                "M-SEARCH * HTTP/1.1\r\n",
                "HOST: 239.255.255.250:1900\r\n",
                "MAN: \"ssdp:discover\"\r\n",
                "MX: 1\r\n",
                "ST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n",
                "\r\n"
            );
            let mut sent = 0;
            for socket in &sockets {
                match socket.send_to(search.as_bytes(), DLNA_MULTICAST_ADDR) {
                    Ok(_) => sent += 1,
                    Err(error) => debug!(
                        local = ?socket.local_addr().ok(),
                        error = %error,
                        "Could not send the SSDP search from one interface"
                    ),
                }
            }
            if sent == 0 {
                anyhow::bail!("Failed to send SSDP discovery from any interface");
            }

            let until = Instant::now() + Duration::from_millis(timeout_ms);
            let mut buf = [0u8; 4096];
            while Instant::now() < until {
                let mut quiet = true;
                for socket in &sockets {
                    match socket.recv_from(&mut buf) {
                        Ok((len, src)) => {
                            quiet = false;
                            let response = String::from_utf8_lossy(&buf[..len]).to_string();
                            if !response.to_ascii_lowercase().contains("mediarenderer") {
                                continue;
                            }
                            let Some((address, port)) =
                                validated_ssdp_location_endpoint(&response, src.ip())
                            else {
                                warn!(
                                    source_address = %src.ip(),
                                    "Ignoring DLNA response without a safe same-device LOCATION"
                                );
                                continue;
                            };
                            // Renderers answer more than once; one entry per endpoint.
                            if answers
                                .iter()
                                .any(|answer| answer.address == address && answer.port == port)
                            {
                                continue;
                            }
                            answers.push(SsdpAnswer {
                                address,
                                port,
                                location: extract_ssdp_header(&response, "LOCATION"),
                                server: extract_ssdp_header(&response, "SERVER"),
                                usn: extract_ssdp_header(&response, "USN"),
                            });
                        }
                        Err(err)
                            if err.kind() == std::io::ErrorKind::WouldBlock
                                || err.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(err) => return Err(err).context("Failed reading SSDP response"),
                    }
                }
                if quiet {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }

            Ok(answers)
        })
        .await??;

        let mut devices = Vec::with_capacity(answers.len());
        for answer in answers {
            devices.push(describe_dlna_renderer(answer).await);
        }
        Ok(devices)
    }
}

async fn persist_discovered_devices(
    manager: &Weak<ServicesManager>,
    devices: &[DiscoveredCastDevice],
    retention_days: u64,
) {
    let Some(manager) = manager.upgrade() else {
        return;
    };
    let actor = crate::graphql::AuthUser::system_admin();
    for device in devices {
        if let Err(error) =
            crate::graphql::entities::cast::persist_discovered_device(&manager, &actor, device)
                .await
        {
            warn!(
                cast_address = %device.address,
                cast_port = device.port,
                error = ?error,
                "Failed to persist automatically discovered Cast device"
            );
        }
    }
    if let Err(error) = crate::graphql::entities::cast::prune_stale_discovered_devices(
        &manager,
        &actor,
        retention_days,
    )
    .await
    {
        warn!(
            error = ?error,
            retention_days,
            "Failed to prune stale automatically discovered Cast devices"
        );
    }
}

#[async_trait]
impl Service for CastService {
    fn name(&self) -> &str {
        "cast"
    }

    fn dependencies(&self) -> Vec<String> {
        vec!["graphql".to_string()]
    }

    async fn start(&self) -> Result<()> {
        if self.config.use_persisted_settings {
            self.load_persisted_settings().await;
        }
        let settings = *self.runtime_settings.read().await;
        if !(5..=86_400).contains(&settings.discovery_interval_secs) {
            anyhow::bail!("Cast discovery interval must be between 5 and 86400 seconds");
        }
        if !(250..=30_000).contains(&settings.discovery_timeout_ms) {
            anyhow::bail!("Cast discovery timeout must be between 250 and 30000 milliseconds");
        }
        if !(1..=3_650).contains(&self.config.discovery_retention_days) {
            anyhow::bail!("Cast discovery retention must be between 1 and 3650 days");
        }
        self.start_pool_sweeper().await;
        if !settings.auto_discovery {
            info!("Cast service started (auto discovery disabled)");
            return Ok(());
        }

        self.start_discovery_loop().await;

        info!("Cast service started (auto discovery enabled)");
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        for (_, monitor) in self.session_monitors.lock().await.drain() {
            monitor.abort();
        }
        if let Some(sweeper) = self.pool_sweeper.lock().await.take() {
            sweeper.abort();
        }
        let pool = Arc::clone(&self.pool);
        let _ = tokio::task::spawn_blocking(move || pool.release_all()).await;
        if let Some(handle) = self.discovery_task.write().await.take() {
            handle.abort();
        }
        let _discovery_guard = self.mdns_discovery_lock.lock().await;
        Self::reset_mdns_daemon(&self.mdns_daemon).await;
        info!("Cast service stopped");
        Ok(())
    }

    async fn health(&self) -> Result<ServiceHealth> {
        let settings = *self.runtime_settings.read().await;
        if settings.auto_discovery
            && self
                .discovery_task
                .read()
                .await
                .as_ref()
                .is_none_or(JoinHandle::is_finished)
        {
            return Ok(ServiceHealth::degraded(
                "Cast discovery worker exited unexpectedly",
            ));
        }
        let devices = self.discovered_devices.read().len();
        let status = self.discovery_status.read().clone();
        let message = format!(
            "{} discovered device(s); media origin {}; last successful discovery {}",
            devices,
            if self.config.media_origin.advertised_media_url.is_some() {
                "from LIBRARIAN_ADVERTISED_MEDIA_URL"
            } else {
                "chosen per receiver"
            },
            status.last_success_at.as_deref().unwrap_or("never")
        );
        Ok(if let Some(error) = status.last_error {
            ServiceHealth::degraded(format!("{message}; {error}"))
        } else {
            ServiceHealth::healthy().with_message(message)
        })
    }
}

trait ServiceHealthExt {
    fn with_message(self, message: String) -> ServiceHealth;
}

impl ServiceHealthExt for ServiceHealth {
    fn with_message(mut self, message: String) -> ServiceHealth {
        self.message = Some(message);
        self
    }
}

/// The IPv4 addresses SSDP searches go out of: every private or link-local
/// interface, skipping container bridges. A server on two networks (a NAS on a
/// LAN and a VLAN, say) would otherwise only search the default route's.
fn ssdp_interfaces() -> Vec<std::net::Ipv4Addr> {
    const SKIP: [&str; 6] = ["lo", "docker", "veth", "br-", "virbr", "cni"];
    let mut addresses: Vec<std::net::Ipv4Addr> = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, _)| !SKIP.iter().any(|prefix| name.starts_with(prefix)))
        .filter_map(|(_, address)| match address {
            IpAddr::V4(v4) if (v4.is_private() || v4.is_link_local()) && !v4.is_loopback() => {
                Some(v4)
            }
            _ => None,
        })
        .collect();
    addresses.sort();
    addresses.dedup();
    addresses
}

/// One non-blocking UDP socket per interface, each sending its multicast out of
/// that interface; one unbound socket when no interface could be listed.
fn ssdp_sockets() -> Result<Vec<UdpSocket>> {
    use socket2::{Domain, Protocol, Socket, Type};
    let mut sockets = Vec::new();
    for address in ssdp_interfaces() {
        let socket = (|| -> std::io::Result<UdpSocket> {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_multicast_if_v4(&address)?;
            socket.bind(&SocketAddr::from((address, 0)).into())?;
            socket.set_nonblocking(true)?;
            Ok(socket.into())
        })();
        match socket {
            Ok(socket) => sockets.push(socket),
            Err(error) => {
                debug!(%address, error = %error, "Could not open an SSDP socket on this interface")
            }
        }
    }
    if sockets.is_empty() {
        let socket = UdpSocket::bind("0.0.0.0:0").context("Failed to bind SSDP socket")?;
        socket
            .set_nonblocking(true)
            .context("Failed to set the SSDP socket non-blocking")?;
        sockets.push(socket);
    }
    Ok(sockets)
}

/// One renderer's SSDP reply, kept until its description has been read.
struct SsdpAnswer {
    address: IpAddr,
    port: u16,
    location: Option<String>,
    server: Option<String>,
    usn: Option<String>,
}

const UPNP_DESCRIPTION_TIMEOUT: Duration = Duration::from_secs(3);
const UPNP_DESCRIPTION_MAX_BYTES: usize = 256 * 1024;

/// Reads the UPnP description an SSDP reply points to (on the replying device
/// only, see `validated_ssdp_location_endpoint`) for the renderer's real name,
/// maker and model. A renderer whose description cannot be read is still listed,
/// named by its address, with the reason in its details.
async fn describe_dlna_renderer(answer: SsdpAnswer) -> DiscoveredCastDevice {
    let mut details = describe::DiscoveryDetails {
        protocol: describe::PROTOCOL_DLNA,
        description_url: answer.location.clone(),
        server: answer.server.clone(),
        usn: answer.usn.clone(),
        addresses: vec![answer.address.to_string()],
        ..Default::default()
    };
    let description = match answer.location.as_deref() {
        Some(location) => match fetch_upnp_description(location).await {
            Ok(description) => Some(description),
            Err(error) => {
                debug!(location, error = %error, "Could not read a DLNA renderer's description");
                details.description_error = Some(error.to_string());
                None
            }
        },
        None => None,
    };
    let description = description.unwrap_or_default();
    details.reported_name = description.friendly_name.clone();
    details.model_description = description.model_description.clone();
    details.model_number = description.model_number.clone();
    details.services = description.services.clone();
    let name = description
        .friendly_name
        .as_deref()
        .map(describe::tidy_friendly_name)
        .unwrap_or_else(|| format!("DLNA renderer ({})", answer.address));
    DiscoveredCastDevice {
        name,
        address: answer.address.to_string(),
        port: i32::from(answer.port),
        model: description.model_name.clone().or(answer.server.clone()),
        device_type: CastDeviceType::DlnaRenderer,
        last_seen_at: chrono::Utc::now().to_rfc3339(),
        manufacturer: description.manufacturer.clone(),
        receiver_id: description
            .udn
            .clone()
            .or_else(|| answer.usn.as_deref().and_then(describe::udn_from_usn)),
        details: details.to_json(),
    }
}

async fn fetch_upnp_description(location: &str) -> Result<describe::UpnpDescription> {
    // The policy factory's LAN profile (no redirects, short connect deadline),
    // with the description's own tighter overall deadline on top.
    let client = crate::services::http_client::outbound_client_builder(
        crate::services::http_client::OutboundHttpProfile::LocalService,
    )
    .timeout(UPNP_DESCRIPTION_TIMEOUT)
    .redirect(reqwest::redirect::Policy::none())
    .build()
    .context("Could not build the HTTP client")?;
    let mut response = client
        .get(location)
        .send()
        .await
        .context("The description did not answer")?
        .error_for_status()
        .context("The description answered with an error")?;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("The description stopped part way")?
    {
        body.extend_from_slice(&chunk);
        if body.len() > UPNP_DESCRIPTION_MAX_BYTES {
            anyhow::bail!("The description is larger than 256 KB");
        }
    }
    describe::parse_upnp_description(&String::from_utf8_lossy(&body))
        .context("The description is not valid XML")
}

fn extract_ssdp_header(response: &str, header: &str) -> Option<String> {
    let needle = format!("{}:", header);
    for line in response.lines() {
        if line
            .to_ascii_lowercase()
            .starts_with(&needle.to_ascii_lowercase())
        {
            return line
                .split_once(':')
                .map(|(_, value)| value.trim().to_string());
        }
    }
    None
}

fn validated_ssdp_location_endpoint(response: &str, source_ip: IpAddr) -> Option<(IpAddr, u16)> {
    let location = extract_ssdp_header(response, "LOCATION")?;
    let url = reqwest::Url::parse(&location).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let location_ip = match url.host()? {
        Host::Ipv4(address) => IpAddr::V4(address),
        Host::Ipv6(address) => IpAddr::V6(address),
        Host::Domain(_) => return None,
    };
    // SSDP is unauthenticated. Keep the descriptor endpoint on the packet
    // source so discovery cannot nominate an arbitrary LAN target.
    if location_ip != source_ip {
        return None;
    }
    let port = url.port_or_known_default()?;
    CastService::validate_target(&location_ip.to_string(), i32::from(port)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_waiter_retains_only_its_receiver_lock_until_worker_exits() {
        let cast = Arc::new(CastService::new(Weak::new(), CastServiceConfig::default()));
        let operation_a = cast
            .lock_session_operations("fd00::50", 8009)
            .await
            .unwrap();
        // Interleave B's admission before dispatching A. A worker must retain
        // its explicit guard, never whichever receiver was admitted most recently.
        let operation_b = cast
            .lock_session_operations("192.168.1.51", 8009)
            .await
            .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_cast = Arc::clone(&cast);
        let worker_operation = Arc::clone(&operation_a);
        let waiter = tokio::spawn(async move {
            worker_cast
                .run_device_command(
                    &worker_operation,
                    "fd00:0:0:0:0:0:0:50",
                    8009,
                    move |_, _| {
                        let _ = started_tx.send(());
                        // Dropping the sender on assertion failure also releases
                        // the worker, so a failed test cannot strand runtime shutdown.
                        release_rx.recv().context("test worker released")?;
                        Ok(())
                    },
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .unwrap()
            .unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        drop(operation_a);
        drop(operation_b);

        let mut alias = Box::pin(cast.lock_session_operations(" fd00:0000:0:0:0:0:0:0050 ", 8009));
        assert!(
            futures::poll!(alias.as_mut()).is_pending(),
            "same endpoint alias must wait for the detached worker"
        );
        let operation_b = tokio::time::timeout(
            Duration::from_secs(2),
            cast.lock_session_operations("192.168.1.51", 8009),
        )
        .await
        .expect("slow A must not hold B's admission")
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            cast.run_device_command(&operation_b, "192.168.1.51", 8009, |_, _| Ok(())),
        )
        .await
        .expect("B must complete while A is still blocked")
        .unwrap();
        drop(operation_b);
        let other_port = tokio::time::timeout(
            Duration::from_secs(2),
            cast.lock_session_operations("fd00::50", 8010),
        )
        .await
        .expect("a distinct port is a distinct receiver endpoint")
        .unwrap();
        drop(other_port);
        assert!(futures::poll!(alias.as_mut()).is_pending());
        assert_eq!(cast.command_slots.available_permits(), 3);

        release_tx.send(()).unwrap();
        let alias = tokio::time::timeout(Duration::from_secs(2), alias)
            .await
            .expect("alias must be admitted once the real worker exits")
            .unwrap();
        cast.run_device_command(&alias, "fd00::50", 8009, |_, _| Ok(()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn executor_rejects_an_admission_guard_for_a_different_endpoint() {
        let cast = CastService::new(Weak::new(), CastServiceConfig::default());
        let operation = cast
            .lock_session_operations("192.168.1.50", 8009)
            .await
            .unwrap();
        for (address, port) in [("192.168.1.51", 8009), ("192.168.1.50", 8010)] {
            let result: Result<()> = cast
                .run_device_command(&operation, address, port, |_, _| {
                    panic!("a mismatched guard must never dispatch a worker");
                })
                .await;
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("guard does not match")
            );
        }
        assert_eq!(cast.command_slots.available_permits(), 4);
    }

    #[tokio::test]
    async fn receiver_handoff_retires_alias_ids_at_the_normalized_endpoint_only() {
        let cast = CastService::new(Weak::new(), CastServiceConfig::default());
        let claims = CastGrantClaims::new(
            "session-a".into(),
            "file".into(),
            "owner".into(),
            "fd00::50".into(),
            1,
            "issuer".into(),
            vec!["member".into()],
            "device-a".into(),
            8009,
        );
        let mut other_port = claims.clone();
        other_port.session_id = "session-b".into();
        other_port.receiver_device_id = "device-b".into();
        other_port.receiver_port = 8010;
        cast.manage_session(claims.clone(), "transport-a".into(), "receiver-a".into(), 1);
        cast.manage_session(
            other_port.clone(),
            "transport-b".into(),
            "receiver-b".into(),
            2,
        );
        let _operation = cast
            .lock_session_operations("fd00::50", 8009)
            .await
            .unwrap();
        assert_eq!(
            cast.release_receiver("alias-device", " fd00:0000:0:0:0:0:0:0050 ", 8009),
            vec![claims.clone()],
        );
        assert!(cast.managed_session(&claims.session_id).is_none());
        assert_eq!(
            cast.managed_session(&other_port.session_id).unwrap().claims,
            other_port
        );
    }

    #[test]
    fn infer_content_type_uses_valid_mime_value() {
        assert_eq!(
            CastService::infer_content_type("movie.mkv", Some(" video/mp4 "), None, None, None),
            "video/mp4"
        );
    }

    #[test]
    fn infer_content_type_replaces_generic_media_kind() {
        assert_eq!(
            CastService::infer_content_type("movie.mkv", Some("video"), None, None, None),
            "video/x-matroska"
        );
        assert_eq!(
            CastService::infer_content_type("song.flac", Some("audio"), None, None, None),
            "audio/flac"
        );
    }

    #[test]
    fn receiver_target_validation_rejects_unsafe_addresses_and_ports() {
        for address in [
            "127.0.0.1",
            "0.0.0.0",
            "8.8.8.8",
            "224.0.0.1",
            "::1",
            "::",
            "ff02::1",
            "example.com",
        ] {
            assert!(
                CastService::validate_target(address, 8009).is_err(),
                "{address} must not be accepted as a Cast receiver target"
            );
        }

        for port in [-1, 0, 65_536, i32::MAX] {
            assert!(
                CastService::validate_target("192.168.1.10", port).is_err(),
                "port {port} must not wrap or be accepted"
            );
        }
    }

    #[test]
    fn receiver_target_validation_accepts_only_lan_ip_literals() {
        assert_eq!(
            CastService::validate_target("192.168.1.10", 8009)
                .expect("private IPv4 should be accepted")
                .1,
            8009
        );
        assert!(CastService::validate_target("169.254.10.20", 8009).is_ok());
        assert!(CastService::validate_target("fd00::10", 8009).is_ok());
        assert!(CastService::validate_target("fe80::10", 8009).is_ok());
    }

    #[test]
    fn playback_number_validation_rejects_non_finite_and_out_of_range_values() {
        for position in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(CastService::validate_position(position).is_err());
        }
        assert_eq!(
            CastService::validate_position(0.0).expect("zero position should be accepted"),
            0.0
        );

        for volume in [-0.1, 1.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(CastService::validate_volume(volume).is_err());
        }
        assert_eq!(
            CastService::validate_volume(1.0).expect("maximum volume should be accepted"),
            1.0
        );
    }

    #[test]
    fn cast_playback_decision_covers_direct_remux_transcode_and_unsupported() {
        let direct = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &CastMediaProfile {
                container: Some("mov,mp4,m4a"),
                video_codec: Some("h264"),
                audio_codec: Some("aac"),
                height: Some(1080),
                bitrate: None,
                is_hdr: false,
            },
            false,
            Some("original"),
        );
        assert_eq!(direct.mode, CastPlaybackMode::Direct);

        let remux = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &CastMediaProfile {
                container: Some("matroska,webm"),
                video_codec: Some("h264"),
                audio_codec: Some("aac"),
                height: Some(1080),
                bitrate: None,
                is_hdr: false,
            },
            false,
            Some("original"),
        );
        assert_eq!(remux.mode, CastPlaybackMode::Remux);

        let transcode = CastService::decide_playback(
            CastDeviceType::Chromecast,
            None,
            &CastMediaProfile {
                container: Some("matroska,webm"),
                video_codec: Some("hevc"),
                audio_codec: Some("dts"),
                height: Some(2160),
                bitrate: None,
                is_hdr: true,
            },
            true,
            Some("1080p"),
        );
        assert_eq!(transcode.mode, CastPlaybackMode::Transcode);

        let unsupported = CastService::decide_playback(
            CastDeviceType::Chromecast,
            None,
            &CastMediaProfile {
                container: None,
                video_codec: None,
                audio_codec: None,
                height: None,
                bitrate: None,
                is_hdr: false,
            },
            false,
            Some("original"),
        );
        assert_eq!(unsupported.mode, CastPlaybackMode::Unsupported);
    }

    fn uhd_hevc(height: i32, bitrate: Option<i32>) -> CastMediaProfile<'static> {
        CastMediaProfile {
            container: Some("mov,mp4,m4a"),
            video_codec: Some("hevc"),
            audio_codec: Some("aac"),
            height: Some(height),
            bitrate,
            is_hdr: false,
        }
    }

    fn h264(height: i32, bitrate: Option<i32>) -> CastMediaProfile<'static> {
        CastMediaProfile {
            video_codec: Some("h264"),
            ..uhd_hevc(height, bitrate)
        }
    }

    #[test]
    fn receiver_profile_and_chosen_quality_limit_direct_and_converted_playback() {
        let limit = |height, kbps| {
            Some(OutputLimit {
                max_height: height,
                max_video_kbps: kbps,
            })
        };
        // A 1080p receiver: 4K is converted down to what it can show.
        let decision = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &h264(2160, None),
            true,
            None,
        );
        assert_eq!(decision.mode, CastPlaybackMode::Transcode);
        assert_eq!(decision.limit, limit(1080, 20_000));

        // The same file plays directly on a 4K receiver.
        let ultra = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast Ultra"),
            &uhd_hevc(2160, Some(30_000_000)),
            true,
            Some("original"),
        );
        assert_eq!(ultra.mode, CastPlaybackMode::Direct, "{ultra:?}");
        assert_eq!(ultra.limit, None);

        // A chosen quality lowers the ceiling; bitrate alone can exceed it.
        let rate = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &h264(720, Some(9_000_000)),
            true,
            Some("720p"),
        );
        assert_eq!(rate.mode, CastPlaybackMode::Transcode);
        assert!(rate.reason.contains("bitrate"), "{rate:?}");
        assert_eq!(rate.limit, limit(720, 6_000));
        let within = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &h264(720, Some(5_000_000)),
            true,
            Some("720p"),
        );
        assert_eq!(within.mode, CastPlaybackMode::Direct);

        // An HD Google TV decodes HEVC but not 4K.
        let hd = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast with Google TV (HD)"),
            &uhd_hevc(2160, None),
            true,
            None,
        );
        assert_eq!(hd.mode, CastPlaybackMode::Transcode);
        assert_eq!(hd.limit, limit(1080, 20_000));

        // A codec conversion also keeps to the limit, even when the size fits.
        let codec = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &uhd_hevc(1080, None),
            true,
            None,
        );
        assert_eq!(codec.mode, CastPlaybackMode::Transcode);
        assert_eq!(codec.limit, limit(1080, 20_000));

        // Exact bitrate boundary: equal to limit stays direct, 1 bps over transcodes.
        let exact = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &h264(720, Some(6_000_000)),
            true,
            Some("720p"),
        );
        assert_eq!(exact.mode, CastPlaybackMode::Direct);
        let just_over = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &h264(720, Some(6_000_001)),
            true,
            Some("720p"),
        );
        assert_eq!(just_over.mode, CastPlaybackMode::Transcode);
        assert_eq!(just_over.limit, limit(720, 6_000));

        // Unanalysed files conservatively transcoded for a video receiver still obey the limit.
        let unanalysed = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &CastMediaProfile::default(),
            true,
            Some("720p"),
        );
        assert_eq!(unanalysed.mode, CastPlaybackMode::Transcode);
        assert_eq!(unanalysed.limit, limit(720, 6_000));

        // Remux copies the video, so an oversized source never remuxes.
        let mkv = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &CastMediaProfile {
                container: Some("matroska,webm"),
                ..h264(2160, None)
            },
            true,
            None,
        );
        assert_eq!(mkv.mode, CastPlaybackMode::Transcode);
    }

    #[test]
    fn unsupported_combinations_are_refused_with_a_reason() {
        // Over the limit with conversion turned off.
        let disabled = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &h264(2160, None),
            false,
            None,
        );
        assert_eq!(disabled.mode, CastPlaybackMode::Unsupported);
        assert!(disabled.reason.contains("disabled"));
        assert_eq!(disabled.limit, None);
        let bitrate = CastService::decide_playback(
            CastDeviceType::Chromecast,
            Some("Chromecast"),
            &h264(1080, Some(80_000_000)),
            false,
            None,
        );
        assert_eq!(bitrate.mode, CastPlaybackMode::Unsupported);
        // Audio receivers get no video, and audio needs no picture limit.
        let audio = CastService::decide_playback(
            CastDeviceType::ChromecastAudio,
            Some("Chromecast Audio"),
            &CastMediaProfile {
                container: Some("flac"),
                audio_codec: Some("flac"),
                bitrate: Some(1_500_000),
                ..CastMediaProfile::default()
            },
            false,
            Some("480p"),
        );
        assert_eq!(audio.mode, CastPlaybackMode::Direct);
        assert_eq!(audio.limit, None);
        assert_eq!(
            CastService::quality_limit(CastDeviceType::ChromecastAudio, None, Some("720p")),
            None
        );
        // Unknown size and bitrate never trip a limit on their own.
        let unknown = CastService::decide_playback(
            CastDeviceType::Chromecast,
            None,
            &CastMediaProfile {
                height: None,
                bitrate: None,
                ..h264(0, None)
            },
            false,
            Some("480p"),
        );
        assert_eq!(unknown.mode, CastPlaybackMode::Direct);
    }

    #[test]
    fn cast_audio_receiver_rejects_video() {
        let decision = CastService::decide_playback(
            CastDeviceType::ChromecastAudio,
            Some("Chromecast Audio"),
            &CastMediaProfile {
                container: Some("mp4"),
                video_codec: Some("h264"),
                audio_codec: Some("aac"),
                height: Some(1080),
                bitrate: None,
                is_hdr: false,
            },
            true,
            Some("original"),
        );
        assert_eq!(decision.mode, CastPlaybackMode::Unsupported);
    }

    #[test]
    fn ssdp_uses_safe_location_endpoint_instead_of_udp_source_port() {
        let response = concat!(
            "HTTP/1.1 200 OK\r\n",
            "ST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n",
            "LOCATION: http://192.168.1.25:1400/xml/device.xml\r\n",
            "\r\n"
        );
        assert_eq!(
            validated_ssdp_location_endpoint(response, "192.168.1.25".parse().expect("test IP")),
            Some(("192.168.1.25".parse().expect("test IP"), 1400))
        );
        assert!(
            validated_ssdp_location_endpoint(response, "192.168.1.26".parse().expect("test IP"))
                .is_none()
        );
    }

    #[cfg(target_os = "linux")]
    fn mdns_daemon_thread_count() -> usize {
        std::fs::read_dir("/proc/self/task")
            .ok()
            .into_iter()
            .flat_map(|entries| entries.filter_map(std::result::Result::ok))
            .filter_map(|entry| std::fs::read_to_string(entry.path().join("comm")).ok())
            .filter(|name| name.trim() == "mDNS_daemon")
            .count()
    }

    #[cfg(target_os = "linux")]
    fn wait_for_mdns_daemon_thread_count(target: usize) -> usize {
        let until = Instant::now() + Duration::from_secs(2);
        let mut observed = mdns_daemon_thread_count();
        while observed != target && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(25));
            observed = mdns_daemon_thread_count();
        }
        observed
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cast_service_reuses_one_mdns_daemon_thread() {
        let mdns_daemon = Arc::new(TokioRwLock::new(None));
        let before = mdns_daemon_thread_count();

        let _first = CastService::get_or_create_mdns_daemon(&mdns_daemon)
            .await
            .expect("first mDNS daemon should be created");
        let after_first = wait_for_mdns_daemon_thread_count(before + 1);
        assert_eq!(
            after_first,
            before + 1,
            "creating the cast mDNS daemon should add exactly one daemon thread"
        );

        let _second = CastService::get_or_create_mdns_daemon(&mdns_daemon)
            .await
            .expect("existing mDNS daemon should be reused");
        std::thread::sleep(Duration::from_millis(50));
        let after_second = mdns_daemon_thread_count();
        assert_eq!(
            after_second, after_first,
            "reusing the cast mDNS daemon must not spawn another daemon thread"
        );

        CastService::reset_mdns_daemon(&mdns_daemon).await;
        let after_shutdown = wait_for_mdns_daemon_thread_count(before);
        assert_eq!(
            after_shutdown, before,
            "stopping the cast service should shut down the mDNS daemon thread"
        );
    }
}
