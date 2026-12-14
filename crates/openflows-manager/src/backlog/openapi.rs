//! OpenAPI documentation for the tenant backlog routes.
//!
//! `crate::openapi` builds the spec from the shared route table and asks this
//! module for the backlog's request/response schemas, which routes need an
//! `Idempotency-Key`, and the component schemas themselves.

use crate::openapi::nullable_string;
use utoipa::openapi::schema::{ArrayBuilder, ComponentsBuilder, SchemaType};
use utoipa::openapi::{ObjectBuilder, Ref, Type};

const BACKLOG: &str = "/api/v1/organizations/{org}/tenants/{tenant}/backlog";
const BACKLOG_ITEM: &str = "/api/v1/organizations/{org}/tenants/{tenant}/backlog/{item}";
const CANDIDATES: &str = "/api/v1/organizations/{org}/tenants/{tenant}/backlog/candidates";
const CLAIM: &str = "/api/v1/runtime/backlog/claim";
const SYNC: &str = "/api/v1/runtime/backlog/sync";

/// The request-body component schema for a backlog operation, if any.
pub(crate) fn request_body_schema(path: &str, method: &str) -> Option<&'static str> {
    match (method, path) {
        ("POST", BACKLOG) => Some("AddBacklogItemRequest"),
        ("PATCH", BACKLOG_ITEM) => Some("UpdateBacklogItemRequest"),
        ("POST", CLAIM) => Some("BacklogClaimRequest"),
        ("POST", SYNC) => Some("BacklogSyncRequest"),
        _ => None,
    }
}

/// The success-response component schema for a backlog operation, if any.
pub(crate) fn response_schema(path: &str, method: &str) -> Option<&'static str> {
    match (method, path) {
        ("GET", BACKLOG) => Some("BacklogList"),
        ("POST", BACKLOG) | ("PATCH", BACKLOG_ITEM) | ("DELETE", BACKLOG_ITEM) => {
            Some("BacklogItem")
        }
        ("GET", CANDIDATES) => Some("BacklogCandidatePage"),
        ("POST", CLAIM) => Some("BacklogClaimResponse"),
        ("POST", SYNC) => Some("BacklogSyncResponse"),
        _ => None,
    }
}

/// Backlog writes made by people carry an `Idempotency-Key`.
pub(crate) fn requires_idempotency_key(path: &str, method: &str) -> bool {
    matches!(
        (method, path),
        ("POST", BACKLOG) | ("PATCH", BACKLOG_ITEM) | ("DELETE", BACKLOG_ITEM)
    )
}

/// A components builder pre-loaded with the backlog schemas.
pub(crate) fn components() -> ComponentsBuilder {
    ComponentsBuilder::new()
        .schema("BacklogItem", backlog_item_schema())
        .schema("BacklogList", backlog_list_schema())
        .schema("BacklogCandidatePage", backlog_candidates_schema())
        .schema("AddBacklogItemRequest", add_backlog_item_schema())
        .schema("UpdateBacklogItemRequest", update_backlog_item_schema())
        .schema("BacklogClaimRequest", backlog_claim_request_schema())
        .schema("BacklogClaimResponse", backlog_claim_response_schema())
        .schema("BacklogSyncRequest", backlog_sync_request_schema())
        .schema("BacklogSyncResponse", backlog_sync_response_schema())
}

fn backlog_item_schema() -> ObjectBuilder {
    let string = || ObjectBuilder::new().schema_type(Type::String);
    let integer = || ObjectBuilder::new().schema_type(Type::Integer);
    let nullable_integer =
        || ObjectBuilder::new().schema_type(SchemaType::Array(vec![Type::Integer, Type::Null]));
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .description(Some(
            "A tenant backlog item. `title` is a display cache; GitHub is authoritative for issue and pull-request state.",
        ))
        .property("id", string())
        .property("tenant_id", string())
        .property("issue_number", integer())
        .property("issue_url", string())
        .property("title", string())
        .property(
            "readiness",
            string().description(Some("`ready` (claimable) or `paused`")),
        )
        .property("rank", integer().description(Some("Lower ranks are claimed first")))
        .property("archived_at", nullable_string())
        .property(
            "progress",
            string().description(Some(
                "queued, claimed, in_progress, in_review, needs_input, failed, done or closed_upstream",
            )),
        )
        .property("phase", nullable_string())
        .property("blocked_reason", nullable_string())
        .property("ticket_id", nullable_string())
        .property("active_role", nullable_string())
        .property("pr_number", nullable_integer())
        .property("pr_state", nullable_string())
        .property("issue_state", nullable_string())
        .property("claim_expires_at", nullable_string())
        .property(
            "stale",
            ObjectBuilder::new()
                .schema_type(Type::Boolean)
                .description(Some("A controller held the item and stopped renewing its claim")),
        )
        .property(
            "version",
            integer().description(Some("Send back on PATCH; changes only with human edits")),
        )
        .property("last_runtime_report_at", nullable_string())
        .property("created_at", string())
        .property("updated_at", string())
        .required("id")
        .required("issue_number")
        .required("readiness")
        .required("progress")
        .required("version")
}

fn backlog_list_schema() -> ObjectBuilder {
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property(
            "items",
            ArrayBuilder::new().items(Ref::from_schema_name("BacklogItem")),
        )
        .property(
            "enforced",
            ObjectBuilder::new()
                .schema_type(Type::Boolean)
                .description(Some("False until the tenant runtime enforces the backlog")),
        )
        .property(
            "tenant_state",
            ObjectBuilder::new().schema_type(Type::String),
        )
        .required("items")
        .required("enforced")
}

fn backlog_candidates_schema() -> ObjectBuilder {
    let candidate = ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("number", ObjectBuilder::new().schema_type(Type::Integer))
        .property("title", ObjectBuilder::new().schema_type(Type::String))
        .property("html_url", ObjectBuilder::new().schema_type(Type::String))
        .property(
            "labels",
            ArrayBuilder::new().items(ObjectBuilder::new().schema_type(Type::String)),
        )
        .property(
            "in_backlog",
            ObjectBuilder::new().schema_type(Type::Boolean),
        );
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("items", ArrayBuilder::new().items(candidate))
        .property(
            "next_page",
            ObjectBuilder::new().schema_type(SchemaType::Array(vec![Type::Integer, Type::Null])),
        )
        .required("items")
}

fn add_backlog_item_schema() -> ObjectBuilder {
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property(
            "issue_number",
            ObjectBuilder::new().schema_type(Type::Integer),
        )
        .property(
            "ready",
            ObjectBuilder::new()
                .schema_type(Type::Boolean)
                .description(Some(
                    "Make the item claimable now. Defaults to false (paused).",
                )),
        )
        .property(
            "position",
            ObjectBuilder::new()
                .schema_type(Type::String)
                .description(Some("`top` or `bottom` (default)")),
        )
        .required("issue_number")
}

fn update_backlog_item_schema() -> ObjectBuilder {
    let string = || ObjectBuilder::new().schema_type(Type::String);
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("version", ObjectBuilder::new().schema_type(Type::Integer))
        .property("readiness", string())
        .property(
            "move",
            ObjectBuilder::new()
                .schema_type(Type::Object)
                .description(Some("Exactly one of `before` or `after` (an item id)"))
                .property("before", string())
                .property("after", string()),
        )
        .property(
            "requeue",
            ObjectBuilder::new()
                .schema_type(Type::Boolean)
                .description(Some("Return a failed or closed item to the queue")),
        )
        .required("version")
}

fn backlog_claim_request_schema() -> ObjectBuilder {
    ObjectBuilder::new().schema_type(Type::Object).property(
        "max",
        ObjectBuilder::new()
            .schema_type(Type::Integer)
            .description(Some("Items to claim, 1-10. Defaults to 1.")),
    )
}

fn backlog_claim_response_schema() -> ObjectBuilder {
    let string = || ObjectBuilder::new().schema_type(Type::String);
    let item = ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("item_id", string())
        .property(
            "issue_number",
            ObjectBuilder::new().schema_type(Type::Integer),
        )
        .property("issue_url", string())
        .property("title", string())
        .property("rank", ObjectBuilder::new().schema_type(Type::Integer))
        .property("claim_token", string())
        .property("claim_expires_at", string());
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("items", ArrayBuilder::new().items(item))
        .required("items")
}

fn backlog_sync_request_schema() -> ObjectBuilder {
    let string = || ObjectBuilder::new().schema_type(Type::String);
    let boolean = || ObjectBuilder::new().schema_type(Type::Boolean);
    let report = ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("progress", string())
        .property("phase", nullable_string())
        .property("blocked_reason", nullable_string())
        .property("active_role", nullable_string())
        .property(
            "pr_number",
            ObjectBuilder::new().schema_type(SchemaType::Array(vec![Type::Integer, Type::Null])),
        )
        .property("pr_state", nullable_string())
        .property("issue_state", nullable_string())
        .property("title", nullable_string())
        .required("progress");
    let ticket = ObjectBuilder::new()
        .schema_type(Type::Object)
        .property(
            "issue_number",
            ObjectBuilder::new().schema_type(Type::Integer),
        )
        .property("ticket_id", string())
        .property("issue_url", string())
        .property("claim_token", nullable_string())
        .property("in_flight", boolean())
        .property("release", boolean())
        .property("report", report)
        .required("issue_number")
        .required("ticket_id")
        .required("issue_url");
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("tickets", ArrayBuilder::new().items(ticket))
        .property(
            "complete",
            boolean().description(Some("`tickets` lists everything the controller holds")),
        )
        .property(
            "earlier",
            ArrayBuilder::new()
                .items(ObjectBuilder::new().schema_type(Type::Integer))
                .description(Some(
                    "issue numbers sent in earlier batches of the same snapshot",
                )),
        )
        .required("tickets")
}

fn backlog_sync_response_schema() -> ObjectBuilder {
    let string = || ObjectBuilder::new().schema_type(Type::String);
    let item = ObjectBuilder::new()
        .schema_type(Type::Object)
        .property(
            "issue_number",
            ObjectBuilder::new().schema_type(Type::Integer),
        )
        .property("item_id", nullable_string())
        .property(
            "status",
            string().description(Some("held, released, claim_lost or not_in_backlog")),
        )
        .property("claim_token", nullable_string())
        .property("readiness", nullable_string())
        .property("archived", ObjectBuilder::new().schema_type(Type::Boolean));
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("enforced", ObjectBuilder::new().schema_type(Type::Boolean))
        .property("items", ArrayBuilder::new().items(item))
        .property("requeued", ObjectBuilder::new().schema_type(Type::Integer))
        .required("items")
}
