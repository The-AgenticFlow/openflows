mod common;

use common::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    insert_user, TestDb,
};
use config::intervention::{ActionKind, EventType, InterventionEvent, Severity};
use config::lifecycle::Phase;
use openflows_manager::human_actions::{reconcile as reconcile_action, ObservedFact};
use openflows_manager::id::{OrganizationId, TenantId};
use openflows_manager::intervention_events::reconcile;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn done_event_replays_without_duplicate_delivery_and_stale_pass_cannot_reopen_it() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let owner = insert_user(db.pool()).await.unwrap();
    let org = insert_organization_with_owner(db.pool(), "intervention-events", owner)
        .await
        .unwrap();
    let connection = insert_connection(db.pool(), org, 94001).await.unwrap();
    insert_repository(db.pool(), org, connection, 94002, "example/events")
        .await
        .unwrap();
    let tenant = insert_running_tenant(db.pool(), org, connection, 94002, "events")
        .await
        .unwrap();
    let subject = format!("intervention-owner-{owner}");
    sqlx::query("INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)")
        .bind(Uuid::new_v4())
        .bind(owner)
        .bind(&subject)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at) VALUES ($1,$2,'github',$3,now())")
        .bind(owner).bind("owner@example.test").bind(&subject).execute(db.pool()).await.unwrap();
    let org = OrganizationId::from_uuid(org);
    let tenant = TenantId::from_uuid(tenant);
    let fact = ObservedFact {
        organization_id: org,
        tenant_id: tenant,
        ticket_id: "ticket-1".into(),
        source: "lifecycle".into(),
        source_version: 2,
        source_key: "done".into(),
        action: None,
        terminal: true,
    };
    reconcile_action(db.pool(), &fact).await.unwrap();
    let event = InterventionEvent {
        event_type: EventType::Done,
        tenant_id: tenant.0.to_string(),
        ticket_id: fact.ticket_id.clone(),
        responsible_agent: "vessel".into(),
        chat_id: None,
        actor: "vessel".into(),
        phase: Phase::Done,
        lifecycle_version: 2,
        revision: 1,
        review_round: 1,
        tested_head: Some("abc".into()),
        pr_number: Some(42),
        severity: Severity::Info,
        action_kind: ActionKind::None,
    };
    reconcile(db.pool(), org, tenant, &event, 2).await.unwrap();
    reconcile(db.pool(), org, tenant, &event, 2).await.unwrap();
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_intervention_events WHERE tenant_id=$1")
            .bind(tenant.0)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(events, 1);
    let deliveries: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_notification_deliveries WHERE tenant_id=$1")
            .bind(tenant.0)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(deliveries, 1);
    let mut old = event.clone();
    old.lifecycle_version = 1;
    reconcile(db.pool(), org, tenant, &old, 1).await.unwrap();
    let pending_old: i64 = sqlx::query_scalar("SELECT count(*) FROM human_intervention_events WHERE tenant_id=$1 AND source_version=1 AND status='pending'")
        .bind(tenant.0).fetch_one(db.pool()).await.unwrap();
    assert_eq!(pending_old, 0);
}
