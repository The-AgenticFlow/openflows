//! Optional staging smoke test for the real SMTP delivery path.
//!
//! The deterministic connected suite (`human_intervention_journey`,
//! `human_intervention_failures`) uses local capture and never contacts a mail
//! provider. This test is the one place an operator can verify `MailWorker`s
//! SMTP transport against a real provider. It is `#[ignore]`d and runs only
//! when `OPENFLOWS_SMOKE_SMTP_HOST` is set:
//!
//!   OPENFLOWS_SMOKE_SMTP_HOST=smtp.example.com \
//!   OPENFLOWS_SMOKE_SMTP_FROM='OpenFlows <noreply@example.com>' \
//!   OPENFLOWS_SMOKE_SMTP_USERNAME=relay \
//!   OPENFLOWS_SMOKE_SMTP_CREDENTIALS_REF=staging/relay-password \
//!   cargo test -p openflows-manager --test human_intervention_smoke -- --ignored
//!
//! Credentials come from the Manager secret provider via
//! `OPENFLOWS_SMOKE_SMTP_CREDENTIALS_REF`; the unauthenticated relay is used
//! when it is omitted. The test creates a real pending request and asserts a
//! delivered, stable `Message-ID` at the provider. It prints only request and
//! delivery IDs and delivery attempts — never credentials. CI never sets these
//! variables, so this test always skips there.

mod common;

use common::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    insert_user, TestDb,
};
use openflows_manager::id::{OrganizationId, TenantId};
use openflows_manager::{config::MailConfig, human_actions::*, mail::MailWorker};
use uuid::Uuid;

const SMTP_HOST: &str = "OPENFLOWS_SMOKE_SMTP_HOST";
const SMTP_FROM: &str = "OPENFLOWS_SMOKE_SMTP_FROM";
const SMTP_USERNAME: &str = "OPENFLOWS_SMOKE_SMTP_USERNAME";
const SMTP_CREDENTIALS_REF: &str = "OPENFLOWS_SMOKE_SMTP_CREDENTIALS_REF";

async fn pending_delivery(db: &TestDb) -> Uuid {
    let pool = db.pool();
    let owner = insert_user(pool).await.unwrap();
    let org = insert_organization_with_owner(pool, "smoke", owner)
        .await
        .unwrap();
    let connection = insert_connection(pool, org, 78001).await.unwrap();
    insert_repository(pool, org, connection, 78002, "example/smoke")
        .await
        .unwrap();
    let tenant = insert_running_tenant(pool, org, connection, 78002, "smoke")
        .await
        .unwrap();
    sqlx::query("INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)")
        .bind(uuid::Uuid::new_v4())
        .bind(owner)
        .bind("smoke-ticket")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at) VALUES ($1,$2,'github',$3,now())")
        .bind(owner)
        .bind("to@example.test")
        .bind("smoke-ticket")
        .execute(pool)
        .await
        .unwrap();
    let fact = ObservedFact {
        organization_id: OrganizationId::from_uuid(org),
        tenant_id: TenantId::from_uuid(tenant),
        ticket_id: "smoke".into(),
        source: "lifecycle".into(),
        source_version: 1,
        source_key: "smoke-1".into(),
        action: Some(CurrentAction {
            event_key: "intervention:v1:smoke".into(),
            action_kind: "submit_approval".into(),
            artifact_key: "1/1/abc/1".into(),
            assignment_key: "tenant_reviewers".into(),
            phase: "submit".into(),
            revision: 1,
            review_round: 1,
            tested_head: Some("abc".into()),
            pr_number: Some(1),
        }),
        terminal: false,
    };
    reconcile(pool, &fact).await.unwrap();
    let delivery: Uuid = sqlx::query_scalar(
        "SELECT d.id FROM human_notification_deliveries d
         JOIN human_action_requests r ON r.id=d.request_id WHERE r.tenant_id=$1",
    )
    .bind(tenant)
    .fetch_one(pool)
    .await
    .unwrap();
    delivery
}

#[tokio::test]
#[ignore = "optional: requires OPENFLOWS_SMOKE_SMTP_* and a staging mail provider"]
async fn staging_smtp_delivers_a_stable_message_id() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let host = std::env::var(SMTP_HOST).ok();
    let Some(host) = host else {
        eprintln!("skipping: {SMTP_HOST} is not set (CI never sets it)");
        return;
    };
    let from = std::env::var(SMTP_FROM)
        .ok()
        .unwrap_or_else(|| "OpenFlows <noreply@example.test>".to_owned());
    let username = std::env::var(SMTP_USERNAME).ok();
    let credentials_ref = std::env::var(SMTP_CREDENTIALS_REF).ok();
    let config = MailConfig {
        transport: "smtp".into(),
        host: Some(host),
        port: 587,
        username,
        credentials_ref,
        from: Some(from),
        capture_dir: String::new(),
        timeout_secs: 30,
        rate_per_minute: 10,
    };
    let services = common::services_with_auth(
        openflows_manager::db::Db::from_pool(db.pool().clone()),
        std::sync::Arc::new(common::FixtureGithubAuth::new(common::FixtureUser {
            id: 78002,
            login: "smoke".into(),
            display_name: "Smoke".into(),
        })),
        "https://manager.example.test",
    );
    let credentials = match &config.credentials_ref {
        Some(reference) => Some(
            String::from_utf8(
                services
                    .secret_provider
                    .get(reference)
                    .await
                    .expect("SMTP credentials secret must resolve"),
            )
            .unwrap(),
        ),
        None => None,
    };
    let delivery = pending_delivery(&db).await;
    let worker = MailWorker::smtp(
        db.pool().clone(),
        &config,
        "https://manager.example.test",
        credentials,
    )
    .expect("SMTP transport");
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
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM human_notification_deliveries WHERE id=$1")
            .bind(delivery)
            .fetch_one(db.pool())
            .await
            .unwrap();
    eprintln!(
        "staging SMTP delivered request delivery={delivery} message={expected} attempts={attempts}"
    );
}
