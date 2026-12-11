use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::Hash,
    net::{Ipv4Addr, SocketAddr},
    num::{
        NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroU8, NonZeroU16, NonZeroU32,
        NonZeroU64, NonZeroUsize,
    },
    path::PathBuf,
    time::Duration,
};

use indexmap::IndexMap;
use serde_json::{Number, Value};
use vector_config_common::{attributes::CustomAttribute, constants, validation::Validation};
use vrl::value::KeyString;

use crate::{
    Configurable, GenerateError, Metadata, ToValue,
    num::ConfigurableNumber,
    schema::{
        SchemaGenerator, SchemaObject, assert_string_schema_for_map, generate_array_schema,
        generate_bool_schema, generate_map_schema, generate_number_schema,
        generate_optional_schema, generate_set_schema, generate_string_schema,
    },
    str::ConfigurableString,
};

// Unit type.
impl Configurable for () {
    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        // Using a unit type in a configuration-related type is never actually valid.
        Err(GenerateError::InvalidType)
    }
}

impl ToValue for () {
    fn to_value(&self) -> Value {
        Value::Null
    }
}

// Heap allocation does not change the configuration representation.
impl<T: Configurable> Configurable for Box<T> {
    fn referenceable_name() -> Option<&'static str> {
        T::referenceable_name()
    }
    fn is_optional() -> bool {
        T::is_optional()
    }
    fn metadata() -> Metadata {
        T::metadata()
    }
    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        T::validate_metadata(metadata)
    }
    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        T::generate_schema(generator)
    }
}

impl<T: ToValue> ToValue for Box<T> {
    fn to_value(&self) -> Value {
        self.as_ref().to_value()
    }
}

// Null and boolean.
impl<T> Configurable for Option<T>
where
    T: Configurable + ToValue + 'static,
{
    fn referenceable_name() -> Option<&'static str> {
        match T::referenceable_name() {
            None => None,
            Some(_) => Some(std::any::type_name::<Self>()),
        }
    }

    fn is_optional() -> bool {
        true
    }

    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        // We have to convert from `Metadata` to `Metadata` which erases the default value.
        let converted = metadata.convert();
        T::validate_metadata(&converted)
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        generate_optional_schema(&T::as_configurable_ref(), generator)
    }
}

impl<T: ToValue> ToValue for Option<T> {
    fn to_value(&self) -> Value {
        match self {
            None => Value::Null,
            Some(inner) => inner.to_value(),
        }
    }
}

impl Configurable for bool {
    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        Ok(generate_bool_schema())
    }
}

impl ToValue for bool {
    fn to_value(&self) -> Value {
        Value::Bool(*self)
    }
}

// Strings.
impl Configurable for String {
    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        Ok(generate_string_schema())
    }
}

impl ToValue for String {
    fn to_value(&self) -> Value {
        Value::String(self.clone())
    }
}

impl Configurable for KeyString {
    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        Ok(generate_string_schema())
    }
}

impl ToValue for KeyString {
    fn to_value(&self) -> Value {
        Value::String(self.clone().into())
    }
}

impl Configurable for char {
    fn metadata() -> Metadata {
        let mut metadata = Metadata::with_transparent(true);
        metadata.add_validation(Validation::Length {
            minimum: Some(1),
            maximum: Some(1),
        });
        metadata
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        Ok(generate_string_schema())
    }
}

impl ToValue for char {
    fn to_value(&self) -> Value {
        Value::String(format!("{self}"))
    }
}

// Numbers.
macro_rules! impl_configurable_numeric {
    ($ty:ty => $into:expr) => {
        impl Configurable for $ty {
            fn metadata() -> Metadata {
                let mut metadata = Metadata::with_transparent(true);
                let numeric_type = <Self as ConfigurableNumber>::class();
                metadata.add_custom_attribute(CustomAttribute::kv(
                    constants::DOCS_META_NUMERIC_TYPE,
                    numeric_type,
                ));

                metadata
            }

            fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
                $crate::__ensure_numeric_validation_bounds::<Self>(metadata)
            }

            fn generate_schema(
                _: &RefCell<SchemaGenerator>,
            ) -> Result<SchemaObject, GenerateError> {
                Ok(generate_number_schema::<Self>())
            }
        }

        impl ToValue for $ty {
            fn to_value(&self) -> Value {
                let into = $into;
                Value::Number(into(*self))
            }
        }
    };
}

impl_configurable_numeric!(u8 => Into::into);
impl_configurable_numeric!(u16 => Into::into);
impl_configurable_numeric!(u32 => Into::into);
impl_configurable_numeric!(u64 => Into::into);
impl_configurable_numeric!(usize => Into::into);
impl_configurable_numeric!(i8 => Into::into);
impl_configurable_numeric!(i16 => Into::into);
impl_configurable_numeric!(i32 => Into::into);
impl_configurable_numeric!(i64 => Into::into);
impl_configurable_numeric!(isize => Into::into);
impl_configurable_numeric!(f32 => |v| Number::from_f64(f64::from(v)).expect("Could not convert number to JSON"));
impl_configurable_numeric!(f64 => |v| Number::from_f64(v).expect("Could not convert number to JSON"));
impl_configurable_numeric!(NonZeroU8 => |v: NonZeroU8| v.get().into());
impl_configurable_numeric!(NonZeroU16 => |v: NonZeroU16| v.get().into());
impl_configurable_numeric!(NonZeroU32 => |v: NonZeroU32| v.get().into());
impl_configurable_numeric!(NonZeroU64 => |v: NonZeroU64| v.get().into());
impl_configurable_numeric!(NonZeroI8 => |v: NonZeroI8| v.get().into());
impl_configurable_numeric!(NonZeroI16 => |v: NonZeroI16| v.get().into());
impl_configurable_numeric!(NonZeroI32 => |v: NonZeroI32| v.get().into());
impl_configurable_numeric!(NonZeroI64 => |v: NonZeroI64| v.get().into());
impl_configurable_numeric!(NonZeroUsize => |v: NonZeroUsize| v.get().into());

// Arrays and maps.
impl<T> Configurable for Vec<T>
where
    T: Configurable + ToValue + 'static,
{
    fn metadata() -> Metadata {
        T::metadata().convert()
    }

    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        let converted = metadata.convert();
        T::validate_metadata(&converted)
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        generate_array_schema(&T::as_configurable_ref(), generator)
    }
}

impl<T: ToValue> ToValue for Vec<T> {
    fn to_value(&self) -> Value {
        Value::Array(self.iter().map(ToValue::to_value).collect())
    }
}

impl<K, V> Configurable for BTreeMap<K, V>
where
    K: ConfigurableString + Ord + ToValue + 'static,
    V: Configurable + ToValue + 'static,
{
    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        let converted = metadata.convert();
        V::validate_metadata(&converted)
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        // Make sure our key type is _truly_ a string schema.
        assert_string_schema_for_map(
            &K::as_configurable_ref(),
            generator,
            std::any::type_name::<Self>(),
        )?;

        generate_map_schema(&V::as_configurable_ref(), generator)
    }
}

impl<K, V> ToValue for BTreeMap<K, V>
where
    K: ToString,
    V: ToValue,
{
    fn to_value(&self) -> Value {
        Value::Object(
            self.iter()
                .map(|(k, v)| (k.to_string(), v.to_value()))
                .collect(),
        )
    }
}

impl<V> Configurable for BTreeSet<V>
where
    V: Configurable + ToValue + Eq + Hash + 'static,
{
    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        let converted = metadata.convert();
        V::validate_metadata(&converted)
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        generate_set_schema(&V::as_configurable_ref(), generator)
    }
}

impl<V: ToValue> ToValue for BTreeSet<V> {
    fn to_value(&self) -> Value {
        Value::Array(self.iter().map(ToValue::to_value).collect())
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "preserve the existing default-hasher API; broader hasher support is deferred"
)]
impl<K, V> Configurable for HashMap<K, V>
where
    K: ConfigurableString + ToValue + Hash + Eq + 'static,
    V: Configurable + ToValue + 'static,
{
    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        let converted = metadata.convert();
        V::validate_metadata(&converted)
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        // Make sure our key type is _truly_ a string schema.
        assert_string_schema_for_map(
            &K::as_configurable_ref(),
            generator,
            std::any::type_name::<Self>(),
        )?;

        generate_map_schema(&V::as_configurable_ref(), generator)
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "preserve the existing default-hasher API; broader hasher support is deferred"
)]
impl<K, V> ToValue for HashMap<K, V>
where
    K: ToString,
    V: ToValue,
{
    fn to_value(&self) -> Value {
        Value::Object(
            self.iter()
                .map(|(k, v)| (k.to_string(), v.to_value()))
                .collect(),
        )
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "preserve the existing default-hasher API; broader hasher support is deferred"
)]
impl<V> Configurable for HashSet<V>
where
    V: Configurable + ToValue + Eq + Hash + 'static,
{
    fn metadata() -> Metadata {
        Metadata::with_transparent(true)
    }

    fn validate_metadata(metadata: &Metadata) -> Result<(), GenerateError> {
        let converted = metadata.convert();
        V::validate_metadata(&converted)
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        generate_set_schema(&V::as_configurable_ref(), generator)
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "preserve the existing default-hasher API; broader hasher support is deferred"
)]
impl<V> ToValue for HashSet<V>
where
    V: ToValue,
{
    fn to_value(&self) -> Value {
        Value::Array(self.iter().map(ToValue::to_value).collect())
    }
}

// Additional types that do not map directly to scalars.
impl Configurable for SocketAddr {
    fn referenceable_name() -> Option<&'static str> {
        Some("stdlib::SocketAddr")
    }

    fn metadata() -> Metadata {
        let mut metadata = Metadata::default();
        metadata.set_description("An internet socket address, either IPv4 or IPv6.");
        metadata
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        // TODO: We don't need anything other than a string schema to (de)serialize a `SocketAddr`,
        // but we eventually should have validation since the format for the possible permutations
        // is well-known and can be easily codified.
        Ok(generate_string_schema())
    }
}

impl ToValue for SocketAddr {
    fn to_value(&self) -> Value {
        Value::String(self.to_string())
    }
}

impl Configurable for Ipv4Addr {
    fn referenceable_name() -> Option<&'static str> {
        Some("stdlib::Ipv4Addr")
    }

    fn metadata() -> Metadata {
        let mut metadata = Metadata::default();
        metadata.set_description("An IPv4 address.");
        metadata
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        // TODO: We don't need anything other than a string schema to (de)serialize a `Ipv4Addr`,
        // but we eventually should have validation since the format for the possible permutations
        // is well-known and can be easily codified.
        Ok(generate_string_schema())
    }
}

impl ToValue for Ipv4Addr {
    fn to_value(&self) -> Value {
        Value::String(self.to_string())
    }
}

impl Configurable for PathBuf {
    fn referenceable_name() -> Option<&'static str> {
        Some("stdlib::PathBuf")
    }

    fn metadata() -> Metadata {
        // Taken from
        // https://stackoverflow.com/questions/44289075/regular-expression-to-validate-windows-and-linux-path-with-extension
        // and manually checked against common Linux and Windows paths. It's probably not 100% correct, but it
        // definitely covers the most basic cases.
        const PATH_REGEX: &str = r#"(\/.*|[a-zA-Z]:\\(?:([^<>:"\/\\|?*]*[^<>:"\/\\|?*.]\\|..\\)*([^<>:"\/\\|?*]*[^<>:"\/\\|?*.]\\?|..\\))?)"#;

        let mut metadata = Metadata::default();
        metadata.set_description("A file path.");

        metadata.add_validation(Validation::Pattern(PATH_REGEX.to_string()));

        metadata
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        Ok(generate_string_schema())
    }
}

impl ToValue for PathBuf {
    fn to_value(&self) -> Value {
        Value::String(self.display().to_string())
    }
}

// The use of `Duration` is deprecated and will be removed in a future version
impl Configurable for Duration {
    fn referenceable_name() -> Option<&'static str> {
        Some("stdlib::Duration")
    }

    fn metadata() -> Metadata {
        let mut metadata = Metadata::default();
        metadata.set_description("An duration of time.");
        metadata
    }

    fn generate_schema(_: &RefCell<SchemaGenerator>) -> Result<SchemaObject, GenerateError> {
        let mut properties = IndexMap::default();
        properties.insert("secs".into(), generate_number_schema::<u64>());
        properties.insert("nanos".into(), generate_number_schema::<u32>());

        let mut required = BTreeSet::default();
        required.insert("secs".into());
        required.insert("nanos".into());

        Ok(crate::schema::generate_struct_schema(
            properties, required, None,
        ))
    }
}

impl ToValue for Duration {
    fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("Could not convert duration to JSON")
    }
}

#[cfg(test)]
mod boxed_tests {
    use super::*;
    use crate::schema::generate_root_schema;

    #[test]
    fn boxed_configuration_preserves_schema_and_value() {
        let boxed = generate_root_schema::<Box<String>>().unwrap();
        let unboxed = generate_root_schema::<String>().unwrap();
        assert_eq!(
            serde_json::to_value(boxed).unwrap(),
            serde_json::to_value(unboxed).unwrap()
        );
        assert_eq!(
            Box::new(String::from("histogram")).to_value(),
            Value::from("histogram")
        );
        assert!(<Box<Option<String>> as Configurable>::is_optional());
    }
}
