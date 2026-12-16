//! Typed client for the Manager runtime API.
//!
//! A hosted controller authenticates with a short-lived workspace runtime
//! credential.  It never receives a Coder user or operator credential.
//! Manager derives the organization, tenant, repository and workspace scope
//! from this credential on every request.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::Mutex;

/// What the Manager's credential broker is asked to issue a token for.
#[derive(Clone, Copy)]
enum BrokerPurpose {
    /// The controller's own REST calls (the `nexus` `api` profile).
    Api,
    /// The Vessel merge manager running inside the controller. The Manager
    /// issues it only to the `nexus` role, and it is the one profile with
    /// contents write.
    Merge,
}

impl BrokerPurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Merge => "merge",
        }
    }
}

/// Installation tokens last an hour, so rotate well inside that window.
const GITHUB_TOKEN_REFRESH: std::time::Duration = std::time::Duration::from_secs(8 * 60);
/// Wait before retrying when the broker could not issue a token.
const GITHUB_TOKEN_RETRY: std::time::Duration = std::time::Duration::from_secs(30);
/// Bound on one exchange, response body included. A Manager that accepts the
/// request and stops writing must not stall rotation, or the token runs out.
const GITHUB_TOKEN_EXCHANGE: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone)]
pub struct RuntimeControlClient {
    base_url: String,
    http: reqwest::Client,
    tokens: Arc<Mutex<RuntimeTokens>>,
}

#[derive(Clone)]
struct RuntimeTokens {
    access: String,
    refresh: String,
}

#[derive(Debug, Deserialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: String,
}

#[derive(Debug, Deserialize)]
struct GithubCredentialResponse {
    token: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkerRequestResponse {
    pub workspace_id: String,
    pub operation_id: String,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkerStatus {
    pub workspace_id: String,
    pub role: String,
    pub slot: Option<i32>,
    pub desired_state: String,
    pub observed_state: String,
    #[serde(default)]
    pub last_heartbeat_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Deserialize)]
pub struct RuntimeChatResponse {
    pub chat_id: String,
    pub workspace_id: String,
    // Older Manager versions did not return this field and had just delivered
    // the initial prompt. Defaulting to true avoids duplicating that prompt
    // during a rolling deployment; current Managers always return it.
    #[serde(default = "default_chat_created")]
    pub created: bool,
}

#[derive(Debug, Deserialize)]
pub struct HumanDecisionAdvice {
    pub id: uuid::Uuid,
    pub source: String,
    pub action_kind: String,
    pub action: String,
    pub rationale: String,
    pub artifact_key: String,
    pub source_version: i64,
    pub phase: String,
    pub revision: i64,
    pub review_round: i64,
    pub tested_head: Option<String>,
    pub pr_number: Option<i64>,
    #[serde(default)]
    pub managed_handoff: bool,
    #[serde(default)]
    pub legacy_answer_handoff: bool,
}

fn default_chat_created() -> bool {
    true
}

#[derive(Serialize)]
struct WorkerRequest<'a> {
    role: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    slot: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    a2a_pair_token: Option<&'a str>,
}

impl RuntimeControlClient {
    #[cfg(test)]
    pub(crate) fn for_test(base_url: String) -> Self {
        Self {
            base_url,
            http: reqwest::Client::new(),
            tokens: Arc::new(Mutex::new(RuntimeTokens {
                access: "test-access".into(),
                refresh: "test-refresh".into(),
            })),
        }
    }

    /// Build a client from the runtime registration result exported by the
    /// Nexus template.  These values exist only in the workspace process.
    pub fn from_env() -> Result<Option<Self>> {
        let base_url = match config::EnvConfig::runtime_manager_url() {
            Some(value) => value,
            None => return Ok(None),
        };
        let access = std::env::var("OF_RUNTIME_ACCESS_TOKEN")
            .context("OPENFLOWS_MANAGER_URL is set but OF_RUNTIME_ACCESS_TOKEN is missing")?;
        let refresh = std::env::var("OF_RUNTIME_REFRESH_TOKEN")
            .context("OPENFLOWS_MANAGER_URL is set but OF_RUNTIME_REFRESH_TOKEN is missing")?;
        if access.trim().is_empty() || refresh.trim().is_empty() {
            bail!("runtime credential values must not be empty");
        }
        Ok(Some(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            http: reqwest::Client::new(),
            tokens: Arc::new(Mutex::new(RuntimeTokens { access, refresh })),
        }))
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<(reqwest::RequestBuilder, String)> {
        let token = self.tokens.lock().await.access.clone();
        Ok((
            self.http
                .request(method, format!("{}{}", self.base_url, path))
                .bearer_auth(&token),
            token,
        ))
    }

    async fn refresh_if_needed(&self, rejected_access: &str) -> Result<()> {
        // A rotation spends a single-use refresh token, so once the request is
        // in flight the replacement pair must be stored even if the caller's
        // deadline cancels this future. Run the exchange in its own task and
        // only wait for it here.
        let tokens = self.tokens.clone();
        let http = self.http.clone();
        let base_url = self.base_url.clone();
        let rejected = rejected_access.to_owned();
        tokio::spawn(
            async move { rotate_runtime_tokens(&tokens, &http, &base_url, &rejected).await },
        )
        .await
        .context("runtime credential rotation task failed")?
    }

    async fn send_retrying_refresh(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
        idempotency_key: Option<&str>,
    ) -> Result<reqwest::Response> {
        for attempt in 0..2 {
            let (mut request, access) = self.request(method.clone(), path).await?;
            if let Some(value) = body.clone() {
                request = request.json(&value);
            }
            if let Some(key) = idempotency_key {
                request = request.header("Idempotency-Key", key);
            }
            let response = request.send().await.context("runtime API request failed")?;
            if response.status() != reqwest::StatusCode::UNAUTHORIZED || attempt == 1 {
                return Ok(response);
            }
            self.refresh_if_needed(&access).await?;
        }
        unreachable!()
    }

    pub async fn reconcile_human_action(&self, fact: serde_json::Value) -> Result<()> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                "/api/v1/runtime/human-actions/reconcile",
                Some(fact),
                None,
            )
            .await?;
        if !response.status().is_success() {
            bail!("human action reconciliation returned {}", response.status());
        }
        Ok(())
    }

    pub async fn human_decisions(&self, ticket_id: &str) -> Result<Vec<HumanDecisionAdvice>> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("ticket_id", ticket_id)
            .finish();
        let path = format!("/api/v1/runtime/human-actions/decisions?{query}");
        let response = self
            .send_retrying_refresh(reqwest::Method::GET, &path, None, None)
            .await?;
        if !response.status().is_success() {
            bail!("human decisions returned {}", response.status());
        }
        response
            .json()
            .await
            .context("invalid human decisions response")
    }

    pub async fn acknowledge_human_decisions(
        &self,
        ticket_id: &str,
        ids: &[uuid::Uuid],
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                "/api/v1/runtime/human-actions/decisions/acknowledge",
                Some(serde_json::json!({"ticket_id": ticket_id, "decision_ids": ids})),
                None,
            )
            .await?;
        if !response.status().is_success() {
            bail!(
                "human decision acknowledgment returned {}",
                response.status()
            );
        }
        Ok(())
    }

    pub async fn heartbeat(&self) -> Result<()> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                "/api/v1/runtime/heartbeat",
                None,
                None,
            )
            .await?;
        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            let code = body
                .pointer("/error/code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("NON_API_RESPONSE");
            let request_id = body
                .pointer("/error/request_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            bail!("runtime heartbeat failed with {status} ({code}, request_id={request_id})")
        }
    }

    /// Lease up to `max` ready backlog items, in rank order.
    pub async fn backlog_claim(&self, max: usize) -> Result<Vec<crate::backlog::ClaimedItem>> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                "/api/v1/runtime/backlog/claim",
                Some(serde_json::json!({ "max": max })),
                None,
            )
            .await?;
        let body: crate::backlog::ClaimResponse = backlog_response(response, "claim").await?;
        Ok(body.items)
    }

    /// Renew held backlog claims, report progress and apply releases.
    pub async fn backlog_sync(
        &self,
        request: &crate::backlog::SyncRequest,
    ) -> Result<crate::backlog::SyncResponse> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                "/api/v1/runtime/backlog/sync",
                Some(serde_json::to_value(request).context("encode backlog sync")?),
                None,
            )
            .await?;
        backlog_response(response, "sync").await
    }

    /// Obtain a repository-scoped installation token for Nexus REST calls.
    /// Manager derives the installation, repository, and permissions from the
    /// authenticated workspace; the controller supplies only the purpose.
    pub async fn github_api_token(&self) -> Result<String> {
        self.github_token_within(BrokerPurpose::Api, GITHUB_TOKEN_EXCHANGE)
            .await
    }

    /// The exchange bounded by `budget`, so a stalled broker cannot hold the
    /// caller (or the rotation loop) forever. Tests pass a short budget.
    async fn github_token_within(
        &self,
        purpose: BrokerPurpose,
        budget: std::time::Duration,
    ) -> Result<String> {
        tokio::time::timeout(budget, self.exchange_github_token(purpose))
            .await
            .with_context(|| format!("GitHub credential broker did not answer within {budget:?}"))?
    }

    async fn exchange_github_token(&self, purpose: BrokerPurpose) -> Result<String> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                "/api/v1/runtime/github-credentials",
                Some(serde_json::json!({ "purpose": purpose.as_str() })),
                None,
            )
            .await?;
        if !response.status().is_success() {
            bail!("GitHub credential broker returned {}", response.status());
        }
        let credential: GithubCredentialResponse = response
            .json()
            .await
            .context("invalid GitHub credential broker response")?;
        if credential.token.is_empty() {
            bail!("GitHub credential broker returned an empty token");
        }
        Ok(credential.token)
    }

    /// Fetch a brokered `merge` token and store it in `token`, the Vessel
    /// client's shared handle, which outlives one installation token. A failure
    /// leaves the current token in place.
    pub async fn refresh_vessel_token(&self, token: &github::SharedToken) -> Result<()> {
        let fresh = self
            .github_token_within(BrokerPurpose::Merge, GITHUB_TOKEN_EXCHANGE)
            .await?;
        token.set(fresh);
        Ok(())
    }

    /// Keep `token` current for as long as the controller runs. Uses the
    /// controller's own runtime session rather than keeping a second one.
    pub async fn keep_vessel_token_fresh(self, token: github::SharedToken) {
        loop {
            let wait = match self.refresh_vessel_token(&token).await {
                Ok(()) => GITHUB_TOKEN_REFRESH,
                Err(error) => {
                    tracing::warn!(%error, "GitHub token refresh failed; retrying");
                    GITHUB_TOKEN_RETRY
                }
            };
            tokio::time::sleep(wait).await;
        }
    }

    pub async fn request_worker(
        &self,
        role: &str,
        slot: Option<i32>,
        ticket_id: Option<&str>,
        branch: Option<&str>,
        a2a_pair_token: Option<&str>,
        idempotency_key: &str,
    ) -> Result<WorkerRequestResponse> {
        let body = serde_json::to_value(WorkerRequest {
            role,
            slot,
            ticket_id,
            branch,
            a2a_pair_token,
        })?;
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                "/api/v1/runtime/workspaces",
                Some(body),
                Some(idempotency_key),
            )
            .await?;
        if response.status().is_success() {
            response
                .json()
                .await
                .context("invalid worker request response")
        } else {
            bail!("worker request failed with {}", response.status())
        }
    }

    pub async fn worker_status(&self, workspace_id: &str) -> Result<WorkerStatus> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::GET,
                &format!("/api/v1/runtime/workspaces/{workspace_id}"),
                None,
                None,
            )
            .await?;
        if response.status().is_success() {
            response
                .json()
                .await
                .context("invalid worker status response")
        } else {
            bail!("worker status request failed with {}", response.status())
        }
    }

    /// Ask Manager to delete a hosted worker workspace. The identifier is the
    /// OpenFlows workspace id returned by `request_worker`, not a Coder id.
    pub async fn delete_worker(&self, workspace_id: &str, idempotency_key: &str) -> Result<()> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::DELETE,
                &format!("/api/v1/runtime/workspaces/{workspace_id}"),
                None,
                Some(idempotency_key),
            )
            .await?;
        if response.status().is_success() {
            Ok(())
        } else {
            bail!("worker delete request failed with {}", response.status())
        }
    }

    pub async fn create_chat(
        &self,
        workspace_id: &str,
        ticket_id: &str,
        prompt: &str,
    ) -> Result<RuntimeChatResponse> {
        let response = self.send_retrying_refresh(
            reqwest::Method::POST,
            "/api/v1/runtime/chats",
            Some(serde_json::json!({"workspace_id":workspace_id,"ticket_id":ticket_id,"prompt":prompt})),
            None,
        ).await?;
        if !response.status().is_success() {
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            let code = body
                .pointer("/error/code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("CODER_CHAT_UNAVAILABLE");
            bail!("managed chat creation failed with {status} ({code})");
        }
        response
            .json()
            .await
            .context("invalid runtime chat response")
    }

    /// Deliver a durable, idempotent follow-up to a Manager-owned Coder Chat.
    /// The message key is scoped to the chat, so controller retries cannot
    /// enqueue the same lifecycle transition or review round twice.
    pub async fn send_chat_message(
        &self,
        chat_id: &str,
        message_key: &str,
        prompt: &str,
    ) -> Result<()> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                &format!("/api/v1/runtime/chats/{chat_id}/messages"),
                Some(serde_json::json!({
                    "message_key": message_key,
                    "prompt": prompt,
                })),
                None,
            )
            .await?;
        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            let code = body
                .pointer("/error/code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("CODER_CHAT_UNAVAILABLE");
            bail!("managed chat message failed with {status} ({code})")
        }
    }

    pub async fn send_legacy_human_answer(
        &self,
        chat_id: &str,
        ticket_id: &str,
        decision_id: uuid::Uuid,
        prompt: &str,
    ) -> Result<()> {
        let response = self
            .send_retrying_refresh(
                reqwest::Method::POST,
                &format!("/api/v1/runtime/chats/{chat_id}/messages"),
                Some(serde_json::json!({
                    "message_key": format!("human-decision:{decision_id}"),
                    "prompt": prompt,
                    "ticket_id": ticket_id,
                    "role": "forge",
                })),
                None,
            )
            .await?;
        if !response.status().is_success() {
            bail!(
                "legacy human answer delivery returned {}",
                response.status()
            );
        }
        Ok(())
    }
}

/// Exchange the single-use runtime refresh token for a new pair and store it.
/// Split out so the rotation outlives a caller cancelled by its own deadline.
async fn rotate_runtime_tokens(
    tokens: &Mutex<RuntimeTokens>,
    http: &reqwest::Client,
    base_url: &str,
    rejected_access: &str,
) -> Result<()> {
    // Hold the lock across the exchange so a heartbeat and a broker request do
    // not consume the same single-use refresh token concurrently.
    let mut tokens = tokens.lock().await;
    if tokens.access != rejected_access {
        return Ok(());
    }
    let response = http
        .post(format!("{base_url}/api/v1/runtime/refresh"))
        .bearer_auth(&tokens.refresh)
        .send()
        .await
        .context("failed to refresh runtime credential")?;
    if !response.status().is_success() {
        bail!(
            "runtime credential refresh failed with {}",
            response.status()
        );
    }
    let refreshed: RefreshResponse = response
        .json()
        .await
        .context("invalid runtime refresh response")?;
    tokens.access = refreshed.access_token;
    tokens.refresh = refreshed.refresh_token;
    Ok(())
}

/// Decode a backlog API response. A Manager without the backlog API answers
/// 404; callers treat every error the same way and start no new work.
async fn backlog_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    what: &str,
) -> Result<T> {
    let status = response.status();
    if status.is_success() {
        return response
            .json()
            .await
            .with_context(|| format!("invalid backlog {what} response"));
    }
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    let code = body
        .pointer("/error/code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("NON_API_RESPONSE");
    bail!("backlog {what} failed with {status} ({code})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};

    #[tokio::test]
    async fn managed_chat_uses_runtime_credential_and_scoped_request() {
        let mut server = Server::new_async().await;
        let request = server
            .mock("POST", "/api/v1/runtime/chats")
            .match_header("authorization", "Bearer runtime-access")
            .match_body(Matcher::Json(serde_json::json!({
                "workspace_id":"worker-id", "ticket_id":"T-CI-001", "prompt":"Begin work"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"chat_id":"chat-id","workspace_id":"worker-id"}"#)
            .create_async()
            .await;
        let runtime = RuntimeControlClient {
            base_url: server.url(),
            http: reqwest::Client::new(),
            tokens: Arc::new(Mutex::new(RuntimeTokens {
                access: "runtime-access".into(),
                refresh: "runtime-refresh".into(),
            })),
        };
        let chat = runtime
            .create_chat("worker-id", "T-CI-001", "Begin work")
            .await
            .unwrap();
        assert_eq!(chat.chat_id, "chat-id");
        request.assert_async().await;
    }

    #[tokio::test]
    async fn managed_chat_follow_up_carries_durable_message_key() {
        let mut server = Server::new_async().await;
        let request = server
            .mock("POST", "/api/v1/runtime/chats/chat-id/messages")
            .match_header("authorization", "Bearer runtime-access")
            .match_body(Matcher::Json(serde_json::json!({
                "message_key":"sentinel:planning:1:1", "prompt":"Review revision one"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"queued":true,"duplicate":false}"#)
            .expect(1)
            .create_async()
            .await;
        let runtime = RuntimeControlClient {
            base_url: server.url(),
            http: reqwest::Client::new(),
            tokens: Arc::new(Mutex::new(RuntimeTokens {
                access: "runtime-access".into(),
                refresh: "runtime-refresh".into(),
            })),
        };

        runtime
            .send_chat_message("chat-id", "sentinel:planning:1:1", "Review revision one")
            .await
            .unwrap();
        request.assert_async().await;
    }

    #[tokio::test]
    async fn broker_api_token_uses_runtime_auth_and_api_purpose() {
        let mut server = Server::new_async().await;
        let exchange = server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .match_header("authorization", "Bearer runtime-access")
            .match_body(Matcher::JsonString(r#"{"purpose":"api"}"#.into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"token":"installation-token"}"#)
            .create_async()
            .await;
        let client = RuntimeControlClient {
            base_url: server.url(),
            http: reqwest::Client::new(),
            tokens: Arc::new(Mutex::new(RuntimeTokens {
                access: "runtime-access".into(),
                refresh: "runtime-refresh".into(),
            })),
        };

        assert_eq!(
            client.github_api_token().await.unwrap(),
            "installation-token"
        );
        exchange.assert_async().await;
    }

    #[tokio::test]
    async fn refresh_replaces_the_shared_token_and_a_failure_keeps_it() {
        let mut server = Server::new_async().await;
        let issued = server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .match_body(Matcher::JsonString(r#"{"purpose":"merge"}"#.into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"token":"fresh"}"#)
            .create_async()
            .await;
        let client = RuntimeControlClient::for_test(server.url());
        let seen = github::GithubRestClient::with_api_base("stale", server.url());
        let shared = seen.token_handle();
        let user = server
            .mock("GET", "/user")
            .match_header("authorization", "Bearer fresh")
            .with_body(r#"{"login":"app"}"#)
            .create_async()
            .await;

        client.refresh_vessel_token(&shared).await.unwrap();
        seen.get_authenticated_user_login().await.unwrap();
        issued.assert_async().await;
        user.assert_async().await;

        issued.remove_async().await;
        let refused = server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .with_status(500)
            .create_async()
            .await;
        assert!(client.refresh_vessel_token(&shared).await.is_err());
        refused.assert_async().await;
        let still = server
            .mock("GET", "/user")
            .match_header("authorization", "Bearer fresh")
            .with_body(r#"{"login":"app"}"#)
            .create_async()
            .await;
        seen.get_authenticated_user_login().await.unwrap();
        still.assert_async().await;
    }

    #[tokio::test]
    async fn a_broker_that_stops_writing_cannot_stall_the_exchange() {
        // Accept the credential request and never answer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        let stalled = RuntimeControlClient::for_test(format!("http://{address}"));

        let started = std::time::Instant::now();
        let error = stalled
            .github_token_within(BrokerPurpose::Api, std::time::Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("did not answer"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        // The retry against a healthy broker still issues a token.
        let mut server = Server::new_async().await;
        server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .with_body(r#"{"token":"fresh"}"#)
            .create_async()
            .await;
        let healthy = RuntimeControlClient::for_test(server.url());
        assert_eq!(healthy.github_api_token().await.unwrap(), "fresh");
    }

    #[tokio::test]
    async fn managed_worker_delete_uses_runtime_route_and_idempotency_key() {
        let mut server = Server::new_async().await;
        let request = server
            .mock("DELETE", "/api/v1/runtime/workspaces/worker-id")
            .match_header("authorization", "Bearer runtime-access")
            .match_header("idempotency-key", "runtime-delete:worker-id")
            .with_status(202)
            .create_async()
            .await;
        let runtime = RuntimeControlClient {
            base_url: server.url(),
            http: reqwest::Client::new(),
            tokens: Arc::new(Mutex::new(RuntimeTokens {
                access: "runtime-access".into(),
                refresh: "runtime-refresh".into(),
            })),
        };

        runtime
            .delete_worker("worker-id", "runtime-delete:worker-id")
            .await
            .unwrap();
        request.assert_async().await;
    }

    #[tokio::test]
    async fn a_cancelled_exchange_still_stores_the_rotated_session() {
        let mut server = Server::new_async().await;
        let rejected = server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .match_header("authorization", "Bearer test-access")
            .with_status(401)
            .expect(1)
            .create_async()
            .await;
        // The rotation commits, but its body arrives after the caller's deadline.
        let rotation = server
            .mock("POST", "/api/v1/runtime/refresh")
            .match_header("authorization", "Bearer test-refresh")
            .with_header("content-type", "application/json")
            .with_chunked_body(|writer| {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                writer.write_all(
                    br#"{"access_token":"rotated-access","refresh_token":"rotated-refresh"}"#,
                )
            })
            .expect(1)
            .create_async()
            .await;
        let heartbeat = server
            .mock("POST", "/api/v1/runtime/heartbeat")
            .match_header("authorization", "Bearer rotated-access")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let exchanged = server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .match_header("authorization", "Bearer rotated-access")
            .match_body(Matcher::JsonString(r#"{"purpose":"api"}"#.into()))
            .with_header("content-type", "application/json")
            .with_body(r#"{"token":"installation-token"}"#)
            .expect(1)
            .create_async()
            .await;

        let client = RuntimeControlClient::for_test(server.url());
        let error = client
            .github_token_within(BrokerPurpose::Api, std::time::Duration::from_millis(500))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("did not answer"), "{error}");

        // The rotation finished in its own task, so the same client works again.
        let mut healed = false;
        for _ in 0..40 {
            if client.heartbeat().await.is_ok() {
                healed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(healed, "the rotated session never became usable");
        assert_eq!(
            client.github_api_token().await.unwrap(),
            "installation-token"
        );

        rejected.assert_async().await;
        rotation.assert_async().await;
        heartbeat.assert_async().await;
        exchanged.assert_async().await;
    }

    #[tokio::test]
    async fn broker_and_heartbeat_share_rotated_runtime_session() {
        let mut server = Server::new_async().await;
        let expired = server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .match_header("authorization", "Bearer expired-access")
            .with_status(401)
            .expect(1)
            .create_async()
            .await;
        let refresh = server
            .mock("POST", "/api/v1/runtime/refresh")
            .match_header("authorization", "Bearer runtime-refresh")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"access_token":"new-access","refresh_token":"new-refresh"}"#)
            .expect(1)
            .create_async()
            .await;
        let exchange = server
            .mock("POST", "/api/v1/runtime/github-credentials")
            .match_header("authorization", "Bearer new-access")
            .match_body(Matcher::JsonString(r#"{"purpose":"api"}"#.into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"token":"installation-token"}"#)
            .expect(1)
            .create_async()
            .await;
        let heartbeat = server
            .mock("POST", "/api/v1/runtime/heartbeat")
            .match_header("authorization", "Bearer new-access")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let client = RuntimeControlClient {
            base_url: server.url(),
            http: reqwest::Client::new(),
            tokens: Arc::new(Mutex::new(RuntimeTokens {
                access: "expired-access".into(),
                refresh: "runtime-refresh".into(),
            })),
        };
        let heartbeat_client = client.clone();

        assert_eq!(
            client.github_api_token().await.unwrap(),
            "installation-token"
        );
        heartbeat_client.heartbeat().await.unwrap();
        expired.assert_async().await;
        refresh.assert_async().await;
        exchange.assert_async().await;
        heartbeat.assert_async().await;
    }
}
