//! OpenAPI response and request schemas for verified contacts and tenant
//! notification settings. Kept here to keep the route table within its limit.

use super::{nullable_string, ObjectBuilder, Type};

pub(super) fn email_contact_schema() -> ObjectBuilder {
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("email", nullable_string())
        .property("source", nullable_string())
        .property("opted_out", ObjectBuilder::new().schema_type(Type::Boolean))
        .required("email")
        .required("source")
        .required("opted_out")
}

pub(super) fn notification_settings_schema() -> ObjectBuilder {
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("mode", ObjectBuilder::new().schema_type(Type::String))
        .property("primary_user_id", nullable_string())
        .property("default_user_id", nullable_string())
        .property(
            "recipient_ready",
            ObjectBuilder::new().schema_type(Type::Boolean),
        )
        .required("mode")
        .required("primary_user_id")
        .required("default_user_id")
        .required("recipient_ready")
}

pub(super) fn update_notification_settings_schema() -> ObjectBuilder {
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .property("mode", ObjectBuilder::new().schema_type(Type::String))
        .property("primary_user_id", nullable_string())
        .required("mode")
}
