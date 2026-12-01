use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap},
    mem,
};

use indexmap::IndexMap;
use serde_json::{Map, Value};
use vector_config_common::{
    attributes::CustomAttribute,
    constants,
    schema::{
        ArrayValidation, InstanceType, NumberValidation, ObjectValidation, RootSchema, Schema,
        SchemaGenerator, SchemaObject, SchemaSettings, SingleOrVec, SubschemaValidation,
    },
};

use super::visitors::{
    DisallowUnevaluatedPropertiesVisitor, GenerateHumanFriendlyNameVisitor,
    InlineSingleUseReferencesVisitor,
};
use crate::{
    Configurable, ConfigurableRef, GenerateError, Metadata, ToValue,
    component::{ComponentSchemaFilter, ComponentSchemaFiltering},
    num::ConfigurableNumber,
};

/// Applies metadata that is not associated with a configurable type to the given schema.
pub fn apply_metadata(schema: &mut SchemaObject, metadata: Metadata) {
    apply_configurable_metadata(&<()>::as_configurable_ref(), schema, metadata);
}

/// Applies resolved metadata to the given schema.
///
/// All metadata, whether it comes from a type, field, or enum variant, flows through this function.
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::needless_pass_by_value,
    reason = "retain ownership of metadata passed through the schema generation pipeline"
)]
fn apply_configurable_metadata(
    config: &ConfigurableRef,
    schema: &mut SchemaObject,
    metadata: Metadata,
) {
    let type_name = config.type_name();
    let base_metadata = config.make_metadata();

    // Calculate the title/description of this schema.
    //
    // If the given `metadata` has either a title or description present, we use both those values,
    // even if one of them is `None`. If both are `None`, we try falling back to the base metadata
    // for the configurable type.
    //
    // This ensures that per-field titles/descriptions can override the base title/description of
    // the type, without mixing and matching, as sometimes the base type's title/description is far
    // too generic and muddles the output. Essentially, if the callsite decides to provide an
    // overridden title/description, it controls the entire title/description.
    let (schema_title, schema_description) =
        if metadata.title().is_some() || metadata.description().is_some() {
            (metadata.title(), metadata.description())
        } else {
            (base_metadata.title(), base_metadata.description())
        };

    // A description _must_ be present, one way or another, _unless_ one of these two conditions is
    // met:
    // - the field is marked transparent
    // - the type is referenceable and _does_ have a description
    //
    // We panic otherwise.
    let has_referenceable_description =
        config.referenceable_name().is_some() && base_metadata.description().is_some();
    let is_transparent = base_metadata.transparent() || metadata.transparent();
    assert!(
        schema_description.is_some() || is_transparent || has_referenceable_description,
        "No description provided for `{type_name}`! All `Configurable` types must define a description, or have one specified at the field-level where the type is being used."
    );

    apply_custom_attributes(schema, &metadata, type_name);
    apply_validations(schema, &metadata);
    apply_schema_metadata(schema, schema_title, schema_description, &metadata);
}

fn apply_schema_metadata(
    schema: &mut SchemaObject,
    title: Option<&'static str>,
    description: Option<&'static str>,
    metadata: &Metadata,
) {
    let mut schema_metadata = schema.metadata.take().unwrap_or_default();
    if title.is_some() || description.is_some() {
        schema_metadata.title = title.map(str::to_owned);
        schema_metadata.description = description.map(str::to_owned);
    }
    schema_metadata.default = metadata
        .default_value()
        .map(ToValue::to_value)
        .or(schema_metadata.default);
    schema_metadata.deprecated = metadata.deprecated();
    schema.metadata = Some(schema_metadata);
}

fn apply_custom_attributes(
    schema: &mut SchemaObject,
    metadata: &Metadata,
    type_name: &'static str,
) {
    let map_entries_len = {
        let custom_map = schema
            .extensions
            .entry("_metadata".to_string())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .expect("metadata extension must always be a map");

        if let Some(message) = metadata.deprecated_message() {
            custom_map.insert(
                "deprecated_message".to_string(),
                serde_json::Value::String(message.to_string()),
            );
        }

        for attribute in metadata.custom_attributes() {
            match attribute {
                CustomAttribute::Flag(key) => {
                    match custom_map.insert(key.clone(), Value::Bool(true)) {
                        // Overriding a flag is fine, because flags are only ever "enabled", so there's
                        // no harm to enabling it... again. Likewise, if there was no existing value,
                        // it's fine.
                        Some(Value::Bool(_)) | None => {}
                        // Any other value being present means we're clashing with a different metadata
                        // attribute, which is not good, so we have to bail out.
                        _ => panic!(
                            "Tried to set metadata flag '{key}' but already existed in schema metadata for `{type_name}`."
                        ),
                    }
                }
                CustomAttribute::KeyValue { key, value } => {
                    custom_map.entry(key.clone())
                        .and_modify(|existing_value| match existing_value {
                            // We already have a flag entry for this key, which we cannot turn into an
                            // array, so we panic in this particular case to signify the weirdness.
                            Value::Bool(_) => {
                                panic!("Tried to overwrite metadata flag '{key}' but already existed in schema metadata for `{type_name}` as a flag.");
                            },
                            // The entry is already a multi-value KV pair, so just append the value.
                            Value::Array(items) => {
                                items.push(value.clone());
                            },
                            // The entry is not already a multi-value KV pair, so turn it into one.
                            _ => {
                                let taken_existing_value = std::mem::replace(existing_value, Value::Null);
                                *existing_value = Value::Array(vec![taken_existing_value, value.clone()]);
                            },
                        })
                        .or_insert(value.clone());
                }
            }
        }

        custom_map.len()
    };

    // If the schema had no existing metadata, and we didn't add any of our own, then remove the
    // metadata extension property entirely, as it would only add noise to the schema output.
    if map_entries_len == 0 {
        schema.extensions.remove("_metadata");
    }
}

fn apply_validations(schema: &mut SchemaObject, metadata: &Metadata) {
    for validation in metadata.validations() {
        validation.apply(schema);
    }
}

pub fn convert_to_flattened_schema(primary: &mut SchemaObject, mut subschemas: Vec<SchemaObject>) {
    // First, we replace the primary schema with an empty schema, because we need to push it the actual primary schema
    // into the list of `allOf` schemas. This is due to the fact that it's not valid to "extend" a schema using `allOf`,
    // so everything has to be in there.
    let primary_subschema = mem::take(primary);
    subschemas.insert(0, primary_subschema);

    let all_of_schemas = subschemas.into_iter().map(Schema::Object).collect();

    // Now update the primary schema to use `allOf` to bring everything together.
    primary.subschemas = Some(Box::new(SubschemaValidation {
        all_of: Some(all_of_schemas),
        ..Default::default()
    }));
}

#[must_use]
pub fn generate_null_schema() -> SchemaObject {
    SchemaObject {
        instance_type: Some(InstanceType::Null.into()),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_bool_schema() -> SchemaObject {
    SchemaObject {
        instance_type: Some(InstanceType::Boolean.into()),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_string_schema() -> SchemaObject {
    SchemaObject {
        instance_type: Some(InstanceType::String.into()),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_number_schema<N>() -> SchemaObject
where
    N: ConfigurableNumber,
{
    // TODO: Once `schemars` has proper integer support, we should allow specifying min/max bounds
    // in a way that's relevant to the number class. As is, we're always forcing bounds to fit into
    // `f64` regardless of whether or not we're using `u64` vs `f64` vs `i16`, and so on.
    let minimum = N::get_enforced_min_bound();
    let maximum = N::get_enforced_max_bound();

    // We always set the minimum/maximum bound to the mechanical limits. Any additional constraining as part of field
    // validators will overwrite these limits.
    let mut schema = SchemaObject {
        instance_type: Some(N::class().as_instance_type().into()),
        number: Some(Box::new(NumberValidation {
            minimum: Some(minimum),
            maximum: Some(maximum),
            ..Default::default()
        })),
        ..Default::default()
    };

    // If the actual numeric type we're generating the schema for is a nonzero variant, and its constraint can't be
    // represented solely by the normal minimum/maximum bounds, we explicitly add an exclusion for the appropriate zero
    // value of the given numeric type.
    if N::requires_nonzero_exclusion() {
        schema.subschemas = Some(Box::new(SubschemaValidation {
            not: Some(Box::new(Schema::Object(SchemaObject {
                const_value: Some(Value::Number(N::get_encoded_zero_value())),
                ..Default::default()
            }))),
            ..Default::default()
        }));
    }

    schema
}

pub(crate) fn generate_array_schema(
    config: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
) -> Result<SchemaObject, GenerateError> {
    // Generate the actual schema for the element type.
    let element_schema = get_or_generate_schema(config, generator, None)?;

    Ok(SchemaObject {
        instance_type: Some(InstanceType::Array.into()),
        array: Some(Box::new(ArrayValidation {
            items: Some(SingleOrVec::Single(Box::new(element_schema.into()))),
            ..Default::default()
        })),
        ..Default::default()
    })
}

pub(crate) fn generate_set_schema(
    config: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
) -> Result<SchemaObject, GenerateError> {
    // Generate the actual schema for the element type.
    let element_schema = get_or_generate_schema(config, generator, None)?;

    Ok(SchemaObject {
        instance_type: Some(InstanceType::Array.into()),
        array: Some(Box::new(ArrayValidation {
            items: Some(SingleOrVec::Single(Box::new(element_schema.into()))),
            unique_items: Some(true),
            ..Default::default()
        })),
        ..Default::default()
    })
}

pub(crate) fn generate_map_schema(
    config: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
) -> Result<SchemaObject, GenerateError> {
    // Generate the actual schema for the element type.
    let element_schema = get_or_generate_schema(config, generator, None)?;

    Ok(SchemaObject {
        instance_type: Some(InstanceType::Object.into()),
        object: Some(Box::new(ObjectValidation {
            additional_properties: Some(Box::new(element_schema.into())),
            ..Default::default()
        })),
        ..Default::default()
    })
}

#[must_use]
pub fn generate_struct_schema(
    properties: IndexMap<String, SchemaObject>,
    required: BTreeSet<String>,
    additional_properties: Option<Box<Schema>>,
) -> SchemaObject {
    let properties = properties
        .into_iter()
        .map(|(k, v)| (k, Schema::Object(v)))
        .collect();
    SchemaObject {
        instance_type: Some(InstanceType::Object.into()),
        object: Some(Box::new(ObjectValidation {
            properties,
            required,
            additional_properties,
            ..Default::default()
        })),
        ..Default::default()
    }
}

pub(crate) fn generate_optional_schema(
    config: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
) -> Result<SchemaObject, GenerateError> {
    // Optional schemas are generally very simple in practice, but because of how we memoize schema
    // generation and use references to schema definitions, we have to handle quite a few cases
    // here.
    //
    // Specifically, for the `T` in `Option<T>`, we might be dealing with:
    // - a scalar type, where we're going to emit a schema that has `"type": ["string","null"]`, or
    //   something to that effect, where we can simply add the `"`null"` instance type and be done
    // - we may have a referenceable type (i.e. `struct FooBar`) and then we need to generate the
    //   schema for that referenceable type and either:
    //   - append a "null" schema as a `oneOf`/`anyOf` if the generated schema for the referenceable
    //     type already uses that mechanism
    //   - create our own `oneOf` schema to map between either the "null" schema or the real schema

    // Generate the inner schema for the inner type. We'll add some override metadata, too, so that
    // we can mark this resulting schema as "optional". This is only consequential to documentation
    // generation so that some of the more complex code for parsing enum schemas can correctly
    // differentiate a `oneOf` schema that represents a Rust enum versus one that simply represents
    // our "null or X" wrapped schema.
    let mut overrides = Metadata::default();
    overrides.add_custom_attribute(CustomAttribute::flag(constants::DOCS_META_OPTIONAL));
    let mut schema = get_or_generate_schema(config, generator, Some(overrides))?;

    // Take the metadata and extensions of the original schema.
    //
    // We'll apply these back to `schema` at the end, which will either place them back where they
    // came from (if we don't have to wrap the original schema) or will apply them to the new
    // wrapped schema.
    let original_metadata = schema.metadata.take();
    let original_extensions = std::mem::take(&mut schema.extensions);

    // Figure out if the schema is a referenceable schema or a scalar schema.
    match schema.instance_type.as_mut() {
        // If the schema has no instance types, this implies it's a non-scalar schema: it references
        // another schema, or it's a composite schema/does subschema validation (`$ref`, `oneOf`,
        // `anyOf`, etc).
        //
        // Figure out which it is, and either modify the schema or generate a new schema accordingly.
        None => match schema.subschemas.as_mut() {
            None => {
                // If we don't have a scalar schema, or a schema that uses subschema validation,
                // then we simply create a new schema that uses `oneOf` to allow mapping to either
                // the existing schema _or_ a null schema.
                //
                // This should handle all cases of "normal" referenceable schema types.
                let wrapped_schema = SchemaObject {
                    subschemas: Some(Box::new(SubschemaValidation {
                        one_of: Some(vec![
                            Schema::Object(generate_null_schema()),
                            Schema::Object(std::mem::take(&mut schema)),
                        ]),
                        ..Default::default()
                    })),
                    ..Default::default()
                };

                schema = wrapped_schema;
            }
            Some(subschemas) => {
                if let Some(any_of) = subschemas.any_of.as_mut() {
                    // A null schema is just another possible variant, so we add it directly.
                    any_of.push(Schema::Object(generate_null_schema()));
                } else if let Some(one_of) = subschemas.one_of.as_mut() {
                    // A null schema is just another possible variant, so we add it directly.
                    one_of.push(Schema::Object(generate_null_schema()));
                } else if subschemas.all_of.is_some() {
                    // If we're dealing with an all-of schema, we have to build a new one-of schema
                    // where the two choices are either the `null` schema, or a subschema comprised of
                    // the all-of subschemas.
                    let all_of = subschemas
                        .all_of
                        .take()
                        .expect("all-of subschemas must be present here");
                    let new_all_of_schema = SchemaObject {
                        subschemas: Some(Box::new(SubschemaValidation {
                            all_of: Some(all_of),
                            ..Default::default()
                        })),
                        ..Default::default()
                    };

                    subschemas.one_of = Some(vec![
                        Schema::Object(generate_null_schema()),
                        Schema::Object(new_all_of_schema),
                    ]);
                } else {
                    return Err(GenerateError::InvalidOptionalSchema);
                }
            }
        },
        Some(sov) => match sov {
            SingleOrVec::Single(ty) if **ty != InstanceType::Null => {
                *sov = vec![**ty, InstanceType::Null].into();
            }
            SingleOrVec::Vec(ty) if !ty.contains(&InstanceType::Null) => {
                ty.push(InstanceType::Null);
            }
            _ => {}
        },
    }

    // Stick the metadata and extensions back on `schema`.
    schema.metadata = original_metadata;
    schema.extensions = original_extensions;

    Ok(schema)
}

/// Generates the schema for a `#[serde(flatten)] Option<T>` field.
///
/// `generate_optional_schema` encodes optionality as `oneOf: [null, T]`, which is correct for a
/// nullable *property*. Flattened fields are merged into the parent object via `allOf`, where the
/// value being validated is never JSON `null`.
///
/// When `T` is an internally (or adjacently) tagged enum, this wraps `T` as
/// `anyOf: [ { not: { required: [<tag>] } }, T ]` so omission matches serde. The wrapper is `anyOf`
/// rather than `oneOf` because a trailing `#[serde(untagged)]` object or map variant also has no
/// tag field; both alternatives then match a serialized `Some(fallback)` value.
///
/// A sibling property that serializes under the same name as the tag is rejected: the absence
/// encoding would treat that sibling as a present variant. That includes an enclosing
/// internally-tagged enum's tag field, which is not a variant field of its own. That layout is
/// unused and is not modeled.
///
/// When `T` is not tagged that way, this falls back to `Option<T>`'s normal (nullable property)
/// schema so flatten-of-struct and similar shapes stay unchanged.
///
/// The wrapper is built from `T` rather than from a shared `Option<T>` definition, so a normal
/// `Option<T>` property keeps its null branch and field-specific metadata stays on this site.
///
/// # Errors
///
/// Returns an error if a sibling field collides with the enum tag or generating the inner schema fails.
pub fn generate_flattened_optional_schema(
    inner: &ConfigurableRef,
    optional: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
    overrides: Option<Metadata>,
    sibling_field_names: &[&str],
) -> Result<SchemaObject, GenerateError> {
    let Some(tag_field) = enum_tag_field_from_metadata(&inner.make_metadata()) else {
        return get_or_generate_schema(optional, generator, overrides);
    };

    if let Some(sibling_field) = sibling_field_names
        .iter()
        .copied()
        .find(|name| *name == tag_field)
    {
        return Err(GenerateError::FlattenedOptionalEnumTagCollision {
            enum_type: inner.type_name(),
            tag_field,
            sibling_field: sibling_field.to_owned(),
        });
    }

    let inner_schema = get_or_generate_schema(inner, generator, None)?;
    let mut schema = SchemaObject {
        subschemas: Some(Box::new(SubschemaValidation {
            any_of: Some(vec![
                Schema::Object(absent_tag_schema(tag_field)),
                Schema::Object(inner_schema),
            ]),
            ..Default::default()
        })),
        ..Default::default()
    };

    // Match `generate_optional_schema`: mark the wrapper optional for docs, and apply field
    // metadata to this site. `optional` is transparent, so a flatten field without its own
    // description does not inherit the inner enum's docs.
    let mut metadata = overrides.unwrap_or_default();
    metadata.add_custom_attribute(CustomAttribute::flag(constants::DOCS_META_OPTIONAL));
    optional.validate_metadata(&metadata)?;
    apply_configurable_metadata(optional, &mut schema, metadata);

    Ok(schema)
}

fn enum_tag_field_from_metadata(metadata: &Metadata) -> Option<String> {
    metadata
        .custom_attributes()
        .iter()
        .find_map(|attribute| match attribute {
            CustomAttribute::KeyValue { key, value }
                if key == constants::DOCS_META_ENUM_TAG_FIELD =>
            {
                value.as_str().map(str::to_owned)
            }
            _ => None,
        })
}

fn absent_tag_schema(tag_field: String) -> SchemaObject {
    SchemaObject {
        subschemas: Some(Box::new(SubschemaValidation {
            not: Some(Box::new(Schema::Object(SchemaObject {
                object: Some(Box::new(ObjectValidation {
                    required: [tag_field].into_iter().collect(),
                    ..Default::default()
                })),
                ..Default::default()
            }))),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_one_of_schema(subschemas: &[SchemaObject]) -> SchemaObject {
    let subschemas = subschemas
        .iter()
        .map(|s| Schema::Object(s.clone()))
        .collect::<Vec<_>>();

    SchemaObject {
        subschemas: Some(Box::new(SubschemaValidation {
            one_of: Some(subschemas),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_any_of_schema(subschemas: &[SchemaObject]) -> SchemaObject {
    let subschemas = subschemas
        .iter()
        .map(|s| Schema::Object(s.clone()))
        .collect::<Vec<_>>();

    SchemaObject {
        subschemas: Some(Box::new(SubschemaValidation {
            any_of: Some(subschemas),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_tuple_schema(subschemas: &[SchemaObject]) -> SchemaObject {
    let subschemas = subschemas
        .iter()
        .map(|s| Schema::Object(s.clone()))
        .collect::<Vec<_>>();

    SchemaObject {
        instance_type: Some(InstanceType::Array.into()),
        array: Some(Box::new(ArrayValidation {
            items: Some(SingleOrVec::Vec(subschemas)),
            // Rust's tuples are closed -- fixed size -- so we set `additionalItems` such that any
            // items past what we have in `items` will cause schema validation to fail.
            additional_items: Some(Box::new(Schema::Bool(false))),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_enum_schema(values: Vec<Value>) -> SchemaObject {
    SchemaObject {
        enum_values: Some(values),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_const_string_schema(value: String) -> SchemaObject {
    SchemaObject {
        const_value: Some(Value::String(value)),
        ..Default::default()
    }
}

#[must_use]
pub fn generate_internal_tagged_variant_schema(
    tag: String,
    value_schema: SchemaObject,
) -> SchemaObject {
    let mut properties = IndexMap::new();
    properties.insert(tag.clone(), value_schema);

    let mut required = BTreeSet::new();
    required.insert(tag);

    generate_struct_schema(properties, required, None)
}

pub fn default_schema_settings() -> SchemaSettings {
    SchemaSettings::new()
        .with_visitor(InlineSingleUseReferencesVisitor::from_settings)
        .with_visitor(DisallowUnevaluatedPropertiesVisitor::from_settings)
        .with_visitor(GenerateHumanFriendlyNameVisitor::from_settings)
}

/// Generate a root schema using the default settings.
///
/// # Errors
///
/// Returns an error if metadata validation or schema generation fails.
pub fn generate_root_schema<T>() -> Result<RootSchema, GenerateError>
where
    T: Configurable + 'static,
{
    generate_root_schema_with_settings::<T>(default_schema_settings())
}

/// Generate a root schema using the default settings, including only the components that the
/// given filter allows.
///
/// # Errors
///
/// Returns an error if metadata validation or schema generation fails.
pub fn generate_root_schema_with_component_filter<T>(
    filter: ComponentSchemaFilter,
) -> Result<RootSchema, GenerateError>
where
    T: Configurable + 'static,
{
    let _filtering = ComponentSchemaFiltering::enable(filter);
    generate_root_schema_with_settings::<T>(default_schema_settings())
}

thread_local! {
    static GENERATING_ROOT_SCHEMA: Cell<bool> = const { Cell::new(false) };
}

struct SchemaGeneration {
    previous: bool,
}

impl SchemaGeneration {
    fn enable() -> Self {
        let previous = GENERATING_ROOT_SCHEMA.replace(true);
        Self { previous }
    }
}

impl Drop for SchemaGeneration {
    fn drop(&mut self) {
        GENERATING_ROOT_SCHEMA.set(self.previous);
    }
}

/// Returns whether the current thread is generating a root configuration schema.
#[must_use]
pub fn is_generating_root_schema() -> bool {
    GENERATING_ROOT_SCHEMA.get()
}

/// Generate a root schema using the supplied settings.
///
/// # Errors
///
/// Returns an error if metadata validation or schema generation fails.
pub fn generate_root_schema_with_settings<T>(
    schema_settings: SchemaSettings,
) -> Result<RootSchema, GenerateError>
where
    T: Configurable + 'static,
{
    let _generation = SchemaGeneration::enable();
    let schema_gen = RefCell::new(schema_settings.into_generator());

    let schema =
        get_or_generate_schema(&T::as_configurable_ref(), &schema_gen, Some(T::metadata()))?;

    Ok(schema_gen.into_inner().into_root_schema(schema))
}

/// Resolve or generate a configurable type schema and apply its metadata.
///
/// # Errors
///
/// Returns an error if metadata validation or generating the configurable type schema fails.
pub fn get_or_generate_schema(
    config: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
    overrides: Option<Metadata>,
) -> Result<SchemaObject, GenerateError> {
    let metadata = config.make_metadata();
    let (mut schema, metadata) = match config.referenceable_name() {
        // When the configurable type has a referenceable name, try looking it up in the schema
        // generator's definition list, and if it exists, create a schema reference to
        // it. Otherwise, generate it and backfill it in the schema generator.
        Some(name) => {
            if !generator.borrow().definitions().contains_key(name) {
                // In order to avoid infinite recursion, we copy the approach that `schemars` takes and
                // insert a dummy boolean schema before actually generating the real schema, and then
                // replace it afterwards. If any recursion occurs, a schema reference will be handed
                // back, which means we don't have to worry about the dummy schema needing to be updated
                // after the fact.
                generator
                    .borrow_mut()
                    .definitions_mut()
                    .insert(name.to_string(), Schema::Bool(false));

                // We generate the schema for the type with its own default metadata, and not the
                // override metadata passed into this method, because the override metadata might
                // only be relevant to the place that the type is being used.
                //
                // For example, if the type was something for setting the logging level, one
                // component that allows the logging level to be changed for that component
                // specifically might want to specify a default value, whereas the configurable
                // should not have a default at all.  So, if we applied that override metadata, we'd
                // be unwittingly applying a default for all usages of the type that didn't override
                // the default themselves.
                let mut schema = config.generate_schema(generator)?;
                apply_configurable_metadata(config, &mut schema, metadata);

                generator
                    .borrow_mut()
                    .definitions_mut()
                    .insert(name.to_string(), Schema::Object(schema));
            }

            (get_schema_ref(generator, name), None)
        }
        // Always generate the schema directly if the type is not referenceable.
        None => (config.generate_schema(generator)?, Some(metadata)),
    };

    // Figure out what metadata we should apply to the resulting schema.
    //
    // If the type was referenceable, we use its implicit metadata when generating the
    // "baseline" schema, because a referenceable type should always be self-contained. We then
    // apply the override metadata, if it exists, to the schema we got back. This allows us to
    // override titles, descriptions, and add additional attributes, and so on.
    //
    // If the type was not referenceable, we only generate its schema without trying to apply any
    // metadata. We do that because applying schema metadata enforces logic like "can't be without a
    // description". The implicit metadata for the type may lack that.
    if let Some(overrides) = overrides.as_ref() {
        config.validate_metadata(overrides)?;
    }

    match metadata {
        // If we generated the schema for a referenceable type, we won't need to merge its implicit
        // metadata into the schema we're returning _here_, so just use the override metadata if
        // it was given.
        None => {
            if let Some(metadata) = overrides {
                apply_configurable_metadata(config, &mut schema, metadata);
            }
        }

        // If we didn't generate the schema for a referenceable type, we'll be holding its implicit
        // metadata here, which we need to merge the override metadata into if it was given. If
        // there was no override metadata, then we just use the base by itself.
        Some(base) => match overrides {
            None => apply_configurable_metadata(config, &mut schema, base),
            Some(overrides) => {
                apply_configurable_metadata(config, &mut schema, base.merge(overrides));
            }
        },
    }

    Ok(schema)
}

/// Generates a shared boolean-or-object input schema for Vector's `bool_or_struct` helper.
///
/// Keep a separate definition so ordinary and flattened uses of the same type remain object-only.
/// The definition inherits type metadata, while defaults and descriptions stay specific to each field.
///
/// # Errors
///
/// Returns an error if generating the object schema or validating field metadata fails.
pub fn generate_bool_or_struct_schema(
    config: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
    overrides: Option<Metadata>,
) -> Result<SchemaObject, GenerateError> {
    // Avoid a generic wrapper's `<...>` in the name: `$ref` fragments must be valid URIs.
    let name = format!("bool_or_struct::{}", config.type_name());
    if !generator.borrow().definitions().contains_key(&name) {
        // Match get_or_generate_schema's recursion guard.
        generator
            .borrow_mut()
            .definitions_mut()
            .insert(name.clone(), Schema::Bool(false));
        let object = get_or_generate_schema(config, generator, None)?;
        let mut boolean = generate_bool_schema();
        boolean.metadata().deprecated = true;
        let mut schema = generate_one_of_schema(&[boolean, object]);
        let mut metadata = config.make_metadata();
        metadata.add_custom_attribute(CustomAttribute::kv(
            constants::DOCS_META_ENUM_TAGGING,
            "untagged",
        ));
        apply_configurable_metadata(config, &mut schema, metadata);
        generator
            .borrow_mut()
            .definitions_mut()
            .insert(name.clone(), Schema::Object(schema));
    }

    let mut schema = get_schema_ref(generator, &name);
    if let Some(metadata) = overrides {
        config.validate_metadata(&metadata)?;
        apply_configurable_metadata(config, &mut schema, metadata);
    }
    Ok(schema)
}

fn get_schema_ref<S: AsRef<str>>(generator: &RefCell<SchemaGenerator>, name: S) -> SchemaObject {
    let ref_path = format!(
        "{}{}",
        generator.borrow().settings().definitions_path(),
        name.as_ref()
    );
    SchemaObject::new_ref(ref_path)
}

/// Asserts that the key type `K` generates a string-like schema, suitable for use in maps.
///
/// This function generates a schema for `K` and ensures that the resulting schema is explicitly,
/// but only, represented as a `string` data type. This is necessary to ensure that `K` can be used
/// as the key type for maps, as maps are represented by the `object` data type in JSON Schema,
/// which must have fields with valid string identifiers.
///
/// # Errors
///
/// If the schema is not a valid, string-like schema, an error variant will be returned describing
/// the issue.
pub(crate) fn assert_string_schema_for_map(
    config: &ConfigurableRef,
    generator: &RefCell<SchemaGenerator>,
    map_type: &'static str,
) -> Result<(), GenerateError> {
    let key_schema = get_or_generate_schema(config, generator, None)?;
    let key_type = config.type_name();

    // We need to force the schema to be treated as transparent so that when the schema generation
    // finalizes the schema, we don't throw an error due to a lack of title/description.
    let mut key_metadata = Metadata::default();
    key_metadata.set_transparent();

    let wrapped_schema = Schema::Object(key_schema);

    // Get a reference to the underlying schema if we're dealing with a reference, or just use what
    // we have if it's the actual definition.
    let generator = generator.borrow();
    let underlying_schema = if wrapped_schema.is_ref() {
        generator.dereference(&wrapped_schema)
    } else {
        Some(&wrapped_schema)
    };

    let is_string_like = match underlying_schema {
        Some(Schema::Object(schema_object)) => match schema_object.instance_type.as_ref() {
            Some(sov) => match sov {
                // Has to be a string.
                SingleOrVec::Single(it) => **it == InstanceType::String,
                // As long as there's only one instance type, and it's string, we're fine
                // with that, too.
                SingleOrVec::Vec(its) => {
                    its.len() == 1 && its.first().is_some_and(|it| it == &InstanceType::String)
                }
            },
            // We match explicitly, so a lack of declared instance types is not considered
            // valid here.
            None => false,
        },
        // We match explicitly, so boolean schemas aren't considered valid here.
        _ => false,
    };

    if is_string_like {
        Ok(())
    } else {
        Err(GenerateError::MapKeyNotStringLike { key_type, map_type })
    }
}

/// A value that distinguishes a generated enum variant from its siblings.
pub enum EnumDiscriminant {
    /// A named struct variant.
    Object,
    /// The schema of a scalar or newtype variant.
    Schema(Box<SchemaObject>),
}

impl EnumDiscriminant {
    /// Creates a discriminant from a variant schema.
    #[must_use]
    pub fn schema(schema: SchemaObject) -> Self {
        Self::Schema(Box::new(schema))
    }

    /// Creates a discriminant for a named struct variant.
    #[must_use]
    pub const fn object() -> Self {
        Self::Object
    }
}

/// Determines whether an enum schema is ambiguous based on discriminants of its variants.
#[must_use]
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "preserve the existing default-hasher API; broader hasher support is deferred"
)]
pub fn has_ambiguous_discriminants(
    discriminants: &HashMap<&'static str, EnumDiscriminant>,
) -> bool {
    // Firstly, if there's less than two discriminants, then there can't be any ambiguity.
    if discriminants.len() < 2 {
        return false;
    }

    discriminants
        .values()
        .enumerate()
        .any(|(index, discriminant)| {
            discriminants
                .values()
                .skip(index + 1)
                .any(|other| discriminants_overlap(discriminant, other))
        })
}

fn discriminants_overlap(left: &EnumDiscriminant, right: &EnumDiscriminant) -> bool {
    match (left, right) {
        (EnumDiscriminant::Object, EnumDiscriminant::Object) => true,
        (EnumDiscriminant::Object, EnumDiscriminant::Schema(schema))
        | (EnumDiscriminant::Schema(schema), EnumDiscriminant::Object) => {
            schema_instance_types(schema).is_none_or(|types| types.contains(&InstanceType::Object))
        }
        (EnumDiscriminant::Schema(left), EnumDiscriminant::Schema(right)) => {
            schemas_overlap(left, right)
        }
    }
}

fn schemas_overlap(left: &SchemaObject, right: &SchemaObject) -> bool {
    match (&left.const_value, &right.const_value) {
        (Some(left), Some(right)) => left == right,
        (Some(value), None) => schema_accepts_instance_type(right, instance_type_for_value(value)),
        (None, Some(value)) => schema_accepts_instance_type(left, instance_type_for_value(value)),
        (None, None) => match (schema_instance_types(left), schema_instance_types(right)) {
            (Some(left), Some(right)) => left.iter().any(|left| {
                right.iter().any(|right| {
                    left == right
                        || matches!(
                            (left, right),
                            (InstanceType::Integer, InstanceType::Number)
                                | (InstanceType::Number, InstanceType::Integer)
                        )
                })
            }),
            // Deliberately conservative: without direct instance types (for example, a nested
            // const-string schema), we cannot prove the variants disjoint, so use `anyOf`.
            _ => true,
        },
    }
}

fn schema_accepts_instance_type(schema: &SchemaObject, instance_type: InstanceType) -> bool {
    schema_instance_types(schema).is_none_or(|types| {
        types.contains(&instance_type)
            || matches!(
                (instance_type, types.as_slice()),
                (InstanceType::Integer, types) if types.contains(&InstanceType::Number)
            )
    })
}

fn schema_instance_types(schema: &SchemaObject) -> Option<Vec<InstanceType>> {
    if let Some(const_value) = schema.const_value.as_ref() {
        return Some(vec![instance_type_for_value(const_value)]);
    }

    schema.instance_type.as_ref().map(|types| match types {
        SingleOrVec::Single(instance_type) => vec![**instance_type],
        SingleOrVec::Vec(instance_types) => instance_types.clone(),
    })
}

fn instance_type_for_value(value: &Value) -> InstanceType {
    match value {
        Value::Null => InstanceType::Null,
        Value::Bool(_) => InstanceType::Boolean,
        Value::Number(number) if number.is_i64() || number.is_u64() => InstanceType::Integer,
        Value::Number(_) => InstanceType::Number,
        Value::String(_) => InstanceType::String,
        Value::Array(_) => InstanceType::Array,
        Value::Object(_) => InstanceType::Object,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_schema_generation_state_is_scoped_to_the_current_thread() {
        assert!(!is_generating_root_schema());

        let outer = SchemaGeneration::enable();
        assert!(is_generating_root_schema());
        std::thread::spawn(|| assert!(!is_generating_root_schema()))
            .join()
            .unwrap();

        {
            let _inner = SchemaGeneration::enable();
            assert!(is_generating_root_schema());
        }
        assert!(is_generating_root_schema());

        drop(outer);
        assert!(!is_generating_root_schema());
    }

    #[test]
    fn single_discriminant_is_not_ambiguous() {
        let discriminants =
            HashMap::from([("only", EnumDiscriminant::schema(generate_string_schema()))]);
        assert!(!has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn const_string_and_string_schema_are_ambiguous() {
        let discriminants = HashMap::from([
            (
                "fixed",
                EnumDiscriminant::schema(generate_const_string_schema("kind".to_string())),
            ),
            ("free", EnumDiscriminant::schema(generate_string_schema())),
        ]);

        assert!(has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn integer_and_number_schemas_are_ambiguous() {
        // Every integer also validates as a number, so these variants overlap.
        let discriminants = HashMap::from([
            (
                "int",
                EnumDiscriminant::schema(generate_number_schema::<i64>()),
            ),
            (
                "float",
                EnumDiscriminant::schema(generate_number_schema::<f64>()),
            ),
        ]);
        assert!(has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn identical_const_strings_are_ambiguous() {
        let discriminants = HashMap::from([
            (
                "a",
                EnumDiscriminant::schema(generate_const_string_schema("dup".to_string())),
            ),
            (
                "b",
                EnumDiscriminant::schema(generate_const_string_schema("dup".to_string())),
            ),
        ]);
        assert!(has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn disjoint_scalar_schemas_are_not_ambiguous() {
        // A string and an integer accept disjoint documents, so `oneOf` is preserved.
        let discriminants = HashMap::from([
            ("text", EnumDiscriminant::schema(generate_string_schema())),
            (
                "number",
                EnumDiscriminant::schema(generate_number_schema::<i64>()),
            ),
        ]);
        assert!(!has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn const_string_and_integer_schema_are_not_ambiguous() {
        let discriminants = HashMap::from([
            (
                "fixed",
                EnumDiscriminant::schema(generate_const_string_schema("kind".to_string())),
            ),
            (
                "number",
                EnumDiscriminant::schema(generate_number_schema::<i64>()),
            ),
        ]);
        assert!(!has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn distinct_const_strings_are_not_ambiguous() {
        let discriminants = HashMap::from([
            (
                "a",
                EnumDiscriminant::schema(generate_const_string_schema("a".to_string())),
            ),
            (
                "b",
                EnumDiscriminant::schema(generate_const_string_schema("b".to_string())),
            ),
        ]);
        assert!(!has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn object_discriminants_are_ambiguous() {
        let discriminants = HashMap::from([
            ("a", EnumDiscriminant::object()),
            ("b", EnumDiscriminant::object()),
        ]);
        assert!(has_ambiguous_discriminants(&discriminants));
    }

    #[test]
    fn object_and_scalar_schema_are_not_ambiguous() {
        // An object variant and a scalar variant accept disjoint documents.
        let discriminants = HashMap::from([
            ("obj", EnumDiscriminant::object()),
            ("scalar", EnumDiscriminant::schema(generate_string_schema())),
        ]);
        assert!(!has_ambiguous_discriminants(&discriminants));
    }
}
