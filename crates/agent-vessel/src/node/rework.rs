//! Rework directive helpers for VESSEL: the `/ci_fix` text and the backlog
//! check that keeps paused or archived tickets from getting new rework.

use pocketflow_core::SharedStore;

/// The backlog's eligible tickets as of the last NEXUS gate pass. A ticket
/// paused or archived since must not get a fresh `/ci_fix` or
/// `/address_review`. Loaded once per `post()` so the large future gains one
/// await rather than one per outcome. With no stored result (runs that never
/// gated), nothing is withheld.
pub(super) struct ReworkGate(Option<Vec<String>>);

impl ReworkGate {
    pub(super) async fn load(store: &SharedStore) -> Self {
        Self(store.get_typed("backlog_eligible").await)
    }

    pub(super) fn allows(&self, ticket_id: &str) -> bool {
        ticket_id.starts_with("T-CI-")
            || self
                .0
                .as_ref()
                .is_none_or(|ids| ids.iter().any(|id| id == ticket_id))
    }
}

/// Build the lightweight `/ci_fix` chat directive for FORGE.
///
/// This is a **pointer**, not a dump of the whole CI output: it names the PR, the
/// ticket, the branch, the failure reason, and the failed check names + `path:line`
/// annotations so FORGE can reproduce and fix in its existing workspace. FORGE is
/// instructed to reuse its existing workspace/branch (via the `/ci_fix` command and
/// `forge-ci-fix` skill) rather than start from scratch.
pub(super) fn build_ci_fix_directive(
    pr_number: u64,
    ticket_id: &str,
    head_branch: &str,
    reason: &str,
    failure_detail: Option<&github::CiFailureDetail>,
) -> String {
    let mut out = String::from("/ci_fix\n");
    out.push_str("state: ci_failed\n");
    out.push_str(&format!("pr: {}\n", pr_number));
    out.push_str(&format!("ticket: {}\n", ticket_id));
    if !head_branch.is_empty() {
        out.push_str(&format!("branch: {}\n", head_branch));
    }
    if !reason.trim().is_empty() {
        out.push_str(&format!("reason: {}\n", reason.trim()));
    }

    if let Some(detail) = failure_detail {
        let check_names = detail.failed_check_names();
        if !check_names.is_empty() {
            out.push_str("checks:\n");
            for name in check_names {
                out.push_str(&format!("- {}\n", name));
            }
        }
        if !detail.annotations.is_empty() {
            out.push_str("annotations:\n");
            for a in &detail.annotations {
                out.push_str(&format!(
                    "- **{}** `{}:{}` {}\n",
                    a.check_name, a.path, a.start_line, a.message
                ));
            }
        }
    }

    out.push_str(
        "\nReuse your existing workspace and branch (you already have this PR checked \
         out). Match the failed checks to .github/workflows/, reproduce and fix ALL \
         errors locally, push, then re-run: openflows-harness status set testing",
    );
    out
}

/// Run an async test body on a roomier stack than the 2 MiB test-thread
/// default: the `post()` future is large and sits near that limit.
#[cfg(test)]
pub(super) fn on_large_stack<F, Fut>(body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(body())
        })
        .unwrap()
        .join()
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::VesselNode;
    use crate::types::{VesselConfig, VesselOutcome};
    use pocketflow_core::Node;
    use serde_json::json;

    /// A failing PR on a ticket that left the backlog must not start any
    /// rework: no retry counted, and the PR stays pending for later.
    #[test]
    fn paused_ticket_with_failing_pr_gets_no_rework_attempt() {
        on_large_stack(|| async {
            let store = SharedStore::new_in_memory();
            store.set("backlog_eligible", json!(["T-7"])).await;
            let pending = json!([{"number": 42, "ticket_id": "T-42", "head_branch": "forge-1/T-42", "worker_id": "forge-1"}]);
            store.set(config::KEY_PENDING_PRS, pending.clone()).await;
            let node = VesselNode::new(VesselConfig::default());
            let result = json!({
                "outcomes": [VesselOutcome::CiFailed {
                    ticket_id: Some("T-42".to_string()),
                    pr_number: 42,
                    reason: "Tests failed".to_string(),
                    failure_detail: None,
                }],
                "has_work": true,
            });
            node.post(&store, result).await.unwrap();

            assert_eq!(store.get("_ci_fix_attempts_42").await, None);
            assert_eq!(store.get(config::KEY_PENDING_PRS).await, Some(pending));
        });
    }

    #[tokio::test]
    async fn gate_exempts_synthetic_ci_tickets_and_ungated_runs() {
        let store = SharedStore::new_in_memory();
        assert!(ReworkGate::load(&store).await.allows("T-42"));
        store.set("backlog_eligible", json!(["T-1"])).await;
        let gate = ReworkGate::load(&store).await;
        assert!(gate.allows("T-1") && !gate.allows("T-42") && gate.allows("T-CI-001"));
    }
}
