//! Transport, Coder and log helpers for the journey harness. Split from
//! `intervention.rs` so each file stays under the repo line limit.
#![allow(dead_code)]

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use openflows_manager::mail::{MailTransport, RenderedEmail, SendFailure};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A secret that is really used during delivery; it must never be recorded.
pub const OPERATOR_TOKEN: &str = "CANARY-operator-credential-7f3a91";
/// Stands in for text a provider might put in an error response.
pub const PROVIDER_ERROR: &str = "CANARY-provider-error password=hunter2 api_key=sk-live-123";
/// Prefix shared by every secret this harness issues.
pub const SECRET_CANARY: &str = "CANARY-secret-";
/// Where Manager tells a reader the request can be opened.
pub const CONSOLE_ACTION_PATH: &str = "/actions/";

#[derive(Default)]
pub struct RecordingTransport {
    pub sent: Mutex<Vec<RenderedEmail>>,
    pub failures: Mutex<VecDeque<SendFailure>>,
    pub calls: AtomicUsize,
}

#[async_trait]
impl MailTransport for RecordingTransport {
    async fn send(&self, email: &RenderedEmail) -> Result<(), SendFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(failure) = self.failures.lock().unwrap().pop_front() {
            return Err(failure);
        }
        self.sent.lock().unwrap().push(email.clone());
        Ok(())
    }
}

/// The minimum of Coder's API that delivery uses. `fail_with` makes the next
/// sends fail with that body, the way an outage or a rejected credential would.
#[derive(Default)]
pub struct FakeCoder {
    pub messages: Mutex<Vec<Value>>,
    pub posts: Mutex<Vec<Value>>,
    pub fail_with: Mutex<Option<String>>,
}

pub async fn coder_me() -> Json<Value> {
    Json(json!({"id":"owner-coder"}))
}

pub async fn coder_history(
    State(coder): State<Arc<FakeCoder>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let messages = coder.messages.lock().unwrap();
    let after = query
        .get("after_id")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    Json(
        json!({"messages": messages.iter().filter(|m| m["id"].as_u64().unwrap_or(0) > after).collect::<Vec<_>>()}),
    )
}

pub async fn coder_send(
    State(coder): State<Arc<FakeCoder>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if let Some(body) = coder.fail_with.lock().unwrap().take() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"message": body})),
        );
    }
    let mut messages = coder.messages.lock().unwrap();
    let message = json!({"id": messages.len() + 1, "role": "user", "content": body["content"]});
    messages.push(message.clone());
    coder.posts.lock().unwrap().push(body);
    (StatusCode::OK, Json(json!({"message": message})))
}

/// What a test asserts on and what it reports as evidence.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DeliveryRow {
    pub status: String,
    pub attempts: i32,
    pub error_code: Option<String>,
    pub provider_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct HandoffRow {
    pub role: String,
    pub status: String,
    pub attempts: i32,
    pub last_error: Option<String>,
    pub delivered_chat_id: Option<String>,
}

pub struct Credential {
    pub token: String,
    pub cookie: Option<String>,
    pub csrf: Option<String>,
}

impl Credential {
    pub fn bearer(token: &str) -> Self {
        Self {
            token: token.to_owned(),
            cookie: None,
            csrf: None,
        }
    }

    /// The same browser session without its CSRF value.
    pub fn without_csrf(&self) -> Self {
        Self {
            token: self.token.clone(),
            cookie: self.cookie.clone(),
            csrf: None,
        }
    }

    pub fn headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        if !self.token.is_empty() {
            headers.insert(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.token).parse().unwrap(),
            );
        }
        if let Some(cookie) = &self.cookie {
            let mut value = format!("of_session={cookie}");
            if let Some(csrf) = &self.csrf {
                value.push_str(&format!("; of_csrf={csrf}"));
                headers.insert("x-csrf-token", csrf.parse().unwrap());
            }
            headers.insert(reqwest::header::COOKIE, value.parse().unwrap());
        }
        headers
    }
}

/// Collect log lines emitted on the test thread while `future` runs.
pub async fn capture_logs<F: std::future::Future>(future: F) -> (F::Output, String) {
    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = BufferWriter;
        fn make_writer(&'a self) -> Self::Writer {
            BufferWriter(self.0.clone())
        }
    }
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for BufferWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .finish();
    // The guard is held across the awaits, so everything polled on this test's
    // thread (a current-thread runtime) is captured.
    let _guard = tracing::subscriber::set_default(subscriber);
    let output = future.await;
    let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap_or_default();
    (output, logs)
}

/// Every error code the delivery paths may record. They are fixed labels, so a
/// provider's message never becomes one.
pub const DELIVERY_ERROR_CODES: &[&str] = &[
    "MAIL_TEMPORARY_FAILURE",
    "MAIL_PERMANENT_FAILURE",
    "MAIL_ATTEMPTS_EXHAUSTED",
    "RECIPIENT_INELIGIBLE",
    "current_worker_unavailable",
    "owner_credential_unavailable",
    "coder_chat_unavailable",
    "state_unavailable",
];
