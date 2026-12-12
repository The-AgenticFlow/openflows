//! GitHub issue lookups: the open issues NEXUS sees each pass, the subset a
//! person opted in with a label (runs without a Manager), and one issue by
//! number for a claimed backlog item outside the first page.

use super::*;

#[derive(Debug, Deserialize)]
pub struct GitHubIssueResponse {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub html_url: String,
    pub pull_request: Option<serde_json::Value>,
    /// `open` or `closed`; absent in some fixtures.
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub labels: Vec<GitHubLabel>,
}

#[derive(Debug, Deserialize)]
pub struct GitHubLabel {
    pub name: String,
}

impl GithubRestClient {
    pub async fn list_open_issues(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<GitHubIssueResponse>> {
        let url = format!(
            "{}/repos/{}/{}/issues?state=open&per_page=100",
            self.api_base, owner, repo
        );
        self.get_json(&url).await
    }

    /// Open issues (and pull requests) carrying `label`, following pagination.
    pub async fn list_open_issues_labeled(
        &self,
        owner: &str,
        repo: &str,
        label: &str,
    ) -> Result<Vec<GitHubIssueResponse>> {
        let url = reqwest::Url::parse_with_params(
            &format!("{}/repos/{}/{}/issues", self.api_base, owner, repo),
            &[("state", "open"), ("labels", label), ("per_page", "100")],
        )
        .context("invalid GitHub issues URL")?;
        self.get_json_paginated(url.as_str()).await
    }

    /// One issue (or pull request) by number. `None` when GitHub reports it
    /// missing or gone (deleted, transferred, or no longer visible).
    pub async fn get_issue(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<Option<GitHubIssueResponse>> {
        let url = format!(
            "{}/repos/{}/{}/issues/{}",
            self.api_base, owner, repo, number
        );
        let resp = self.send_with_retry(|| self.build_get(&url)).await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
            return Ok(None);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub API error {}: {}", status, body);
        }
        resp.json()
            .await
            .map(Some)
            .with_context(|| format!("Failed to parse GitHub response from {}", url))
    }
}
