//! Converts logs directly to and from the wire format of [`EventArray`](super::EventArray), without
//! rebuilding every event as generated types. Field numbers are those of `proto/event.proto`.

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

/// Writes the same bytes as the generated code, or returns their length if it is over `limit`.
pub(in crate::event) fn encode(logs: &[LogEvent], limit: usize) -> Result<Vec<u8>, usize> {
    let metadata: Vec<_> = logs
        .iter()
        .map(|log| Metadata::from(log.metadata().clone()))
        .collect();
    let mut measure = Measure::default();
    encode_logs(logs, &metadata, &mut measure);
    if measure.len > limit {
        return Err(measure.len);
    }
    let mut write = Write {
        buffer: Vec::with_capacity(measure.len),
        lengths: measure.lengths.into_iter(),
    };
    encode_logs(logs, &metadata, &mut write);
    Ok(write.buffer)
}

/// Lengths come before contents, so the same logs go through [`Measure`] and then [`Write`].
trait Output {
    fn nested(&mut self, tag: u32, encode: impl FnOnce(&mut Self));
    fn bytes(&mut self, bytes: &[u8]);
    fn message(&mut self, message: &impl Message);
}

#[derive(Default)]
struct Measure {
    len: usize,
    /// One per nested field, parents before their children.
    lengths: Vec<usize>,
}

impl Output for Measure {
    fn nested(&mut self, tag: u32, encode: impl FnOnce(&mut Self)) {
        let (index, start) = (self.lengths.len(), self.len);
        self.lengths.push(0);
        encode(self);
        let len = self.len - start;
        self.lengths[index] = len;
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
    buffer: Vec<u8>,
    lengths: std::vec::IntoIter<usize>,
}

impl Output for Write {
    fn nested(&mut self, tag: u32, encode: impl FnOnce(&mut Self)) {
        let len = self.lengths.next().expect("both passes are the same");
        encoding::encode_key(tag, WireType::LengthDelimited, &mut self.buffer);
        encoding::encode_varint(len as u64, &mut self.buffer);
        encode(self);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.buffer.put_slice(bytes);
    }

    fn message(&mut self, message: &impl Message) {
        message.encode_raw(&mut self.buffer);
    }
}

fn encode_logs(logs: &[LogEvent], metadata: &[Metadata], output: &mut impl Output) {
    output.nested(1, |output| {
        for (log, metadata) in logs.iter().zip(metadata) {
            output.nested(1, |output| encode_log(log, metadata, output));
        }
    });
}

fn encode_log(log: &LogEvent, metadata: &Metadata, output: &mut impl Output) {
    if let Value::Object(fields) = log.value() {
        encode_map(fields, output);
    } else {
        // Same dummy field as in `From<LogEvent> for WithMetadata<Log>`.
        encode_map(&ObjectMap::from([(".".into(), Value::Null)]), output);
        output.nested(2, |output| encode_value(log.value(), output));
    }
    output.nested(3, |output| encode_value(log.metadata().value(), output));
    output.nested(4, |output| output.message(metadata));
}

fn encode_map(fields: &ObjectMap, output: &mut impl Output) {
    for (key, value) in fields {
        output.nested(1, |output| {
            if !key.is_empty() {
                output.nested(1, |output| output.bytes(key.as_bytes()));
            }
            output.nested(2, |output| encode_value(value, output));
        });
    }
}

fn encode_value(value: &Value, output: &mut impl Output) {
    match value {
        Value::Bytes(bytes) => output.nested(1, |output| output.bytes(bytes)),
        Value::String(string) => output.nested(1, |output| output.bytes(string.as_bytes())),
        Value::Object(fields) => output.nested(7, |output| encode_map(fields, output)),
        Value::Array(items) => output.nested(8, |output| {
            for item in items {
                output.nested(1, |output| encode_value(item, output));
            }
        }),
        scalar => output.message(&encode_scalar(scalar.clone())),
    }
}

/// Returns `None` for anything unexpected, which is left to the generated code.
pub(in crate::event) fn decode(buffer: &[u8]) -> Option<Vec<LogEvent>> {
    match single_field(buffer)? {
        (1, logs) => decode_repeated(logs, decode_log),
        _ => None,
    }
}

fn decode_log(buffer: &[u8]) -> Option<LogEvent> {
    let (mut fields, mut value, mut metadata) = (Vec::new(), None, None);
    for field in split_fields(buffer) {
        match field? {
            (1, entry) => fields.push(decode_entry(entry, MAX_VALUE_NESTING_FRAMES)?),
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
    let value = value.unwrap_or_else(|| Value::Object(fields.into_iter().collect()));
    Some(LogEvent::from_parts(value, metadata?))
}

fn decode_entry(buffer: &[u8], frames_left: usize) -> Option<(KeyString, Value)> {
    let (mut key, mut value) = ("", None);
    for field in split_fields(buffer) {
        match field? {
            (1, field) => key = std::str::from_utf8(field).ok()?,
            (2, field) if value.is_none() => value = Some(decode_value(field, frames_left)?),
            _ => return None,
        }
    }
    Some((key.into(), value?))
}

fn decode_value(buffer: &[u8], frames_left: usize) -> Option<Value> {
    match single_field(buffer) {
        Some((1, bytes)) => Some(Value::Bytes(Bytes::copy_from_slice(bytes))),
        Some((7, map)) => {
            let frames_left = frames_left.checked_sub(OBJECT_FRAME_COST)?;
            decode_repeated(map, |entry| decode_entry(entry, frames_left)).map(Value::Object)
        }
        Some((8, array)) => {
            let frames_left = frames_left.checked_sub(ARRAY_FRAME_COST)?;
            decode_repeated(array, |item| decode_value(item, frames_left)).map(Value::Array)
        }
        _ => decode_scalar(super::Value::decode(buffer).ok()?).ok()?,
    }
}

/// Decodes a message that only has a repeated field 1.
fn decode_repeated<T, C: FromIterator<T>>(
    buffer: &[u8],
    decode: impl Fn(&[u8]) -> Option<T>,
) -> Option<C> {
    split_fields(buffer)
        .map(|field| match field? {
            (1, item) => decode(item),
            _ => None,
        })
        .collect()
}

fn single_field(buffer: &[u8]) -> Option<(u32, &[u8])> {
    let mut fields = split_fields(buffer);
    let field = fields.next()?;
    if fields.next().is_some() { None } else { field }
}

/// Yields the tag and contents of each field, or `None` for one that is not length-delimited.
fn split_fields(mut buffer: &[u8]) -> impl Iterator<Item = Option<(u32, &[u8])>> {
    std::iter::from_fn(move || {
        (!buffer.is_empty()).then(|| {
            let (tag, WireType::LengthDelimited) = encoding::decode_key(&mut buffer).ok()? else {
                return None;
            };
            let len = encoding::decode_varint(&mut buffer).ok()?.try_into().ok()?;
            let field;
            (field, buffer) = buffer.split_at_checked(len)?;
            Some((tag, field))
        })
    })
}
