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

    /// Follow GitHub's `Link: <…>; rel="next"` pagination and collect every
    /// page into a single `Vec<T>`. Stops after 10 pages (1 000 items at
    /// per_page=100) to bound the request count.
    async fn get_json_paginated<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<Vec<T>> {
        const MAX_PAGES: usize = 10;
        let mut all = Vec::new();
        let mut next_url = Some(url.to_string());
        for _ in 0..MAX_PAGES {
            let Some(page_url) = next_url.take() else {
                break;
            };
            debug!(url = %page_url, "GitHub API GET (paginated)");
            let resp = self.send_with_retry(|| self.build_get(&page_url)).await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!("GitHub API error {}: {}", status, body);
            }
            next_url = resp
                .headers()
                .get("link")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_next_link);
            let page: Vec<T> = resp
                .json()
                .await
                .with_context(|| format!("Failed to parse GitHub response from {}", page_url))?;
            if page.is_empty() {
                break;
            }
            all.extend(page);
        }
        Ok(all)
    }
}

/// Extract the `rel="next"` URL from a GitHub `Link` header.
fn parse_next_link(header: &str) -> Option<String> {
    for part in header.split(',') {
        let part = part.trim();
        if part.ends_with("rel=\"next\"") {
            if let (Some(start), Some(end)) = (part.find('<'), part.find('>')) {
                let url = &part[start + 1..end];
                if url.starts_with("https://") {
                    return Some(url.to_string());
                }
            }
        }
    }
    None
}
