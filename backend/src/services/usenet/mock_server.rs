#![allow(dead_code)] // Each user (unit tests, integration tests) needs a different subset.
//! A loopback news server for tests (unit and integration). Self-contained (tokio and std only)
//! so `backend/tests` can include it by path. Never compiled into the application.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

#[derive(Default)]
struct State {
    articles: HashMap<String, Vec<u8>>,
    user: Option<String>,
    password: Option<String>,
}

/// A running mock server. Articles are raw bodies (already yEnc encoded) keyed by message id
/// without angle brackets.
#[derive(Clone)]
pub struct MockNewsServer {
    pub port: u16,
    state: Arc<Mutex<State>>,
    bodies_served: Arc<AtomicUsize>,
    sign_ins_refused: Arc<AtomicUsize>,
    task: Arc<tokio::task::JoinHandle<()>>,
}

impl MockNewsServer {
    /// Start on a free loopback port, requiring `user`/`password` when given.
    pub async fn start(user: Option<&str>, password: Option<&str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock news server");
        let port = listener.local_addr().expect("address").port();
        let state = Arc::new(Mutex::new(State {
            user: user.map(str::to_string),
            password: password.map(str::to_string),
            ..Default::default()
        }));
        let bodies_served = Arc::new(AtomicUsize::new(0));
        let sign_ins_refused = Arc::new(AtomicUsize::new(0));
        let task = {
            let state = state.clone();
            let bodies_served = bodies_served.clone();
            let sign_ins_refused = sign_ins_refused.clone();
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let state = state.clone();
                    let bodies_served = bodies_served.clone();
                    let sign_ins_refused = sign_ins_refused.clone();
                    tokio::spawn(async move {
                        let _ = serve(socket, state, bodies_served, sign_ins_refused).await;
                    });
                }
            })
        };
        Self {
            port,
            state,
            bodies_served,
            sign_ins_refused,
            task: Arc::new(task),
        }
    }

    pub async fn add_article(&self, message_id: &str, body: Vec<u8>) {
        self.state
            .lock()
            .await
            .articles
            .insert(message_id.to_string(), body);
    }

    pub async fn remove_article(&self, message_id: &str) {
        self.state.lock().await.articles.remove(message_id);
    }

    pub fn bodies_served(&self) -> usize {
        self.bodies_served.load(Ordering::SeqCst)
    }

    pub fn sign_ins_refused(&self) -> usize {
        self.sign_ins_refused.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

async fn serve(
    socket: tokio::net::TcpStream,
    state: Arc<Mutex<State>>,
    bodies_served: Arc<AtomicUsize>,
    sign_ins_refused: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let (read, mut write) = socket.into_split();
    let mut reader = BufReader::new(read);
    write.write_all(b"200 mock news server ready\r\n").await?;
    let needs_auth = state.lock().await.user.is_some();
    let mut signed_in = !needs_auth;
    let mut pending_user: Option<String> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let command = line.trim_end_matches(['\r', '\n']);
        let upper = command.to_ascii_uppercase();
        if let Some(user) = command
            .strip_prefix("AUTHINFO USER ")
            .or_else(|| command.strip_prefix("authinfo user "))
        {
            pending_user = Some(user.to_string());
            write.write_all(b"381 password required\r\n").await?;
        } else if let Some(password) = command
            .strip_prefix("AUTHINFO PASS ")
            .or_else(|| command.strip_prefix("authinfo pass "))
        {
            let state = state.lock().await;
            if pending_user.as_deref() == state.user.as_deref()
                && Some(password) == state.password.as_deref()
            {
                signed_in = true;
                write.write_all(b"281 welcome\r\n").await?;
            } else {
                sign_ins_refused.fetch_add(1, Ordering::SeqCst);
                write.write_all(b"481 authentication failed\r\n").await?;
            }
        } else if upper == "DATE" {
            if signed_in {
                write.write_all(b"111 20261216000000\r\n").await?;
            } else {
                write.write_all(b"480 authentication required\r\n").await?;
            }
        } else if upper.starts_with("BODY ") {
            if !signed_in {
                write.write_all(b"480 authentication required\r\n").await?;
                continue;
            }
            let id = command[5..]
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string();
            let body = state.lock().await.articles.get(&id).cloned();
            match body {
                None => write.write_all(b"430 no such article\r\n").await?,
                Some(body) => {
                    bodies_served.fetch_add(1, Ordering::SeqCst);
                    write.write_all(b"222 0 body follows\r\n").await?;
                    let mut out = Vec::with_capacity(body.len() + 64);
                    for raw in body.split(|byte| *byte == b'\n') {
                        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
                        if raw.is_empty() {
                            continue;
                        }
                        if raw.starts_with(b".") {
                            out.push(b'.');
                        }
                        out.extend_from_slice(raw);
                        out.extend_from_slice(b"\r\n");
                    }
                    out.extend_from_slice(b".\r\n");
                    write.write_all(&out).await?;
                }
            }
        } else if upper == "QUIT" {
            write.write_all(b"205 bye\r\n").await?;
            return Ok(());
        } else {
            write.write_all(b"500 unknown command\r\n").await?;
        }
    }
}
