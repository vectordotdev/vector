//! Diagnose unused configuration keys without changing which configurations Serde accepts.
//!
//! Serde buffers flattened structs and tagged enums before deserializing them, so wrappers such
//! as `serde_ignored` cannot observe all discarded fields. The generated schema describes the
//! fields of each input variant, including aliases and arbitrary maps. Evaluate a permissive
//! copy of that schema to collect the fields belonging to matching variants.

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde_json::{Map, Value};
use vector_config::{
    component::{
        ComponentMarker, ComponentSchemaFilter, EnrichmentTableComponent, SinkComponent,
        SourceComponent, TransformComponent,
    },
    constants::{METADATA, SERDE_ALIASES, SERDE_VARIANT_ALIASES},
    schema::generate_root_schema_with_component_filter,
};

use super::ComponentHint;
use crate::config::ConfigBuilder;

const CLOSED_OBJECT: &str = "x-vector-closed-object";
const OPEN_OBJECT: &str = "x-vector-open-object";
const IGNORED_FIELD: &str = "x-vector-ignored-field";
const SERDE_IGNORED: &str = "serde::ignored";
pub(super) const SERDE_OPTIONAL_TAG: &str = "serde::optional_tag";

pub(super) fn find(map: &Map<String, Value>, hint: Option<ComponentHint>) -> Vec<String> {
    let value = match hint {
        Some(ComponentHint::Test) => serde_json::json!({"tests": map.values().collect::<Vec<_>>()}),
        Some(hint) => serde_json::json!({hint.as_component_field(): map}),
        None => Value::Object(map.clone()),
    };
    // Unconfigured components cannot have ignored fields. Describing only the configured ones
    // keeps the schema proportional to the configuration, and it is dropped after this call.
    let Some(schema) = build_schema(component_filter(&value)) else {
        return Vec::new();
    };
    ignored_paths(&schema, &value)
}

/// Restricts each component kind to the types configured in `value`.
fn component_filter(value: &Value) -> ComponentSchemaFilter {
    fn allow<T: ComponentMarker + 'static>(
        filter: &mut ComponentSchemaFilter,
        value: &Value,
        field: &str,
    ) {
        // Entries without a string type contribute nothing; Serde reports them.
        let types = value
            .get(field)
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::values)
            .filter_map(|component| component.get("type")?.as_str())
            .map(str::to_owned);
        filter.allow::<T>(types);
    }

    let mut filter = ComponentSchemaFilter::default();
    allow::<SourceComponent>(&mut filter, value, "sources");
    allow::<TransformComponent>(&mut filter, value, "transforms");
    allow::<SinkComponent>(&mut filter, value, "sinks");
    allow::<EnrichmentTableComponent>(&mut filter, value, "enrichment_tables");
    filter
}

fn build_schema(filter: ComponentSchemaFilter) -> Option<Value> {
    let result = generate_root_schema_with_component_filter::<ConfigBuilder>(filter)
        .map_err(|error| format!("{error:?}"))
        .and_then(|schema| serde_json::to_value(schema).map_err(|error| error.to_string()))
        .map(|mut schema| {
            prepare_schema(&mut schema);
            schema
        });
    match result {
        Ok(schema) => Some(schema),
        Err(error) => {
            warn!(%error, "Could not check configuration for ignored fields.");
            None
        }
    }
}

pub(super) fn warnings(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            format!(
                "DEPRECATED: Configuration field `{path}` is ignored. Remove it; a future release will reject ignored fields. See https://vector.dev/deprecations/#ignored-configuration-fields."
            )
        })
        .collect()
}

#[derive(Default)]
struct ObjectFields {
    closed: bool,
    open: bool,
    evaluated: BTreeSet<String>,
}

#[derive(Default)]
struct Annotations {
    objects: BTreeMap<String, ObjectFields>,
    ignored: BTreeSet<String>,
}

impl Annotations {
    fn merge(&mut self, other: Self) {
        for (path, fields) in other.objects {
            let object = self.objects.entry(path).or_default();
            object.closed |= fields.closed;
            object.open |= fields.open;
            object.evaluated.extend(fields.evaluated);
        }
        self.ignored.extend(other.ignored);
    }
}

/// Evaluates only the field shapes retained by `prepare_schema`. Nothing is cached between loads.
struct Evaluator<'a> {
    definitions: Option<&'a Map<String, Value>>,
    defs: Option<&'a Map<String, Value>>,
    depth: usize,
}

impl<'a> Evaluator<'a> {
    fn new(schema: &'a Value) -> Self {
        Self {
            definitions: schema.get("definitions").and_then(Value::as_object),
            defs: schema.get("$defs").and_then(Value::as_object),
            depth: 0,
        }
    }

    fn evaluate(&mut self, schema: &'a Value, value: &Value, path: &str) -> Option<Annotations> {
        if self.depth > 256 {
            debug!("Skipped deeply recursive schema in ignored-field diagnostics.");
            return Some(Annotations::default());
        }
        self.depth += 1;
        let result = self.evaluate_schema(schema, value, path);
        self.depth -= 1;
        result
    }

    fn evaluate_schema(
        &mut self,
        schema: &'a Value,
        value: &Value,
        path: &str,
    ) -> Option<Annotations> {
        if schema == &Value::Bool(false) {
            return None;
        }
        let mut annotations = Annotations::default();
        let Some(schema) = schema.as_object() else {
            return Some(annotations);
        };

        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            let fragment = percent_encoding::percent_decode_str(reference.strip_prefix('#')?)
                .decode_utf8()
                .ok()?;
            let (definitions, name) = if let Some(name) = fragment.strip_prefix("/definitions/") {
                (self.definitions?, name)
            } else {
                (self.defs?, fragment.strip_prefix("/$defs/")?)
            };
            let name = name.replace("~1", "/").replace("~0", "~");
            annotations.merge(self.evaluate(definitions.get(&name)?, value, path)?);
        }
        if let Some(types) = schema.get("type") {
            let valid = match types {
                Value::String(kind) => matches_type(kind, value),
                Value::Array(kinds) => kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|kind| matches_type(kind, value)),
                _ => true,
            };
            if !valid {
                return None;
            }
        }
        if let Some(expected) = schema.get("const")
            && !equal(expected, value)
        {
            return None;
        }
        if let Some(variants) = schema.get("enum").and_then(Value::as_array)
            && !variants.iter().any(|variant| equal(variant, value))
        {
            return None;
        }
        if let Some(required) = schema.get("required").and_then(Value::as_array)
            && let Some(object) = value.as_object()
            && required
                .iter()
                .filter_map(Value::as_str)
                .any(|key| !object.contains_key(key))
        {
            return None;
        }
        if let Some(inner) = schema.get("not")
            && self.evaluate(inner, value, path).is_some()
        {
            return None;
        }
        if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
            for branch in branches {
                annotations.merge(self.evaluate(branch, value, path)?);
            }
        }
        if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
            let mut valid = false;
            // Every matching form contributes fields, including overlapping untagged variants.
            for branch in branches {
                if let Some(result) = self.evaluate(branch, value, path) {
                    valid = true;
                    annotations.merge(result);
                }
            }
            if !valid {
                return None;
            }
        }
        if let Some(condition) = schema.get("if") {
            let branch = if let Some(result) = self.evaluate(condition, value, path) {
                annotations.merge(result);
                "then"
            } else {
                "else"
            };
            if let Some(branch) = schema.get(branch) {
                annotations.merge(self.evaluate(branch, value, path)?);
            }
        }
        if let Some(object) = value.as_object() {
            annotations.merge(self.evaluate_object(schema, value, object, path)?);
        }
        if let Some(array) = value.as_array() {
            annotations.merge(self.evaluate_array(schema, array, path)?);
        }
        if schema.get(IGNORED_FIELD) == Some(&Value::Bool(true)) {
            annotations.ignored.insert(path.to_owned());
        }
        Some(annotations)
    }

    fn evaluate_object(
        &mut self,
        schema: &'a Map<String, Value>,
        value: &Value,
        object: &Map<String, Value>,
        path: &str,
    ) -> Option<Annotations> {
        let mut annotations = Annotations::default();
        let mut evaluated = BTreeSet::new();
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, child) in properties {
                if let Some(value) = object.get(name) {
                    annotations.merge(self.evaluate(child, value, &child_path(path, name))?);
                    evaluated.insert(name.clone());
                }
            }
        }
        if let Some(patterns) = schema.get("patternProperties").and_then(Value::as_object) {
            for (pattern, child) in patterns {
                let pattern = match Regex::new(pattern) {
                    Ok(pattern) => pattern,
                    Err(error) => {
                        debug!(%error, "Skipped unsupported pattern in ignored-field diagnostics.");
                        continue;
                    }
                };
                for (name, value) in object {
                    if pattern.is_match(name) {
                        annotations.merge(self.evaluate(child, value, &child_path(path, name))?);
                        evaluated.insert(name.clone());
                    }
                }
            }
        }
        if let Some(child) = schema.get("additionalProperties") {
            for (name, value) in object {
                if !evaluated.contains(name) {
                    annotations.merge(self.evaluate(child, value, &child_path(path, name))?);
                    evaluated.insert(name.clone());
                }
            }
        }
        if let Some(child) = schema.get("propertyNames") {
            for name in object.keys() {
                self.evaluate(child, &Value::String(name.clone()), path)?;
            }
        }
        if let Some(dependencies) = schema.get("dependentSchemas").and_then(Value::as_object) {
            for (name, child) in dependencies {
                if object.contains_key(name) {
                    annotations.merge(self.evaluate(child, value, path)?);
                }
            }
        }
        let fields = annotations.objects.entry(path.to_owned()).or_default();
        fields.closed |= schema.get(CLOSED_OBJECT) == Some(&Value::Bool(true));
        fields.open |= schema.get(OPEN_OBJECT) == Some(&Value::Bool(true));
        fields.evaluated.extend(evaluated);
        Some(annotations)
    }

    fn evaluate_array(
        &mut self,
        schema: &'a Map<String, Value>,
        array: &[Value],
        path: &str,
    ) -> Option<Annotations> {
        let mut annotations = Annotations::default();
        let mut prefix_len = 0;
        if let Some(prefix) = schema.get("prefixItems").and_then(Value::as_array) {
            prefix_len = prefix.len();
            for (index, (child, value)) in prefix.iter().zip(array).enumerate() {
                annotations.merge(self.evaluate(child, value, &format!("{path}/{index}"))?);
            }
        }
        if let Some(items) = schema.get("items") {
            let (start, remaining) = if let Some(items) = items.as_array() {
                for (index, (child, value)) in items.iter().zip(array).enumerate() {
                    annotations.merge(self.evaluate(child, value, &format!("{path}/{index}"))?);
                }
                (items.len(), schema.get("additionalItems"))
            } else {
                (prefix_len, Some(items))
            };
            if let Some(child) = remaining {
                for (index, value) in array.iter().enumerate().skip(start) {
                    annotations.merge(self.evaluate(child, value, &format!("{path}/{index}"))?);
                }
            }
        }
        if let Some(child) = schema.get("contains")
            && !array.iter().enumerate().any(|(index, value)| {
                self.evaluate(child, value, &format!("{path}/{index}"))
                    .is_some()
            })
        {
            return None;
        }
        Some(annotations)
    }
}

fn matches_type(kind: &str, value: &Value) -> bool {
    match kind {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        _ => true,
    }
}

/// JSON Schema compares numbers by value, including inside arrays and objects.
#[allow(clippy::cast_possible_truncation)]
fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            let integer = |number: &serde_json::Number| {
                number
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| number.as_u64().map(i128::from))
            };
            match (integer(left), integer(right)) {
                (Some(left), Some(right)) => left == right,
                (Some(integer), None) | (None, Some(integer)) => {
                    let float = if left.is_f64() { left } else { right }
                        .as_f64()
                        .expect("JSON number");
                    // Only integral floats can match. Widening to i128 prevents saturation from
                    // making out-of-range floats equal to valid i64/u64 JSON integers.
                    float.fract() == 0.0 && float as i128 == integer
                }
                (None, None) => left.as_f64() == right.as_f64(),
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, left)| right.get(key).is_some_and(|right| equal(left, right)))
        }
        _ => left == right,
    }
}

fn child_path(path: &str, name: &str) -> String {
    let escaped = name.replace('~', "~0").replace('/', "~1");
    format!("{path}/{escaped}")
}

fn ignored_paths(schema: &Value, value: &Value) -> Vec<String> {
    let Some(Annotations {
        objects,
        mut ignored,
    }) = Evaluator::new(schema).evaluate(schema, value, "")
    else {
        // Serde remains authoritative. A schema mismatch is not evidence that a field is unused.
        debug!(
            "Skipped ignored-field diagnostics because the configuration did not match its input schema."
        );
        return Vec::new();
    };
    for (path, fields) in objects {
        if fields.closed
            && !fields.open
            && let Some(object) = value.pointer(&path).and_then(Value::as_object)
        {
            for name in object
                .keys()
                .filter(|name| !fields.evaluated.contains(*name))
            {
                ignored.insert(child_path(&path, name));
            }
        }
    }
    ignored.into_iter().collect()
}

fn prepare_schema(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    add_aliases(object);
    if let Some(tag) = object
        .get(METADATA)
        .and_then(|metadata| metadata.get(SERDE_OPTIONAL_TAG))
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        make_tag_optional(object, &tag);
    }
    let ignored = object
        .get(METADATA)
        .and_then(|metadata| metadata.get(SERDE_IGNORED))
        == Some(&Value::Bool(true));
    // Keep field shapes and variant selection; Serde handles value constraints.
    // Documentation annotations are irrelevant to field recognition and can be large.
    for key in [
        METADATA,
        "title",
        "description",
        "default",
        "examples",
        "deprecated",
        "format",
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "pattern",
        "minItems",
        "maxItems",
        "uniqueItems",
        "minProperties",
        "maxProperties",
    ] {
        object.remove(key);
    }
    if ignored {
        object.insert(IGNORED_FIELD.into(), Value::Bool(true));
    }
    if object.remove("unevaluatedProperties") == Some(Value::Bool(false)) {
        object.insert(CLOSED_OBJECT.into(), Value::Bool(true));
    }
    match object.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            object.remove("additionalProperties");
            object.insert(CLOSED_OBJECT.into(), Value::Bool(true));
        }
        Some(Value::Bool(true)) => {
            object.insert(OPEN_OBJECT.into(), Value::Bool(true));
        }
        _ => {}
    }
    // Input forms can overlap (for example an enum's named string and general string forms).
    // Recognize fields from every matching form rather than diagnosing an ambiguous value.
    if let Some(mut variants) = object.remove("oneOf") {
        // Feature-restricted builds can have no registered components of a given kind.
        if variants.as_array().is_some_and(Vec::is_empty) {
            variants = serde_json::json!([false]);
        }
        if object.contains_key("anyOf") {
            object
                .entry("allOf")
                .or_insert_with(|| serde_json::json!([]))
                .as_array_mut()
                .expect("allOf is an array")
                .push(serde_json::json!({"anyOf": variants}));
        } else {
            object.insert("anyOf".into(), variants);
        }
    }
    if let Some(Value::String(reference)) = object.get_mut("$ref") {
        // Rust generic type names in definition references contain characters forbidden in URIs.
        let mut url = url::Url::parse("https://vector.invalid/").expect("valid static schema URL");
        if let Some(fragment) = reference.strip_prefix('#') {
            url.set_fragment(Some(fragment));
            *reference = format!("#{}", url.fragment().expect("fragment was set"));
        }
    }
    prepare_subschemas(object);
}

pub(super) fn make_tag_optional(schema: &mut Map<String, Value>, tag: &str) {
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| name.as_str() != Some(tag));
    }
    // Flattened fields place the variant's own properties inside allOf.
    if let Some(children) = schema.get_mut("allOf").and_then(Value::as_array_mut) {
        for child in children.iter_mut().filter_map(Value::as_object_mut) {
            make_tag_optional(child, tag);
        }
    }
}

fn prepare_subschemas(object: &mut Map<String, Value>) {
    for key in [
        "properties",
        "patternProperties",
        "definitions",
        "$defs",
        "dependentSchemas",
    ] {
        if let Some(children) = object.get_mut(key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                prepare_schema(child);
            }
        }
    }
    for key in ["allOf", "anyOf", "prefixItems"] {
        if let Some(children) = object.get_mut(key).and_then(Value::as_array_mut) {
            for child in children {
                prepare_schema(child);
            }
        }
    }
    for key in [
        "additionalProperties",
        "items",
        "additionalItems",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
    ] {
        if let Some(child) = object.get_mut(key) {
            if let Some(children) = child.as_array_mut() {
                for child in children {
                    prepare_schema(child);
                }
            } else {
                prepare_schema(child);
            }
        }
    }
}

fn add_aliases(schema: &mut Map<String, Value>) {
    if let Some(aliases) = schema
        .get(METADATA)
        .and_then(|metadata| metadata.get(SERDE_VARIANT_ALIASES))
        .and_then(Value::as_array)
        .cloned()
    {
        if let Some(value) = schema.remove("const") {
            schema.insert(
                "enum".into(),
                Value::Array(std::iter::once(value).chain(aliases).collect()),
            );
        } else if let Some(values) = schema.get_mut("enum").and_then(Value::as_array_mut) {
            values.extend(aliases);
        }
    }
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    let mut groups = Vec::new();
    let mut added = Vec::new();
    for (name, property) in properties.iter() {
        if let Some(aliases) = property
            .get(METADATA)
            .and_then(|metadata| metadata.get(SERDE_ALIASES))
            .and_then(Value::as_array)
        {
            let mut names = vec![name.clone()];
            for alias in aliases.iter().filter_map(Value::as_str) {
                names.push(alias.to_owned());
                added.push((alias.to_owned(), property.clone()));
            }
            groups.push(names);
        }
    }
    properties.extend(added);
    for names in groups {
        if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut)
            && let Some(index) = required
                .iter()
                .position(|name| name.as_str() == Some(names[0].as_str()))
        {
            required.remove(index);
            let alternatives: Vec<_> = names
                .iter()
                .map(|name| serde_json::json!({"required": [name]}))
                .collect();
            schema
                .entry("allOf")
                .or_insert_with(|| serde_json::json!([]))
                .as_array_mut()
                .expect("allOf is an array")
                .push(serde_json::json!({"anyOf": alternatives}));
        }
    }
}

#[cfg(test)]
#[path = "tests/ignored_fields.rs"]
mod tests;
