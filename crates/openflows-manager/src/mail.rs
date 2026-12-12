//! Durable, authenticated-recipient email delivery for human action requests.
//!
//! The mail worker uses the dedicated delivery queue from migration 0026.
//! SMTP is the hosted transport; local mode captures RFC 822 files for review.

use crate::{config::MailConfig, error::ManagerError};
use async_trait::async_trait;
use lettre::{
    message::{Mailbox, Message, MultiPart, SinglePart},
    transport::smtp::authentication::Credentials,
    AsyncSmtpTransport, AsyncTransport, Tokio1Executor,
};
use sqlx::PgPool;
use std::{path::PathBuf, sync::Arc, time::Duration};
use uuid::Uuid;

const POLL_INTERVAL: Duration = Duration::from_secs(3);
const LEASE_SECONDS: i64 = 180;
const BATCH_SIZE: i64 = 1;
const MAX_ATTEMPTS: i32 = 8;

#[derive(Debug, Clone)]
pub struct RenderedEmail {
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    pub message_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendFailure {
    Transient,
    Permanent,
}

#[async_trait]
pub trait MailTransport: Send + Sync {
    async fn send(&self, email: &RenderedEmail) -> Result<(), SendFailure>;
}

#[derive(Clone)]
pub struct CaptureTransport {
    directory: PathBuf,
}

impl CaptureTransport {
    pub fn new(directory: impl Into<PathBuf>) -> Result<Self, ManagerError> {
        let directory = directory.into();
        std::fs::create_dir_all(&directory).map_err(|_| {
            ManagerError::Config("cannot create local mail capture directory".into())
        })?;
        Ok(Self { directory })
    }
}

#[async_trait]
impl MailTransport for CaptureTransport {
    async fn send(&self, email: &RenderedEmail) -> Result<(), SendFailure> {
        let path = self.directory.join(format!("{}.eml", Uuid::new_v4()));
        let raw = format!(
            "To: {}\r\nSubject: {}\r\nMessage-ID: {}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"openflows-boundary\"\r\n\r\n--openflows-boundary\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n--openflows-boundary\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{}\r\n--openflows-boundary--\r\n",
            safe_header(&email.to),
            safe_header(&email.subject),
            email.message_id,
            email.text,
            email.html,
        );
        tokio::fs::write(path, raw)
            .await
            .map_err(|_| SendFailure::Transient)
    }
}

#[derive(Clone)]
struct SmtpTransport {
    client: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
    timeout: Duration,
}

impl SmtpTransport {
    fn new(config: &MailConfig, credentials: Option<String>) -> Result<Self, ManagerError> {
        let host = config
            .host
            .as_deref()
            .ok_or_else(|| ManagerError::Config("SMTP host is required".into()))?;
        let from = config
            .from
            .as_deref()
            .ok_or_else(|| ManagerError::Config("SMTP sender is required".into()))?
            .parse::<Mailbox>()
            .map_err(|_| ManagerError::Config("SMTP sender is not a valid email mailbox".into()))?;
        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)
            .map_err(|_| ManagerError::Config("SMTP STARTTLS configuration failed".into()))?
            .port(config.port)
            .timeout(Some(Duration::from_secs(config.timeout_secs)));
        if let Some(secret) = credentials {
            let username = config.username.as_deref().ok_or_else(|| {
                ManagerError::Config(
                    "OPENFLOWS_MAIL_USERNAME is required with SMTP credentials".into(),
                )
            })?;
            let password = String::from_utf8(secret.into_bytes())
                .map_err(|_| ManagerError::Config("SMTP credentials secret is not UTF-8".into()))?;
            if password.trim().is_empty() {
                return Err(ManagerError::Config(
                    "SMTP credentials secret is empty".into(),
                ));
            }
            builder = builder.credentials(Credentials::new(username.to_owned(), password));
        }
        Ok(Self {
            client: builder.build(),
            from,
            timeout: Duration::from_secs(config.timeout_secs),
        })
    }
}

#[async_trait]
impl MailTransport for SmtpTransport {
    async fn send(&self, email: &RenderedEmail) -> Result<(), SendFailure> {
        let to = email
            .to
            .parse::<Mailbox>()
            .map_err(|_| SendFailure::Permanent)?;
        let message = Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(
                email
                    .subject
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(180)
                    .collect::<String>(),
            )
            .message_id(Some(email.message_id.clone()))
            .reply_to(self.from.clone())
            .multipart(
                MultiPart::alternative()
                    .singlepart(SinglePart::plain(email.text.clone()))
                    .singlepart(SinglePart::html(email.html.clone())),
            )
            .map_err(|_| SendFailure::Permanent)?;
        match tokio::time::timeout(self.timeout, self.client.send(message)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) if error.is_permanent() => Err(SendFailure::Permanent),
            Ok(Err(_)) | Err(_) => Err(SendFailure::Transient),
        }
    }
}

#[derive(Clone)]
struct ClaimedDelivery {
    id: Uuid,
    token: Uuid,
    attempts: i32,
    attempt_id: Uuid,
}

#[derive(Debug, Clone)]
struct DeliveryContext {
    id: Uuid,
    request_id: Option<Uuid>,
    recipient_email: String,
    organization_slug: String,
    ticket_id: String,
    action_kind: String,
    artifact_key: String,
    phase: String,
    revision: i64,
    review_round: i64,
    tested_head: Option<String>,
    pr_number: Option<i64>,
    kind: String,
}

#[derive(Clone)]
pub struct MailWorker {
    pool: PgPool,
    transport: Arc<dyn MailTransport>,
    public_url: String,
    rate_per_minute: u32,
}

impl MailWorker {
    pub async fn from_config(
        pool: PgPool,
        config: &MailConfig,
        public_url: &str,
        provider: &dyn crate::secrets::SecretProvider,
    ) -> Result<Self, ManagerError> {
        match config.transport.as_str() {
            "capture" => Self::capture(pool, config, public_url),
            "smtp" => {
                let credentials = match &config.credentials_ref {
                    Some(reference) => Some(
                        String::from_utf8(provider.get(reference).await.map_err(|_| {
                            ManagerError::Config("failed to resolve SMTP credentials".into())
                        })?)
                        .map_err(|_| {
                            ManagerError::Config("SMTP credentials secret is not UTF-8".into())
                        })?,
                    ),
                    None => None,
                };
                Self::smtp(pool, config, public_url, credentials)
            }
            _ => Err(ManagerError::Config("unsupported mail transport".into())),
        }
    }
    /// Construct a worker with an injected transport. Production constructors
    /// below choose SMTP or local capture; integrations can use a deterministic
    /// transport to exercise retries and terminal failures.
    pub fn with_transport(
        pool: PgPool,
        transport: Arc<dyn MailTransport>,
        public_url: &str,
        rate_per_minute: u32,
    ) -> Self {
        Self {
            pool,
            transport,
            public_url: public_url.trim_end_matches('/').to_owned(),
            rate_per_minute: rate_per_minute.clamp(1, 60),
        }
    }

    pub fn capture(
        pool: PgPool,
        config: &MailConfig,
        public_url: &str,
    ) -> Result<Self, ManagerError> {
        Ok(Self {
            pool,
            transport: Arc::new(CaptureTransport::new(&config.capture_dir)?),
            public_url: public_url.trim_end_matches('/').to_owned(),
            rate_per_minute: config.rate_per_minute,
        })
    }

    pub fn smtp(
        pool: PgPool,
        config: &MailConfig,
        public_url: &str,
        credentials: Option<String>,
    ) -> Result<Self, ManagerError> {
        Ok(Self {
            pool,
            transport: Arc::new(SmtpTransport::new(config, credentials)?),
            public_url: public_url.trim_end_matches('/').to_owned(),
            rate_per_minute: config.rate_per_minute,
        })
    }

    pub async fn run_forever(&self) -> Result<(), ManagerError> {
        let pause = Duration::from_secs((60 / self.rate_per_minute.max(1)).max(1) as u64);
        loop {
            if let Err(error) = self.run_once().await {
                tracing::warn!(error = %error, "mail worker poll failed");
            }
            tokio::time::sleep(pause.max(POLL_INTERVAL)).await;
        }
    }

    pub async fn run_once(&self) -> Result<(), ManagerError> {
        let claims = self.claim(BATCH_SIZE).await?;
        let spacing = Duration::from_secs((60 / self.rate_per_minute.max(1)).max(1) as u64);
        for (index, claim) in claims.iter().cloned().enumerate() {
            self.process(claim).await?;
            if index + 1 < claims.len() {
                tokio::time::sleep(spacing).await;
            }
        }
        Ok(())
    }

    async fn claim(&self, limit: i64) -> Result<Vec<ClaimedDelivery>, ManagerError> {
        let mut tx = self.pool.begin().await?;
        // Serialize count and reservation across Manager replicas.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(0x4f46_4d41_494c_i64)
            .execute(&mut *tx)
            .await?;
        // Expired leases count as attempts even if the process crashed after sending.
        sqlx::query(
            "UPDATE human_notification_deliveries SET status='failed',
             error_code='MAIL_ATTEMPTS_EXHAUSTED',lease_owner=NULL,
             lease_token=NULL,lease_expires_at=NULL
             WHERE status='pending' AND attempts >= $1
               AND (lease_expires_at IS NULL OR lease_expires_at < clock_timestamp())",
        )
        .bind(MAX_ATTEMPTS)
        .execute(&mut *tx)
        .await?;
        let recent_attempts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM human_notification_attempts
             WHERE attempted_at >= clock_timestamp() - interval '1 minute'",
        )
        .fetch_one(&mut *tx)
        .await?;
        if recent_attempts >= i64::from(self.rate_per_minute) {
            tx.commit().await?;
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM human_notification_deliveries
             WHERE status='pending' AND (retry_at IS NULL OR retry_at <= clock_timestamp())
               AND (lease_expires_at IS NULL OR lease_expires_at < clock_timestamp())
             ORDER BY created_at LIMIT $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let mut claims = Vec::with_capacity(ids.len());
        for id in ids {
            let token = Uuid::new_v4();
            let row: Option<i32> = sqlx::query_scalar(
                "UPDATE human_notification_deliveries
                 SET lease_owner=$2, lease_token=$3,
                     lease_expires_at=clock_timestamp()+make_interval(secs=>$4),
                     attempts=attempts+1
                 WHERE id=$1 AND status='pending' RETURNING attempts",
            )
            .bind(id)
            .bind(format!("mail-worker-{}", std::process::id()))
            .bind(token)
            .bind(LEASE_SECONDS as f64)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(attempts) = row {
                let attempt_id = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO human_notification_attempts(id,delivery_id,status)
                     VALUES ($1,$2,'retry')",
                )
                .bind(attempt_id)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                claims.push(ClaimedDelivery {
                    id,
                    token,
                    attempts,
                    attempt_id,
                });
            }
        }
        tx.commit().await?;
        Ok(claims)
    }

    async fn process(&self, claim: ClaimedDelivery) -> Result<(), ManagerError> {
        // Hold shared locks on the user, membership and contact while sending.
        // Revocation/opt-out transactions therefore commit either before this
        // final check (and block delivery) or after the delivery is recorded.
        let mut tx = self.pool.begin().await?;
        let context = self.authorized_context(&mut tx, &claim).await?;
        let Some(context) = context else {
            self.finish_cancelled(&mut tx, &claim).await?;
            tx.commit().await?;
            return Ok(());
        };
        let email = render(&context, &self.public_url);
        let result = self.transport.send(&email).await;
        match result {
            Ok(()) => {
                self.finish_delivered(&mut tx, &claim, &email.message_id)
                    .await?
            }
            Err(failure) => self.finish_failure(&mut tx, &claim, failure).await?,
        }
        tx.commit().await?;
        Ok(())
    }

    /// Re-reads membership, user status, opt-out and verified contact after
    /// acquiring the lease. No queued address is trusted for dispatch.
    async fn authorized_context(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        claim: &ClaimedDelivery,
    ) -> Result<Option<DeliveryContext>, ManagerError> {
        let row = sqlx::query_as::<
            _,
            (
                Uuid,
                Option<Uuid>,
                String,
                String,
                String,
                String,
                String,
                String,
                i64,
                i64,
                Option<String>,
                Option<i64>,
                String,
            ),
        >(
            "SELECT d.id,d.request_id,c.email,o.slug,COALESCE(r.ticket_id,e.ticket_id),
                    COALESCE(r.action_kind,e.event_type),COALESCE(r.artifact_key,e.event_type),
                    COALESCE(r.phase,e.phase),COALESCE(r.revision,e.revision),
                    COALESCE(r.review_round,e.review_round),COALESCE(r.tested_head,e.tested_head),
                    COALESCE(r.pr_number,e.pr_number),d.kind
             FROM human_notification_deliveries d
             LEFT JOIN human_action_requests r ON r.id=d.request_id
             LEFT JOIN human_intervention_events e ON e.id=d.event_id
             JOIN organizations o ON o.id=d.organization_id AND o.status='ready'
             JOIN tenants t ON t.id=d.tenant_id AND t.organization_id=d.organization_id
               AND t.desired_state NOT IN ('deleting','deleted')
             JOIN users u ON u.id=d.recipient_user_id AND u.status='active'
             JOIN memberships m ON m.organization_id=d.organization_id AND m.user_id=u.id
               AND m.status='active' AND (m.role='admin' OR u.id=o.owner_user_id)
             JOIN user_email_contacts c ON c.user_id=u.id
             LEFT JOIN tenant_notification_settings s ON s.tenant_id=d.tenant_id
             WHERE d.id=$1 AND d.status='pending' AND d.lease_token=$2
               AND (r.status='pending' OR e.status='pending')
               AND d.recipient_user_id=COALESCE(s.primary_user_id,
                 (SELECT m2.user_id FROM memberships m2
                  JOIN users u2 ON u2.id=m2.user_id AND u2.status='active'
                  JOIN user_email_contacts c2 ON c2.user_id=m2.user_id
                  WHERE m2.organization_id=o.id AND m2.status='active' AND m2.role='admin'
                  ORDER BY (m2.user_id=o.owner_user_id) DESC,m2.user_id LIMIT 1))
               AND NOT EXISTS (SELECT 1 FROM user_email_opt_outs x WHERE x.user_id=u.id)
             FOR SHARE OF u,m,c",
        )
        .bind(claim.id)
        .bind(claim.token)
        .fetch_optional(&mut **tx)
        .await?;
        Ok(row.map(
            |(
                id,
                request_id,
                recipient_email,
                organization_slug,
                ticket_id,
                action_kind,
                artifact_key,
                phase,
                revision,
                review_round,
                tested_head,
                pr_number,
                kind,
            )| DeliveryContext {
                id,
                request_id,
                recipient_email,
                organization_slug,
                ticket_id,
                action_kind,
                artifact_key,
                phase,
                revision,
                review_round,
                tested_head,
                pr_number,
                kind,
            },
        ))
    }

    async fn finish_cancelled(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        claim: &ClaimedDelivery,
    ) -> Result<(), ManagerError> {
        let changed = sqlx::query(
            "UPDATE human_notification_deliveries SET status='cancelled',lease_owner=NULL,
              lease_token=NULL,lease_expires_at=NULL,error_code='RECIPIENT_INELIGIBLE'
             WHERE id=$1 AND status='pending' AND lease_token=$2",
        )
        .bind(claim.id)
        .bind(claim.token)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed == 1 {
            self.record_attempt(tx, claim, "failed", None, "RECIPIENT_INELIGIBLE")
                .await?;
        }
        Ok(())
    }

    async fn finish_delivered(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        claim: &ClaimedDelivery,
        provider_id: &str,
    ) -> Result<(), ManagerError> {
        let changed = sqlx::query(
            "UPDATE human_notification_deliveries SET status='delivered',delivered_at=now(),
              provider_message_id=$3,error_code=NULL,lease_owner=NULL,lease_token=NULL,lease_expires_at=NULL
             WHERE id=$1 AND status='pending' AND lease_token=$2",
        ).bind(claim.id).bind(claim.token).bind(provider_id).execute(&mut **tx).await?.rows_affected();
        if changed == 1 {
            self.record_attempt(tx, claim, "delivered", Some(provider_id), "")
                .await?;
            sqlx::query(
                "UPDATE human_intervention_events SET status='delivered'
                WHERE id=(SELECT event_id FROM human_notification_deliveries WHERE id=$1)
                  AND status='pending'",
            )
            .bind(claim.id)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    async fn finish_failure(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        claim: &ClaimedDelivery,
        failure: SendFailure,
    ) -> Result<(), ManagerError> {
        let terminal = failure == SendFailure::Permanent || claim.attempts >= MAX_ATTEMPTS;
        let error_code = match failure {
            SendFailure::Transient => "MAIL_TEMPORARY_FAILURE",
            SendFailure::Permanent => "MAIL_PERMANENT_FAILURE",
        };
        let delay = 2_i32.pow(claim.attempts.clamp(1, 8) as u32).min(256);
        let status = if terminal { "failed" } else { "retry" };
        let changed = sqlx::query(
            "UPDATE human_notification_deliveries SET status=CASE WHEN $3 THEN 'failed' ELSE 'pending' END,
              retry_at=CASE WHEN $3 THEN NULL ELSE clock_timestamp()+make_interval(secs=>$4) END,
              error_code=$5,lease_owner=NULL,lease_token=NULL,lease_expires_at=NULL
             WHERE id=$1 AND status='pending' AND lease_token=$2",
        ).bind(claim.id).bind(claim.token).bind(terminal).bind(delay as f64).bind(error_code)
        .execute(&mut **tx).await?.rows_affected();
        if changed == 1 {
            self.record_attempt(tx, claim, status, None, error_code)
                .await?;
        }
        if terminal {
            tracing::error!(delivery_id=%claim.id, error_code, attempts=claim.attempts, "email delivery reached terminal failure");
        } else {
            tracing::warn!(delivery_id=%claim.id, error_code, attempts=claim.attempts, retry_seconds=delay, "email delivery will retry");
        }
        Ok(())
    }

    async fn record_attempt(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        claim: &ClaimedDelivery,
        status: &str,
        provider_message_id: Option<&str>,
        error_code: &str,
    ) -> Result<(), ManagerError> {
        sqlx::query(
            "UPDATE human_notification_attempts
             SET status=$2,provider_message_id=$3,error_code=NULLIF($4,'')
             WHERE id=$1 AND delivery_id=$5",
        )
        .bind(claim.attempt_id)
        .bind(status)
        .bind(provider_message_id)
        .bind(error_code)
        .bind(claim.id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

fn escape_html(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '&' => "&amp;".to_owned(),
            '<' => "&lt;".to_owned(),
            '>' => "&gt;".to_owned(),
            '"' => "&quot;".to_owned(),
            '\'' => "&#39;".to_owned(),
            c if c.is_control() => " ".to_owned(),
            _ => c.to_string(),
        })
        .collect()
}

fn safe_text(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

fn render(context: &DeliveryContext, public_url: &str) -> RenderedEmail {
    let (headline, action) = match context.kind.as_str() {
        "blocker_question" => (
            "A blocker needs your attention",
            "Review the blocker and add guidance.",
        ),
        "delivery_failure" => (
            "A notification could not be delivered",
            "Open the action page to review delivery status.",
        ),
        "completion_summary" => ("Work is complete", "Review the completion summary."),
        "phase_milestone" => (
            "Work reached a new phase",
            "Open the project to review the latest milestone.",
        ),
        _ => (
            "Your action is needed",
            "Review the request and respond in OpenFlows.",
        ),
    };
    let action_url = match context.request_id {
        Some(request_id) => action_url(public_url, &context.organization_slug, request_id),
        None => public_url.trim_end_matches('/').to_owned(),
    };
    let artifact_label = if context.artifact_key.is_empty() {
        "No artifact is attached to this request."
    } else if context.request_id.is_none() {
        "Sign in to OpenFlows to inspect the current work."
    } else {
        "The associated artifact is available from the authenticated action page."
    };
    let (link_label, footer) = if context.request_id.is_some() {
        ("Open the authenticated action page", "This request is valid only while it remains current; it expires when resolved, superseded, or closed. The page shows its current status. The email link does not approve the request, and email replies are not processed.")
    } else {
        ("Open OpenFlows", "This milestone reports a committed lifecycle transition. Email replies are not processed.")
    };
    let subject = format!(
        "OpenFlows: {headline} — {}",
        safe_header(&context.ticket_id)
    );
    let ticket = safe_text(&context.ticket_id, 160);
    let phase = safe_text(&context.phase, 100);
    let action_kind = safe_text(&context.action_kind, 100);
    let tested_head = safe_text(
        context.tested_head.as_deref().unwrap_or("not applicable"),
        80,
    );
    let text = format!(
        "{headline}\n\nTicket: {}\nPhase: {}\nAction: {}\nRevision: {} · review round: {}\nTested head: {}\nPull request: {}\n\n{action}\n{artifact_label}\n\n{link_label}: {action_url}\n\n{footer}\n",
        ticket,
        phase,
        action_kind,
        context.revision,
        context.review_round,
        tested_head,
        context
            .pr_number
            .map(|number| number.to_string())
            .unwrap_or_else(|| "not applicable".into()),
    );
    let html = format!(
        "<!doctype html><html><body><h1>{}</h1><p>Ticket: <strong>{}</strong></p><p>Phase: {}</p><p>Action: {}</p><p>Revision: {} · review round: {}</p><p>Tested head: {}</p><p>Pull request: {}</p><p>{}</p><p>{}</p><p><a href=\"{}\">{}</a></p><p>{}</p></body></html>",
        escape_html(headline),
        escape_html(&ticket),
        escape_html(&phase),
        escape_html(&action_kind),
        context.revision,
        context.review_round,
        escape_html(&tested_head),
        context
            .pr_number
            .map(|number| number.to_string())
            .unwrap_or_else(|| "not applicable".into()),
        escape_html(action),
        escape_html(artifact_label),
        escape_html(&action_url),
        escape_html(link_label),
        escape_html(footer),
    );
    RenderedEmail {
        to: context.recipient_email.clone(),
        subject,
        text,
        html,
        message_id: format!("<{}@openflows>", context.id),
    }
}

fn action_url(public_url: &str, organization_slug: &str, request_id: Uuid) -> String {
    let mut url = url::Url::parse(public_url).expect("validated Manager public URL");
    url.path_segments_mut()
        .expect("Manager public URL is a hierarchical URL")
        .push("o")
        .push(organization_slug)
        .push("actions")
        .push(&request_id.to_string());
    url.to_string()
}

fn safe_header(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn email() -> RenderedEmail {
        RenderedEmail {
            to: "user@example.test".into(),
            subject: "Action required".into(),
            text: "Please review".into(),
            html: "<p>Please review</p>".into(),
            message_id: "<request@openflows>".into(),
        }
    }

    #[tokio::test]
    async fn local_capture_writes_both_message_parts_and_stable_id() {
        let directory = tempfile::tempdir().unwrap();
        let capture = CaptureTransport::new(directory.path()).unwrap();
        capture.send(&email()).await.unwrap();
        let mut files = tokio::fs::read_dir(directory.path()).await.unwrap();
        let path = files.next_entry().await.unwrap().unwrap().path();
        let message = tokio::fs::read_to_string(path).await.unwrap();
        assert!(message.contains("Message-ID: <request@openflows>"));
        assert!(message.contains("Content-Type: text/plain"));
        assert!(message.contains("Content-Type: text/html"));
    }

    #[tokio::test]
    async fn smtp_waiting_for_greeting_times_out_as_transient() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
        });
        let config = MailConfig {
            transport: "smtp".into(),
            host: Some("127.0.0.1".into()),
            port: address.port(),
            username: None,
            credentials_ref: None,
            from: Some("OpenFlows <sender@example.test>".into()),
            capture_dir: String::new(),
            timeout_secs: 1,
            rate_per_minute: 30,
        };
        let smtp = SmtpTransport::new(&config, None).unwrap();
        assert_eq!(smtp.send(&email()).await, Err(SendFailure::Transient));
    }

    #[test]
    fn html_escapes_untrusted_action_details_and_links_are_not_tokens() {
        let context = DeliveryContext {
            id: Uuid::nil(),
            request_id: Some(Uuid::new_v4()),
            recipient_email: "user@example.test".into(),
            organization_slug: "example-org".into(),
            ticket_id: "<script>alert(1)</script>".into(),
            action_kind: "testing_approval".into(),
            artifact_key: "artifact <unsafe>".into(),
            phase: "testing & review".into(),
            revision: 4,
            review_round: 2,
            tested_head: None,
            pr_number: None,
            kind: "required_action".into(),
        };
        let email = render(&context, "https://manager.example.test");
        assert!(email
            .html
            .contains(&context.request_id.unwrap().to_string()));
        assert!(email
            .text
            .contains(&context.request_id.unwrap().to_string()));
        assert!(!email.html.contains(&format!("/actions/{}", context.id)));
        assert!(email.html.contains("&lt;script&gt;"));
        assert!(!email.html.contains("<script>"));
        assert!(email.text.contains("expires when resolved"));
        assert!(email.html.contains("/o/example-org/actions/"));
        assert!(!email.text.to_lowercase().contains("bearer "));
        assert_eq!(email.message_id, format!("<{}@openflows>", context.id));
    }

    #[test]
    fn milestone_email_is_informational() {
        let context = DeliveryContext {
            id: Uuid::nil(),
            request_id: None,
            recipient_email: "user@example.test".into(),
            organization_slug: "example-org".into(),
            ticket_id: "ticket-1".into(),
            action_kind: "done".into(),
            artifact_key: "done".into(),
            phase: "done".into(),
            revision: 2,
            review_round: 3,
            tested_head: Some("abc".into()),
            pr_number: Some(42),
            kind: "completion_summary".into(),
        };
        let email = render(&context, "https://manager.example.test");
        assert!(email.subject.contains("Work is complete"));
        assert!(email.text.contains("committed lifecycle transition"));
        assert!(!email.text.contains("expires when resolved"));
        assert!(email.html.contains("https://manager.example.test"));
    }
}
