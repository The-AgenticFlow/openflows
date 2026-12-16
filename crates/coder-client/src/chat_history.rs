use super::CoderClient;
use crate::CoderHttpError;
use anyhow::{Context, Result};

impl CoderClient {
    /// Get recent messages from a Chat.
    /// GET /api/v2/chats/{chat_id}/messages?after_id={id}&limit={n}
    pub async fn get_chat_messages(
        &self,
        chat_id: &str,
        limit: u64,
    ) -> Result<Vec<crate::types::ChatMessage>> {
        self.get_chat_messages_after(chat_id, limit, None).await
    }

    /// Read a page after an opaque Coder message ID. `"0"` starts at the
    /// beginning, allowing uncertain sends to be reconciled beyond recent history.
    pub async fn get_chat_messages_after(
        &self,
        chat_id: &str,
        limit: u64,
        after_id: Option<&str>,
    ) -> Result<Vec<crate::types::ChatMessage>> {
        let mut path = format!("/api/v2/chats/{}/messages?limit={}", chat_id, limit);
        if let Some(after_id) = after_id {
            path.push_str("&after_id=");
            path.push_str(
                &url::form_urlencoded::byte_serialize(after_id.as_bytes()).collect::<String>(),
            );
        }
        let resp = self
            .authenticated_request(reqwest::Method::GET, &path)
            .send()
            .await
            .context("Failed to get chat messages")?;

        if resp.status().is_success() {
            let body: serde_json::Value = resp.json().await?;
            let mut messages: Vec<crate::types::ChatMessage> = body
                .get("messages")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            // Queued follow-ups are accepted deliveries too. Include them so
            // callers can reconcile an uncertain POST response before retrying
            // and avoid scheduling the same agent turn twice.
            if let Some(queued) = body
                .get("queued_messages")
                .and_then(|v| v.as_array())
                .filter(|_| after_id.is_none())
            {
                messages.extend(queued.iter().filter_map(|value| {
                    let mut message: crate::types::ChatMessage =
                        serde_json::from_value(value.clone()).ok()?;
                    message.role = "user".into();
                    Some(message)
                }));
            }
            Ok(messages)
        } else {
            Err(CoderHttpError {
                operation: "get chat messages",
                status: resp.status(),
            }
            .into())
        }
    }
}
