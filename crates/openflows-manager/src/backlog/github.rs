//! Read-only GitHub issue access for the backlog, isolated behind a testable trait.
//!
//! The backlog only ever *reads* issues: to list candidates a person can add,
//! and to check that an issue being added exists, is open and is not a pull
//! request. GitHub stays authoritative for issue content; nothing here writes.
//!
//! Hosted mode exchanges a short-lived installation token limited to the
//! tenant's one repository and `issues: read`, and revokes it after the call.
//! Connected-local mode has no App installation token in the Manager, so the
//! caller passes the signed-in local GitHub user token instead. Upstream error
//! bodies are never forwarded; failures map to stable codes.

use crate::connections::{AppSigner, GithubAppApi};
use crate::error::ManagerError;
use async_trait::async_trait;
use reqwest::StatusCode;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// The upper bound GitHub accepts for `per_page`.
pub const MAX_PER_PAGE: u32 = 100;

/// Which repository to read, and how to authenticate. Always resolved
/// server-side from the tenant row, never from caller input.
#[derive(Clone)]
pub struct RepoAccess {
    /// `owner/name`.
    pub full_name: String,
    pub installation_id: i64,
    pub repository_id: i64,
    /// Connected-local mode only: the local GitHub user token.
    pub user_token: Option<String>,
}

impl std::fmt::Debug for RepoAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoAccess")
            .field("full_name", &self.full_name)
            .field("installation_id", &self.installation_id)
            .field("repository_id", &self.repository_id)
            .field(
                "user_token",
                &self.user_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// One GitHub issue as the backlog needs it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GithubIssue {
    pub number: i32,
    pub title: String,
    pub html_url: String,
    /// `open` or `closed`.
    pub state: String,
    pub is_pull_request: bool,
    pub labels: Vec<String>,
}

#[async_trait]
pub trait IssueSource: Send + Sync {
    /// One page (1-based) of open issues and pull requests, newest first.
    /// Callers filter out pull requests.
    async fn open_issues(
        &self,
        access: &RepoAccess,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<GithubIssue>, ManagerError>;

    /// One issue by number; `None` when GitHub reports it missing.
    async fn issue(
        &self,
        access: &RepoAccess,
        number: i32,
    ) -> Result<Option<GithubIssue>, ManagerError>;
}

/// The real GitHub-backed issue source.
pub struct RealIssueSource {
    app_api: Arc<dyn GithubAppApi>,
    signer: Arc<dyn AppSigner>,
    client: reqwest::Client,
    api_base: String,
}

impl RealIssueSource {
    pub fn new(
        app_api: Arc<dyn GithubAppApi>,
        signer: Arc<dyn AppSigner>,
        api_base: String,
    ) -> Self {
        RealIssueSource {
            app_api,
            signer,
            client: reqwest::Client::builder()
                .user_agent("openflows-manager")
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("failed to build http client"),
            api_base,
        }
    }

    /// Run `f` with a token that can read the repository's issues. An exchanged
    /// installation token is revoked afterwards (best effort) so no read token
    /// outlives the request.
    async fn with_token<T, F, Fut>(&self, access: &RepoAccess, f: F) -> Result<T, ManagerError>
    where
        F: FnOnce(String) -> Fut + Send,
        Fut: std::future::Future<Output = Result<T, ManagerError>> + Send,
        T: Send,
    {
        if let Some(token) = &access.user_token {
            return f(token.clone()).await;
        }
        let jwt = self.signer.sign().await?;
        let permissions = BTreeMap::from([("issues".to_string(), "read".to_string())]);
        let token = self
            .app_api
            .exchange_installation_token(
                &jwt,
                access.installation_id,
                &[access.repository_id],
                &permissions,
            )
            .await?;
        let result = f(token.token.clone()).await;
        if self
            .app_api
            .revoke_installation_token(&jwt, access.installation_id, &token.token)
            .await
            .is_err()
        {
            tracing::warn!("backlog issue-read token cleanup failed; token expires on its own");
        }
        result
    }

    async fn get(
        &self,
        url: String,
        token: String,
    ) -> Result<Option<serde_json::Value>, ManagerError> {
        let resp = self
            .client
            .get(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|_| unavailable())?;
        match resp.status() {
            s if s.is_success() => resp.json().await.map(Some).map_err(|_| unavailable()),
            StatusCode::NOT_FOUND | StatusCode::GONE => Ok(None),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::FORBIDDEN => Err(ManagerError::api(
                "GITHUB_UNAVAILABLE",
                "GitHub refused or rate-limited the request",
            )
            .retryable(true)),
            _ => Err(unavailable()),
        }
    }

    fn repo_url(&self, access: &RepoAccess, rest: &str) -> String {
        format!(
            "{}/repos/{}{}",
            self.api_base.trim_end_matches('/'),
            access.full_name,
            rest
        )
    }
}

fn unavailable() -> ManagerError {
    ManagerError::api("GITHUB_UNAVAILABLE", "GitHub could not be reached").retryable(true)
}

/// Parse one GitHub REST issue object; `None` when it lacks required fields.
pub fn parse_issue(value: &serde_json::Value) -> Option<GithubIssue> {
    let number = i32::try_from(value.get("number")?.as_i64()?).ok()?;
    Some(GithubIssue {
        number,
        title: value.get("title")?.as_str()?.chars().take(512).collect(),
        html_url: value.get("html_url")?.as_str()?.to_string(),
        state: value.get("state")?.as_str()?.to_string(),
        is_pull_request: value.get("pull_request").is_some_and(|v| !v.is_null()),
        labels: value
            .get("labels")
            .and_then(|l| l.as_array())
            .map(|labels| {
                labels
                    .iter()
                    .filter_map(|l| l.get("name").and_then(|n| n.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

#[async_trait]
impl IssueSource for RealIssueSource {
    async fn open_issues(
        &self,
        access: &RepoAccess,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<GithubIssue>, ManagerError> {
        let url = self.repo_url(
            access,
            &format!(
                "/issues?state=open&sort=created&direction=desc&per_page={}&page={}",
                per_page.clamp(1, MAX_PER_PAGE),
                page.max(1)
            ),
        );
        self.with_token(access, |token| async move {
            let body = self.get(url, token).await?.ok_or_else(|| {
                ManagerError::api(
                    "REPOSITORY_UNAVAILABLE",
                    "the tenant repository is not accessible",
                )
            })?;
            let items = body.as_array().ok_or_else(unavailable)?;
            Ok(items.iter().filter_map(parse_issue).collect())
        })
        .await
    }

    async fn issue(
        &self,
        access: &RepoAccess,
        number: i32,
    ) -> Result<Option<GithubIssue>, ManagerError> {
        let url = self.repo_url(access, &format!("/issues/{number}"));
        self.with_token(access, |token| async move {
            Ok(self.get(url, token).await?.as_ref().and_then(parse_issue))
        })
        .await
    }
}

/// An in-memory issue source for tests and fixtures.
#[derive(Default)]
pub struct FixtureIssueSource {
    pub issues: std::sync::Mutex<Vec<GithubIssue>>,
    /// When set, every call fails with `GITHUB_UNAVAILABLE`.
    pub unavailable: std::sync::atomic::AtomicBool,
}

impl FixtureIssueSource {
    pub fn with_issues(issues: Vec<GithubIssue>) -> Self {
        FixtureIssueSource {
            issues: std::sync::Mutex::new(issues),
            ..Default::default()
        }
    }

    fn check(&self) -> Result<(), ManagerError> {
        if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
            Err(unavailable())
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl IssueSource for FixtureIssueSource {
    async fn open_issues(
        &self,
        _access: &RepoAccess,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<GithubIssue>, ManagerError> {
        self.check()?;
        let per_page = per_page.clamp(1, MAX_PER_PAGE) as usize;
        let skip = (page.max(1) as usize - 1) * per_page;
        Ok(self
            .issues
            .lock()
            .expect("fixture lock")
            .iter()
            .filter(|i| i.state == "open")
            .skip(skip)
            .take(per_page)
            .cloned()
            .collect())
    }

    async fn issue(
        &self,
        _access: &RepoAccess,
        number: i32,
    ) -> Result<Option<GithubIssue>, ManagerError> {
        self.check()?;
        Ok(self
            .issues
            .lock()
            .expect("fixture lock")
            .iter()
            .find(|i| i.number == number)
            .cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_issue;

    #[test]
    fn parses_issues_and_flags_pull_requests() {
        let issue = parse_issue(&serde_json::json!({
            "number": 7, "title": "Fix login", "state": "open",
            "html_url": "https://github.com/acme/app/issues/7",
            "labels": [{"name": "bug"}, {"name": "p1"}]
        }))
        .unwrap();
        assert_eq!(issue.number, 7);
        assert!(!issue.is_pull_request);
        assert_eq!(issue.labels, vec!["bug", "p1"]);

        let pr = parse_issue(&serde_json::json!({
            "number": 8, "title": "PR", "state": "open",
            "html_url": "https://github.com/acme/app/pull/8",
            "pull_request": {"url": "x"}
        }))
        .unwrap();
        assert!(pr.is_pull_request);
    }

    #[test]
    fn rejects_issues_missing_required_fields() {
        assert!(parse_issue(&serde_json::json!({"title": "no number"})).is_none());
    }
}
