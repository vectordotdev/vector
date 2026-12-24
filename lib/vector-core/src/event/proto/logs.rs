//! Converts logs directly to and from the wire format of [`EventArray`](super::EventArray). The
//! generated types would rebuild every event as a second tree.

use bytes::{BufMut, Bytes};
use prost::{
    Message,
    encoding::{self, WireType},
};
use vrl::value::{KeyString, ObjectMap, Value};

use super::{Metadata, decode_value as decode_scalar, encode_value as encode_scalar};
use crate::event::{EventMetadata, LogEvent};

/// Writes the same bytes as the generated code.
pub(in crate::event) fn encode(logs: &[LogEvent]) -> Vec<u8> {
    let mut buf = Vec::new();
    put_nested(1, &mut buf, |buf| {
        for log in logs {
            put_nested(1, buf, |buf| put_log(log, buf));
        }
    });
    buf
}

fn put_log(log: &LogEvent, buf: &mut Vec<u8>) {
    if let Value::Object(fields) = log.value() {
        put_fields(fields, buf);
    } else {
        // Same dummy field as in `From<LogEvent> for WithMetadata<Log>`.
        put_fields(&ObjectMap::from([(".".into(), Value::Null)]), buf);
        put_nested(2, buf, |buf| put_value(log.value(), buf));
    }
    put_nested(3, buf, |buf| put_value(log.metadata().value(), buf));
    encoding::message::encode(4, &Metadata::from(log.metadata().clone()), buf);
}

fn put_fields(fields: &ObjectMap, buf: &mut Vec<u8>) {
    for (key, value) in fields {
        put_nested(1, buf, |buf| {
            if !key.is_empty() {
                put_nested(1, buf, |buf| buf.put_slice(key.as_bytes()));
            }
            put_nested(2, buf, |buf| put_value(value, buf));
        });
    }
}

fn put_value(value: &Value, buf: &mut Vec<u8>) {
    match value {
        Value::Object(fields) => put_nested(7, buf, |buf| put_fields(fields, buf)),
        Value::Array(items) => put_nested(8, buf, |buf| {
            for item in items {
                put_nested(1, buf, |buf| put_value(item, buf));
            }
        }),
        Value::Bytes(bytes) => put_nested(1, buf, |buf| buf.put_slice(bytes)),
        scalar => encode_scalar(scalar.clone()).encode_raw(buf),
    }
}

/// Writes a length-delimited field, and makes room for its length once that is known.
fn put_nested(tag: u32, buf: &mut Vec<u8>, put: impl FnOnce(&mut Vec<u8>)) {
    encoding::encode_key(tag, WireType::LengthDelimited, buf);
    let start = buf.len();
    buf.put_u8(0); // Enough for most lengths.
    put(buf);
    let len = buf.len() - start - 1;
    let extra = encoding::encoded_len_varint(len as u64) - 1;
    if extra > 0 {
        buf.put_bytes(0, extra);
        buf.copy_within(start + 1..=start + len, start + 1 + extra);
    }
    let mut prefix = &mut buf[start..];
    encoding::encode_varint(len as u64, &mut prefix);
}

/// Returns `None` for anything unexpected, which is left to the generated code.
pub(in crate::event) fn decode(buf: &[u8]) -> Option<Vec<LogEvent>> {
    let [(1, logs)] = fields(buf).collect::<Option<Vec<_>>>()?[..] else {
        return None;
    };
    fields(logs)
        .map(|log| match log? {
            (1, log) => decode_log(log),
            _ => None,
        })
        .collect()
}

fn decode_log(buf: &[u8]) -> Option<LogEvent> {
    let (mut map, mut value, mut metadata) = (Vec::new(), None, None);
    for field in fields(buf) {
        match field? {
            (1, entry) => map.push(decode_entry(entry)?),
            (2, field) => value = Some(decode_value(field)?),
            (3, _) => {} // Deprecated copy of the value in the full metadata.
            (4, field) => {
                metadata = Some(EventMetadata::try_from(Metadata::decode(field).ok()?).ok()?);
            }
            _ => return None,
        }
    }
    let value = value.unwrap_or_else(|| Value::Object(map.into_iter().collect()));
    Some(LogEvent::from_parts(value, metadata?))
}

fn decode_entry(buf: &[u8]) -> Option<(KeyString, Value)> {
    let (mut key, mut value) = ("", None);
    for field in fields(buf) {
        match field? {
            (1, field) => key = std::str::from_utf8(field).ok()?,
            (2, field) => value = Some(decode_value(field)?),
            _ => return None,
        }
    }
    Some((key.into(), value?))
}

fn decode_value(buf: &[u8]) -> Option<Value> {
    let mut kinds = fields(buf);
    match (kinds.next()?, kinds.next()) {
        (Some((1, bytes)), None) => Some(Value::Bytes(Bytes::copy_from_slice(bytes))),
        (Some((7, map)), None) => fields(map)
            .map(|entry| match entry? {
                (1, entry) => decode_entry(entry),
                _ => None,
            })
            .collect::<Option<_>>()
            .map(Value::Object),
        (Some((8, array)), None) => fields(array)
            .map(|item| match item? {
                (1, item) => decode_value(item),
                _ => None,
            })
            .collect::<Option<_>>()
            .map(Value::Array),
        _ => decode_scalar(super::Value::decode(buf).ok()?).ok()?,
    }
}

/// Splits a message into its tags and contents. Yields `None` at the first field that is not
/// length-delimited.
fn fields(mut buf: &[u8]) -> impl Iterator<Item = Option<(u32, &[u8])>> {
    std::iter::from_fn(move || {
        (!buf.is_empty()).then(|| {
            let (tag, WireType::LengthDelimited) = encoding::decode_key(&mut buf).ok()? else {
                return None;
            };
            let len = encoding::decode_varint(&mut buf).ok()?.try_into().ok()?;
            let field;
            (field, buf) = buf.split_at_checked(len)?;
            Some((tag, field))
        })
    })
}
