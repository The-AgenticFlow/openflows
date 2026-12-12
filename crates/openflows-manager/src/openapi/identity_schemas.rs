//! OpenAPI schemas for user and organization identity responses.

use super::{nullable_string, ObjectBuilder, Type};

pub(super) fn user_schema() -> ObjectBuilder {
    let string = || ObjectBuilder::new().schema_type(Type::String);
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .description(Some("A user as returned by `/api/v1/me`"))
        .property("id", string())
        .property("display_name", string())
        .property("status", string())
        .required("id")
        .required("display_name")
        .required("status")
}

pub(super) fn organization_schema() -> ObjectBuilder {
    let string = || ObjectBuilder::new().schema_type(Type::String);
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .description(Some("An organization as returned to members"))
        .property("id", string())
        .property("slug", string())
        .property("display_name", string())
        .property("status", string())
        .property("owner_user_id", string())
        .property("coder_organization_id", nullable_string())
        .required("id")
        .required("slug")
        .required("display_name")
        .required("status")
        .required("owner_user_id")
}
