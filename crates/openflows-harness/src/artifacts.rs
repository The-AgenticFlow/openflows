//! Workspace artifact bundle installation.
//!
//! Every hosted role workspace installs its role assets from its pinned image,
//! so no workspace fetches static assets over the network. The bundle compiled
//! into this binary remains only for the local development path until its own
//! migration is agreed.
//!
//! The digest is verified before anything is written and entries are confined
//! to the install directory, so a corrupted bundle changes nothing.

use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::{Component, Path};

/// Result of a successful install.
#[derive(Debug, PartialEq, Eq)]
pub struct Installed {
    /// sha256 of the archive that was installed.
    pub digest: String,
    /// Number of files written.
    pub files: usize,
}

/// Install the artifact bundle compiled into this binary into `dir`.
pub fn install_bundled(dir: &Path) -> Result<Installed> {
    let archive = workspace_assets::archive().context("cannot serialize the bundled artifacts")?;
    let digest = workspace_assets::digest(&archive);
    install(&archive, &digest, None, dir)
}

/// Verify and unpack an archive into `dir`.
///
/// The digest is checked before anything is written, so a truncated or
/// corrupted archive leaves the previous bundle untouched. Entries are
/// validated to stay inside `dir`: absolute paths, parent traversal, symlinks
/// and hard links are refused.
pub fn install(
    archive: &[u8],
    expected_digest: &str,
    pin: Option<&str>,
    dir: &Path,
) -> Result<Installed> {
    let digest = workspace_assets::digest(archive);
    if digest != expected_digest {
        bail!(
            "artifact bundle integrity check failed: expected {expected_digest} \
             but the archive hashes to {digest}"
        );
    }
    if let Some(pin) = pin {
        if pin != digest {
            bail!(
                "artifact bundle release mismatch: this workspace pins {pin} \
                 but the bundle hashes to {digest}."
            );
        }
    }
    // Extract beside the target and swap only once the whole archive is on
    // disk. A workspace volume survives restarts, so installing over the old
    // bundle would leave files a new release dropped still readable.
    let staging = sibling(dir, "staging");
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .with_context(|| format!("cannot clear {}", staging.display()))?;
    }
    let files = match unpack(archive, &staging) {
        Ok(files) => files,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    swap_into_place(&staging, dir)?;
    Ok(Installed { digest, files })
}

/// A directory next to `dir`, so the swap is a rename on one filesystem.
fn sibling(dir: &Path, suffix: &str) -> std::path::PathBuf {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("bundle");
    dir.with_file_name(format!("{name}.{suffix}"))
}

/// Replace `target` with `staging`. The previous bundle is kept until the new
/// one is in place, so a failed swap leaves the workspace with the old bundle
/// rather than with nothing.
fn swap_into_place(staging: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let previous = sibling(target, "previous");
    let had_previous = target.exists();
    if had_previous {
        if previous.exists() {
            std::fs::remove_dir_all(&previous)
                .with_context(|| format!("cannot clear {}", previous.display()))?;
        }
        std::fs::rename(target, &previous).with_context(|| {
            format!(
                "cannot move the previous bundle out of {}",
                target.display()
            )
        })?;
    }
    match std::fs::rename(staging, target) {
        Ok(()) => {
            if had_previous {
                let _ = std::fs::remove_dir_all(&previous);
            }
            Ok(())
        }
        Err(error) => {
            if had_previous {
                let _ = std::fs::rename(&previous, target);
            }
            Err(error)
                .with_context(|| format!("cannot install the bundle into {}", target.display()))
        }
    }
}

fn unpack(archive: &[u8], dir: &Path) -> Result<usize> {
    let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(archive));
    let mut tar = tar::Archive::new(decoder);
    let mut files = 0usize;
    for entry in tar.entries().context("cannot read the artifact archive")? {
        let mut entry = entry.context("cannot read an artifact archive entry")?;
        let kind = entry.header().entry_type();
        let path = entry
            .path()
            .context("artifact entry has no path")?
            .into_owned();
        let relative = safe_relative(&path).with_context(|| {
            format!(
                "artifact archive entry {} escapes the install directory",
                path.display()
            )
        })?;
        if !(kind.is_file() || kind.is_dir()) {
            bail!(
                "artifact archive entry {} is a link, which the bundle never contains",
                relative.display()
            );
        }
        if kind.is_dir() {
            std::fs::create_dir_all(dir.join(&relative))?;
            continue;
        }
        let target = dir.join(&relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut content = Vec::new();
        entry
            .read_to_end(&mut content)
            .with_context(|| format!("cannot read artifact {}", relative.display()))?;
        std::fs::write(&target, &content)
            .with_context(|| format!("cannot write artifact {}", target.display()))?;
        // Hooks are executed directly; everything else is read as data.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if relative.extension().is_some_and(|ext| ext == "sh") {
                0o755
            } else {
                0o644
            };
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))
                .with_context(|| format!("cannot set permissions on {}", target.display()))?;
        }
        files += 1;
    }
    Ok(files)
}

/// Reject anything that is not a plain relative path inside the install root.
fn safe_relative(path: &Path) -> Result<std::path::PathBuf> {
    if path.as_os_str().is_empty() {
        bail!("empty path");
    }
    let mut cleaned = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => cleaned.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path is not relative to the install directory")
            }
        }
    }
    if cleaned.as_os_str().is_empty() {
        bail!("empty path");
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_archive() -> Vec<u8> {
        workspace_assets::archive().unwrap()
    }

    #[test]
    fn installs_the_tree_under_the_given_directory() {
        let archive = sample_archive();
        let digest = workspace_assets::digest(&archive);
        let dir = tempfile::tempdir().unwrap();
        let installed = install(&archive, &digest, Some(&digest), dir.path()).unwrap();
        assert_eq!(installed.digest, digest);
        assert!(installed.files > 0);
        assert!(dir
            .path()
            .join("orchestration/agent/agents/forge.agent.md")
            .is_file());
        assert!(dir
            .path()
            .join("plugin/hooks/forge/session_start.sh")
            .is_file());
    }

    #[test]
    fn install_is_idempotent_so_a_retry_is_safe() {
        let archive = sample_archive();
        let digest = workspace_assets::digest(&archive);
        let dir = tempfile::tempdir().unwrap();
        let first = install(&archive, &digest, None, dir.path()).unwrap();
        let second = install(&archive, &digest, None, dir.path()).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn hooks_are_executable_and_data_is_not() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let archive = sample_archive();
            let digest = workspace_assets::digest(&archive);
            let dir = tempfile::tempdir().unwrap();
            install(&archive, &digest, None, dir.path()).unwrap();
            let hook = std::fs::metadata(dir.path().join("plugin/hooks/forge/session_start.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let persona =
                std::fs::metadata(dir.path().join("orchestration/agent/agents/forge.agent.md"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
            assert_eq!(hook, 0o755);
            assert_eq!(persona, 0o644);
        }
    }

    #[test]
    fn reinstalling_drops_files_the_new_bundle_no_longer_ships() {
        let archive = sample_archive();
        let digest = workspace_assets::digest(&archive);
        let dir = tempfile::tempdir().unwrap();
        install(&archive, &digest, None, dir.path()).unwrap();

        // A hook or command removed by a later release must not survive.
        let stale = dir.path().join("orchestration/plugin/commands/removed.md");
        std::fs::write(&stale, "stale").unwrap();
        install(&archive, &digest, None, dir.path()).unwrap();
        assert!(!stale.exists(), "a stale file from the old bundle survived");

        assert!(
            !sibling(dir.path(), "staging").exists(),
            "staging left behind"
        );
        assert!(
            !sibling(dir.path(), "previous").exists(),
            "previous left behind"
        );
    }

    #[test]
    fn rejects_a_pin_that_does_not_match_the_bundle() {
        let archive = sample_archive();
        let digest = workspace_assets::digest(&archive);
        let dir = tempfile::tempdir().unwrap();
        let error = install(&archive, &digest, Some("00"), dir.path()).unwrap_err();
        assert!(error.to_string().contains("release mismatch"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn rejects_an_archive_that_does_not_match_the_reported_digest() {
        let archive = sample_archive();
        let dir = tempfile::tempdir().unwrap();
        let error = install(&archive, "not-the-digest", None, dir.path()).unwrap_err();
        assert!(error.to_string().contains("integrity check failed"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn refuses_entries_that_escape_the_install_directory() {
        for path in ["../escape", "/etc/passwd", "a/../../escape"] {
            let error = safe_relative(Path::new(path)).unwrap_err();
            assert!(
                error.to_string().contains("relative") || error.to_string().contains("empty"),
                "unexpected error for {path}: {error}"
            );
        }
        assert!(safe_relative(Path::new("orchestration/agent/agents/forge.agent.md")).is_ok());
    }
}
