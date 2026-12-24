#![no_main]

use bytes::Bytes;
use codecs::{NativeDeserializerConfig, decoding::format::Deserializer as _};
use libfuzzer_sys::fuzz_target;
use vector_core::config::LogNamespace;

fuzz_target!(|data: &[u8]| {
    // Exercise both protobuf decoding and conversion into Vector events. Malformed
    // input may return an error, but must not panic.
    drop(
        NativeDeserializerConfig
            .build()
            .parse(Bytes::copy_from_slice(data), LogNamespace::Vector),
    );
});
