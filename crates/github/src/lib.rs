// crates/github/src/lib.rs
//
// github crate — REST API client for GitHub.
// - REST: Direct API calls (used by Nexus for issue/PR sync and by VESSEL).

pub mod rest;
mod ticket_id;
mod token;

#[cfg(test)]
mod ticket_id_tests;

pub use rest::{
    effective_review_state, latest_review_per_user, CheckAnnotationDetail, CiFailureDetail,
    FailedCheck, GitHubIssueResponse, GitHubLabel, GithubRestClient, PrReview, PrReviewState,
    ReviewComment, ReviewCommentInput,
};
pub use token::SharedToken;
