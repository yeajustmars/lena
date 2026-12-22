// lena-core/src/schema.rs

//! Schema bootstrapping for Leña.
//! Maps the UIR vocabulary defined in `lena-protocol` to MesoDB `0.3.3` `AttributeSpec` / `SchemaMap`.

use lena_protocol::schema::{
    ATTR_CALL_CALLEE, ATTR_CALL_CALLER, ATTR_CALL_STATUS, ATTR_CODE_HASH, ATTR_CODE_RAW,
    ATTR_CODE_SIGNATURE, ATTR_DOC_TEXT, ATTR_ENTITY_LANGUAGE, ATTR_ENTITY_TYPE, ATTR_LOC_END_COL,
    ATTR_LOC_END_LINE, ATTR_LOC_FILE, ATTR_LOC_START_COL, ATTR_LOC_START_LINE, ATTR_PARENT_ENTITY,
    ATTR_SYMBOL_CONTAINER, ATTR_SYMBOL_EXTERNAL, ATTR_SYMBOL_FQSN, ATTR_SYMBOL_KIND,
    ATTR_SYMBOL_MODULE, ATTR_SYMBOL_NAME, ATTR_SYMBOL_SUBMODULE, ATTR_SYMBOL_VISIBILITY,
};
use mesodb_core::{
    db::AttributeSpec,
    schema::{Cardinality, SchemaMap, UniqueMode, ValueType},
};

/// Returns the canonical UIR attribute specifications for both embedded bootstrapping
/// and remote `POST /api/v1/schema` registration.
#[must_use]
pub fn uir_attribute_specs() -> Vec<AttributeSpec> {
    vec![
        // Identity & Classification
        AttributeSpec::new(ATTR_ENTITY_TYPE, ValueType::Keyword),
        AttributeSpec::new(ATTR_ENTITY_LANGUAGE, ValueType::Keyword),
        AttributeSpec::new(ATTR_SYMBOL_FQSN, ValueType::String)
            .unique(UniqueMode::Identity)
            .cardinality(Cardinality::One),
        AttributeSpec::new(ATTR_SYMBOL_MODULE, ValueType::String),
        AttributeSpec::new(ATTR_SYMBOL_SUBMODULE, ValueType::String),
        AttributeSpec::new(ATTR_SYMBOL_CONTAINER, ValueType::String),
        AttributeSpec::new(ATTR_SYMBOL_NAME, ValueType::String),
        AttributeSpec::new(ATTR_SYMBOL_KIND, ValueType::Keyword),
        AttributeSpec::new(ATTR_SYMBOL_VISIBILITY, ValueType::Keyword),
        AttributeSpec::new(ATTR_SYMBOL_EXTERNAL, ValueType::Boolean),
        // Code Payloads & Docs
        AttributeSpec::new(ATTR_CODE_RAW, ValueType::String),
        AttributeSpec::new(ATTR_CODE_SIGNATURE, ValueType::String),
        AttributeSpec::new(ATTR_CODE_HASH, ValueType::String),
        AttributeSpec::new(ATTR_DOC_TEXT, ValueType::String),
        // Location Tracking
        AttributeSpec::new(ATTR_LOC_FILE, ValueType::String),
        AttributeSpec::new(ATTR_LOC_START_LINE, ValueType::Int64),
        AttributeSpec::new(ATTR_LOC_START_COL, ValueType::Int64),
        AttributeSpec::new(ATTR_LOC_END_LINE, ValueType::Int64),
        AttributeSpec::new(ATTR_LOC_END_COL, ValueType::Int64),
        // Graph Edges
        AttributeSpec::new(ATTR_PARENT_ENTITY, ValueType::Ref),
        AttributeSpec::new(ATTR_CALL_CALLER, ValueType::Ref),
        AttributeSpec::new(ATTR_CALL_CALLEE, ValueType::Ref),
        AttributeSpec::new(ATTR_CALL_STATUS, ValueType::Keyword),
    ]
}

/// Bootstraps the complete Universal Intermediate Representation (UIR) schema for embedded MesoDB.
#[must_use]
pub fn bootstrap() -> SchemaMap {
    let mut schema = SchemaMap::new();
    for spec in uir_attribute_specs() {
        schema.add_attribute_full(
            &spec.ident,
            spec.value_type,
            spec.unique,
            spec.cardinality,
            spec.is_component,
            spec.no_history,
        );
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_schema_bootstrap_contains_all_attributes() {
        let schema = bootstrap();

        let fqsn = schema.get_by_ident(ATTR_SYMBOL_FQSN).expect("Missing FQSN");
        assert_eq!(fqsn.value_type, ValueType::String);
        assert_eq!(fqsn.unique, UniqueMode::Identity);
        assert!(fqsn.is_unique());

        let ent_type = schema
            .get_by_ident(ATTR_ENTITY_TYPE)
            .expect("Missing entity type");
        assert_eq!(ent_type.value_type, ValueType::Keyword);

        let callee = schema
            .get_by_ident(ATTR_CALL_CALLEE)
            .expect("Missing Callee");
        assert_eq!(callee.value_type, ValueType::Ref);
        assert!(!callee.is_unique());
    }

    #[test]
    fn test_bootstrap_identity_and_external_attributes() {
        let schema = bootstrap();

        let module = schema
            .get_by_ident(ATTR_SYMBOL_MODULE)
            .expect("Missing Module");
        assert_eq!(module.value_type, ValueType::String);

        let submodule = schema
            .get_by_ident(ATTR_SYMBOL_SUBMODULE)
            .expect("Missing Submodule");
        assert_eq!(submodule.value_type, ValueType::String);

        let container = schema
            .get_by_ident(ATTR_SYMBOL_CONTAINER)
            .expect("Missing Container");
        assert_eq!(container.value_type, ValueType::String);

        let external = schema
            .get_by_ident(ATTR_SYMBOL_EXTERNAL)
            .expect("Missing External flag");
        assert_eq!(external.value_type, ValueType::Boolean);
        assert!(!external.is_unique());
    }
}
