//! Resolve the ticket a PR belongs to, from its title, body and branch.

use crate::rest::docs;

/// Resolve the ticket id for a PR.
///
/// An explicit `T-...` anywhere wins over an issue reference (`#12`), because the
/// explicit id is what the tenant wrote. Explicit ids are searched in all sources
/// before any `#N` fallback, so a branch such as `forge/T-123` beats `Closes #5`.
pub(crate) fn extract_ticket_id(
    title: &str,
    body: &Option<String>,
    branch: &str,
) -> Option<String> {
    if let Some(ticket) = docs::docs_branch_ticket(branch) {
        return ticket;
    }

    // Explicit ids are searched in every source before `#N` is considered, so a
    // body such as "Closes #5" never beats the branch's `T-123`.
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
