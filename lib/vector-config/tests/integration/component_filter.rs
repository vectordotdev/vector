//! Restricting root schema generation to selected components.

use std::{cell::RefCell, collections::BTreeSet};

use indexmap::IndexMap;
use serde_json::Value;
use vector_config::{
    Configurable, GenerateError, Metadata,
    component::{
        ComponentSchemaFilter, SinkComponent, SinkDescription, SourceComponent, SourceDescription,
    },
    schema::{
        SchemaGenerator, SchemaObject, generate_root_schema,
        generate_root_schema_with_component_filter, generate_struct_schema, get_or_generate_schema,
    },
};

/// Every registered source, like Vector's boxed source configuration.
struct Sources;

impl Configurable for Sources {
    fn referenceable_name() -> Option<&'static str> {
        Some("component_filter::Sources")
    }

    fn metadata() -> Metadata {
        Metadata::with_description("Registered sources.")
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        SourceDescription::generate_schemas(generator)
    }
}

/// Every registered sink, like Vector's boxed sink configuration.
struct Sinks;

impl Configurable for Sinks {
    fn referenceable_name() -> Option<&'static str> {
        Some("component_filter::Sinks")
    }

    fn metadata() -> Metadata {
        Metadata::with_description("Registered sinks.")
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        SinkDescription::generate_schemas(generator)
    }
}

struct Components;

impl Configurable for Components {
    fn metadata() -> Metadata {
        Metadata::with_description("Registered components.")
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        let properties = IndexMap::from([
            (
                "sources".to_owned(),
                get_or_generate_schema(&Sources::as_configurable_ref(), generator, None)?,
            ),
            (
                "sinks".to_owned(),
                get_or_generate_schema(&Sinks::as_configurable_ref(), generator, None)?,
            ),
        ]);
        Ok(generate_struct_schema(properties, BTreeSet::new(), None))
    }
}

fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => {
            let pointer = reference.strip_prefix('#').expect("local reference");
            resolve(root, root.pointer(pointer).expect("reference resolves"))
        }
        None => schema,
    }
}

/// Returns the `type` tag of each component variant in the given root property.
fn component_names(root: &Value, property: &str) -> Vec<String> {
    resolve(root, &root["properties"][property])["oneOf"]
        .as_array()
        .expect("components are one of their variants")
        .iter()
        .map(|variant| {
            resolve(root, variant)["allOf"]
                .as_array()
                .expect("component variants are flattened")
                .iter()
                .find_map(|part| part.pointer("/properties/type/const")?.as_str())
                .expect("component variants are tagged")
                .to_owned()
        })
        .collect()
}

fn filtered_schema(filter: ComponentSchemaFilter) -> Value {
    serde_json::to_value(
        generate_root_schema_with_component_filter::<Components>(filter)
            .expect("should generate filtered root schema"),
    )
    .expect("serialize schema to JSON")
}

#[test]
fn filtered_root_schema_contains_only_allowed_components() {
    let mut filter = ComponentSchemaFilter::default();
    filter.allow::<SourceComponent>(["vector".to_owned(), "unregistered".to_owned()]);
    let root = filtered_schema(filter);

    assert_eq!(component_names(&root, "sources"), ["vector"]);
    // Kinds the filter does not mention keep every registered component.
    assert_eq!(component_names(&root, "sinks"), SinkDescription::types());
    // Excluded components contribute no schema, including their field definitions.
    let rendered = root.to_string();
    assert!(!rendered.contains("listen_addr"), "{rendered}");
    assert!(!rendered.contains("A source for collecting events over TCP."));

    let unfiltered = serde_json::to_value(generate_root_schema::<Components>().unwrap()).unwrap();
    assert_eq!(
        component_names(&unfiltered, "sources"),
        ["simple", "vector"]
    );
    assert!(unfiltered.to_string().contains("listen_addr"));
}

#[test]
fn filter_without_names_excludes_every_component_of_that_kind() {
    let mut filter = ComponentSchemaFilter::default();
    filter.allow::<SinkComponent>([]);
    let root = filtered_schema(filter);

    assert_eq!(component_names(&root, "sinks"), Vec::<String>::new());
    assert_eq!(
        component_names(&root, "sources"),
        SourceDescription::types()
    );
}

#[test]
fn empty_filter_matches_unfiltered_root_schema() {
    let filtered = serde_json::to_string(
        &generate_root_schema_with_component_filter::<Components>(ComponentSchemaFilter::default())
            .unwrap(),
    )
    .unwrap();
    let unfiltered = serde_json::to_string(&generate_root_schema::<Components>().unwrap()).unwrap();
    assert_eq!(filtered, unfiltered);
}
