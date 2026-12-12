//! Rework directive helpers for VESSEL: the `/ci_fix` text and the backlog
//! check that keeps paused or archived tickets from getting new rework.

use pocketflow_core::SharedStore;

/// Whether the tenant backlog still allows new rework work on this ticket.
/// A ticket paused or archived since the last NEXUS gate pass must not get a
/// fresh `/ci_fix` or `/address_review`. With no stored gate result (runs
/// that never gated), nothing is withheld.
pub(super) async fn backlog_allows_rework(store: &SharedStore, ticket_id: &str) -> bool {
    if ticket_id.starts_with("T-CI-") {
        return true;
    }
    match store.get_typed::<Vec<String>>("backlog_eligible").await {
        Some(ids) => ids.iter().any(|id| id == ticket_id),
        None => true,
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
