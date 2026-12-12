use super::*;

/// Load a local JSON object mapping secret references to UTF-8 values.
/// Parse errors deliberately exclude file contents, which contain credentials.
///
/// This is deliberately idempotent. A filesystem provider already contains
/// the values after the first Manager start, so a restart must not fail just
/// because `put` correctly refuses to overwrite an existing secret.
///
/// `master_key_ref` names the secret that holds the envelope master key
/// (`OPENFLOWS_CRYPTO_MASTER_KEY_REF`). That secret must never be silently
/// replaced when the seeded value differs from the stored one, otherwise
/// existing encrypted records become unreadable.
pub(super) async fn populate_development_secrets(
    provider: &dyn crate::secrets::SecretProvider,
    contents: &[u8],
    master_key_ref: &Option<String>,
) -> Result<(), ManagerError> {
    let values: std::collections::HashMap<String, String> = serde_json::from_slice(contents)
        .map_err(|_| ManagerError::Config("invalid development secrets file".into()))?;
    for (name, value) in values {
        match provider.put(&name, value.as_bytes()).await {
            Ok(_) => {}
            Err(crate::secrets::SecretError::AlreadyExists(_)) => {
                let current = provider
                    .get(&name)
                    .await
                    .map_err(|_| ManagerError::Config("cannot verify development secret".into()))?;
                if current != value.as_bytes() {
                    // Protect the configured master-key reference (not a
                    // hardcoded filename). When no ref is configured the dev
                    // key is used, so the legacy `master-key` name is still
                    // guarded for the local/test seed.
                    let is_master_key = matches!(
                        master_key_ref.as_deref(),
                        Some(ref_name)
                            if name == ref_name || name.ends_with(&format!("/{ref_name}"))
                    ) || (master_key_ref.is_none()
                        && (name == "master-key" || name.ends_with("/master-key")));
                    if is_master_key {
                        return Err(ManagerError::Config(
                            "development master key differs from the existing stored value; refusing to replace it"
                                .into(),
                        ));
                    }
                    provider
                        .replace(&name, value.as_bytes())
                        .await
                        .map_err(|_| {
                            ManagerError::Config(format!(
                                "cannot renew development secret '{name}'"
                            ))
                        })?;
                }
            }
            Err(_) => {
                return Err(ManagerError::Config(
                    "cannot populate development secrets".into(),
                ))
            }
        }
    }
    Ok(())
}
