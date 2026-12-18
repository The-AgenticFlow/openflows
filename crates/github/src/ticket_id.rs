//! Resolve the ticket a PR belongs to, from its title, body and branch.

use crate::rest::docs;

/// Resolve the ticket id for a PR.
///
/// An explicit ticket in the source branch wins over ids in the PR title or body.
/// If the branch has no ticket, explicit title/body ids win over issue references
/// such as `#12`.
pub(crate) fn extract_ticket_id(
    title: &str,
    body: &Option<String>,
    branch: &str,
) -> Option<String> {
    if let Some(ticket) = docs::docs_branch_ticket(branch) {
        return ticket;
    }

    // Bind PRs to their source ticket regardless of explicit IDs in PR text.
    if let Some(ticket) = explicit_ticket(branch) {
        return Some(ticket);
    }

    // A body such as "Closes #5" is considered only after explicit ticket IDs.
    let sources = [title, body.as_deref().unwrap_or(""), branch];
    for source in sources {
        if let Some(ticket) = explicit_ticket(source) {
            return Some(ticket);
        }
    }

    let issue = regex::Regex::new(r"#(\d+)").ok()?;
    for source in sources {
        if let Some(caps) = issue.captures(source) {
            return Some(format!("T-{}", &caps[1]));
        }
    }
    None
}

/// Match a complete `T-` id. The first segment must start uppercase or numeric so
/// prose such as "t-shirt" is not a ticket, while later segments may be lowercase
/// (`T-CI-beta`).
fn explicit_ticket(text: &str) -> Option<String> {
    let re = regex::Regex::new(r"\bT-[A-Z0-9][A-Za-z0-9-]*").ok()?;
    let found = re.find(text)?.as_str().trim_end_matches('-');
    Some(found.to_string())
}
