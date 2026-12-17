use super::*;

pub fn local_test_config() -> ManagerConfig {
    ManagerConfig {
        mode: Mode::Local,
        connected_local_enabled: false,
        database_url: None,
        secret_provider: DEFAULT_SECRET_PROVIDER.to_string(),
        http_addr: "127.0.0.1:3002".to_string(),
        auth: AuthConfig {
            client_id: String::new(),
            public_url: "http://127.0.0.1:3002".to_string(),
            github_api_base: "https://api.github.com".to_string(),
            cookie_secure: false,
            allow_loopback: true,
            master_key: Some(dev_master_key()),
        },
        github_client_secret_ref: None,
        crypto_master_key_ref: None,
        coder_url: None,
        coder_operator_token_ref: None,
        coder_hook_secret_ref: None,
        coder_version_baseline: DEFAULT_CODER_VERSION_BASELINE.to_string(),
        provisioner_backend: DEFAULT_PROVISIONER_BACKEND.to_string(),
        redis_admin_url: None,
        runtime_redis_url: None,
        github_app: GithubAppConfig {
            app_id: None,
            app_slug: None,
            private_key_ref: None,
            webhook_secret_ref: None,
            webhook_body_limit: DEFAULT_WEBHOOK_BODY_LIMIT,
        },
        release_source: ReleaseSourceConfig::Local,
        tenant_limits: TenantLimits {
            max_tenants_per_org: DEFAULT_TENANT_MAX_PER_ORG,
            max_workers_per_tenant: DEFAULT_TENANT_MAX_WORKERS,
            max_concurrent_provisioning_ops: DEFAULT_TENANT_MAX_PROVISIONING_OPS,
        },
        mail: MailConfig {
            transport: "capture".into(),
            host: None,
            port: 587,
            username: None,
            credentials_ref: None,
            from: None,
            capture_dir: ".openflows/mail-capture".into(),
            timeout_secs: 15,
            rate_per_minute: 30,
        },
    }
}
