mod any_value;
mod legacy;
mod native;

pub use legacy::{double_text_len, event_attribute_becomes_json, native_to_legacy};
pub use native::{decode_legacy_tracer_payload, decode_tracer_payload, encode_tracer_payload};

#[cfg(test)]
mod tests;
