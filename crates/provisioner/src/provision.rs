use anyhow::Context;
use std::path::PathBuf;
use tracing::info;

use crate::transport::WorkspaceTransport;

/// Provisions configuration files and skills into worker workspaces.
pub struct Provisioner {
    /// Orchestrator source directory (contains orchestration/).
    orchestrator_dir: PathBuf,
}

impl Provisioner {
    pub fn new(orchestrator_dir: impl Into<PathBuf>) -> Self {
        Self {
            orchestrator_dir: orchestrator_dir.into(),
        }
    }

    /// Materialize all provisioning artifacts into a workspace via the transport.
    ///
    /// Reads `registry.json` for the given role and provisions:
    /// 1. `.agents/skills/<name>/SKILL.md` for each listed skill
    /// 2. `.mcp.json` from the role's mcp config
    /// 3. Standards files (CODING.md, SECURITY.md, REVIEW.md)
    /// 4. Role persona file (as `<role>.agent.md` and `AGENTS.md`)
    pub async fn provision_role(
        &self,
        transport: &dyn WorkspaceTransport,
        role: &str,
        registry: &config::Registry,
    ) -> anyhow::Result<()> {
        let entry = registry
            .team
            .iter()
            .find(|entry| entry.id == role)
            .ok_or_else(|| anyhow::anyhow!("Role '{}' not found in registry", role))?;

        if !entry.enabled {
            info!(role, "Role is disabled — skipping provisioning");
            return Ok(());
        }

        let mut generated_paths = Vec::new();
        let runtime_owned = transport
            .path_exists(".agents/.openflows-runtime-assets")
            .await
            .context("Failed to check runtime asset ownership")?;

        // Required skills must be available before an agent can start.
        transport
            .create_dir_all(".agents/skills")
            .await
            .context("Failed to create required skills directory")?;
        for skill_name in &entry.skills {
            let source = self
                .orchestrator_dir
                .join("orchestration/plugin/skills")
                .join(skill_name)
                .join("SKILL.md");
            let target = format!(".agents/skills/{skill_name}/SKILL.md");
            if !runtime_owned || !transport.path_exists(&target).await? {
                transport
                    .copy_file(&source, &target)
                    .await
                    .with_context(|| format!("Failed to provision required skill {skill_name}"))?;
            }
            generated_paths.push(target);
        }

        // Keep complete command documents accessible beyond startup excerpts.
        let commands = self.orchestrator_dir.join("orchestration/plugin/commands");
        if commands.is_dir() {
            for entry in std::fs::read_dir(&commands)? {
                let path = entry?.path();
                if path.extension().and_then(|s| s.to_str()) == Some("md") {
                    let name = path.file_name().unwrap().to_string_lossy();
                    let target = format!(".agents/commands/{name}");
                    if !runtime_owned || !transport.path_exists(&target).await? {
                        transport
                            .copy_file(&path, &target)
                            .await
                            .context("Failed to provision command instructions")?;
                    }
                    generated_paths.push(target);
                }
            }
        }

        // 2. Provision .mcp.json
        if !entry.mcp.is_null() && !entry.mcp.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            let mcp_json = serde_json::to_string_pretty(&entry.mcp)?;
            transport
                .write_file(".mcp.json", &mcp_json)
                .await
                .context("Failed to write .mcp.json")?;
            generated_paths.push(".mcp.json".to_owned());
            info!(role, "Provisioned .mcp.json");
        }

        // 3. Provision standards files
        let standards_dir = self
            .orchestrator_dir
            .join("orchestration")
            .join("agent")
            .join("standards");

        for standard in &["CODING.md", "SECURITY.md", "REVIEW.md"] {
            let path = standards_dir.join(standard);
            if path.exists() {
                transport
                    .copy_file(&path, standard)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to provision {}: {}", standard, e))?;
                generated_paths.push((*standard).to_owned());
                info!(standard, role, "Provisioned standard");
            }
        }

        // 4. Provision role persona
        let persona_path = self
            .orchestrator_dir
            .join("orchestration")
            .join("agent")
            .join("agents")
            .join(format!("{}.agent.md", role));

        anyhow::ensure!(
            persona_path.is_file(),
            "Required persona missing: {}",
            persona_path.display()
        );
        {
            if !runtime_owned || !transport.path_exists(&format!("{}.agent.md", role)).await? {
                transport
                    .copy_file(&persona_path, &format!("{}.agent.md", role))
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to provision persona: {}", e))?;
            }
            generated_paths.push(format!("{role}.agent.md"));
            info!(role, "Provisioned persona");

            // Also materialize the persona as the workspace's AGENTS.md. Coder's
            // Coder Agents reads AGENTS.md from the agent's working directory (and
            // ~/.coder/AGENTS.md) and injects it into the system prompt for every
            // conversation in this workspace, so the persona is delivered
            // server-side and persists across chats instead of being bundled into a
            // fragile first request.
            if !runtime_owned || !transport.path_exists("AGENTS.md").await? {
                transport
                    .copy_file(&persona_path, "AGENTS.md")
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to provision AGENTS.md persona: {}", e))?;
            }
            generated_paths.push("AGENTS.md".to_owned());
            info!(role, "Provisioned AGENTS.md persona");
        }

        // Local excludes keep generated instructions out of candidate commits; tracked changes stay visible.
        generated_paths.sort();
        generated_paths.dedup();
        let mut patterns = Vec::new();
        for path in generated_paths {
            anyhow::ensure!(!path.contains(['\n', '\r']), "Invalid generated file path");
            let literal = path
                .replace('\\', "\\\\")
                .replace('*', "\\*")
                .replace('?', "\\?")
                .replace('[', "\\[")
                .replace(']', "\\]");
            patterns.push(format!("'/{}'", literal.replace('\'', "'\\''")));
        }
        let command = format!(
            "set -eu\nif git rev-parse --git-dir >/dev/null 2>&1; then\n\
             exclude=$(git rev-parse --git-path info/exclude)\n\
             mkdir -p \"$(dirname \"$exclude\")\"\n\
             touch \"$exclude\"\n\
             for pattern in {}; do\n\
             if ! grep -qxF -- \"$pattern\" \"$exclude\"; then printf '\\n%s\\n' \"$pattern\" >> \"$exclude\"; fi\n\
             done\nfi",
            patterns.join(" ")
        );
        let result = transport.execute(&command).await?;
        anyhow::ensure!(
            result.exit_code == 0,
            "Failed to exclude generated instructions: {}",
            result.stderr
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use config::registry::{Registry, RegistryEntry};
    use std::collections::HashMap;
    use std::path::Path;

    /// In-memory transport that records all file writes for assertions.
    #[derive(Default)]
    struct MemTransport {
        files: std::sync::Mutex<HashMap<String, String>>,
    }

    impl MemTransport {
        fn written(&self, path: &str) -> Option<String> {
            self.files.lock().unwrap().get(path).cloned()
        }
    }

    #[async_trait]
    impl WorkspaceTransport for MemTransport {
        async fn read_file(&self, path: &str) -> anyhow::Result<String> {
            self.files
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("file not found: {}", path))
        }
        async fn write_file(&self, path: &str, content: &str) -> anyhow::Result<()> {
            self.files
                .lock()
                .unwrap()
                .insert(path.to_string(), content.to_string());
            Ok(())
        }
        async fn execute(&self, _command: &str) -> anyhow::Result<crate::transport::CommandOutput> {
            Ok(crate::transport::CommandOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
        async fn list_directory(
            &self,
            _path: &str,
        ) -> anyhow::Result<Vec<crate::transport::DirEntry>> {
            Ok(vec![])
        }
        async fn symlink_or_copy(&self, _source: &Path, _target: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn create_dir_all(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn path_exists(&self, path: &str) -> anyhow::Result<bool> {
            Ok(self.files.lock().unwrap().contains_key(path))
        }
        async fn remove_dir_all(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn copy_file(&self, source_local: &Path, target: &str) -> anyhow::Result<()> {
            let content = std::fs::read_to_string(source_local)?;
            self.write_file(target, &content).await
        }
    }

    fn persona_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join("orchestration/agent/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("forge.agent.md"),
            "# Forge persona\nBuild awesome code.\n",
        )
        .unwrap();
        dir
    }

    fn registry() -> Registry {
        Registry {
            default_cli: String::new(),
            allowed_domains: vec![],
            team: vec![
                RegistryEntry {
                    id: "forge".to_string(),
                    enabled: true,
                    max_instances: 1,
                    skills: vec![],
                    mcp: serde_json::Value::Null,
                    cli: String::new(),
                    model_backend: None,
                    routing_key: None,
                    github_token_env: None,
                    allowed_domains: None,
                    coder_module: None,
                },
                RegistryEntry {
                    id: "lore".to_string(),
                    enabled: false,
                    max_instances: 1,
                    skills: vec![],
                    mcp: serde_json::Value::Null,
                    cli: String::new(),
                    model_backend: None,
                    routing_key: None,
                    github_token_env: None,
                    allowed_domains: None,
                    coder_module: None,
                },
            ],
        }
    }

    #[tokio::test]
    async fn required_instruction_files_cannot_be_missing() {
        let orch = tempfile::tempdir().unwrap();
        let transport = MemTransport::default();
        assert!(Provisioner::new(orch.path())
            .provision_role(&transport, "forge", &registry())
            .await
            .is_err());
        let orch = persona_dir();
        let mut reg = registry();
        reg.team[0].skills.push("missing-skill".into());
        assert!(Provisioner::new(orch.path())
            .provision_role(&transport, "forge", &reg)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn provisions_agents_md_persona_for_enabled_role() {
        let orch = persona_dir();
        let commands = orch.path().join("orchestration/plugin/commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("plan.md"), "Read the full planning skill").unwrap();
        let transport = MemTransport::default();
        let provisioner = Provisioner::new(orch.path());
        provisioner
            .provision_role(&transport, "forge", &registry())
            .await
            .unwrap();

        let agents_md = transport.written("AGENTS.md").expect("AGENTS.md written");
        assert!(agents_md.contains("Forge persona"));
        let persona = transport
            .written("forge.agent.md")
            .expect("forge.agent.md written");
        assert!(persona.contains("Forge persona"));
        assert_eq!(
            transport.written(".agents/commands/plan.md").as_deref(),
            Some("Read the full planning skill")
        );
    }

    #[tokio::test]
    async fn preserves_runtime_installed_role_assets() {
        let orch = persona_dir();
        let commands = orch.path().join("orchestration/plugin/commands");
        let skills = orch
            .path()
            .join("orchestration/plugin/skills/forge-planning");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(commands.join("plan.md"), "Old command").unwrap();
        std::fs::write(skills.join("SKILL.md"), "Old skill").unwrap();
        let transport = MemTransport::default();
        transport
            .write_file("AGENTS.md", "Runtime persona")
            .await
            .unwrap();
        transport
            .write_file("forge.agent.md", "Runtime persona")
            .await
            .unwrap();
        transport
            .write_file(".agents/commands/plan.md", "Runtime command")
            .await
            .unwrap();
        transport
            .write_file(".agents/skills/forge-planning/SKILL.md", "Runtime skill")
            .await
            .unwrap();
        transport
            .write_file(".agents/.openflows-runtime-assets", "")
            .await
            .unwrap();
        let mut reg = registry();
        reg.team[0].skills.push("forge-planning".into());

        Provisioner::new(orch.path())
            .provision_role(&transport, "forge", &reg)
            .await
            .unwrap();
        assert_eq!(
            transport.written("AGENTS.md").as_deref(),
            Some("Runtime persona")
        );
        assert_eq!(
            transport.written("forge.agent.md").as_deref(),
            Some("Runtime persona")
        );
        assert_eq!(
            transport.written(".agents/commands/plan.md").as_deref(),
            Some("Runtime command")
        );
        assert_eq!(
            transport
                .written(".agents/skills/forge-planning/SKILL.md")
                .as_deref(),
            Some("Runtime skill")
        );

        transport
            .files
            .lock()
            .unwrap()
            .remove(".agents/.openflows-runtime-assets");
        Provisioner::new(orch.path())
            .provision_role(&transport, "forge", &reg)
            .await
            .unwrap();
        assert_eq!(
            transport.written(".agents/commands/plan.md").as_deref(),
            Some("Old command")
        );
        assert_eq!(
            transport
                .written(".agents/skills/forge-planning/SKILL.md")
                .as_deref(),
            Some("Old skill")
        );
    }

    #[tokio::test]
    async fn skips_agents_md_for_disabled_role() {
        let orch = persona_dir();
        let transport = MemTransport::default();
        let provisioner = Provisioner::new(orch.path());
        provisioner
            .provision_role(&transport, "lore", &registry())
            .await
            .unwrap();

        assert_eq!(transport.written("AGENTS.md"), None);
        assert_eq!(transport.written("lore.agent.md"), None);
    }
}
