mod common;

use async_trait::async_trait;
use common::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    insert_user, TestDb,
};
use openflows_manager::{
    human_actions::{reconcile, CurrentAction, ObservedFact},
    id::{OrganizationId, TenantId},
    mail::{MailTransport, MailWorker, RenderedEmail, SendFailure},
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use uuid::Uuid;

#[derive(Clone)]
struct FailingTransport {
    failure: SendFailure,
    sends: Arc<AtomicUsize>,
}

struct SuccessTransport;

#[async_trait]
impl MailTransport for SuccessTransport {
    async fn send(&self, _: &RenderedEmail) -> Result<(), SendFailure> {
        Ok(())
    }
}

#[async_trait]
impl MailTransport for FailingTransport {
    async fn send(&self, _: &RenderedEmail) -> Result<(), SendFailure> {
        self.sends.fetch_add(1, Ordering::SeqCst);
        Err(self.failure)
    }
}

async fn pending_delivery(db: &TestDb, suffix: &str) -> (Uuid, Uuid) {
    let pool = db.pool();
    let owner = insert_user(pool).await.unwrap();
    let org = insert_organization_with_owner(pool, &format!("mail-{suffix}"), owner)
        .await
        .unwrap();
    let installation_id = 94001 + suffix.bytes().map(i64::from).sum::<i64>();
    let repository_id = installation_id + 10000;
    let connection = insert_connection(pool, org, installation_id).await.unwrap();
    insert_repository(
        pool,
        org,
        connection,
        repository_id,
        "example/mail-delivery",
    )
    .await
    .unwrap();
    let tenant = insert_running_tenant(pool, org, connection, repository_id, "mail-delivery")
        .await
        .unwrap();
    let subject = format!("mail-user-{suffix}");
    sqlx::query("INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)")
        .bind(Uuid::new_v4())
        .bind(owner)
        .bind(&subject)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at) VALUES ($1,$2,'github',$3,now())")
        .bind(owner).bind(format!("{suffix}@example.test")).bind(subject).execute(pool).await.unwrap();
    let fact = ObservedFact {
        organization_id: OrganizationId::from_uuid(org),
        tenant_id: TenantId::from_uuid(tenant),
        ticket_id: format!("ticket-{suffix}"),
        source: "lifecycle".into(),
        source_version: 1,
        source_key: format!("state-{suffix}"),
        action: Some(CurrentAction {
            event_key: format!("intervention:v1:{suffix}"),
            action_kind: "submit_approval".into(),
            artifact_key: "revision-1/head-abc".into(),
            assignment_key: "reviewer".into(),
            phase: "submit".into(),
            revision: 1,
            review_round: 1,
            tested_head: Some("abc".into()),
            pr_number: Some(42),
        }),
        terminal: false,
    };
    reconcile(pool, &fact).await.unwrap();
    let delivery: Uuid =
        sqlx::query_scalar("SELECT id FROM human_notification_deliveries WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_one(pool)
            .await
            .unwrap();
    (delivery, owner)
}

fn worker(db: &TestDb, failure: SendFailure, sends: Arc<AtomicUsize>) -> MailWorker {
    MailWorker::with_transport(
        db.pool().clone(),
        Arc::new(FailingTransport { failure, sends }),
        "https://manager.example.test",
        10_000,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn successful_delivery_records_stable_message_id() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let (delivery, _) = pending_delivery(&db, "success").await;
    let worker = MailWorker::with_transport(
        db.pool().clone(),
        Arc::new(SuccessTransport),
        "https://manager.example.test",
        30,
    );
    worker.run_once().await.unwrap();
    let (status, provider_id): (String, Option<String>) = sqlx::query_as(
        "SELECT status,provider_message_id FROM human_notification_deliveries WHERE id=$1",
    )
    .bind(delivery)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(status, "delivered");
    let expected = format!("<{delivery}@openflows>");
    assert_eq!(provider_id.as_deref(), Some(expected.as_str()));
    let attempt_id: Option<String> = sqlx::query_scalar(
        "SELECT provider_message_id FROM human_notification_attempts WHERE delivery_id=$1",
    )
    .bind(delivery)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(attempt_id.as_deref(), Some(expected.as_str()));
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn transient_provider_failures_retry_with_the_same_delivery() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let (delivery, _) = pending_delivery(&db, "retry").await;
    let sends = Arc::new(AtomicUsize::new(0));
    worker(&db, SendFailure::Transient, sends.clone())
        .run_once()
        .await
        .unwrap();
    let first: (String, i32) =
        sqlx::query_as("SELECT status,attempts FROM human_notification_deliveries WHERE id=$1")
            .bind(delivery)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(first, ("pending".into(), 1));
    sqlx::query("UPDATE human_notification_deliveries SET retry_at=NULL WHERE id=$1")
        .bind(delivery)
        .execute(db.pool())
        .await
        .unwrap();
    worker(&db, SendFailure::Transient, sends.clone())
        .run_once()
        .await
        .unwrap();
    let second: (String, i32) =
        sqlx::query_as("SELECT status,attempts FROM human_notification_deliveries WHERE id=$1")
            .bind(delivery)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(second, ("pending".into(), 2));
    let attempts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM human_notification_attempts WHERE delivery_id=$1 AND status='retry'",
    )
    .bind(delivery)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(sends.load(Ordering::SeqCst), 2);
    for _ in 0..6 {
        sqlx::query("UPDATE human_notification_deliveries SET retry_at=NULL WHERE id=$1")
            .bind(delivery)
            .execute(db.pool())
            .await
            .unwrap();
        worker(&db, SendFailure::Transient, sends.clone())
            .run_once()
            .await
            .unwrap();
    }
    let terminal: (String, i32) =
        sqlx::query_as("SELECT status,attempts FROM human_notification_deliveries WHERE id=$1")
            .bind(delivery)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(terminal, ("failed".into(), 8));
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn exhausted_expired_lease_is_terminal_without_another_send() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let (delivery, _) = pending_delivery(&db, "expired-lease").await;
    sqlx::query(
        "UPDATE human_notification_deliveries SET attempts=8,
         lease_token=$2,lease_expires_at=now()-interval '1 second' WHERE id=$1",
    )
    .bind(delivery)
    .bind(Uuid::new_v4())
    .execute(db.pool())
    .await
    .unwrap();
    let sends = Arc::new(AtomicUsize::new(0));
    worker(&db, SendFailure::Transient, sends.clone())
        .run_once()
        .await
        .unwrap();
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status,attempts FROM human_notification_deliveries WHERE id=$1")
            .bind(delivery)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!((status.as_str(), attempts), ("failed", 8));
    assert_eq!(sends.load(Ordering::SeqCst), 0);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn permanent_provider_failure_is_terminal_and_revoked_contact_is_not_sent() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let (failed_delivery, _) = pending_delivery(&db, "permanent").await;
    let sends = Arc::new(AtomicUsize::new(0));
    worker(&db, SendFailure::Permanent, sends.clone())
        .run_once()
        .await
        .unwrap();
    let status: String =
        sqlx::query_scalar("SELECT status FROM human_notification_deliveries WHERE id=$1")
            .bind(failed_delivery)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(sends.load(Ordering::SeqCst), 1);

    let (cancelled_delivery, owner) = pending_delivery(&db, "revoked").await;
    sqlx::query("DELETE FROM user_email_contacts WHERE user_id=$1")
        .bind(owner)
        .execute(db.pool())
        .await
        .unwrap();
    let before = sends.load(Ordering::SeqCst);
    worker(&db, SendFailure::Transient, sends.clone())
        .run_once()
        .await
        .unwrap();
    let status: String =
        sqlx::query_scalar("SELECT status FROM human_notification_deliveries WHERE id=$1")
            .bind(cancelled_delivery)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(status, "cancelled");
    assert_eq!(sends.load(Ordering::SeqCst), before);
}
