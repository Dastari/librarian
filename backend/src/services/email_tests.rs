//! Digest rules, and delivery against a local stand-in for SMTP2GO.

use std::sync::Mutex;

use super::*;
use crate::graphql::entities::{
    CreateEmailSettingsInput, CreateNotificationInput, CreateUserInput,
};
use crate::services::DatabaseService;
use graphql_orm::DbPool;

const KEY: &str = "api-NOTAREALKEY";

async fn database() -> Database {
    let db = Database::new(DbPool::connect("sqlite::memory:").await.unwrap());
    crate::services::database::bootstrap_schema(&db)
        .await
        .unwrap();
    DatabaseService::new(db).pool().clone()
}

async fn user(db: &Database, email: Option<&str>) -> User {
    User::insert(
        db,
        CreateUserInput {
            username: uuid::Uuid::new_v4().to_string(),
            email: email.map(ToString::to_string),
            password_hash: "fixture".to_string(),
            role: "admin".to_string(),
            display_name: None,
            avatar_url: None,
            is_active: true,
            last_login_at: None,
            phone: None,
            genre_interests: None,
            must_change_password: false,
            two_factor_enabled_at: None,
            recovery_codes_remaining: 0,
            password_changed_at: None,
            totp_secret: None,
            totp_pending_secret: None,
            recovery_codes: None,
        },
    )
    .await
    .unwrap()
}

async fn notify(db: &Database, user: &User, kind: &str, title: &str, action: Option<&str>) {
    Notification::insert(
        db,
        CreateNotificationInput {
            user_id: user.id.clone(),
            notification_type: kind.to_string(),
            category: "import".to_string(),
            title: title.to_string(),
            message: "A <b>message</b>".to_string(),
            library_id: None,
            torrent_id: None,
            media_file_id: None,
            pending_match_id: None,
            action_type: action.map(ToString::to_string),
            action_data: None,
            read_at: None,
            resolved_at: None,
            resolution: None,
        },
    )
    .await
    .unwrap();
}

async fn settings(db: &Database) -> EmailSettings {
    EmailSettings::insert(
        db,
        CreateEmailSettingsInput {
            enabled: true,
            sender: "library@example.test".to_string(),
            notify_ready: true,
            notify_attention: true,
            api_key: String::new(),
            has_api_key: false,
            last_sent_at: None,
            last_error: None,
            delivery_state: None,
        },
    )
    .await
    .unwrap()
}

type Received = Arc<Mutex<Vec<serde_json::Value>>>;

/// Answers with each of `answers` in turn, then with the last one again.
async fn smtp2go(answers: Vec<(u16, serde_json::Value)>) -> (Mailer, Received) {
    let received = Received::default();
    let seen = received.clone();
    let router = axum::Router::new().route(
        "/send",
        axum::routing::post(
            move |headers: axum::http::HeaderMap,
                  axum::Json(body): axum::Json<serde_json::Value>| {
                let mut seen = seen.lock().unwrap();
                assert_eq!(headers["x-smtp2go-api-key"], KEY);
                let (status, answer) = answers[seen.len().min(answers.len() - 1)].clone();
                seen.push(body);
                async move {
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        axum::Json(answer),
                    )
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/send", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut mailer = Mailer::new(KEY.to_string(), "library@example.test").unwrap();
    mailer.endpoint = endpoint;
    (mailer, received)
}

fn accepted() -> (u16, serde_json::Value) {
    (
        200,
        json!({ "request_id": "1", "data": { "succeeded": 1, "failed": 0, "failures": [], "email_id": "1" } }),
    )
}

async fn run(db: &Database, mailer: &Mailer, now: DateTime<Utc>) -> EmailSettings {
    let row = stored(db).await.unwrap().unwrap();
    deliver(db, &row, mailer, now).await.unwrap();
    stored(db).await.unwrap().unwrap()
}

#[tokio::test]
async fn new_notifications_arrive_once_in_one_email() {
    let db = database().await;
    let (mailer, received) = smtp2go(vec![accepted()]).await;
    settings(&db).await;
    let person = user(&db, Some("person@example.test")).await;
    user(&db, None).await;
    let now = Utc::now();

    // Turning it on sends nothing by itself.
    run(&db, &mailer, now - TimeDelta::minutes(5)).await;
    notify(
        &db,
        &person,
        "SUCCESS",
        "Show S01E01 is ready",
        Some(READY_ACTION),
    )
    .await;
    notify(&db, &person, "error", "A source needs you", None).await;
    notify(&db, &person, "INFO", "Nothing to do", None).await;
    // Not until they have settled.
    run(&db, &mailer, now).await;
    assert!(received.lock().unwrap().is_empty());

    let row = run(&db, &mailer, now + TimeDelta::minutes(2)).await;
    run(&db, &mailer, now + TimeDelta::hours(1)).await;
    let sent = received.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["to"], json!(["person@example.test"]));
    assert_eq!(sent[0]["sender"], "Librarian <library@example.test>");
    assert_eq!(sent[0]["subject"], "1 ready, 1 need attention");
    let text = sent[0]["text_body"].as_str().unwrap();
    assert!(text.contains("Show S01E01 is ready") && !text.contains("Nothing to do"));
    let html = sent[0]["html_body"].as_str().unwrap();
    assert!(html.contains("A &lt;b&gt;message&lt;/b&gt;"), "{html}");
    assert!(row.last_sent_at.is_some() && row.last_error.is_none());
}

#[tokio::test]
async fn a_failure_is_kept_retried_later_and_never_shows_the_key() {
    let db = database().await;
    let refused = (
        200,
        json!({ "data": { "succeeded": 0, "failed": 1, "failures": [format!("bad sender {KEY}")] } }),
    );
    let (mailer, received) = smtp2go(vec![refused, accepted()]).await;
    settings(&db).await;
    let person = user(&db, Some("person@example.test")).await;
    let now = Utc::now();
    run(&db, &mailer, now - TimeDelta::minutes(5)).await;
    notify(&db, &person, "WARNING", "Look at this", None).await;

    let row = run(&db, &mailer, now + TimeDelta::minutes(2)).await;
    let error = row.last_error.expect("the failure is shown");
    assert!(
        error.contains("bad sender") && !error.contains(KEY),
        "{error}"
    );
    // One failure doubles the wait to 20 minutes.
    run(&db, &mailer, now + TimeDelta::minutes(15)).await;
    assert_eq!(received.lock().unwrap().len(), 1);
    let row = run(&db, &mailer, now + TimeDelta::minutes(23)).await;
    assert_eq!(received.lock().unwrap().len(), 2);
    assert_eq!(row.last_error, None);
}

#[tokio::test]
async fn what_was_turned_off_and_what_is_old_is_left_out() {
    let db = database().await;
    let person = user(&db, Some("person@example.test")).await;
    let mut row = settings(&db).await;
    notify(&db, &person, "SUCCESS", "Ready", Some(READY_ACTION)).await;
    notify(&db, &person, "WARNING", "Attention", None).await;
    let all = Notification::query(db.pool()).fetch_all().await.unwrap();
    let titles = |row: &EmailSettings, now| {
        due(row, &Delivery::default(), all.clone(), now)
            .into_iter()
            .map(|item| item.2.title)
            .collect::<Vec<_>>()
    };
    let now = Utc::now() + TimeDelta::minutes(2);
    assert_eq!(titles(&row, now).len(), 2);
    row.notify_attention = false;
    assert_eq!(titles(&row, now), ["Ready"]);
    assert!(titles(&row, now + TimeDelta::hours(25)).is_empty());

    let items = due(&row, &Delivery::default(), all.clone(), now);
    let linked = digest("a@b.test", &items, Some("https://tv.example.test"));
    assert_eq!(linked.subject, "Ready");
    assert!(linked.html.contains("<a href=\"https://tv.example.test\">"));
    assert!(!digest("a@b.test", &items, None).html.contains("<a "));
}

#[test]
fn a_sender_is_an_address_with_or_without_a_name() {
    assert_eq!(sender_line(" a@b.test ").unwrap(), "Librarian <a@b.test>");
    assert_eq!(sender_line("Films <a@b.test>").unwrap(), "Films <a@b.test>");
    for wrong in [
        "",
        "someone",
        "a@b.test, c@d.test",
        "Films <a@b.test",
        "A\n<a@b.test>",
    ] {
        assert!(sender_line(wrong).is_err(), "{wrong:?}");
    }
}
