//! Converts logs directly to and from the wire format of [`EventArray`](super::EventArray). The
//! generated types would rebuild every event as a second tree.

use bytes::{BufMut, Bytes};
use prost::{
    Message,
    encoding::{self, WireType},
};
use vrl::value::{KeyString, ObjectMap, Value};

use super::{Metadata, decode_value as decode_scalar, encode_value as encode_scalar};
use crate::event::{
    EventMetadata, LogEvent,
    ser::{ARRAY_FRAME_COST, MAX_VALUE_NESTING_FRAMES, OBJECT_FRAME_COST},
};

/// Writes the same bytes as the generated code, or returns the size that they need if it is over
/// `limit`.
pub(in crate::event) fn encode(logs: &[LogEvent], limit: usize) -> Result<Vec<u8>, usize> {
    let metadata: Vec<_> = logs
        .iter()
        .map(|log| Metadata::from(log.metadata().clone()))
        .collect();
    let mut measure = Measure::default();
    put_logs(logs, &metadata, &mut measure);
    if measure.len > limit {
        return Err(measure.len);
    }
    let mut write = Write {
        buf: Vec::with_capacity(measure.len),
        nested: measure.nested.into_iter(),
    };
    put_logs(logs, &metadata, &mut write);
    Ok(write.buf)
}

/// Runs twice over the same logs: lengths come before contents, so they are measured first.
trait Output {
    fn nested(&mut self, tag: u32, put: impl FnOnce(&mut Self));
    fn bytes(&mut self, bytes: &[u8]);
    fn message(&mut self, message: &impl Message);
}

#[derive(Default)]
struct Measure {
    len: usize,
    /// The length of every nested field, parents before their children.
    nested: Vec<usize>,
}

impl Output for Measure {
    fn nested(&mut self, tag: u32, put: impl FnOnce(&mut Self)) {
        let (index, start) = (self.nested.len(), self.len);
        self.nested.push(0);
        put(self);
        let len = self.len - start;
        self.nested[index] = len;
        self.len += encoding::key_len(tag) + encoding::encoded_len_varint(len as u64);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.len += bytes.len();
    }

    fn message(&mut self, message: &impl Message) {
        self.len += message.encoded_len();
    }
}

struct Write {
    buf: Vec<u8>,
    nested: std::vec::IntoIter<usize>,
}

impl Output for Write {
    fn nested(&mut self, tag: u32, put: impl FnOnce(&mut Self)) {
        let len = self.nested.next().expect("both passes are the same");
        encoding::encode_key(tag, WireType::LengthDelimited, &mut self.buf);
        encoding::encode_varint(len as u64, &mut self.buf);
        put(self);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.buf.put_slice(bytes);
    }

    fn message(&mut self, message: &impl Message) {
        message.encode_raw(&mut self.buf);
    }
}

fn put_logs(logs: &[LogEvent], metadata: &[Metadata], out: &mut impl Output) {
    out.nested(1, |out| {
        for (log, metadata) in logs.iter().zip(metadata) {
            out.nested(1, |out| put_log(log, metadata, out));
        }
    });
}

fn put_log(log: &LogEvent, metadata: &Metadata, out: &mut impl Output) {
    if let Value::Object(fields) = log.value() {
        put_fields(fields, out);
    } else {
        // Same dummy field as in `From<LogEvent> for WithMetadata<Log>`.
        put_fields(&ObjectMap::from([(".".into(), Value::Null)]), out);
        out.nested(2, |out| put_value(log.value(), out));
    }
    out.nested(3, |out| put_value(log.metadata().value(), out));
    out.nested(4, |out| out.message(metadata));
}

fn put_fields(fields: &ObjectMap, out: &mut impl Output) {
    for (key, value) in fields {
        out.nested(1, |out| {
            if !key.is_empty() {
                out.nested(1, |out| out.bytes(key.as_bytes()));
            }
            out.nested(2, |out| put_value(value, out));
        });
    }
}

fn put_value(value: &Value, out: &mut impl Output) {
    match value {
        Value::Object(fields) => out.nested(7, |out| put_fields(fields, out)),
        Value::Array(items) => out.nested(8, |out| {
            for item in items {
                out.nested(1, |out| put_value(item, out));
            }
        }),
        Value::Bytes(bytes) => out.nested(1, |out| out.bytes(bytes)),
        scalar => out.message(&encode_scalar(scalar.clone())),
    }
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
            (1, entry) => map.push(decode_entry(entry, MAX_VALUE_NESTING_FRAMES)?),
            (2, field) if value.is_none() => {
                value = Some(decode_value(field, MAX_VALUE_NESTING_FRAMES)?);
            }
            (3, _) => {} // Deprecated copy of the value in the full metadata.
            (4, field) if metadata.is_none() => {
                metadata = Some(EventMetadata::try_from(Metadata::decode(field).ok()?).ok()?);
            }
            _ => return None,
        }
    }
    let value = value.unwrap_or_else(|| Value::Object(map.into_iter().collect()));
    Some(LogEvent::from_parts(value, metadata?))
}

fn decode_entry(buf: &[u8], budget: usize) -> Option<(KeyString, Value)> {
    let (mut key, mut value) = ("", None);
    for field in fields(buf) {
        match field? {
            (1, field) => key = std::str::from_utf8(field).ok()?,
            (2, field) if value.is_none() => value = Some(decode_value(field, budget)?),
            _ => return None,
        }
    }
    Some((key.into(), value?))
}

/// `budget` is what is left of [`MAX_VALUE_NESTING_FRAMES`].
fn decode_value(buf: &[u8], budget: usize) -> Option<Value> {
    let mut kinds = fields(buf);
    match (kinds.next()?, kinds.next()) {
        (Some((1, bytes)), None) => Some(Value::Bytes(Bytes::copy_from_slice(bytes))),
        (Some((7, map)), None) => {
            let budget = budget.checked_sub(OBJECT_FRAME_COST)?;
            fields(map)
                .map(|entry| match entry? {
                    (1, entry) => decode_entry(entry, budget),
                    _ => None,
                })
                .collect::<Option<_>>()
                .map(Value::Object)
        }
        (Some((8, array)), None) => {
            let budget = budget.checked_sub(ARRAY_FRAME_COST)?;
            fields(array)
                .map(|item| match item? {
                    (1, item) => decode_value(item, budget),
                    _ => None,
                })
                .collect::<Option<_>>()
                .map(Value::Array)
        }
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
