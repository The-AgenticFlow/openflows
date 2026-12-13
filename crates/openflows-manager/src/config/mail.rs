pub const MAIL_TRANSPORT_ENV: &str = "OPENFLOWS_MAIL_TRANSPORT";
pub const MAIL_HOST_ENV: &str = "OPENFLOWS_MAIL_HOST";
pub const MAIL_PORT_ENV: &str = "OPENFLOWS_MAIL_PORT";
pub const MAIL_USERNAME_ENV: &str = "OPENFLOWS_MAIL_USERNAME";
pub const MAIL_CREDENTIALS_REF_ENV: &str = "OPENFLOWS_MAIL_CREDENTIALS_REF";
pub const MAIL_FROM_ENV: &str = "OPENFLOWS_MAIL_FROM";
pub const MAIL_CAPTURE_DIR_ENV: &str = "OPENFLOWS_MAIL_CAPTURE_DIR";
pub const MAIL_TIMEOUT_SECS_ENV: &str = "OPENFLOWS_MAIL_TIMEOUT_SECS";
pub const MAIL_RATE_PER_MINUTE_ENV: &str = "OPENFLOWS_MAIL_RATE_PER_MINUTE";

/// Outbound mail configuration. SMTP credentials are resolved through the
/// Manager secret provider; capture mode writes RFC 822 messages locally.
#[derive(Debug, Clone)]
pub struct MailConfig {
    pub transport: String,
    pub host: Option<String>,
    pub port: u16,
    pub username: Option<String>,
    pub credentials_ref: Option<String>,
    pub from: Option<String>,
    pub capture_dir: String,
    pub timeout_secs: u64,
    pub rate_per_minute: u32,
}

impl MailConfig {
    pub(super) fn from_env(hosted: bool) -> Result<Self, String> {
        let value = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        let transport = value(MAIL_TRANSPORT_ENV)
            .unwrap_or_else(|| if hosted { "smtp" } else { "capture" }.into());
        if transport != "capture" && transport != "smtp" {
            return Err(format!("{MAIL_TRANSPORT_ENV} must be 'capture' or 'smtp'"));
        }
        let host = value(MAIL_HOST_ENV);
        let credentials_ref = value(MAIL_CREDENTIALS_REF_ENV);
        let from = value(MAIL_FROM_ENV);
        if transport == "smtp" {
            if host.as_deref().is_none_or(str::is_empty) {
                return Err(format!("{MAIL_HOST_ENV} is required for SMTP"));
            }
            if from.as_deref().is_none_or(str::is_empty) {
                return Err(format!("{MAIL_FROM_ENV} is required for SMTP"));
            }
            if hosted && credentials_ref.is_none() {
                return Err(format!("hosted SMTP requires {MAIL_CREDENTIALS_REF_ENV}"));
            }
            if credentials_ref.is_some() != value(MAIL_USERNAME_ENV).is_some() {
                return Err(format!(
                    "{MAIL_USERNAME_ENV} and {MAIL_CREDENTIALS_REF_ENV} must be configured together"
                ));
            }
        } else if hosted {
            return Err(format!("hosted mode requires {MAIL_TRANSPORT_ENV}=smtp"));
        }
        let port = value(MAIL_PORT_ENV)
            .map(|v| {
                v.parse::<u16>()
                    .map_err(|_| format!("{MAIL_PORT_ENV} must be a valid TCP port"))
            })
            .transpose()?
            .unwrap_or(587);
        let timeout_secs = value(MAIL_TIMEOUT_SECS_ENV)
            .map(|v| {
                v.parse::<u64>()
                    .map_err(|_| format!("{MAIL_TIMEOUT_SECS_ENV} must be a positive integer"))
            })
            .transpose()?
            .unwrap_or(15);
        let rate_per_minute = value(MAIL_RATE_PER_MINUTE_ENV)
            .map(|v| {
                v.parse::<u32>()
                    .map_err(|_| format!("{MAIL_RATE_PER_MINUTE_ENV} must be a positive integer"))
            })
            .transpose()?
            .unwrap_or(30);
        if port == 0 || timeout_secs == 0 || rate_per_minute == 0 {
            return Err("mail port, timeout, and rate limit must be positive".into());
        }
        if timeout_secs > 120 {
            return Err(format!(
                "{MAIL_TIMEOUT_SECS_ENV} must not exceed 120 seconds"
            ));
        }
        if rate_per_minute > 60 {
            return Err(format!(
                "{MAIL_RATE_PER_MINUTE_ENV} must not exceed 60 per minute"
            ));
        }
        if let Some(address) = &from {
            address
                .parse::<lettre::message::Mailbox>()
                .map_err(|_| format!("{MAIL_FROM_ENV} must be a valid email mailbox"))?;
        }
        Ok(Self {
            transport,
            host,
            port,
            username: value(MAIL_USERNAME_ENV),
            credentials_ref,
            from,
            capture_dir: value(MAIL_CAPTURE_DIR_ENV)
                .unwrap_or_else(|| ".openflows/mail-capture".into()),
            timeout_secs,
            rate_per_minute,
        })
    }
}
