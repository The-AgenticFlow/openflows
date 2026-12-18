//! Ticket-id matching for PRs, kept out of `rest.rs` to respect its line cap.

use crate::ticket_id::extract_ticket_id;

#[test]
fn binds_ticket_ids_with_non_numeric_segments() {
    assert_eq!(
        extract_ticket_id("ci: add workflow", &None, "forge/T-CI-001").as_deref(),
        Some("T-CI-001")
    );
    assert_eq!(
        extract_ticket_id(
            "ci: add workflow",
            &Some("per ticket T-CI-001".to_string()),
            "main"
        )
        .as_deref(),
        Some("T-CI-001")
    );
}

#[test]
fn keeps_numeric_ids_and_issue_refs_working() {
    assert_eq!(
        extract_ticket_id("chore: x", &None, "forge/T-123").as_deref(),
        Some("T-123")
    );
    assert_eq!(
        extract_ticket_id("fix: x", &Some("Closes #5".to_string()), "main").as_deref(),
        Some("T-5")
    );
}

#[test]
fn explicit_ticket_in_the_branch_beats_conflicting_pr_text() {
    assert_eq!(
        extract_ticket_id(
            "fix: follow-up to T-12",
            &Some("T-009 now emits Closes #9".to_string()),
            "forge/T-691"
        )
        .as_deref(),
        Some("T-691")
    );
}

#[test]
fn explicit_ticket_in_the_branch_beats_an_issue_reference() {
    assert_eq!(
        extract_ticket_id("fix: x", &Some("Closes #5".to_string()), "forge/T-123").as_deref(),
        Some("T-123")
    );
    assert_eq!(
        extract_ticket_id(
            "fix: x",
            &Some("Closes #5, also T-CI-001".to_string()),
            "main"
        )
        .as_deref(),
        Some("T-CI-001")
    );
}

#[test]
fn a_mixed_case_segment_is_not_truncated() {
    assert_eq!(
        extract_ticket_id("ci: x", &None, "forge/T-CI-beta").as_deref(),
        Some("T-CI-beta")
    );
    assert_eq!(
        extract_ticket_id("ci: x", &Some("see T-CI-beta now".to_string()), "main").as_deref(),
        Some("T-CI-beta")
    );
}

#[test]
fn ignores_prose_that_is_not_a_ticket() {
    assert_eq!(
        extract_ticket_id("docs: t-shirt sizes", &None, "main"),
        None
    );
    assert_eq!(
        extract_ticket_id("docs: no id here", &Some("nothing".into()), "main"),
        None
    );
}
