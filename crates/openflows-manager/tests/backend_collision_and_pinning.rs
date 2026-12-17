//! Regression tests for Coder template version isolation (same-org Docker +
//! Kubernetes publishing), legacy NULL backend pin handling, migration 0024
//! backfill safety, and tenant/workspace backend pinning.
//!
//! Run with:
//! `cargo test -p openflows-manager --test backend_collision_and_pinning -- --ignored`

mod common;

use axum::{routing::get, routing::post, Json, Router};
use common::TestDb;
use openflows_manager::coder::RealCoderAdapter;
use openflows_manager::error::ManagerError;
use openflows_manager::id::{OrganizationId, ReleaseId, TenantId, WorkspaceId};
use openflows_manager::provisioning::{
    record_workspace_and_tenant_pin, resolve_nexus_release_for_tenant,
    resolve_worker_release_for_tenant,
};
use openflows_manager::templates::packaging::{
    build_deterministic_archive, sha256_hex, Role, RoleManifestEntry, TemplateManifest,
};
use openflows_manager::templates::repository::ReleaseRepository;
use openflows_manager::templates::service::{
    version_name_for_backend, ReleaseArtifacts, ReleaseService,
};
use openflows_manager::templates::{ProvisionerBackend, ReleaseCompatibilityTarget};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

fn digest_char(ch: char) -> String {
    format!("sha256:{}", std::iter::repeat_n(ch, 64).collect::<String>())
}

fn build_dual_backend_artifacts(release_name: &str) -> (ReleaseArtifacts, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut roles = BTreeMap::new();
    let mut variants = BTreeMap::new();
    let mut archives = BTreeMap::new();

    for backend in ProvisionerBackend::ALL {
        for role in Role::ALL {
            let role_dir = dir.path().join(backend.as_str()).join(role.template_name());
            std::fs::create_dir_all(&role_dir).unwrap();
            std::fs::write(
                role_dir.join("main.tf"),
                format!("resource \"role\" {{ backend = \"{backend}\" role = \"{role}\" }}\n"),
            )
            .unwrap();
            let archive = build_deterministic_archive(&role_dir).unwrap();
            let entry = RoleManifestEntry {
                role,
                backend,
                archive: role.archive_name_for_backend(backend),
                sha256: sha256_hex(&archive),
                parameter_schema_version: 2,
                architecture: "amd64".to_string(),
                image_repository: Some("ghcr.io/openflows/workspace-runtime".to_string()),
                image_digest: Some(digest_char('d')),
                workspace_runtime_release: Some("2026.11.0".to_string()),
            };
            if backend == ProvisionerBackend::Docker {
                roles.insert(role, entry.clone());
            }
            variants.insert((backend, role), entry);
            archives.insert((backend, role), archive);
        }
    }

    let manifest = TemplateManifest {
        program_image_digest: None,
        schema_version: TemplateManifest::CURRENT_V2_SCHEMA_VERSION,
        release: release_name.to_string(),
        required_roles: Role::ALL.to_vec(),
        roles,
        variants,
    };
    (
        ReleaseArtifacts::from_backend_archives(manifest, archives),
        dir,
    )
}

#[derive(Default)]
struct FakeCoderState {
    templates: Vec<Value>,
    versions: Vec<Value>,
    uploads: HashMap<String, usize>,
    next_id: usize,
}

async fn start_fake_coder(
    state: Arc<Mutex<FakeCoderState>>,
) -> (RealCoderAdapter, tokio::task::JoinHandle<()>) {
    let s_tpl = state.clone();
    let s_create_tpl = state.clone();
    let s_list_ver = state.clone();
    let s_create_ver = state.clone();
    let s_get_ver = state.clone();
    let s_upload = state.clone();

    let router = Router::new()
        .route(
            "/api/v2/organizations/{org}/templates",
            get(move || {
                let s = s_tpl.clone();
                async move { Json(s.lock().unwrap().templates.clone()) }
            })
            .post(
                move |axum::extract::Path(org): axum::extract::Path<String>,
                      Json(body): Json<Value>| {
                    let s = s_create_tpl.clone();
                    async move {
                        let mut g = s.lock().unwrap();
                        g.next_id += 1;
                        let id = format!("tpl-{}", g.next_id);
                        if let Some(active_id) = body
                            .get("template_version_id")
                            .or_else(|| body.get("active_version_id"))
                            .and_then(|v| v.as_str())
                        {
                            for v in &mut g.versions {
                                if v["id"] == active_id {
                                    v["template_id"] = json!(id);
                                }
                            }
                        }
                        let tpl = json!({"id": id, "name": body["name"], "organization_id": org});
                        g.templates.push(tpl.clone());
                        Json(tpl)
                    }
                },
            ),
        )
        .route(
            "/api/v2/templates/{id}/versions",
            get(move |axum::extract::Path(tid): axum::extract::Path<String>| {
                let s = s_list_ver.clone();
                async move {
                    let vers = s
                        .lock()
                        .unwrap()
                        .versions
                        .iter()
                        .filter(|v| v["template_id"] == tid)
                        .cloned()
                        .collect::<Vec<_>>();
                    Json(vers)
                }
            }),
        )
        .route(
            "/api/v2/files",
            post(move |body: axum::body::Bytes| {
                let s = s_upload.clone();
                async move {
                    let hash = sha256_hex(&body);
                    *s.lock().unwrap().uploads.entry(hash.clone()).or_default() += 1;
                    Json(json!({"hash": hash}))
                }
            }),
        )
        .route(
            "/api/v2/organizations/{org}/templateversions",
            post(move |axum::extract::Path(org): axum::extract::Path<String>, Json(body): Json<Value>| {
                let s = s_create_ver.clone();
                async move {
                    let mut g = s.lock().unwrap();
                    g.next_id += 1;
                    let id = format!("ver-{}", g.next_id);
                    let ver = json!({
                        "id": id,
                        "name": body["name"],
                        "template_id": body.get("template_id").cloned().unwrap_or(json!("tpl-1")),
                        "organization_id": org,
                        "job": {"id": format!("job-{}", g.next_id), "status": "succeeded"}
                    });
                    g.versions.push(ver.clone());
                    Json(ver)
                }
            }),
        )
        .route(
            "/api/v2/templateversions/{id}",
            get(move |axum::extract::Path(id): axum::extract::Path<String>| {
                let s = s_get_ver.clone();
                async move {
                    let ver = s
                        .lock()
                        .unwrap()
                        .versions
                        .iter()
                        .find(|v| v["id"] == id)
                        .cloned()
                        .unwrap();
                    Json(ver)
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = coder_client::CoderClient::new(&format!("http://{addr}"), "test-token");
    let adapter = RealCoderAdapter::new(client, "2.25.0");
    (adapter, server)
}

async fn seed_org_with_coder(
    pool: &sqlx::PgPool,
    slug: &str,
    coder_org: &str,
) -> (OrganizationId, uuid::Uuid, i64) {
    let user = common::insert_user(pool).await.unwrap();
    let org_uuid = common::insert_organization_with_owner(pool, slug, user)
        .await
        .unwrap();
    sqlx::query("UPDATE organizations SET coder_organization_id = $2 WHERE id = $1")
        .bind(org_uuid)
        .bind(coder_org)
        .execute(pool)
        .await
        .unwrap();
    let id_seq = NEXT_REPO_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let conn = common::insert_connection(pool, org_uuid, id_seq)
        .await
        .unwrap();
    let repo_id = id_seq;
    common::insert_repository(pool, org_uuid, conn, repo_id, &format!("{slug}/repo"))
        .await
        .unwrap();
    (OrganizationId::from_uuid(org_uuid), conn, repo_id)
}

static NEXT_REPO_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(300);

async fn seed_tenant(
    pool: &sqlx::PgPool,
    org_id: OrganizationId,
    conn: uuid::Uuid,
    _repo_id: i64,
    slug: &str,
) -> TenantId {
    let repo_id = NEXT_REPO_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    common::insert_repository(pool, org_id.0, conn, repo_id, &format!("test/{slug}"))
        .await
        .unwrap();
    TenantId::from_uuid(
        common::insert_running_tenant(pool, org_id.0, conn, repo_id, slug)
            .await
            .unwrap(),
    )
}

async fn seed_workspace(
    pool: &sqlx::PgPool,
    org_id: OrganizationId,
    tenant_id: TenantId,
    pinned_version_id: Option<&str>,
    pinned_backend: Option<&str>,
    pinned_release_id: Option<ReleaseId>,
) -> WorkspaceId {
    let ws_uuid = common::insert_running_workspace(pool, org_id.0, tenant_id.0, "nexus", 0)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE workspaces
            SET pinned_version_id = $2,
                pinned_backend = $3,
                pinned_release_id = $4
          WHERE id = $1",
    )
    .bind(ws_uuid)
    .bind(pinned_version_id)
    .bind(pinned_backend)
    .bind(pinned_release_id.map(|r| r.0))
    .execute(pool)
    .await
    .unwrap();
    WorkspaceId::from_uuid(ws_uuid)
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn same_org_docker_and_kubernetes_publish_without_version_collision_and_remain_idempotent() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool();
    let repo = ReleaseRepository::new(pool.clone());
    let service = ReleaseService::new(pool.clone(), repo.clone());
    let (org_id, _, _) = seed_org_with_coder(pool, "shared-coder-org", "shared-org").await;

    let (artifacts, _dir) = build_dual_backend_artifacts("2026.11.1-dual");
    let (artifacts_copy, _dir2) = build_dual_backend_artifacts("2026.11.1-dual");
    let (release_id, _) = service
        .import_release(artifacts_copy, "local://dual")
        .await
        .unwrap();
    repo.approve_configured_release(release_id).await.unwrap();

    // Seed a pre-existing legacy Docker version in Coder named `{release_id}`
    // on `openflows-nexus` so we also verify existing Docker versions are reused.
    let legacy_ver_name = release_id.to_string();
    let state = Arc::new(Mutex::new(FakeCoderState {
        templates: vec![json!({
            "id": "tpl-nexus",
            "name": "openflows-nexus",
            "organization_id": "shared-org"
        })],
        versions: vec![json!({
            "id": "ver-legacy-docker",
            "name": legacy_ver_name,
            "template_id": "tpl-nexus",
            "organization_id": "shared-org",
            "job": {"id": "job-legacy", "status": "succeeded"}
        })],
        ..Default::default()
    }));
    let (adapter, server) = start_fake_coder(state.clone()).await;

    let docker_target = ReleaseCompatibilityTarget::docker_default();
    let k8s_target = ReleaseCompatibilityTarget::kubernetes_default("amd64");

    // Publish Docker and Kubernetes into the SAME Coder organization.
    service
        .publish_for_org_backend(org_id, release_id, &docker_target, &adapter, &artifacts)
        .await
        .unwrap();
    service
        .publish_for_org_backend(org_id, release_id, &k8s_target, &adapter, &artifacts)
        .await
        .unwrap();

    let docker_nexus = repo
        .get_org_template_version_for_backend(
            org_id,
            release_id,
            ProvisionerBackend::Docker,
            Role::Nexus,
        )
        .await
        .unwrap()
        .unwrap();
    let k8s_nexus = repo
        .get_org_template_version_for_backend(
            org_id,
            release_id,
            ProvisionerBackend::Kubernetes,
            Role::Nexus,
        )
        .await
        .unwrap()
        .unwrap();

    // Existing Docker version must be reused, and Kubernetes must get its own distinct version.
    assert_eq!(
        docker_nexus.coder_version_id.as_deref(),
        Some("ver-legacy-docker")
    );
    assert_ne!(k8s_nexus.coder_version_id, docker_nexus.coder_version_id);

    // Every role must have distinct Coder version IDs and distinct version names.
    for role in Role::ALL {
        let d = repo
            .get_org_template_version_for_backend(
                org_id,
                release_id,
                ProvisionerBackend::Docker,
                role,
            )
            .await
            .unwrap()
            .unwrap();
        let k = repo
            .get_org_template_version_for_backend(
                org_id,
                release_id,
                ProvisionerBackend::Kubernetes,
                role,
            )
            .await
            .unwrap()
            .unwrap();
        assert_ne!(d.coder_version_id, k.coder_version_id);
    }

    let count_after_first_publish = state.lock().unwrap().versions.len();
    assert_eq!(
        count_after_first_publish,
        Role::ALL.len() * 2,
        "unexpected versions: {:?}",
        state.lock().unwrap().versions
    );

    // Re-publishing both backends in the same org must be idempotent (no new versions created).
    service
        .publish_for_org_backend(org_id, release_id, &docker_target, &adapter, &artifacts)
        .await
        .unwrap();
    service
        .publish_for_org_backend(org_id, release_id, &k8s_target, &adapter, &artifacts)
        .await
        .unwrap();
    assert_eq!(
        state.lock().unwrap().versions.len(),
        count_after_first_publish
    );
    assert_eq!(
        version_name_for_backend(release_id, ProvisionerBackend::Docker),
        release_id.to_string()
    );
    assert_eq!(
        version_name_for_backend(release_id, ProvisionerBackend::Kubernetes),
        format!("{release_id}-kubernetes")
    );

    server.abort();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn legacy_null_backend_pin_and_workspace_isolation() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool();
    let repo = ReleaseRepository::new(pool.clone());
    let service = ReleaseService::new(pool.clone(), repo.clone());
    let (org_id, conn, repo_id) = seed_org_with_coder(pool, "legacy-pin-org", "legacy-org").await;

    let (artifacts, _dir) = build_dual_backend_artifacts("2026.11.2-dual");
    let (release_id, _) = service
        .import_release(artifacts, "local://dual-2")
        .await
        .unwrap();
    repo.approve_configured_release(release_id).await.unwrap();
    repo.bind_org_release(org_id, release_id).await.unwrap();

    for backend in ProvisionerBackend::ALL {
        for role in Role::ALL {
            repo.upsert_org_template_version_for_backend(
                org_id,
                release_id,
                backend,
                role,
                &format!("tpl-{}", role.as_str()),
                &format!("ver-{backend}-{}", role.as_str()),
                "job-1",
                "ready",
                None,
            )
            .await
            .unwrap();
        }
    }

    let docker_target = ReleaseCompatibilityTarget::docker_default();
    let k8s_target = ReleaseCompatibilityTarget::kubernetes_default("amd64");

    // 1. Legacy tenant with pinned_release_id != NULL and pinned_backend = NULL.
    let legacy_tenant = seed_tenant(pool, org_id, conn, repo_id, "legacy-null-backend").await;
    sqlx::query("UPDATE tenants SET pinned_release_id = $2, pinned_backend = NULL WHERE id = $1")
        .bind(legacy_tenant.0)
        .bind(release_id.0)
        .execute(pool)
        .await
        .unwrap();

    let err = resolve_nexus_release_for_tenant(pool, &repo, org_id, legacy_tenant, &k8s_target)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"),
        "expected RELEASE_NOT_RESOLVED, got {err:?}"
    );
    assert!(
        !repo
            .set_tenant_pin_if_unset(
                org_id,
                legacy_tenant,
                release_id,
                ProvisionerBackend::Kubernetes
            )
            .await
            .unwrap(),
        "legacy NULL backend pin must never initialize to kubernetes"
    );
    let ok_docker =
        resolve_nexus_release_for_tenant(pool, &repo, org_id, legacy_tenant, &docker_target)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(ok_docker.backend, ProvisionerBackend::Docker);

    // 2. Legacy Docker workspace (pinned_backend = NULL, pinned_version_id != NULL) blocks Kubernetes on that tenant.
    let ws_tenant = seed_tenant(pool, org_id, conn, repo_id, "legacy-ws-null").await;
    let legacy_ws = seed_workspace(pool, org_id, ws_tenant, Some("legacy-ver-1"), None, None).await;
    let err = resolve_nexus_release_for_tenant(pool, &repo, org_id, ws_tenant, &k8s_target)
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));
    assert!(
        !repo
            .set_workspace_pin(
                org_id,
                legacy_ws,
                release_id,
                ProvisionerBackend::Kubernetes,
                Some("ver-k8s"),
            )
            .await
            .unwrap(),
        "legacy workspace must not silently switch to kubernetes"
    );

    // 3. Tenant pinned to Docker rejects Kubernetes.
    let docker_tenant = seed_tenant(pool, org_id, conn, repo_id, "docker-pinned").await;
    repo.set_tenant_pin_if_unset(
        org_id,
        docker_tenant,
        release_id,
        ProvisionerBackend::Docker,
    )
    .await
    .unwrap();
    let err = resolve_worker_release_for_tenant(
        pool,
        &repo,
        org_id,
        docker_tenant,
        Role::Forge,
        &k8s_target,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));

    // 4. Tenant pinned to Kubernetes rejects Docker.
    let k8s_tenant = seed_tenant(pool, org_id, conn, repo_id, "k8s-pinned").await;
    repo.set_tenant_pin_if_unset(
        org_id,
        k8s_tenant,
        release_id,
        ProvisionerBackend::Kubernetes,
    )
    .await
    .unwrap();
    let err = resolve_worker_release_for_tenant(
        pool,
        &repo,
        org_id,
        k8s_tenant,
        Role::Forge,
        &docker_target,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));

    // 5. New tenants receive the intended configured backend pin.
    let fresh_k8s_tenant = seed_tenant(pool, org_id, conn, repo_id, "fresh-k8s").await;
    let fresh_ws = seed_workspace(pool, org_id, fresh_k8s_tenant, None, None, None).await;
    let spec = resolve_nexus_release_for_tenant(pool, &repo, org_id, fresh_k8s_tenant, &k8s_target)
        .await
        .unwrap()
        .unwrap();
    record_workspace_and_tenant_pin(pool, &repo, org_id, fresh_k8s_tenant, fresh_ws, &spec)
        .await
        .unwrap();
    let (_, pinned_backend) = repo
        .get_tenant_pin(org_id, fresh_k8s_tenant)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pinned_backend, Some(ProvisionerBackend::Kubernetes));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn migration_0024_backfills_legacy_docker_pins_on_existing_db() {
    let db = TestDb::new().await.unwrap();
    let pool = db.pool();

    // Apply migrations 0001..=0023 (pre-0024 schema) directly.
    let migrator = sqlx::migrate!("./migrations");
    for m in migrator.iter() {
        if m.version < 24 {
            sqlx::raw_sql(&m.sql).execute(pool).await.unwrap();
        }
    }

    let (org_id, conn, repo_id) = seed_org_with_coder(pool, "mig-0024-org", "mig-org").await;
    let release_id = ReleaseId::new();
    sqlx::query(
        "INSERT INTO template_releases (id, version, artifact_uri, manifest_sha256, status)
         VALUES ($1, '2026.11.3-mig', 'local://mig', $2, 'approved')",
    )
    .bind(release_id.0)
    .bind("a".repeat(64))
    .execute(pool)
    .await
    .unwrap();

    let pinned_legacy_t = seed_tenant(pool, org_id, conn, repo_id, "mig-pinned").await;
    sqlx::query("UPDATE tenants SET pinned_release_id = $2 WHERE id = $1")
        .bind(pinned_legacy_t.0)
        .bind(release_id.0)
        .execute(pool)
        .await
        .unwrap();

    let ws_legacy_t = seed_tenant(pool, org_id, conn, repo_id, "mig-has-ws").await;
    let legacy_ws = WorkspaceId::from_uuid(
        common::insert_running_workspace(pool, org_id.0, ws_legacy_t.0, "nexus", 0)
            .await
            .unwrap(),
    );

    let unprovisioned_t = seed_tenant(pool, org_id, conn, repo_id, "mig-fresh").await;

    // Now apply migration 0024 against the existing pre-0024 database state.
    let migration_sql = include_str!("../migrations/0024_template_release_backend_variants.sql");
    sqlx::raw_sql(migration_sql).execute(pool).await.unwrap();

    let repo = ReleaseRepository::new(pool.clone());
    assert_eq!(
        repo.get_tenant_pin(org_id, pinned_legacy_t).await.unwrap(),
        Some((Some(release_id), Some(ProvisionerBackend::Docker)))
    );
    assert_eq!(
        repo.get_tenant_pin(org_id, ws_legacy_t).await.unwrap(),
        Some((None, Some(ProvisionerBackend::Docker)))
    );
    assert_eq!(
        repo.get_tenant_pin(org_id, unprovisioned_t).await.unwrap(),
        Some((None, None))
    );
    let ws_backend: Option<String> =
        sqlx::query_scalar("SELECT pinned_backend FROM workspaces WHERE id = $1")
            .bind(legacy_ws.0)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(ws_backend.as_deref(), Some("docker"));
}

async fn seed_docker_nexus_release(
    repo: &ReleaseRepository,
    releases: &ReleaseService,
    org_id: OrganizationId,
    version: &str,
    ver_id: &str,
    bind: bool,
) -> ReleaseId {
    let (artifacts, _dir) = build_dual_backend_artifacts(version);
    let (release_id, _) = releases
        .import_release(artifacts, &format!("local://{version}"))
        .await
        .unwrap();
    repo.approve_configured_release(release_id).await.unwrap();
    repo.upsert_org_template_version_for_backend(
        org_id,
        release_id,
        ProvisionerBackend::Docker,
        Role::Nexus,
        "tpl-nexus",
        ver_id,
        &format!("job-{version}"),
        "ready",
        None,
    )
    .await
    .unwrap();
    if bind {
        repo.bind_org_release(org_id, release_id).await.unwrap();
    }
    release_id
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn record_workspace_and_tenant_pin_rejects_stale_release_after_concurrent_pin() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool();
    let repo = ReleaseRepository::new(pool.clone());
    let releases = ReleaseService::new(pool.clone(), repo.clone());

    let (org_id, conn, repo_id) = seed_org_with_coder(pool, "race-pin-org", "race-org").await;
    let docker_target = ReleaseCompatibilityTarget::docker_default();
    let r1_id =
        seed_docker_nexus_release(&repo, &releases, org_id, "2026.11.4-r1", "ver-r1", true).await;

    let tenant_id = seed_tenant(pool, org_id, conn, repo_id, "race-tenant").await;
    let stale_ws = WorkspaceId::from_uuid(
        common::insert_running_workspace(pool, org_id.0, tenant_id.0, "forge", 1)
            .await
            .unwrap(),
    );
    let winner_ws = seed_workspace(pool, org_id, tenant_id, None, None, None).await;

    // Request 1 resolves R1 before the org is promoted to R2.
    let r1_spec = resolve_nexus_release_for_tenant(pool, &repo, org_id, tenant_id, &docker_target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r1_spec.release_id, r1_id);

    // Org is promoted to R2 and Request 2 wins the tenant pin for R2.
    let r2_id =
        seed_docker_nexus_release(&repo, &releases, org_id, "2026.11.4-r2", "ver-r2", true).await;

    let r2_spec = resolve_nexus_release_for_tenant(pool, &repo, org_id, tenant_id, &docker_target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r2_spec.release_id, r2_id);

    record_workspace_and_tenant_pin(pool, &repo, org_id, tenant_id, winner_ws, &r2_spec)
        .await
        .unwrap();

    // Request 1 resumes with stale R1 spec: it must fail and must NOT pin stale_ws to R1.
    let err = record_workspace_and_tenant_pin(pool, &repo, org_id, tenant_id, stale_ws, &r1_spec)
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));

    let stale_pin: (Option<uuid::Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pinned_release_id, pinned_backend, pinned_version_id FROM workspaces WHERE id = $1",
    )
    .bind(stale_ws.0)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(stale_pin, (None, None, None));

    // Tenant pin remains R2 / Docker, and pinning a workspace with R2 succeeds.
    assert_eq!(
        repo.get_tenant_pin(org_id, tenant_id).await.unwrap(),
        Some((Some(r2_id), Some(ProvisionerBackend::Docker)))
    );
    let worker_ws = WorkspaceId::from_uuid(
        common::insert_running_workspace(pool, org_id.0, tenant_id.0, "forge", 2)
            .await
            .unwrap(),
    );
    record_workspace_and_tenant_pin(pool, &repo, org_id, tenant_id, worker_ws, &r2_spec)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn record_workspace_and_tenant_pin_validates_ownership_release_and_version_pins() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool();
    let repo = ReleaseRepository::new(pool.clone());
    let releases = ReleaseService::new(pool.clone(), repo.clone());

    let (org_a, conn_a, repo_a) = seed_org_with_coder(pool, "own-org-a", "own-a").await;
    let (org_b, conn_b, repo_b) = seed_org_with_coder(pool, "own-org-b", "own-b").await;
    let tenant_a1 = seed_tenant(pool, org_a, conn_a, repo_a, "tenant-a1").await;
    let tenant_a2 = seed_tenant(pool, org_a, conn_a, repo_a, "tenant-a2").await;
    let tenant_b1 = seed_tenant(pool, org_b, conn_b, repo_b, "tenant-b1").await;

    let (r1_artifacts, _d1) = build_dual_backend_artifacts("2026.11.5-r1");
    let (r1_id, _) = releases
        .import_release(r1_artifacts, "local://own-r1")
        .await
        .unwrap();
    repo.approve_configured_release(r1_id).await.unwrap();
    let (r2_artifacts, _d2) = build_dual_backend_artifacts("2026.11.5-r2");
    let (r2_id, _) = releases
        .import_release(r2_artifacts, "local://own-r2")
        .await
        .unwrap();
    repo.approve_configured_release(r2_id).await.unwrap();

    // Workspace belonging to a different tenant in the same org must be rejected.
    let ws_other_tenant = seed_workspace(pool, org_a, tenant_a2, None, None, None).await;
    let err = repo
        .record_workspace_and_tenant_pin(
            org_a,
            tenant_a1,
            ws_other_tenant,
            r1_id,
            ProvisionerBackend::Docker,
            "ver-r1",
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));

    // Workspace belonging to a different org must be rejected.
    let ws_other_org = seed_workspace(pool, org_b, tenant_b1, None, None, None).await;
    let err = repo
        .record_workspace_and_tenant_pin(
            org_a,
            tenant_a1,
            ws_other_org,
            r1_id,
            ProvisionerBackend::Docker,
            "ver-r1",
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));

    // Legacy Docker workspace with NULL backend pin: compatible Docker claim backfills
    // backend and is idempotent, while different release or version or Kubernetes rejects.
    let legacy_ws = seed_workspace(
        pool,
        org_a,
        tenant_a1,
        Some("ver-legacy"),
        None,
        Some(r1_id),
    )
    .await;
    let err = repo
        .record_workspace_and_tenant_pin(
            org_a,
            tenant_a1,
            legacy_ws,
            r1_id,
            ProvisionerBackend::Kubernetes,
            "ver-legacy",
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));

    repo.record_workspace_and_tenant_pin(
        org_a,
        tenant_a1,
        legacy_ws,
        r1_id,
        ProvisionerBackend::Docker,
        "ver-legacy",
    )
    .await
    .unwrap();
    // Idempotent repeat succeeds.
    repo.record_workspace_and_tenant_pin(
        org_a,
        tenant_a1,
        legacy_ws,
        r1_id,
        ProvisionerBackend::Docker,
        "ver-legacy",
    )
    .await
    .unwrap();

    // Overwriting an existing workspace version pin with a different version rejects.
    let err = repo
        .record_workspace_and_tenant_pin(
            org_a,
            tenant_a1,
            legacy_ws,
            r1_id,
            ProvisionerBackend::Docker,
            "ver-other",
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));

    // Overwriting an existing workspace release pin with a different release rejects even
    // if the tenant itself is not yet pinned.
    let tenant_a3 = seed_tenant(pool, org_a, conn_a, repo_a, "tenant-a3").await;
    let ws_pinned_r1 = seed_workspace(
        pool,
        org_a,
        tenant_a3,
        Some("ver-r1"),
        Some("docker"),
        Some(r1_id),
    )
    .await;
    let err = repo
        .record_workspace_and_tenant_pin(
            org_a,
            tenant_a3,
            ws_pinned_r1,
            r2_id,
            ProvisionerBackend::Docker,
            "ver-r1",
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn concurrent_release_claims_on_same_tenant_cannot_both_succeed() {
    let db = TestDb::new().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool();
    let repo = ReleaseRepository::new(pool.clone());
    let releases = ReleaseService::new(pool.clone(), repo.clone());

    let (org_id, conn, repo_id) = seed_org_with_coder(pool, "conc-org", "conc-coder").await;
    let docker_target = ReleaseCompatibilityTarget::docker_default();
    let r1_id =
        seed_docker_nexus_release(&repo, &releases, org_id, "2026.11.6-r1", "ver-c1", true).await;

    let tenant_id = seed_tenant(pool, org_id, conn, repo_id, "conc-tenant").await;
    let ws_r1 = seed_workspace(pool, org_id, tenant_id, None, None, None).await;
    let ws_r2 = WorkspaceId::from_uuid(
        common::insert_running_workspace(pool, org_id.0, tenant_id.0, "forge", 1)
            .await
            .unwrap(),
    );

    let r1_spec = resolve_nexus_release_for_tenant(pool, &repo, org_id, tenant_id, &docker_target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r1_spec.release_id, r1_id);

    let r2_id =
        seed_docker_nexus_release(&repo, &releases, org_id, "2026.11.6-r2", "ver-c2", true).await;

    let r2_spec = resolve_nexus_release_for_tenant(pool, &repo, org_id, tenant_id, &docker_target)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(r1_spec.release_id, r2_spec.release_id);

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let pool1 = pool.clone();
    let repo1 = repo.clone();
    let b1 = barrier.clone();
    let t1 = tokio::spawn(async move {
        b1.wait().await;
        record_workspace_and_tenant_pin(&pool1, &repo1, org_id, tenant_id, ws_r1, &r1_spec).await
    });

    let pool2 = pool.clone();
    let repo2 = repo.clone();
    let b2 = barrier.clone();
    let t2 = tokio::spawn(async move {
        b2.wait().await;
        record_workspace_and_tenant_pin(&pool2, &repo2, org_id, tenant_id, ws_r2, &r2_spec).await
    });

    let (res1, res2) = tokio::join!(t1, t2);
    let res1 = res1.unwrap();
    let res2 = res2.unwrap();
    let (winning_release, winning_ws, losing_ws) = match (res1, res2) {
        (Ok(()), Err(err)) => {
            assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));
            (r1_id, ws_r1, ws_r2)
        }
        (Err(err), Ok(())) => {
            assert!(matches!(err, ManagerError::Api(ref e) if e.code == "RELEASE_NOT_RESOLVED"));
            (r2_id, ws_r2, ws_r1)
        }
        other => panic!("expected one Ok and one Err, got {other:?}"),
    };

    assert_eq!(
        repo.get_tenant_pin(org_id, tenant_id).await.unwrap(),
        Some((Some(winning_release), Some(ProvisionerBackend::Docker)))
    );
    let winning_pin: (Option<uuid::Uuid>, Option<String>) =
        sqlx::query_as("SELECT pinned_release_id, pinned_backend FROM workspaces WHERE id = $1")
            .bind(winning_ws.0)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        (winning_pin.0, winning_pin.1.as_deref()),
        (Some(winning_release.0), Some("docker"))
    );
    let losing_pin: (Option<uuid::Uuid>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pinned_release_id, pinned_backend, pinned_version_id FROM workspaces WHERE id = $1",
    )
    .bind(losing_ws.0)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(losing_pin, (None, None, None));
}
