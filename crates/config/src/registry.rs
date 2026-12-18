// crates/config/src/registry.rs
//
// Reads orchestration/agent/registry.json — single source of truth for team membership.
// NEXUS reloads this on every poll cycle for zero-downtime team changes.

use anyhow::{Context, Result};
use envconfig::Envconfig;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// CLI backend type for agent execution.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, Hash)]
#[serde(rename_all = "lowercase")]
pub enum CliBackend {
    /// Claude Code CLI (default)
    #[default]
    Claude,
    /// OpenAI Codex CLI
    Codex,
    /// Aider AI coding assistant
    Aider,
    /// Block Goose AI agent
    Goose,
}

impl std::str::FromStr for CliBackend {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_lowercase().as_str() {
            "codex" => CliBackend::Codex,
            "claude" => CliBackend::Claude,
            "aider" => CliBackend::Aider,
            "goose" => CliBackend::Goose,
            _ => CliBackend::Claude, // Default fallback
        })
    }
}

impl CliBackend {
    /// Parse from string, with fallback to default.
    pub fn parse(s: &str) -> Self {
        s.parse().unwrap_or(CliBackend::Claude)
    }

    /// Convert to string for display.
    pub fn as_str(&self) -> &'static str {
        match self {
            CliBackend::Claude => "claude",
            CliBackend::Codex => "codex",
            CliBackend::Aider => "aider",
            CliBackend::Goose => "goose",
        }
    }

    /// Get the CLI binary name/path.
    pub fn binary_name(&self) -> &'static str {
        match self {
            CliBackend::Claude => "claude",
            CliBackend::Codex => "codex",
            CliBackend::Aider => "aider",
            CliBackend::Goose => "goose",
        }
    }

    /// Get the environment variable for CLI path override.
    pub fn path_env_var(&self) -> &'static str {
        match self {
            CliBackend::Claude => "CLAUDE_PATH",
            CliBackend::Codex => "CODEX_PATH",
            CliBackend::Aider => "AIDER_PATH",
            CliBackend::Goose => "GOOSE_PATH",
        }
    }
}

/// Coder Registry module configuration for agent workspace templates.
/// Maps an agent CLI to a Terraform module source with version and parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CoderModule {
    /// Terraform module source URL, e.g. "registry.coder.com/coder/claude-code/coder"
    pub source: String,
    /// Module version, e.g. "5.2.0"
    pub version: String,
    /// Module parameters passed to the Terraform module
    #[serde(default)]
    pub params: serde_json::Value,
}

impl CoderModule {
    /// Create a new Coder module configuration.
    pub fn new(source: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            version: version.into(),
            params: serde_json::Value::Object(serde_json::Map::new()),
        }
    }

    /// Create with parameters.
    pub fn with_params(
        source: impl Into<String>,
        version: impl Into<String>,
        params: serde_json::Value,
    ) -> Self {
        Self {
            source: source.into(),
            version: version.into(),
            params,
        }
    }

    /// Get the workdir parameter, defaulting to "/home/coder/workspace".
    pub fn workdir(&self) -> String {
        self.params
            .get("workdir")
            .and_then(|v| v.as_str())
            .unwrap_or("/home/coder/workspace")
            .to_string()
    }

    /// Get the permission_mode parameter, defaulting to "auto".
    pub fn permission_mode(&self) -> String {
        self.params
            .get("permission_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string()
    }

    /// Check if AI Gateway is enabled for this module.
    /// Defaults to true for claude-code modules, false otherwise.
    pub fn ai_gateway_enabled(&self) -> bool {
        if let Some(v) = self.params.get("enable_ai_gateway") {
            return v.as_bool().unwrap_or(false);
        }
        self.source.contains("claude-code")
    }
}

/// Resolve the effective AI-Gateway-enabled flag from a single source of
/// truth: the `USE_AI_GATEWAY` environment variable (authority, accepts
/// `"true"`/`"1"`), with a fallback to a per-module default.
///
/// Both the runtime harness (`agent_forge`) and the Coder tfvars provisioner
/// (`provisioner::provision`) call this so the deployed workspace's
/// `coder_ai_gateway` tfvar and the harness's runtime `ai_gateway_enabled`
/// flag always agree — preventing split-authority bugs where `USE_AI_GATEWAY=false`
/// disables harness delegation while an already-provisioned workspace keeps
/// the gateway wired in.
pub fn resolve_ai_gateway_enabled(module_default: bool) -> bool {
    match std::env::var("USE_AI_GATEWAY") {
        Ok(v) => v == "true" || v == "1",
        Err(_) => module_default,
    }
}

/// Role-specific permission mode defaults for agent modules.
pub fn default_permission_mode_for_role(role: &str) -> &'static str {
    match role {
        "forge" | "vessel" | "lore" => "acceptEdits",
        "sentinel" | "nexus" => "plan",
        _ => "auto",
    }
}

/// Runtime role configuration. Legacy active/instances names are input aliases,
/// not separate switches. Chat models and plan mode are owned by Coder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RegistryEntry {
    pub id: String,
    /// v2: Whether this role is enabled.
    #[serde(default = "default_true", alias = "active")]
    pub enabled: bool,
    /// v2: Maximum parallel worker instances for this role.
    #[serde(default = "default_one_instance", alias = "instances")]
    pub max_instances: u32,
    /// v2: Skill names to provision into the workspace's .agents/skills/.
    #[serde(default)]
    pub skills: Vec<String>,
    /// v2: MCP server config to provision as .mcp.json.
    #[serde(default)]
    pub mcp: serde_json::Value,

    // Optional CLI/identity compatibility settings used by existing consumers.
    #[serde(default)]
    pub cli: String,
    #[serde(default)]
    pub model_backend: Option<String>,
    #[serde(default)]
    pub routing_key: Option<String>,
    #[serde(default)]
    pub github_token_env: Option<String>,
    #[serde(default)]
    pub allowed_domains: Option<Vec<String>>,
    #[serde(default)]
    pub coder_module: Option<CoderModule>,
}

fn default_true() -> bool {
    true
}

fn default_one_instance() -> u32 {
    1
}

/// The full registry — a thin wrapper around the team list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    /// Default CLI backend for agents without explicit cli field
    #[serde(default = "default_cli")]
    pub default_cli: String,
    /// Network domains allowed for all agents by default (for sandbox configuration).
    /// Individual agents can override with their own `allowed_domains`.
    /// Examples: ["api.github.com", "*.github.com", "pypi.org", "crates.io"]
    #[serde(default = "default_allowed_domains")]
    pub allowed_domains: Vec<String>,
    pub team: Vec<RegistryEntry>,
}

fn default_cli() -> String {
    "claude".to_string()
}

/// Default allowed domains for all agents.
/// These are domains that the sandbox permits network access to.
fn default_allowed_domains() -> Vec<String> {
    vec!["api.github.com".to_string(), "*.github.com".to_string()]
}

/// Environment variable name for overriding the default CLI backend.
pub const DEFAULT_CLI_ENV_VAR: &str = "DEFAULT_CLI";

/// Default agent module mapping: cli -> (source, version).
/// Used when an agent entry has no explicit `coder_module` field.
pub const DEFAULT_AGENT_MODULES: &[(&str, &str, &str)] = &[
    (
        "claude",
        "registry.coder.com/coder/claude-code/coder",
        "5.2.0",
    ),
    // codex/aider/goose versions must be verified against live registry
    (
        "codex",
        "registry.coder.com/coder-labs/codex/coder",
        "VERIFY_ON_REGISTRY",
    ),
    (
        "aider",
        "registry.coder.com/coder/aider/coder",
        "VERIFY_ON_REGISTRY",
    ),
    (
        "goose",
        "registry.coder.com/coder/goose/coder",
        "VERIFY_ON_REGISTRY",
    ),
];

/// Resolve the coder module for a given CLI backend name.
/// Checks the entry's explicit `coder_module` first, then falls back
/// to the default mapping.
pub fn resolve_coder_module(cli: &str, entry_module: Option<&CoderModule>) -> CoderModule {
    if let Some(m) = entry_module {
        return m.clone();
    }
    for &(key, source, version) in DEFAULT_AGENT_MODULES {
        if key == cli {
            return CoderModule::new(source, version);
        }
    }
    // Hardcoded fallback for unknown CLI names
    CoderModule::new("registry.coder.com/coder/claude-code/coder", "5.2.0")
}

impl RegistryEntry {
    /// Get the CLI backend for this agent, respecting priority:
    /// 1. Agent-specific `cli` field (highest priority)
    /// 2. Provided default (from env var or registry default_cli)
    /// 3. Hardcoded "claude" fallback
    pub fn cli_backend(&self, default: &str) -> CliBackend {
        let cli = if self.cli.is_empty() {
            default
        } else {
            &self.cli
        };
        CliBackend::parse(cli)
    }

    /// Get the allowed domains for this agent, falling back to the provided
    /// registry-level defaults if the agent doesn't have its own list.
    pub fn resolve_allowed_domains<'a>(&'a self, registry_defaults: &'a [String]) -> &'a [String] {
        match &self.allowed_domains {
            Some(domains) if !domains.is_empty() => domains.as_slice(),
            _ => registry_defaults,
        }
    }

    /// Canonical worker count, including legacy input normalized at load time.
    pub fn effective_instances(&self) -> u32 {
        self.max_instances
    }
}

impl Registry {
    /// Get the effective default CLI backend, respecting priority:
    /// 1. DEFAULT_CLI environment variable (highest priority)
    /// 2. registry.json default_cli field
    /// 3. Hardcoded "claude" fallback
    pub fn effective_default_cli(&self) -> CliBackend {
        // Check environment variable first
        if let Ok(env_cli) = std::env::var(DEFAULT_CLI_ENV_VAR) {
            if !env_cli.is_empty() {
                return CliBackend::parse(&env_cli);
            }
        }
        // Fall back to registry default_cli
        CliBackend::parse(&self.default_cli)
    }

    /// Resolve CLI backend for a specific agent, respecting priority:
    /// 1. Agent-specific `cli` field (highest priority)
    /// 2. DEFAULT_CLI environment variable
    /// 3. registry.json default_cli field
    /// 4. Hardcoded "claude" fallback
    pub fn resolve_cli_backend(&self, agent_id: &str) -> CliBackend {
        let base_id = self.normalize_agent_id(agent_id);
        match self.get(base_id) {
            Some(entry) => {
                // If agent has explicit cli field, use it
                if !entry.cli.is_empty() {
                    return CliBackend::parse(&entry.cli);
                }
                // Otherwise use effective default (env var > registry default)
                self.effective_default_cli()
            }
            None => {
                // Agent not found, use effective default
                self.effective_default_cli()
            }
        }
    }
}

impl Registry {
    /// Load from a path (typically `orchestration/agent/registry.json`).
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read registry at {}", path.display()))?;
        let registry: Registry = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse registry at {}", path.display()))?;
        Ok(registry)
    }

    /// Active agents only.
    pub fn active_agents(&self) -> impl Iterator<Item = &RegistryEntry> {
        self.team.iter().filter(|e| e.enabled)
    }

    /// Look up a specific agent by id. Returns None if not found or inactive.
    pub fn get(&self, id: &str) -> Option<&RegistryEntry> {
        self.team.iter().find(|e| e.id == id && e.enabled)
    }

    /// Normalize agent ID by stripping instance suffix (e.g., "forge-1" -> "forge").
    /// Returns the base ID if no suffix, or if the ID is exactly in the registry.
    pub fn normalize_agent_id<'a>(&self, agent_id: &'a str) -> &'a str {
        if self.get(agent_id).is_some() {
            return agent_id;
        }
        if let Some(pos) = agent_id.rfind('-') {
            let base = &agent_id[..pos];
            if self.get(base).is_some() {
                return base;
            }
        }
        agent_id
    }

    /// Total active instance count across all agents.
    pub fn total_instances(&self) -> u32 {
        self.active_agents().map(|e| e.effective_instances()).sum()
    }

    /// FORGE worker slot names: ["forge-1", "forge-2", ...]
    pub fn forge_slots(&self) -> Vec<String> {
        match self.get("forge") {
            None => vec![],
            Some(entry) => (1..=entry.effective_instances())
                .map(|i| format!("forge-{}", i))
                .collect(),
        }
    }

    /// All worker slot names including non-forge agents like "lore".
    /// Returns slots for all enabled agents with max_instances > 0.
    pub fn all_worker_slots(&self) -> Vec<String> {
        let mut slots = Vec::new();
        for entry in self.active_agents() {
            let count = entry.effective_instances();
            if count > 0 {
                if entry.id == "forge" {
                    for i in 1..=count {
                        slots.push(format!("forge-{}", i));
                    }
                } else if count == 1 {
                    slots.push(entry.id.clone());
                } else {
                    for i in 1..=count {
                        slots.push(format!("{}-{}", entry.id, i));
                    }
                }
            }
        }
        slots
    }

    /// Set forge/sentinel max_instances to `pairs` each,
    /// preserving all other entries, enforcing the FORGE-SENTINEL pair invariant.
    pub fn with_team_fleet(&self, pairs: u32) -> Registry {
        let mut clone = self.clone();
        for entry in clone.team.iter_mut() {
            if entry.id == "forge" || entry.id == "sentinel" {
                entry.max_instances = pairs;
            }
        }
        clone
    }

    /// Resolve the workspace provider for a given slot ID.
    ///
    /// Resolve the GitHub token for a given agent. Falls back to the Coder
    /// external-auth token. Handles instance IDs (e.g., "forge-1") by
    /// stripping suffix to find base agent. Returns an error if the agent exists
    /// but is inactive (not in active_agents).
    pub fn resolve_github_token(&self, agent_id: &str) -> Result<String> {
        let base_id = self.normalize_agent_id(agent_id);
        // Existence check must also consider inactive agents, including the
        // suffix-stripped base (e.g. "lore-1" -> "lore"), since normalize_agent_id
        // only strips suffixes for *active* agents.
        let stripped = agent_id
            .rsplit_once('-')
            .map(|(b, _)| b)
            .unwrap_or(agent_id);
        let entry_exists = self
            .team
            .iter()
            .any(|e| e.id == base_id || e.id == stripped);
        let token = match self.get(base_id) {
            Some(entry) => match &entry.github_token_env {
                Some(env_var) => std::env::var(env_var)
                    .with_context(|| format!("{} not set for agent {}", env_var, agent_id))?,
                None => Self::resolve_global_github_token()
                    .context("no GitHub token available for agent without github_token_env")?,
            },
            None => {
                if entry_exists {
                    // Agent exists but is inactive — this is an error, not a fallback case.
                    // Silently returning the global PAT would mask misconfiguration.
                    // Use the stripped id so the message matches the registry key
                    // (e.g. "lore" rather than the instance id "lore-1").
                    let display_id = if base_id == agent_id {
                        stripped
                    } else {
                        base_id
                    };
                    anyhow::bail!(
                        "Agent '{}' exists but is inactive — set enabled: true in registry.json or remove agent from flow",
                        display_id
                    );
                } else {
                    // Agent not found at all — fall back to the global token for backward compat
                    Self::resolve_global_github_token()
                        .with_context(|| format!("Agent '{}' not found in registry", base_id))?
                }
            }
        };
        Ok(token)
    }

    /// Resolve the GitHub token from the Manager-brokered token file.
    fn resolve_global_github_token() -> Result<String> {
        crate::GithubConfig::init_from_env()
            .map_err(|e| anyhow::anyhow!("GitHub config: {e}"))?
            .resolve_token()
            .filter(|t| !t.is_empty())
            .context(
                "no Manager-brokered GitHub token available (set OPENFLOWS_GITHUB_API_TOKEN_FILE)",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;
    use tempfile::NamedTempFile;

    // These tests mutate process-wide environment state and must not race.
    static DEFAULT_CLI_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn canonical_registry_controls_enabled_roles_and_slots() {
        let reg: Registry = serde_json::from_str(
            r#"{"team":[
            {"id":"forge","enabled":true,"max_instances":2},
            {"id":"lore","enabled":false,"max_instances":1}
        ]}"#,
        )
        .unwrap();
        assert_eq!(reg.forge_slots(), vec!["forge-1", "forge-2"]);
        assert!(reg.get("lore").is_none());
    }

    #[test]
    fn legacy_names_serialize_as_canonical_fields() {
        let reg: Registry =
            serde_json::from_str(r#"{"team":[{"id":"forge","active":true,"instances":2}]}"#)
                .unwrap();
        let json = serde_json::to_value(reg).unwrap();
        let entry = &json["team"][0];
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["max_instances"], 2);
        assert!(entry.get("active").is_none());
        assert!(entry.get("instances").is_none());
    }

    #[test]
    fn checked_in_registry_loads() {
        let reg: Registry =
            serde_json::from_str(include_str!("../../../orchestration/agent/registry.json"))
                .unwrap();
        assert_eq!(reg.forge_slots(), vec!["forge-1", "forge-2"]);
        assert!(reg.get("lore").is_none());
    }

    #[test]
    fn registry_rejects_conflicting_and_unsupported_settings() {
        for fields in [
            r#""enabled":true,"active":false"#,
            r#""max_instances":2,"instances":1"#,
            r#""model":"ignored-model""#,
            r#""plan_mode":true"#,
            r#""unsupported_field":2"#,
        ] {
            let input = format!(r#"{{"team":[{{"id":"forge",{fields}}}]}}"#);
            assert!(serde_json::from_str::<Registry>(&input).is_err(), "{input}");
        }
    }

    fn sample_registry_json() -> &'static str {
        r#"{
          "default_cli": "claude",
          "team": [
            { "id": "nexus",    "cli": "claude", "active": true,  "instances": 1, "model_backend": "anthropic/claude-sonnet-4-5", "routing_key": "nexus-key" },
            { "id": "forge",    "cli": "claude", "active": true,  "instances": 2, "model_backend": "anthropic/claude-sonnet-4-5", "routing_key": "forge-key" },
            { "id": "sentinel", "cli": "claude", "active": true,  "instances": 1, "model_backend": "gemini/gemini-2.5-pro",      "routing_key": "sentinel-key" },
            { "id": "vessel",   "cli": "claude", "active": true,  "instances": 1, "model_backend": "groq/llama-3.3-70b-versatile", "routing_key": "vessel-key" },
            { "id": "lore",     "cli": "claude", "active": false, "instances": 1, "model_backend": "openai/gpt-4o-mini",       "routing_key": "lore-key" }
          ]
        }"#
    }

    fn sample_registry_with_codex() -> &'static str {
        r#"{
          "default_cli": "claude",
          "team": [
            { "id": "nexus",    "cli": "codex",  "active": true,  "instances": 1, "model_backend": "openai/gpt-4o", "routing_key": "nexus-key" },
            { "id": "forge",    "cli": "codex",  "active": true,  "instances": 2, "model_backend": "openai/gpt-4o", "routing_key": "forge-key" },
            { "id": "sentinel", "cli": "claude", "active": true,  "instances": 1, "model_backend": "anthropic/claude-sonnet-4-5", "routing_key": "sentinel-key" },
            { "id": "vessel",   "cli": "claude", "active": true,  "instances": 1, "model_backend": "anthropic/claude-sonnet-4-5", "routing_key": "vessel-key" },
            { "id": "lore",     "cli": "codex",  "active": true,  "instances": 1, "model_backend": "openai/gpt-4o", "routing_key": "lore-key" }
          ]
        }"#
    }

    fn write_temp(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    #[test]
    fn test_load_registry() {
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        assert_eq!(reg.team.len(), 5);
    }

    #[test]
    fn test_active_agents_excludes_inactive() {
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        let active: Vec<_> = reg.active_agents().collect();
        assert_eq!(active.len(), 4); // lore is inactive
        assert!(active.iter().all(|e| e.enabled));
    }

    #[test]
    fn test_forge_slots() {
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        assert_eq!(reg.forge_slots(), vec!["forge-1", "forge-2"]);
    }

    #[test]
    fn test_get_inactive_returns_none() {
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        assert!(reg.get("lore").is_none());
    }

    #[test]
    fn test_get_active_returns_some() {
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        let nexus = reg.get("nexus").unwrap();
        assert_eq!(nexus.max_instances, 1);
    }

    #[test]
    fn test_default_cli_backend() {
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        assert_eq!(reg.default_cli, "claude");
    }

    #[test]
    fn test_cli_backend_parse() {
        assert_eq!(CliBackend::parse("claude"), CliBackend::Claude);
        assert_eq!(CliBackend::parse("CODEX"), CliBackend::Codex);
        assert_eq!(CliBackend::parse("Codex"), CliBackend::Codex);
        assert_eq!(CliBackend::parse("unknown"), CliBackend::Claude); // fallback
    }

    #[test]
    fn test_cli_backend_as_str() {
        assert_eq!(CliBackend::Claude.as_str(), "claude");
        assert_eq!(CliBackend::Codex.as_str(), "codex");
    }

    #[test]
    fn test_registry_with_mixed_cli_backends() {
        let f = write_temp(sample_registry_with_codex());
        let reg = Registry::load(f.path()).unwrap();

        // Check default_cli
        assert_eq!(reg.default_cli, "claude");

        // Check individual agents
        let nexus = reg.get("nexus").unwrap();
        assert_eq!(nexus.cli_backend(&reg.default_cli), CliBackend::Codex);

        let forge = reg.get("forge").unwrap();
        assert_eq!(forge.cli_backend(&reg.default_cli), CliBackend::Codex);

        let sentinel = reg.get("sentinel").unwrap();
        assert_eq!(sentinel.cli_backend(&reg.default_cli), CliBackend::Claude);

        let lore = reg.get("lore").unwrap();
        assert_eq!(lore.cli_backend(&reg.default_cli), CliBackend::Codex);
    }

    #[test]
    fn test_agent_cli_respects_default() {
        let json = r#"{
          "default_cli": "codex",
          "team": [
            { "id": "nexus", "cli": "", "active": true, "instances": 1 },
            { "id": "forge", "cli": "claude", "active": true, "instances": 1 }
          ]
        }"#;
        let f = write_temp(json);
        let reg = Registry::load(f.path()).unwrap();

        // nexus has empty cli, should use default
        let nexus = reg.get("nexus").unwrap();
        assert_eq!(nexus.cli_backend(&reg.default_cli), CliBackend::Codex);

        // forge has explicit claude
        let forge = reg.get("forge").unwrap();
        assert_eq!(forge.cli_backend(&reg.default_cli), CliBackend::Claude);
    }

    #[test]
    fn test_normalize_agent_id() {
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        assert_eq!(reg.normalize_agent_id("forge"), "forge");
        assert_eq!(reg.normalize_agent_id("forge-1"), "forge");
        assert_eq!(reg.normalize_agent_id("forge-2"), "forge");
        assert_eq!(reg.normalize_agent_id("nexus"), "nexus");
        assert_eq!(reg.normalize_agent_id("unknown"), "unknown");
    }

    #[test]
    fn test_effective_default_cli_without_env() {
        let _guard = DEFAULT_CLI_ENV_LOCK.lock().unwrap();
        // When DEFAULT_CLI env var is not set, should use registry default_cli
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();
        // Clear env var if set
        std::env::remove_var(DEFAULT_CLI_ENV_VAR);
        assert_eq!(reg.effective_default_cli(), CliBackend::Claude);
    }

    #[test]
    fn test_effective_default_cli_with_env_override() {
        let _guard = DEFAULT_CLI_ENV_LOCK.lock().unwrap();
        // When DEFAULT_CLI env var is set, it should override registry default_cli
        let f = write_temp(sample_registry_json());
        let reg = Registry::load(f.path()).unwrap();

        // Set env var to codex
        std::env::set_var(DEFAULT_CLI_ENV_VAR, "codex");
        assert_eq!(reg.effective_default_cli(), CliBackend::Codex);

        // Clean up
        std::env::remove_var(DEFAULT_CLI_ENV_VAR);
    }

    #[test]
    fn test_resolve_cli_backend_agent_specific() {
        // Agent-specific cli field should take highest priority
        let f = write_temp(sample_registry_with_codex());
        let reg = Registry::load(f.path()).unwrap();

        // nexus has cli: "codex" in registry
        assert_eq!(reg.resolve_cli_backend("nexus"), CliBackend::Codex);

        // sentinel has cli: "claude" in registry
        assert_eq!(reg.resolve_cli_backend("sentinel"), CliBackend::Claude);
    }

    #[test]
    fn test_resolve_cli_backend_env_override() {
        let _guard = DEFAULT_CLI_ENV_LOCK.lock().unwrap();
        // When agent has no explicit cli, DEFAULT_CLI env var should be used
        let json = r#"{
          "default_cli": "claude",
          "team": [
            { "id": "nexus", "cli": "", "active": true, "instances": 1 },
            { "id": "forge", "cli": "codex", "active": true, "instances": 1 }
          ]
        }"#;
        let f = write_temp(json);
        let reg = Registry::load(f.path()).unwrap();

        // Set env var to codex
        std::env::set_var(DEFAULT_CLI_ENV_VAR, "codex");

        // nexus has empty cli, should use env var (codex)
        assert_eq!(reg.resolve_cli_backend("nexus"), CliBackend::Codex);

        // forge has explicit cli: "codex", should still use that (highest priority)
        assert_eq!(reg.resolve_cli_backend("forge"), CliBackend::Codex);

        // Clean up
        std::env::remove_var(DEFAULT_CLI_ENV_VAR);
    }

    #[test]
    fn test_resolve_cli_backend_fallback_chain() {
        let _guard = DEFAULT_CLI_ENV_LOCK.lock().unwrap();
        // Test the full fallback chain: agent-specific > env var > registry default > hardcoded
        let json = r#"{
          "default_cli": "claude",
          "team": [
            { "id": "agent1", "cli": "codex", "active": true, "instances": 1 },
            { "id": "agent2", "cli": "", "active": true, "instances": 1 }
          ]
        }"#;
        let f = write_temp(json);
        let reg = Registry::load(f.path()).unwrap();

        // Case 1: agent-specific cli (highest priority)
        assert_eq!(reg.resolve_cli_backend("agent1"), CliBackend::Codex);

        // Case 2: no agent-specific, no env var -> use registry default
        std::env::remove_var(DEFAULT_CLI_ENV_VAR);
        assert_eq!(reg.resolve_cli_backend("agent2"), CliBackend::Claude);

        // Case 3: no agent-specific, env var set -> use env var
        std::env::set_var(DEFAULT_CLI_ENV_VAR, "codex");
        assert_eq!(reg.resolve_cli_backend("agent2"), CliBackend::Codex);

        // Clean up
        std::env::remove_var(DEFAULT_CLI_ENV_VAR);
    }

    #[test]
    fn test_resolve_cli_backend_with_instance_id() {
        // Test that instance IDs (e.g., "forge-1") are normalized to base ID
        let f = write_temp(sample_registry_with_codex());
        let reg = Registry::load(f.path()).unwrap();

        // forge has cli: "codex" in registry
        assert_eq!(reg.resolve_cli_backend("forge-1"), CliBackend::Codex);
        assert_eq!(reg.resolve_cli_backend("forge-2"), CliBackend::Codex);
    }

    fn fleet_sample() -> Registry {
        // Worker counts use the canonical max_instances field.
        let json = r#"{
          "default_cli": "claude",
          "team": [
            { "id": "nexus",    "active": true, "max_instances": 1 },
            { "id": "forge",    "active": true, "max_instances": 2, "skills": ["x"] },
            { "id": "sentinel", "active": true, "max_instances": 1, "skills": ["review"] },
            { "id": "vessel",   "active": true, "max_instances": 1 }
          ]
        }"#;
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn test_with_team_fleet_sets_both_roles() {
        let reg = fleet_sample();
        let fleet = reg.with_team_fleet(3);

        assert_eq!(fleet.get("forge").unwrap().effective_instances(), 3);
        assert_eq!(fleet.get("sentinel").unwrap().effective_instances(), 3);
        // Non-pair roles unchanged.
        assert_eq!(fleet.get("nexus").unwrap().effective_instances(), 1);
        assert_eq!(fleet.get("vessel").unwrap().effective_instances(), 1);
        // Unrelated fields preserved verbatim.
        assert_eq!(fleet.get("forge").unwrap().skills, vec!["x"]);
        assert_eq!(fleet.get("sentinel").unwrap().skills, vec!["review"]);
        // Original is untouched (immutable copy).
        assert_eq!(reg.get("forge").unwrap().effective_instances(), 2);
    }

    #[test]
    fn test_with_team_fleet_fleet3_slots() {
        let fleet = fleet_sample().with_team_fleet(3);
        assert_eq!(fleet.forge_slots(), vec!["forge-1", "forge-2", "forge-3"]);
        let sentinel_slots: Vec<_> = fleet
            .all_worker_slots()
            .into_iter()
            .filter(|s| s.starts_with("sentinel"))
            .collect();
        assert_eq!(
            sentinel_slots,
            vec!["sentinel-1", "sentinel-2", "sentinel-3"]
        );
    }

    #[test]
    fn test_with_team_fleet_fleet1() {
        let fleet = fleet_sample().with_team_fleet(1);
        assert_eq!(fleet.forge_slots(), vec!["forge-1"]);
        // sentinel with count 1 yields the bare "sentinel" slot
        let sentinel_slots: Vec<_> = fleet
            .all_worker_slots()
            .into_iter()
            .filter(|s| s.starts_with("sentinel"))
            .collect();
        assert_eq!(sentinel_slots, vec!["sentinel"]);
        assert_eq!(fleet.get("forge").unwrap().max_instances, 1);
        assert_eq!(fleet.get("sentinel").unwrap().max_instances, 1);
    }
}
