//! Notification email through SMTP2GO (design.md Q182).
//!
//! The in-app notification stays the record. This sends a short digest of the ones a person has
//! not seen yet: downloads that are ready to play, and things that need attention. Nothing is sent
//! until an administrator turns it on in Settings, where the key is stored encrypted
//! (`EmailSettings`). Mail goes only to the address on each person's own account.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use graphql_orm::graphql::filters::{BoolFilter, DateFilter, StringFilter};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::db::Database;
use crate::graphql::entities::{
    EmailSettings, Notification, NotificationWhereInput, UpdateEmailSettingsInput, User,
    UserWhereInput,
};
use crate::services::ServicesManager;
use crate::services::http_client::{self, OutboundHttpProfile};
use crate::services::lan_advertise::WEB_URL_KEY;
use crate::services::torrent::database::get_setting_string;

/// The `action_type` of a notification that says an import can be played.
pub const READY_ACTION: &str = "imported";

const ENDPOINT: &str = "https://api.smtp2go.com/v3/email/send";
const TIMEOUT: Duration = Duration::from_secs(20);
const RESPONSE_LIMIT: usize = 256 * 1024;
/// Wait this long after a notification, so the files of one import arrive as one email.
const SETTLE: TimeDelta = TimeDelta::seconds(60);
/// At most one email to a person in this time. Doubles after each failure.
const SPACING_MINUTES: i64 = 10;
const LONGEST_SPACING_MINUTES: i64 = 6 * 60;
/// Older than this is no longer news, so an outage doesn't end in a flood.
const STALE: TimeDelta = TimeDelta::hours(24);
const LISTED: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Mail {
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
}

/// Sends one message at a time. The key never appears in an error or a log.
pub struct Mailer {
    client: reqwest::Client,
    endpoint: String,
    key: String,
    sender: String,
}

#[derive(Debug, Default, Deserialize)]
struct SendResponse {
    #[serde(default)]
    data: SendData,
}

#[derive(Debug, Default, Deserialize)]
struct SendData {
    #[serde(default)]
    succeeded: u32,
    #[serde(default)]
    failed: u32,
    #[serde(default)]
    failures: Vec<serde_json::Value>,
    error: Option<String>,
}

impl Mailer {
    fn new(key: String, sender: &str) -> Result<Self> {
        Ok(Self {
            client: http_client::outbound_client(OutboundHttpProfile::Metadata)?,
            endpoint: ENDPOINT.to_string(),
            key,
            sender: sender_line(sender)?,
        })
    }

    /// SMTP2GO answers 200 even when it took nothing, so the counts decide. There is no
    /// idempotency key, so a failure is never retried here.
    pub async fn send(&self, mail: &Mail) -> Result<()> {
        let response = self
            .client
            .post(&self.endpoint)
            .header("X-Smtp2go-Api-Key", &self.key)
            .timeout(TIMEOUT)
            .json(&json!({
                "sender": self.sender,
                "to": [mail.to],
                "subject": mail.subject,
                "text_body": mail.text,
                "html_body": mail.html,
            }))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("Could not reach SMTP2GO")?;
        let status = response.status();
        let answer: SendResponse = http_client::response_json_limited(response, RESPONSE_LIMIT)
            .await
            .with_context(|| format!("SMTP2GO gave an unexpected answer ({status})"))?;
        if status.is_success() && answer.data.succeeded > 0 && answer.data.failed == 0 {
            return Ok(());
        }
        let reason = answer
            .data
            .error
            .or_else(|| {
                answer.data.failures.first().map(|failure| {
                    failure
                        .as_str()
                        .map_or_else(|| failure.to_string(), ToString::to_string)
                })
            })
            .unwrap_or_else(|| status.to_string());
        let reason: String = reason
            .replace(&self.key, "[key]")
            .chars()
            .take(300)
            .collect();
        anyhow::bail!("SMTP2GO did not send the email: {reason}")
    }
}

/// `Name <address>` as given, or the address alone under Librarian's name.
fn sender_line(sender: &str) -> Result<String> {
    let sender = sender.trim();
    let address = match sender.split_once('<') {
        Some((_, rest)) => rest
            .strip_suffix('>')
            .context("The sender must be an address or \"Name <address>\"")?,
        None => sender,
    };
    anyhow::ensure!(
        is_address(address) && !sender.contains(['\r', '\n']),
        "Enter the address mail is sent from"
    );
    Ok(if address == sender {
        format!("Librarian <{address}>")
    } else {
        sender.to_string()
    })
}

fn string_eq(value: &str) -> StringFilter {
    StringFilter {
        eq: Some(value.to_string()),
        ..Default::default()
    }
}

fn is_address(value: &str) -> bool {
    value.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && domain.contains('.')
            && !value.contains(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | ',' | ';'))
    })
}

async fn stored(db: &Database) -> Result<Option<EmailSettings>> {
    Ok(EmailSettings::query(db.pool())
        .limit(1)
        .fetch_all()
        .await?
        .into_iter()
        .next())
}

async fn stored_key(services: &ServicesManager, row: &EmailSettings) -> Result<String> {
    let unreadable = "The saved email key could not be read. Enter it again.";
    let sources = services.get_sources().await.context(unreadable)?;
    let manager = sources.get_manager().await.context(unreadable)?;
    manager
        .encryption()
        .decrypt_envelope(&row.api_key)
        .map_err(|_| anyhow::anyhow!(unreadable))
}

/// Send a test message with what was typed, or what is stored where nothing was. It doesn't depend
/// on email being enabled, so it can be checked first.
pub async fn send_test(
    services: &ServicesManager,
    key: Option<String>,
    sender: Option<String>,
    to: &str,
) -> Result<()> {
    let typed = |value: Option<String>| {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let database = services
        .get_database()
        .await
        .context("Database service not available")?;
    let row = stored(database.pool()).await?;
    let key = match (typed(key), &row) {
        (Some(key), _) => key,
        (None, Some(row)) if row.has_api_key => stored_key(services, row).await?,
        _ => anyhow::bail!("Enter an API key first"),
    };
    let sender = typed(sender)
        .or_else(|| row.map(|row| row.sender))
        .unwrap_or_default();
    Mailer::new(key, &sender)?
        .send(&Mail {
            to: to.to_string(),
            subject: "Librarian can send you email".to_string(),
            text: "This is a test from Librarian's notification settings. Email is working.\n"
                .to_string(),
            html: page(
                "<p>This is a test from Librarian's notification settings. Email is working.</p>",
            ),
        })
        .await
}

/// What has been emailed to one person.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Delivery {
    /// Unix seconds: notifications up to here are dealt with.
    cursor: i64,
    /// Unix seconds of the last try, sent or not.
    tried_at: Option<i64>,
    failures: u32,
}

impl Delivery {
    fn may_try(&self, now: DateTime<Utc>) -> bool {
        let spacing = (SPACING_MINUTES << self.failures.min(6)).min(LONGEST_SPACING_MINUTES);
        self.tried_at
            .is_none_or(|tried| now.timestamp() >= tried + spacing * 60)
    }
}

type DeliveryState = BTreeMap<String, Delivery>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ready,
    Attention,
}

fn kind_of(notification: &Notification) -> Option<Kind> {
    if notification.action_type.as_deref() == Some(READY_ACTION) {
        return Some(Kind::Ready);
    }
    ["WARNING", "ERROR", "ACTION_REQUIRED"]
        .iter()
        .any(|kind| notification.notification_type.eq_ignore_ascii_case(kind))
        .then_some(Kind::Attention)
}

/// Stored either as Unix seconds or as RFC 3339, depending on what wrote it.
fn created(notification: &Notification) -> Option<i64> {
    let value = notification.created_at.trim();
    value.parse().ok().or_else(|| {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|time| time.timestamp())
    })
}

/// The unseen notifications to email now, oldest first.
fn due(
    row: &EmailSettings,
    delivery: &Delivery,
    notifications: Vec<Notification>,
    now: DateTime<Utc>,
) -> Vec<(i64, Kind, Notification)> {
    let after = delivery.cursor.max((now - STALE).timestamp());
    let until = (now - SETTLE).timestamp();
    let mut due: Vec<_> = notifications
        .into_iter()
        .filter(|item| item.read_at.is_none() && item.resolved_at.is_none())
        .filter_map(|item| {
            let at = created(&item)?;
            let kind = kind_of(&item)?;
            let wanted = match kind {
                Kind::Ready => row.notify_ready,
                Kind::Attention => row.notify_attention,
            };
            (wanted && at > after && at <= until).then_some((at, kind, item))
        })
        .collect();
    due.sort_by(|a, b| (a.0, &a.2.id).cmp(&(b.0, &b.2.id)));
    due
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page(body: &str) -> String {
    format!(
        "<!doctype html><html><body style=\"font-family:system-ui,sans-serif;line-height:1.5\">{body}</body></html>"
    )
}

/// `home` is the saved web address, linked when there is one.
fn digest(to: &str, items: &[(i64, Kind, Notification)], home: Option<&str>) -> Mail {
    let count = |kind| items.iter().filter(|item| item.1 == kind).count();
    let subject = match (items, count(Kind::Ready), count(Kind::Attention)) {
        ([only], _, _) => only.2.title.clone(),
        (_, ready, 0) => format!("{ready} downloads are ready"),
        (_, 0, attention) => format!("{attention} things need attention"),
        (_, ready, attention) => format!("{ready} ready, {attention} need attention"),
    };
    let subject = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text = String::new();
    let mut html = String::new();
    for (kind, heading) in [
        (Kind::Ready, "Ready to play"),
        (Kind::Attention, "Needs attention"),
    ] {
        let total = count(kind);
        if total == 0 {
            continue;
        }
        text.push_str(&format!("{heading}\n"));
        html.push_str(&format!("<h3>{heading}</h3><ul>"));
        for (_, _, item) in items.iter().filter(|item| item.1 == kind).take(LISTED) {
            text.push_str(&format!("- {}\n  {}\n", item.title, item.message));
            html.push_str(&format!(
                "<li><strong>{}</strong><br>{}</li>",
                escape(&item.title),
                escape(&item.message)
            ));
        }
        if total > LISTED {
            text.push_str(&format!("+{} more\n", total - LISTED));
            html.push_str(&format!("<li>+{} more</li>", total - LISTED));
        }
        text.push('\n');
        html.push_str("</ul>");
    }
    match home {
        Some(home) => {
            text.push_str(&format!("Open Librarian: {home}\n"));
            html.push_str(&format!(
                "<p><a href=\"{}\">Open Librarian</a></p>",
                escape(home)
            ));
        }
        None => {
            text.push_str("Open Librarian to see everything.\n");
            html.push_str("<p>Open Librarian to see everything.</p>");
        }
    }
    Mail {
        to: to.to_string(),
        subject: subject.chars().take(200).collect(),
        text,
        html: page(&html),
    }
}

/// One pass over everybody. What was dealt with is saved before the next person, so a restart
/// doesn't email anyone twice.
async fn deliver(
    db: &Database,
    row: &EmailSettings,
    mailer: &Mailer,
    now: DateTime<Utc>,
) -> Result<()> {
    let mut state: DeliveryState = row
        .delivery_state
        .as_deref()
        .and_then(|state| serde_json::from_str(state).ok())
        .unwrap_or_default();
    let users = User::query(db.pool())
        .filter(UserWhereInput {
            is_active: Some(BoolFilter {
                eq: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await?;
    let home = get_setting_string(db, WEB_URL_KEY)
        .await
        .ok()
        .flatten()
        .filter(|url| !url.is_empty());
    for user in users {
        let Some(address) = user
            .email
            .as_deref()
            .map(str::trim)
            .filter(|address| is_address(address))
        else {
            continue;
        };
        // Start from now: turning email on doesn't send what is already waiting in the app.
        let Some(delivery) = state.get(&user.id).cloned() else {
            let start = Delivery {
                cursor: now.timestamp(),
                ..Default::default()
            };
            state.insert(user.id.clone(), start);
            save(db, row, &state, None).await?;
            continue;
        };
        if !delivery.may_try(now) {
            continue;
        }
        let unseen = || {
            Some(DateFilter {
                is_null: Some(true),
                ..Default::default()
            })
        };
        let waiting = Notification::query(db.pool())
            .filter(NotificationWhereInput {
                user_id: Some(string_eq(&user.id)),
                read_at: unseen(),
                resolved_at: unseen(),
                ..Default::default()
            })
            .fetch_all()
            .await?;
        let items = due(row, &delivery, waiting, now);
        let Some(last) = items.last().map(|item| item.0) else {
            continue;
        };
        let sent = mailer.send(&digest(address, &items, home.as_deref())).await;
        let next = match &sent {
            Ok(()) => Delivery {
                cursor: last,
                tried_at: Some(now.timestamp()),
                failures: 0,
            },
            Err(error) => {
                tracing::warn!(user_id = %user.id, error = %format!("{error:#}"), "Notification email was not sent");
                Delivery {
                    tried_at: Some(now.timestamp()),
                    failures: delivery.failures.saturating_add(1),
                    ..delivery
                }
            }
        };
        state.insert(user.id.clone(), next);
        save(db, row, &state, Some((sent, now))).await?;
    }
    Ok(())
}

async fn save(
    db: &Database,
    row: &EmailSettings,
    state: &DeliveryState,
    outcome: Option<(Result<()>, DateTime<Utc>)>,
) -> Result<()> {
    let mut input = UpdateEmailSettingsInput {
        delivery_state: Some(Some(serde_json::to_string(state)?)),
        ..Default::default()
    };
    match outcome {
        Some((Ok(()), at)) => {
            input.last_sent_at = Some(Some(at.to_rfc3339()));
            input.last_error = Some(None);
        }
        Some((Err(error), _)) => input.last_error = Some(Some(format!("{error:#}"))),
        None => {}
    }
    EmailSettings::update_by_id(db, &row.id, input).await?;
    Ok(())
}

async fn pass(services: &ServicesManager, now: DateTime<Utc>) -> Result<()> {
    let Some(database) = services.get_database().await else {
        return Ok(());
    };
    let db = database.pool();
    let Some(row) = stored(db).await? else {
        return Ok(());
    };
    if !row.enabled || !row.has_api_key {
        // Turning it on again starts afresh instead of sending what was missed.
        if row.delivery_state.is_some() {
            EmailSettings::update_by_id(
                db,
                &row.id,
                UpdateEmailSettingsInput {
                    delivery_state: Some(None),
                    ..Default::default()
                },
            )
            .await?;
        }
        return Ok(());
    }
    let ready = match stored_key(services, &row).await {
        Ok(key) => Mailer::new(key, &row.sender),
        Err(error) => Err(error),
    };
    match ready {
        Ok(mailer) => deliver(db, &row, &mailer, now).await,
        Err(error) => {
            let reason = format!("{error:#}");
            if row.last_error.as_deref() != Some(&reason) {
                EmailSettings::update_by_id(
                    db,
                    &row.id,
                    UpdateEmailSettingsInput {
                        last_error: Some(Some(reason)),
                        ..Default::default()
                    },
                )
                .await?;
            }
            Ok(())
        }
    }
}

pub async fn run_loop(
    services: Arc<ServicesManager>,
    cancel: CancellationToken,
    startup_delay: Duration,
    tick: Duration,
) {
    let mut wait = startup_delay;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
        wait = tick;
        tokio::select! {
            _ = cancel.cancelled() => break,
            result = pass(&services, Utc::now()) => {
                if let Err(error) = result {
                    tracing::warn!(error = %format!("{error:#}"), "Notification email pass failed");
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "email_tests.rs"]
mod tests;
