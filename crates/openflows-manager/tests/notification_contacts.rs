//! PostgreSQL acceptance checks for default recipient, verified contact,
//! cross-organization isolation, and membership revocation.

mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use common::{
    insert_connection, insert_organization_with_owner, insert_repository, insert_running_tenant,
    insert_user, TestDb,
};
use openflows_manager::id::{OrganizationId, TenantId};
use openflows_manager::routes::notifications::eligible_recipient;
use std::sync::Arc;
use tower::ServiceExt;

async fn login_once(services: &openflows_manager::server::ManagerServices) {
    let (_, state) = services.login.start().await.unwrap();
    services
        .login
        .callback(&state, &state, "code", "")
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn default_recipient_requires_verified_active_owner_in_correct_organization() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool();
    let owner = insert_user(pool).await.unwrap();
    let org = insert_organization_with_owner(pool, "notify-a", owner)
        .await
        .unwrap();
    let connection = insert_connection(pool, org, 91001).await.unwrap();
    insert_repository(pool, org, connection, 92001, "example/notify")
        .await
        .unwrap();
    let tenant = insert_running_tenant(pool, org, connection, 92001, "notify")
        .await
        .unwrap();
    let org_id = OrganizationId::from_uuid(org);
    let tenant_id = TenantId::from_uuid(tenant);

    assert!(eligible_recipient(pool, org_id, tenant_id)
        .await
        .unwrap()
        .is_none());
    sqlx::query("INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)")
        .bind(uuid::Uuid::new_v4())
        .bind(owner)
        .bind("123")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at) VALUES ($1,$2,'github',$3,now())")
        .bind(owner).bind("owner@example.test").bind("123")
        .execute(pool).await.unwrap();
    assert_eq!(
        eligible_recipient(pool, org_id, tenant_id)
            .await
            .unwrap()
            .unwrap()
            .1,
        "owner@example.test"
    );

    let admin = insert_user(pool).await.unwrap();
    sqlx::query("INSERT INTO memberships (organization_id,user_id,role,status) VALUES ($1,$2,'admin','active')")
        .bind(org).bind(admin).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO identities (id,user_id,provider,subject) VALUES ($1,$2,'github',$3)")
        .bind(uuid::Uuid::new_v4())
        .bind(admin)
        .bind("456")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_email_contacts (user_id,email,provider,provider_subject,verified_at) VALUES ($1,$2,'github',$3,now())")
        .bind(admin).bind("admin@example.test").bind("456")
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO tenant_notification_settings (tenant_id,mode,primary_user_id,updated_by) VALUES ($1,'hands_on',$2,$3)")
        .bind(tenant).bind(admin).bind(owner).execute(pool).await.unwrap();
    assert_eq!(
        eligible_recipient(pool, org_id, tenant_id)
            .await
            .unwrap()
            .unwrap()
            .1,
        "admin@example.test"
    );
    sqlx::query("UPDATE memberships SET status='removed' WHERE organization_id=$1 AND user_id=$2")
        .bind(org)
        .bind(admin)
        .execute(pool)
        .await
        .unwrap();
    assert!(eligible_recipient(pool, org_id, tenant_id)
        .await
        .unwrap()
        .is_none());
    sqlx::query("DELETE FROM tenant_notification_settings WHERE tenant_id=$1")
        .bind(tenant)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE memberships SET status='active' WHERE organization_id=$1 AND user_id=$2")
        .bind(org)
        .bind(admin)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM user_email_contacts WHERE user_id=$1")
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        eligible_recipient(pool, org_id, tenant_id)
            .await
            .unwrap()
            .unwrap()
            .1,
        "admin@example.test"
    );
    sqlx::query("UPDATE memberships SET status='removed' WHERE organization_id=$1 AND user_id=$2")
        .bind(org)
        .bind(admin)
        .execute(pool)
        .await
        .unwrap();

    let other_owner = insert_user(pool).await.unwrap();
    let other_org = insert_organization_with_owner(pool, "notify-b", other_owner)
        .await
        .unwrap();
    assert!(
        eligible_recipient(pool, OrganizationId::from_uuid(other_org), tenant_id)
            .await
            .unwrap()
            .is_none()
    );

    sqlx::query("UPDATE memberships SET status='removed' WHERE organization_id=$1 AND user_id=$2")
        .bind(org)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    assert!(eligible_recipient(pool, org_id, tenant_id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn github_login_replaces_and_removes_provider_verified_contact() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let fixture = Arc::new(common::FixtureGithubAuth::new(common::FixtureUser {
        id: 777,
        login: "contact-owner".into(),
        display_name: "Contact Owner".into(),
    }));
    let services = common::services_with_auth(
        openflows_manager::db::Db::from_pool(db.pool().clone()),
        fixture.clone(),
        "http://localhost:3000",
    );
    *fixture.verified_email.lock().unwrap() = Some("first@example.test".into());
    login_once(&services).await;
    let user = services
        .users
        .find_by_provider_subject("github", "777")
        .await
        .unwrap()
        .unwrap()
        .0;
    let current: Option<String> =
        sqlx::query_scalar("SELECT email FROM user_email_contacts WHERE user_id=$1")
            .bind(user.0)
            .fetch_optional(db.pool())
            .await
            .unwrap();
    assert_eq!(current.as_deref(), Some("first@example.test"));

    *fixture.verified_email.lock().unwrap() = Some("second@example.test".into());
    login_once(&services).await;
    let current: Option<String> =
        sqlx::query_scalar("SELECT email FROM user_email_contacts WHERE user_id=$1")
            .bind(user.0)
            .fetch_optional(db.pool())
            .await
            .unwrap();
    assert_eq!(current.as_deref(), Some("second@example.test"));

    *fixture.verified_email.lock().unwrap() = None;
    login_once(&services).await;
    let current: Option<String> =
        sqlx::query_scalar("SELECT email FROM user_email_contacts WHERE user_id=$1")
            .bind(user.0)
            .fetch_optional(db.pool())
            .await
            .unwrap();
    assert!(current.is_none());

    *fixture.verified_email.lock().unwrap() = Some("third@example.test".into());
    login_once(&services).await;
    let router = common::router_with(db.pool().clone(), fixture.clone(), "http://localhost:3000");
    let cli = services.sessions.create_cli_session(user).await.unwrap();
    let remove = Request::builder()
        .method("DELETE")
        .uri("/api/v1/me/email")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", cli.access_token),
        )
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(remove).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    login_once(&services).await;
    let current: Option<String> =
        sqlx::query_scalar("SELECT email FROM user_email_contacts WHERE user_id=$1")
            .bind(user.0)
            .fetch_optional(db.pool())
            .await
            .unwrap();
    assert!(current.is_none(), "opt-out must survive a later login");

    let enable = Request::builder()
        .method("POST")
        .uri("/api/v1/me/email/enable")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", cli.access_token),
        )
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.oneshot(enable).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    login_once(&services).await;
    let current: Option<String> =
        sqlx::query_scalar("SELECT email FROM user_email_contacts WHERE user_id=$1")
            .bind(user.0)
            .fetch_optional(db.pool())
            .await
            .unwrap();
    assert_eq!(current.as_deref(), Some("third@example.test"));
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn notification_settings_default_and_admin_update_are_audited() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let fixture = Arc::new(common::FixtureGithubAuth::new(common::FixtureUser {
        id: 888,
        login: "settings-admin".into(),
        display_name: "Settings Admin".into(),
    }));
    let (services, router) =
        common::build_context(db.pool().clone(), fixture, "http://localhost:3000");
    let token = common::login_as_user(&services, 888, "settings-admin").await;
    let owner = services
        .users
        .find_by_provider_subject("github", "888")
        .await
        .unwrap()
        .unwrap()
        .0;
    let org = insert_organization_with_owner(db.pool(), "notify-settings", owner.0)
        .await
        .unwrap();
    let connection = insert_connection(db.pool(), org, 93001).await.unwrap();
    insert_repository(db.pool(), org, connection, 94001, "example/settings")
        .await
        .unwrap();
    let tenant = insert_running_tenant(db.pool(), org, connection, 94001, "settings")
        .await
        .unwrap();
    let path = format!("/api/v1/organizations/{org}/tenants/{tenant}/notifications");

    let get = Request::builder()
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(get).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["mode"], "autopilot");
    assert!(body["default_user_id"].is_null());
    assert_eq!(body["recipient_ready"], false);

    let patch = Request::builder()
        .method("PATCH")
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"mode":"hands_on"}"#))
        .unwrap();
    let response = router.clone().oneshot(patch).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["mode"], "hands_on");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tenant_notification_settings_history WHERE tenant_id=$1 AND old_mode='autopilot' AND new_mode='hands_on'")
        .bind(tenant).fetch_one(db.pool()).await.unwrap();
    assert_eq!(count, 1);

    let viewer_token = common::login_as_user(&services, 889, "settings-viewer").await;
    let viewer = services
        .users
        .find_by_provider_subject("github", "889")
        .await
        .unwrap()
        .unwrap()
        .0;
    sqlx::query("INSERT INTO memberships (organization_id,user_id,role,status) VALUES ($1,$2,'viewer','active')")
        .bind(org).bind(viewer.0).execute(db.pool()).await.unwrap();
    let invalid = Request::builder()
        .method("PATCH")
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"mode":"hands_on","primary_user_id":"{}"}}"#,
            viewer.0
        )))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(invalid).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let other_admin = common::login_as_user(&services, 890, "settings-other-admin").await;
    let _ = other_admin;
    let other_admin_id = services
        .users
        .find_by_provider_subject("github", "890")
        .await
        .unwrap()
        .unwrap()
        .0;
    sqlx::query("INSERT INTO memberships (organization_id,user_id,role,status) VALUES ($1,$2,'admin','active')")
        .bind(org).bind(other_admin_id.0).execute(db.pool()).await.unwrap();
    let choose = Request::builder()
        .method("PATCH")
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"mode":"hands_on","primary_user_id":"{}"}}"#,
            other_admin_id.0
        )))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(choose).await.unwrap().status(),
        StatusCode::OK
    );
    let mode_only = Request::builder()
        .method("PATCH")
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"mode":"autopilot"}"#))
        .unwrap();
    let response = router.clone().oneshot(mode_only).await.unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["primary_user_id"], other_admin_id.0.to_string());
    let restore_default = Request::builder()
        .method("PATCH")
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"mode":"autopilot","primary_user_id":null}"#))
        .unwrap();
    let response = router.clone().oneshot(restore_default).await.unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert!(body["primary_user_id"].is_null());
    let patch = Request::builder()
        .method("PATCH")
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {viewer_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"mode":"autopilot"}"#))
        .unwrap();
    assert_eq!(
        router.oneshot(patch).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}
