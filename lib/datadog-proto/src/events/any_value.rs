use std::collections::BTreeMap;

use bytes::Bytes;
use ordered_float::NotNan;
use vector_core::event::{ObjectMap, Value};

use crate::trace::idx::{
    AnyValue, ArrayValue, InvalidStringRef, KeyValue, KeyValueList, StringTable,
    any_value::Value as IdxValue,
};

const BYTES_TAG_KEY: &str = "$bytes";
const ESCAPED_OBJECT_KEY: &str = "$object";

/// Wraps binary `bytesValue` / `meta_struct` data in a tagged object so it stays distinct from
/// UTF-8 strings across `vector-core` protobuf round-trips, which decode every `RawBytes` value as
/// `Value::Bytes`.
pub(super) fn bytes_value(bytes: Bytes) -> Value {
    Value::Object(ObjectMap::from([(
        BYTES_TAG_KEY.into(),
        Value::Bytes(bytes),
    )]))
}

pub(super) fn as_tagged_bytes(entries: &ObjectMap) -> Option<Bytes> {
    if entries.len() != 1 {
        return None;
    }
    match entries.get(BYTES_TAG_KEY)? {
        Value::Bytes(bytes) => Some(bytes.clone()),
        Value::String(text) => Some(Bytes::copy_from_slice(text.as_bytes())),
        _ => None,
    }
}

pub(super) fn as_escaped_object(entries: &ObjectMap) -> Option<&ObjectMap> {
    if entries.len() != 1 {
        return None;
    }
    entries.get(ESCAPED_OBJECT_KEY).and_then(Value::as_object)
}

fn escape_object_if_needed(object: ObjectMap) -> ObjectMap {
    if as_tagged_bytes(&object).is_some() || as_escaped_object(&object).is_some() {
        ObjectMap::from([(ESCAPED_OBJECT_KEY.into(), Value::Object(object))])
    } else {
        object
    }
}

pub(super) fn to_value(
    table: &StringTable<'_>,
    value: &AnyValue,
) -> Result<Value, InvalidStringRef> {
    match &value.value {
        None => Ok(Value::Null),
        Some(IdxValue::StringValueRef(index)) => Ok(Value::from(table.get(*index)?)),
        Some(IdxValue::BoolValue(bool_value)) => Ok(Value::from(*bool_value)),
        Some(IdxValue::IntValue(int_value)) => Ok(Value::from(*int_value)),
        Some(IdxValue::DoubleValue(double_value)) => Ok(float_value(*double_value)),
        Some(IdxValue::BytesValue(bytes)) => Ok(bytes_value(Bytes::copy_from_slice(bytes))),
        Some(IdxValue::ArrayValue(array)) => Ok(Value::Array(
            array
                .values
                .iter()
                .map(|item| to_value(table, item))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Some(IdxValue::KeyValueList(list)) => {
            let mut object = ObjectMap::new();
            for entry in &list.key_values {
                let key = table.get(entry.key)?;
                let item = entry
                    .value
                    .as_ref()
                    .map(|item| to_value(table, item))
                    .transpose()?
                    .unwrap_or(Value::Null);
                object.insert(key.into(), item);
            }
            Ok(Value::Object(escape_object_if_needed(object)))
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum UnsetAttribute {
    /// Chunk, payload, and link tags. An unset value is an empty string, matching the legacy
    /// tag conversion. A NaN double stays null so it still becomes the tag `"NaN"`.
    EmptyString,
    /// Span attributes. An unset value is omitted, so it does not block a promoted `env`,
    /// `version`, `component`, or `span.kind`. A NaN double stays null, becomes a null metric,
    /// and does block promotion.
    Skip,
    /// Span-event attributes. An unset value stays null, including array elements.
    Null,
}

pub(super) fn attributes_to_object(
    table: &StringTable<'_>,
    attributes: &BTreeMap<u32, AnyValue>,
    unset: UnsetAttribute,
) -> Result<ObjectMap, InvalidStringRef> {
    let mut object = ObjectMap::new();
    for (key_ref, value) in attributes {
        let item = match &value.value {
            None => match unset {
                UnsetAttribute::EmptyString => Value::from(""),
                UnsetAttribute::Skip => continue,
                UnsetAttribute::Null => Value::Null,
            },
            _ => to_value(table, value)?,
        };
        object.insert(table.get(*key_ref)?.into(), item);
    }
    Ok(object)
}

/// `NaN` is stored as [`Value::Null`]. Unset array elements and span-event attributes are also
/// stored as null, and [`Value`] cannot tell those cases apart. Encoding null as a NaN double
/// is the inverse for a double.
pub(super) fn from_value(interner: &mut super::native::Interner, value: &Value) -> AnyValue {
    let value = match value {
        Value::String(text) => IdxValue::StringValueRef(interner.intern(text)),
        Value::Bytes(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => IdxValue::StringValueRef(interner.intern(text)),
            Err(_) => IdxValue::BytesValue(bytes.to_vec()),
        },
        Value::Boolean(bool_value) => IdxValue::BoolValue(*bool_value),
        Value::Integer(int_value) => IdxValue::IntValue(*int_value),
        Value::Float(float_value) => IdxValue::DoubleValue(float_value.into_inner()),
        Value::Null => IdxValue::DoubleValue(f64::NAN),
        Value::Array(items) => IdxValue::ArrayValue(ArrayValue {
            values: items
                .iter()
                .map(|item| from_value(interner, item))
                .collect(),
        }),
        Value::Object(entries) => {
            if let Some(bytes) = as_tagged_bytes(entries) {
                IdxValue::BytesValue(bytes.to_vec())
            } else {
                let entries = as_escaped_object(entries).unwrap_or(entries);
                IdxValue::KeyValueList(KeyValueList {
                    key_values: entries
                        .iter()
                        .map(|(key, item)| KeyValue {
                            key: interner.intern(key),
                            value: Some(from_value(interner, item)),
                        })
                        .collect(),
                })
            }
        }
        Value::Timestamp(_) | Value::Regex(_) => {
            IdxValue::StringValueRef(interner.intern(&value.to_string_lossy()))
        }
    };
    AnyValue { value: Some(value) }
}

pub(super) fn object_to_attributes(
    interner: &mut super::native::Interner,
    object: &ObjectMap,
) -> BTreeMap<u32, AnyValue> {
    object
        .iter()
        .map(|(key, value)| (interner.intern(key), from_value(interner, value)))
        .collect()
}

pub(super) fn float_value(value: f64) -> Value {
    NotNan::new(value).map_or(Value::Null, Value::Float)
}
