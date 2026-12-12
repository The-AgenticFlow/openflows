mod common;

use common::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    insert_user, TestDb,
};
use openflows_manager::human_actions::{reconcile, CurrentAction, ObservedFact, ReconcileResult};
use openflows_manager::id::{OrganizationId, TenantId};

async fn fixture(db: &TestDb) -> ObservedFact {
    let pool = db.pool();
    let owner = insert_user(pool).await.unwrap();
    let org = insert_organization_with_owner(pool, "human-actions", owner)
        .await
        .unwrap();
    let connection = insert_connection(pool, org, 93001).await.unwrap();
    insert_repository(pool, org, connection, 93002, "example/human-actions")
        .await
        .unwrap();
    let tenant = insert_running_tenant(pool, org, connection, 93002, "human-actions")
        .await
        .unwrap();
    ObservedFact {
        organization_id: OrganizationId::from_uuid(org),
        tenant_id: TenantId::from_uuid(tenant),
        ticket_id: "ticket-1".into(),
        source: "lifecycle".into(),
        source_version: 10,
        source_key: "state-10".into(),
        action: Some(CurrentAction {
            event_key: "intervention:v1:event-10".into(),
            action_kind: "submit_approval".into(),
            artifact_key: "revision-2/round-3/head-abc/pr-42".into(),
            assignment_key: "reviewer-a".into(),
            phase: "submit".into(),
            revision: 2,
            review_round: 3,
            tested_head: Some("abc".into()),
            pr_number: Some(42),
        }),
        terminal: false,
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn concurrent_replay_creates_one_request() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let fact = fixture(&db).await;
    let (a, b) = tokio::join!(reconcile(db.pool(), &fact), reconcile(db.pool(), &fact));
    let results = [a.unwrap(), b.unwrap()];
    assert!(results.contains(&ReconcileResult::Advanced));
    assert!(results.contains(&ReconcileResult::Unchanged));
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_action_requests WHERE tenant_id=$1")
            .bind(fact.tenant_id.0)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn older_fact_cannot_reopen_cleared_action() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let old = fixture(&db).await;
    assert_eq!(
        reconcile(db.pool(), &old).await.unwrap(),
        ReconcileResult::Advanced
    );
    let mut cleared = old.clone();
    cleared.source_version = 11;
    cleared.source_key = "state-11".into();
    cleared.action = None;
    assert_eq!(
        reconcile(db.pool(), &cleared).await.unwrap(),
        ReconcileResult::Advanced
    );
    assert_eq!(
        reconcile(db.pool(), &old).await.unwrap(),
        ReconcileResult::Stale
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM human_action_requests WHERE tenant_id=$1 AND status='pending'",
    )
    .bind(old.tenant_id.0)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(pending, 0);
    let cursor: i64 = sqlx::query_scalar(
        "SELECT source_version FROM human_action_cursors WHERE tenant_id=$1 AND ticket_id=$2",
    )
    .bind(old.tenant_id.0)
    .bind(&old.ticket_id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(cursor, 11);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn completion_clears_other_sources_and_rejects_late_escalation() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let lifecycle = fixture(&db).await;
    reconcile(db.pool(), &lifecycle).await.unwrap();

    let mut escalation = lifecycle.clone();
    escalation.source = "controller_escalation".into();
    escalation.source_version = 1;
    escalation.source_key = "recovery-1".into();
    escalation.action.as_mut().unwrap().action_kind = "recover_worker".into();
    escalation.action.as_mut().unwrap().event_key = "intervention:v1:recovery-1".into();
    reconcile(db.pool(), &escalation).await.unwrap();

    let mut done = lifecycle;
    done.source_version += 1;
    done.source_key = "done".into();
    done.action = None;
    done.terminal = true;
    reconcile(db.pool(), &done).await.unwrap();
    assert_eq!(
        reconcile(db.pool(), &escalation).await.unwrap(),
        ReconcileResult::Stale
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM human_action_requests WHERE tenant_id=$1 AND status='pending'",
    )
    .bind(done.tenant_id.0)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(pending, 0);
}
