use anyhow::{Context, Result};
use config::Envconfig;
use tracing::{info, warn};

use workspace_assets::files as bundled_files;

pub use workspace_assets::BundledFile;

/// Publish the complete instruction bundle (personas, skills, commands,
/// standards, MCP config and the per-role skill manifests) for hosted workers.
/// Worker templates materialize the role persona, commands, standards and
/// skills into the customer checkout before emitting their readiness heartbeat.
pub fn publish_worker_instructions(artifacts_dir: &std::path::Path) -> Result<()> {
    publish_paths(artifacts_dir, "orchestration/")
}

fn publish_paths(artifacts_dir: &std::path::Path, prefix: &str) -> Result<()> {
    for file in workspace_assets::tree()
        .into_iter()
        .filter(|file| file.relative_path.starts_with(prefix))
    {
        let target = artifacts_dir.join(&file.relative_path);
        std::fs::create_dir_all(target.parent().unwrap())?;
        std::fs::write(&target, file.content)
            .with_context(|| format!("Cannot publish worker artifact {}", target.display()))?;
        if file.relative_path.ends_with(".sh") {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
                    .with_context(|| format!("Cannot set permissions on {}", target.display()))?;
            }
        }
    }
    Ok(())
}

const ORCHESTRATION_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct OrchestrationResolver {
    candidates: Vec<std::path::PathBuf>,
    orchestrator_dir: std::path::PathBuf,
    // Where files go when the resolved directory is read-only (image-owned layout).
    home: std::path::PathBuf,
}

impl OrchestrationResolver {
    pub fn new() -> Result<Self> {
        let tenant = config::TenantConfig::init_from_env()?;
        let home = tenant.openflows_home();
        let openflows_home_path = Some(home.clone());

        let mut candidates: Vec<std::path::PathBuf> = Vec::new();

        if let Some(ref home) = openflows_home_path {
            candidates.push(home.clone());
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                if !dir.as_os_str().is_empty() {
                    candidates.push(dir.to_path_buf());
                }
                if let Some(parent) = dir.parent() {
                    if !parent.as_os_str().is_empty() {
                        candidates.push(parent.to_path_buf());
                    }
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd);
        }

        let (orchestrator_dir, found_registry) = candidates
            .iter()
            .find_map(|dir| {
                let registry = dir.join("orchestration/agent/registry.json");
                if registry.exists() {
                    // Reject candidates that are inside an orchestration subdirectory
                    // to prevent doubled paths like /foo/orchestration/orchestration/agent/
                    let dir_str = dir.to_string_lossy();
                    if dir_str.ends_with("/orchestration/agent")
                        || dir_str.ends_with("/orchestration")
                        || dir_str.ends_with("/orchestration/agent/")
                        || dir_str.ends_with("/orchestration/")
                    {
                        warn!(dir = %dir.display(), "Skipping candidate inside orchestration subdirectory — would cause doubled paths");
                        return None;
                    }
                    Some((dir.clone(), true))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                let home = tenant.openflows_home();
                (home, false)
            });

        if found_registry {
            info!(dir = %orchestrator_dir.display(), "Found existing registry at");
        }

        Ok(Self {
            candidates,
            orchestrator_dir,
            home,
        })
    }

    fn write_version_file(&self, orch_dir: &std::path::Path) -> Result<()> {
        let version_path = orch_dir.join(".version");
        std::fs::write(&version_path, ORCHESTRATION_VERSION).with_context(|| {
            format!("Failed to write version file to {}", version_path.display())
        })?;
        Ok(())
    }

    fn read_disk_version(&self, orch_dir: &std::path::Path) -> Option<String> {
        let version_path = orch_dir.join(".version");
        std::fs::read_to_string(version_path)
            .ok()
            .map(|s| s.trim().to_string())
    }

    /// Make sure the bundled orchestration files exist and return their directory.
    ///
    /// A runtime image can seed a read-only `orchestration/` next to the binary. When
    /// writing there is refused, the seeded files are copied to the tenant home and
    /// that becomes the orchestrator dir, so the controller still starts.
    pub fn ensure_orchestration_dir(&mut self) -> Result<std::path::PathBuf> {
        match self.materialize() {
            Err(e) if is_not_writable(&e) && self.orchestrator_dir != self.home => {
                let seed = self.orchestrator_dir.join("orchestration");
                warn!(
                    dir = %seed.display(),
                    home = %self.home.display(),
                    error = %e,
                    "Orchestration dir is not writable; using the tenant home instead"
                );
                self.orchestrator_dir = self.home.clone();
                copy_missing(&seed, &self.home.join("orchestration"))
                    .context("Failed to copy the seeded orchestration files to the tenant home")?;
                self.materialize()
            }
            result => result,
        }
    }

    fn materialize(&self) -> Result<std::path::PathBuf> {
        let orch_dir = self.orchestrator_dir.join("orchestration");

        // Read the previously recorded version BEFORE writing anything,
        // so we can detect stale on-disk files.
        let disk_version = self.read_disk_version(&orch_dir);

        let mut written = 0usize;

        for file in bundled_files() {
            let target = orch_dir.join(file.relative_path);
            if target.exists() {
                continue;
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create directory {}", parent.display()))?;
            }
            std::fs::write(&target, file.content)
                .with_context(|| format!("Failed to write bundled file {}", target.display()))?;

            // Shell scripts need executable permissions so the
            // orchestration system can invoke them as hooks.
            if file.relative_path.ends_with(".sh") {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
                        .with_context(|| {
                            format!("Failed to set permissions on {}", target.display())
                        })?;
                }
            }

            written += 1;
            info!(path = %target.display(), "Wrote bundled orchestration file");
        }

        self.write_version_file(&orch_dir)?;

        if written > 0 {
            info!(
                dir = %orch_dir.display(),
                written,
                version = ORCHESTRATION_VERSION,
                "Materialized bundled orchestration files"
            );
        }

        if let Some(ref dv) = disk_version {
            if dv != ORCHESTRATION_VERSION {
                warn!(
                    disk_version = %dv,
                    bundled_version = ORCHESTRATION_VERSION,
                    dir = %orch_dir.display(),
                    "Orchestration files on disk are from an older version ({}). \
                     Run 'openflows --reset-orchestration' to update them.",
                    dv
                );
            }
        }

        Ok(orch_dir)
    }

    pub fn reset_orchestration_dir(&self) -> Result<std::path::PathBuf> {
        let orch_dir = self.orchestrator_dir.join("orchestration");
        let mut written = 0usize;

        for file in bundled_files() {
            let target = orch_dir.join(file.relative_path);

            // Preserve user-customized registry.json so reset doesn't
            // discard agent toggles, model backends, etc. configured via setup.
            // If registry.json is corrupted, users can delete it manually and
            // re-run --reset-orchestration to restore defaults.
            if file.relative_path == "agent/registry.json" && target.exists() {
                info!(
                    path = %target.display(),
                    "Preserving existing registry.json — manual edits will not be overwritten. \
                     To reset it, delete this file and re-run --reset-orchestration."
                );
                continue;
            }

            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create directory {}", parent.display()))?;
            }
            std::fs::write(&target, file.content)
                .with_context(|| format!("Failed to write bundled file {}", target.display()))?;

            if file.relative_path.ends_with(".sh") {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
                        .with_context(|| {
                            format!("Failed to set permissions on {}", target.display())
                        })?;
                }
            }

            written += 1;
        }

        self.write_version_file(&orch_dir)?;

        info!(
            dir = %orch_dir.display(),
            written,
            version = ORCHESTRATION_VERSION,
            "Reset orchestration files to bundled defaults (preserved user registry)"
        );

        Ok(orch_dir)
    }

    pub fn orchestrator_dir(&self) -> &std::path::Path {
        &self.orchestrator_dir
    }

    pub fn registry_path(&self) -> std::path::PathBuf {
        self.orchestrator_dir
            .join("orchestration/agent/registry.json")
    }

    pub fn persona_path(&self, filename: &str) -> std::path::PathBuf {
        let relative = format!("orchestration/agent/agents/{}", filename);
        let direct = self.orchestrator_dir.join(&relative);
        if direct.exists() {
            return direct;
        }
        for candidate in &self.candidates {
            let path = candidate.join(&relative);
            if path.exists() {
                return path;
            }
        }
        direct
    }

    pub fn validate(&self) -> Result<()> {
        let orch_dir = self.orchestrator_dir.join("orchestration");
        let registry = orch_dir.join("agent/registry.json");
        if !registry.exists() {
            anyhow::bail!(
                "orchestration/agent/registry.json not found at {}\n\
                 Searched: {}\n\
                 Run 'openflows --reset-orchestration' to regenerate all files from defaults.",
                registry.display(),
                self.candidates
                    .iter()
                    .map(|c| c.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        let required_personas = [
            "nexus.agent.md",
            "forge.agent.md",
            "sentinel.agent.md",
            "vessel.agent.md",
        ];

        let agents_dir = orch_dir.join("agent/agents");
        let mut missing_personas = Vec::new();
        for name in &required_personas {
            if !agents_dir.join(name).exists() {
                missing_personas.push(*name);
            }
        }

        if !missing_personas.is_empty() {
            anyhow::bail!(
                "Missing required persona files in {}: {}\n\
                 The orchestrator_dir resolved to: {}\n\
                 Run 'openflows --reset-orchestration' to regenerate all files from defaults.",
                agents_dir.display(),
                missing_personas.join(", "),
                self.orchestrator_dir.display()
            );
        }

        Ok(())
    }
}

/// True when `err` was caused by a refused write (permissions or a read-only mount).
fn is_not_writable(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        })
    })
}

/// Copy every file under `src` that is not already under `dst`, keeping the copy writable.
fn copy_missing(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dst)
        .with_context(|| format!("Failed to create directory {}", dst.display()))?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_missing(&entry.path(), &target)?;
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target)
                .with_context(|| format!("Failed to copy {}", target.display()))?;
            // A copy keeps the source mode; the image's files may be read-only.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&target)?.permissions();
                perms.set_mode(perms.mode() | 0o200);
                std::fs::set_permissions(&target, perms)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod worker_mcp_tests {
    #[test]
    fn publishes_complete_worker_instructions_without_a_source_checkout() {
        let dir = tempfile::tempdir().unwrap();
        super::publish_worker_instructions(dir.path()).unwrap();
        assert!(dir
            .path()
            .join("orchestration/agent/agents/forge.agent.md")
            .is_file());
        assert!(dir
            .path()
            .join("orchestration/plugin/skills/forge-planning/SKILL.md")
            .is_file());
        assert!(dir
            .path()
            .join("orchestration/plugin/commands/plan.md")
            .is_file());
        assert!(dir
            .path()
            .join("orchestration/plugin/mcp/.mcp.json")
            .is_file());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("orchestration/agent/roles/sentinel.skills"))
                .unwrap(),
            "sentinel-review\nsentinel-criteria\nshared-harness-protocol\n"
        );
    }
}

#[cfg(all(test, unix))]
mod read_only_seed_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn chmod_tree(dir: &std::path::Path, dir_mode: u32, file_mode: u32) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                chmod_tree(&path, dir_mode, file_mode);
            } else {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(file_mode))
                    .unwrap();
            }
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(dir_mode)).unwrap();
    }

    /// A runtime image seeds `<dir>/orchestration` for one role, owned by root and read-only.
    struct ReadOnlySeed {
        dir: tempfile::TempDir,
    }

    impl ReadOnlySeed {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let agents = dir.path().join("orchestration/agent/agents");
            std::fs::create_dir_all(&agents).unwrap();
            std::fs::write(agents.join("nexus.agent.md"), "image-seeded persona").unwrap();
            std::fs::write(dir.path().join("orchestration/agent/registry.json"), "{}").unwrap();
            std::fs::write(dir.path().join("orchestration/.version"), "0.0.1").unwrap();
            chmod_tree(&dir.path().join("orchestration"), 0o555, 0o444);
            Self { dir }
        }

        fn path(&self) -> &std::path::Path {
            self.dir.path()
        }

        /// Root ignores file modes, so a "read-only" seed proves nothing there.
        fn is_enforced(&self) -> bool {
            std::fs::write(self.path().join("orchestration/probe"), b"").is_err()
        }
    }

    impl Drop for ReadOnlySeed {
        fn drop(&mut self) {
            chmod_tree(&self.dir.path().join("orchestration"), 0o755, 0o644);
        }
    }

    fn resolver(
        orchestrator_dir: &std::path::Path,
        home: &std::path::Path,
    ) -> OrchestrationResolver {
        OrchestrationResolver {
            candidates: vec![orchestrator_dir.to_path_buf()],
            orchestrator_dir: orchestrator_dir.to_path_buf(),
            home: home.to_path_buf(),
        }
    }

    #[test]
    fn falls_back_to_the_home_when_the_seeded_dir_is_read_only() {
        let seed = ReadOnlySeed::new();
        if !seed.is_enforced() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let mut resolver = resolver(seed.path(), home.path());

        let dir = resolver.ensure_orchestration_dir().unwrap();

        assert_eq!(dir, home.path().join("orchestration"));
        assert_eq!(resolver.orchestrator_dir(), home.path());
        // What the image seeded is kept, not replaced by the bundled default.
        assert_eq!(
            std::fs::read_to_string(dir.join("agent/agents/nexus.agent.md")).unwrap(),
            "image-seeded persona"
        );
        // What the image did not seed is filled in from the bundle.
        assert!(dir.join("agent/agents/forge.agent.md").is_file());
        resolver.validate().unwrap();
        // The copies are writable, which the controller needs to persist a tenant registry.
        std::fs::write(resolver.registry_path(), "{\"team\":[]}").unwrap();
    }

    #[test]
    fn keeps_the_resolved_dir_when_it_is_writable() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut resolver = resolver(dir.path(), home.path());

        resolver.ensure_orchestration_dir().unwrap();

        assert_eq!(resolver.orchestrator_dir(), dir.path());
        assert!(dir
            .path()
            .join("orchestration/agent/agents/forge.agent.md")
            .is_file());
        assert!(!home.path().join("orchestration").exists());
    }

    #[test]
    fn only_refused_writes_trigger_the_fallback() {
        let denied = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("Failed to write bundled file");
        assert!(is_not_writable(&denied));
        assert!(!is_not_writable(&anyhow::anyhow!("something else")));
        let missing = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(!is_not_writable(&missing));
    }
}
