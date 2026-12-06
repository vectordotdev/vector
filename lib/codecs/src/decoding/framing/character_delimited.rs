use bytes::{Buf, Bytes, BytesMut};
use memchr::memchr;
use tokio_util::codec::Decoder;
use tracing::{trace, warn};
use vector_common::internal_event::emit;
use vector_config::configurable_component;
use vector_core::serde::AsciiChar;

use super::BoxedFramingError;
use crate::internal_events::DecoderFrameTooLongError;

/// The behavior to apply when a frame exceeds the maximum allowed byte size.
#[configurable_component]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OversizedAction {
    /// Drop the entire oversized frame.
    #[default]
    Drop,

    /// Truncate the frame to the maximum allowed size and emit the partial content.
    ///
    /// The remainder of the oversized frame is discarded up to the next delimiter.
    Truncate,
}

/// Config used to build a `CharacterDelimitedDecoder`.
#[configurable_component]
#[derive(Debug, Clone)]
pub struct CharacterDelimitedDecoderConfig {
    /// Options for the character delimited decoder.
    pub character_delimited: CharacterDelimitedDecoderOptions,
}

impl CharacterDelimitedDecoderConfig {
    /// Creates a `CharacterDelimitedDecoderConfig` with the specified delimiter and default max length.
    #[must_use]
    pub const fn new(delimiter: AsciiChar) -> Self {
        Self {
            character_delimited: CharacterDelimitedDecoderOptions::new(delimiter, None),
        }
    }
    /// Build the `CharacterDelimitedDecoder` from this configuration.
    #[must_use]
    pub const fn build(&self) -> CharacterDelimitedDecoder {
        let oversized_action = self.character_delimited.oversized_action;
        if let Some(max_length) = self.character_delimited.max_length {
            CharacterDelimitedDecoder::new_with_max_length(
                self.character_delimited.delimiter.as_byte(),
                max_length,
            )
            .with_oversized_action(oversized_action)
        } else {
            CharacterDelimitedDecoder::new(self.character_delimited.delimiter.as_byte())
        }
    }
}

/// Options for building a `CharacterDelimitedDecoder`.
#[configurable_component]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterDelimitedDecoderOptions {
    /// The character that delimits byte sequences.
    pub delimiter: AsciiChar,

    /// The maximum length of the byte buffer.
    ///
    /// This length does *not* include the trailing delimiter.
    ///
    /// By default, no maximum length is enforced. If events are malformed, this can lead to
    /// additional resource usage as events continue to be buffered in memory, and can potentially
    /// lead to memory exhaustion in extreme cases.
    ///
    /// If there is a risk of processing malformed data, such as logs with user-controlled input,
    /// consider setting the maximum length to a reasonably large value as a safety net. This
    /// prevents processing from being unbounded.
    #[serde(skip_serializing_if = "vector_core::serde::is_default")]
    pub max_length: Option<usize>,

    /// The behavior when a frame exceeds `max_length`.
    ///
    /// When set to `drop` (the default), the entire oversized frame is discarded.
    /// When set to `truncate`, the frame is truncated to `max_length` bytes and the
    /// remainder is discarded up to the next delimiter.
    ///
    /// This option has no effect if `max_length` is not set.
    #[serde(default, skip_serializing_if = "vector_core::serde::is_default")]
    pub oversized_action: OversizedAction,
}

impl CharacterDelimitedDecoderOptions {
    /// Create a `CharacterDelimitedDecoderOptions` with a delimiter and optional `max_length`.
    #[must_use]
    pub const fn new(delimiter: AsciiChar, max_length: Option<usize>) -> Self {
        Self {
            delimiter,
            max_length,
            oversized_action: OversizedAction::Drop,
        }
    }
}

/// A decoder for handling bytes that are delimited by (a) chosen character(s).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct CharacterDelimitedDecoder {
    /// The delimiter used to separate byte sequences.
    pub delimiter: u8,
    /// The maximum length of the byte buffer.
    pub max_length: usize,
    /// The behavior when a frame exceeds `max_length`.
    pub oversized_action: OversizedAction,
    /// Whether the decoder is skipping the rest of an oversized frame, up to the next delimiter.
    discarding: bool,
}

impl CharacterDelimitedDecoder {
    /// Creates a `CharacterDelimitedDecoder` with the specified delimiter.
    #[must_use]
    pub const fn new(delimiter: u8) -> Self {
        CharacterDelimitedDecoder {
            delimiter,
            max_length: usize::MAX,
            oversized_action: OversizedAction::Drop,
            discarding: false,
        }
    }

    /// Creates a `CharacterDelimitedDecoder` with a maximum frame length limit.
    ///
    /// Any frames longer than `max_length` bytes will be discarded entirely.
    #[must_use]
    pub const fn new_with_max_length(delimiter: u8, max_length: usize) -> Self {
        CharacterDelimitedDecoder {
            max_length,
            ..CharacterDelimitedDecoder::new(delimiter)
        }
    }

    /// Sets the behavior when a frame exceeds `max_length`.
    #[must_use]
    pub const fn with_oversized_action(mut self, action: OversizedAction) -> Self {
        self.oversized_action = action;
        self
    }

    /// Returns the maximum frame length when decoding.
    #[must_use]
    pub const fn max_length(&self) -> usize {
        self.max_length
    }

    /// Whether the decoder is skipping the rest of an oversized frame.
    #[cfg(test)]
    pub(super) const fn is_discarding(&self) -> bool {
        self.discarding
    }
}

impl CharacterDelimitedDecoder {
    /// Handles a buffer that already holds more than `max_length` bytes without a delimiter.
    ///
    /// The buffered bytes are released and the rest of the frame is discarded as it arrives, so
    /// a peer that never sends a delimiter cannot grow the buffer without bound.
    fn handle_oversized_partial_frame(&mut self, buf: &mut BytesMut) -> Option<Bytes> {
        self.discarding = true;
        match self.oversized_action {
            OversizedAction::Drop => {
                emit(DecoderFrameTooLongError {
                    length: buf.len(),
                    max_length: self.max_length,
                });
                buf.clear();
                None
            }
            OversizedAction::Truncate => {
                warn!(
                    message = "Truncating frame larger than max_length.",
                    buffered_len = buf.len(),
                    max_length = self.max_length,
                );
                let frame = buf.split_to(self.max_length).freeze();
                buf.clear();
                Some(frame)
            }
        }
    }
}

impl Decoder for CharacterDelimitedDecoder {
    type Item = Bytes;
    type Error = BoxedFramingError;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Bytes>, Self::Error> {
        loop {
            // This function has the following goal: we are searching for
            // sub-buffers delimited by `self.delimiter` with size no more than
            // `self.max_length`. If a sub-buffer is found that exceeds
            // `self.max_length` we either discard it or truncate it (depending
            // on `self.oversized_action`), else we return it.
            //
            // The limit is enforced as data arrives: once more than
            // `self.max_length` bytes are buffered without a delimiter, the
            // frame is handled as oversized and the rest of it is skipped up to
            // the next delimiter, instead of being buffered.
            if self.discarding {
                let Some(next_delimiter_idx) = memchr(self.delimiter, buf) else {
                    buf.clear();
                    return Ok(None);
                };
                buf.advance(next_delimiter_idx + 1);
                self.discarding = false;
                continue;
            }

            match memchr(self.delimiter, buf) {
                None => {
                    if buf.len() > self.max_length {
                        return Ok(self.handle_oversized_partial_frame(buf));
                    }
                    return Ok(None);
                }
                Some(next_delimiter_idx) => {
                    if next_delimiter_idx > self.max_length {
                        match self.oversized_action {
                            OversizedAction::Drop => {
                                emit(DecoderFrameTooLongError {
                                    length: next_delimiter_idx,
                                    max_length: self.max_length,
                                });
                                buf.advance(next_delimiter_idx + 1);
                            }
                            OversizedAction::Truncate => {
                                warn!(
                                    message = "Truncating frame larger than max_length.",
                                    original_len = next_delimiter_idx,
                                    max_length = self.max_length,
                                );
                                let frame = buf.split_to(self.max_length).freeze();
                                // Discard the remaining bytes up to and including the delimiter.
                                buf.advance(next_delimiter_idx - self.max_length + 1);
                                return Ok(Some(frame));
                            }
                        }
                    } else {
                        let frame = buf.split_to(next_delimiter_idx).freeze();
                        trace!(
                            message = "Decoding the frame.",
                            bytes_processed = frame.len()
                        );
                        buf.advance(1); // scoot past the delimiter
                        return Ok(Some(frame));
                    }
                }
            }
        }
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<Bytes>, Self::Error> {
        // `decode` handles oversized frames, so whatever it leaves behind fits in `max_length`.
        if let Some(frame) = self.decode(buf)? {
            return Ok(Some(frame));
        }
        // The stream ended, so there is no tail of an oversized frame left to skip.
        self.discarding = false;
        if buf.is_empty() {
            Ok(None)
        } else {
            let bytes: Bytes = buf.split_to(buf.len()).freeze();
            Ok(Some(bytes))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bytes::BufMut;
    use indoc::indoc;

    use super::*;

    #[test]
    fn delimiter_schema_matches_its_ascii_string_representation() {
        let schema = serde_json::to_value(
            vector_config::schema::generate_root_schema::<CharacterDelimitedDecoderOptions>()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(schema["properties"]["delimiter"]["type"], "string");

        let input = serde_json::json!({"delimiter": "1"});
        let options: CharacterDelimitedDecoderOptions =
            serde_json::from_value(input.clone()).unwrap();
        assert_eq!(options.delimiter.as_byte(), b'1');
        assert_eq!(serde_json::to_value(options).unwrap(), input);
        assert!(
            serde_json::from_value::<CharacterDelimitedDecoderOptions>(
                serde_json::json!({"delimiter": 1})
            )
            .is_err()
        );
    }

    #[test]
    fn decode() {
        let mut codec = CharacterDelimitedDecoder::new(b'\n');
        let buf = &mut BytesMut::new();
        buf.put_slice(b"abc\n");
        assert_eq!(Some("abc".into()), codec.decode(buf).unwrap());
    }

    #[test]
    fn decode_max_length() {
        const MAX_LENGTH: usize = 6;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH);
        let buf = &mut BytesMut::new();

        // limit is 6 so it will skip longer lines
        buf.put_slice(b"1234567\n123456\n123412314\n123");

        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("123456")));
        assert_eq!(codec.decode(buf).unwrap(), None);

        let buf = &mut BytesMut::new();

        // limit is 6 so it will skip longer lines
        buf.put_slice(b"1234567\n123456\n123412314\n123");

        assert_eq!(codec.decode_eof(buf).unwrap(), Some(Bytes::from("123456")));
        assert_eq!(codec.decode_eof(buf).unwrap(), Some(Bytes::from("123")));
        assert_eq!(codec.decode_eof(buf).unwrap(), None);
    }

    #[test]
    fn decode_drop_emits_frame_too_long_error() {
        use vector_core::{
            event::MetricValue,
            metrics::{Controller, init_test},
        };

        init_test();
        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', 3);
        let buf = &mut BytesMut::new();

        // One oversized frame dropped by `decode`, one by `decode_eof`.
        buf.put_slice(b"toolong\nok\nalsotoolong");
        assert_eq!(codec.decode_eof(buf).unwrap(), Some(Bytes::from("ok")));
        assert_eq!(codec.decode_eof(buf).unwrap(), None);

        let metrics = Controller::get()
            .expect("There must be a controller")
            .capture_metrics();

        let errors = metrics
            .iter()
            .filter(|metric| metric.name() == "component_errors_total")
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 1);
        let tags = errors[0].tags().expect("component_errors_total has tags");
        assert_eq!(tags.get("error_code"), Some("decoder_frame_too_long"));
        assert_eq!(tags.get("error_type"), Some("parser_failed"));
        assert_eq!(tags.get("stage"), Some("processing"));
        let MetricValue::Counter { value } = errors[0].value() else {
            panic!("component_errors_total has invalid type")
        };
        assert!((*value - 2.0).abs() < f64::EPSILON);

        // Frames are dropped before any event exists, so no events are counted as discarded.
        assert!(
            !metrics
                .iter()
                .any(|metric| metric.name() == "component_discarded_events_total")
        );
    }

    // Regression test for [infinite loop bug](https://github.com/vectordotdev/vector/issues/2564)
    // Derived from https://github.com/tokio-rs/tokio/issues/1483
    #[test]
    fn decode_discard_repeat() {
        const MAX_LENGTH: usize = 1;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH);
        let buf = &mut BytesMut::new();

        buf.reserve(200);
        buf.put(&b"aa"[..]);
        assert!(codec.decode(buf).unwrap().is_none());
        buf.put(&b"a"[..]);
        assert!(codec.decode(buf).unwrap().is_none());
    }

    #[test]
    fn decode_bounds_buffer_without_delimiter() {
        const MAX_LENGTH: usize = 8;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH);
        let buf = &mut BytesMut::new();

        // A peer that never sends a delimiter must not be able to grow the buffer.
        for _ in 0..1_000 {
            buf.put_slice(b"aaaa");
            assert_eq!(codec.decode(buf).unwrap(), None);
            assert!(buf.len() <= MAX_LENGTH);
        }

        // The tail of the oversized frame is skipped, and the next frame is intact.
        buf.put_slice(b"tail\nok\n");
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("ok")));
        assert_eq!(codec.decode(buf).unwrap(), None);
    }

    #[test]
    fn decode_truncate_bounds_buffer_without_delimiter() {
        const MAX_LENGTH: usize = 4;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH)
            .with_oversized_action(OversizedAction::Truncate);
        let buf = &mut BytesMut::new();

        // The truncated frame is emitted once the limit is exceeded, before the delimiter arrives.
        buf.put_slice(b"abcdefgh");
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("abcd")));
        assert!(buf.is_empty());

        // The rest of that frame is discarded as it arrives.
        buf.put_slice(b"ijkl");
        assert_eq!(codec.decode(buf).unwrap(), None);
        assert!(buf.is_empty());

        buf.put_slice(b"mn\nok\n");
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("ok")));
        assert_eq!(codec.decode(buf).unwrap(), None);
    }

    #[test]
    fn decode_eof_ends_discarding() {
        const MAX_LENGTH: usize = 4;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH);
        let buf = &mut BytesMut::new();

        buf.put_slice(b"toolong");
        assert_eq!(codec.decode(buf).unwrap(), None);
        buf.put_slice(b"more");
        assert_eq!(codec.decode_eof(buf).unwrap(), None);

        // After the end of the stream the decoder starts on a fresh frame.
        buf.put_slice(b"ok");
        assert_eq!(codec.decode_eof(buf).unwrap(), Some(Bytes::from("ok")));
    }

    #[test]
    fn decode_json_escaped() {
        let mut input = HashMap::new();
        input.insert("key", "value");
        input.insert("new", "li\nne");

        let mut bytes = serde_json::to_vec(&input).unwrap();
        bytes.push(b'\n');

        let mut codec = CharacterDelimitedDecoder::new(b'\n');
        let buf = &mut BytesMut::new();

        buf.reserve(bytes.len());
        buf.extend(bytes);

        let result = codec.decode(buf).unwrap();

        assert!(result.is_some());
        assert!(buf.is_empty());
    }

    #[test]
    fn decode_json_multiline() {
        let events = indoc! {r#"
            {"log":"\u0009at org.springframework.security.web.context.SecurityContextPersistenceFilter.doFilter(SecurityContextPersistenceFilter.java:105)\n","stream":"stdout","time":"2019-01-18T07:49:27.374616758Z"}
            {"log":"\u0009at org.springframework.security.web.FilterChainProxy$VirtualFilterChain.doFilter(FilterChainProxy.java:334)\n","stream":"stdout","time":"2019-01-18T07:49:27.374640288Z"}
            {"log":"\u0009at org.springframework.security.web.context.request.async.WebAsyncManagerIntegrationFilter.doFilterInternal(WebAsyncManagerIntegrationFilter.java:56)\n","stream":"stdout","time":"2019-01-18T07:49:27.374655505Z"}
            {"log":"\u0009at org.springframework.web.filter.OncePerRequestFilter.doFilter(OncePerRequestFilter.java:107)\n","stream":"stdout","time":"2019-01-18T07:49:27.374671955Z"}
            {"log":"\u0009at org.springframework.security.web.FilterChainProxy$VirtualFilterChain.doFilter(FilterChainProxy.java:334)\n","stream":"stdout","time":"2019-01-18T07:49:27.374690312Z"}
            {"log":"\u0009at org.springframework.security.web.FilterChainProxy.doFilterInternal(FilterChainProxy.java:215)\n","stream":"stdout","time":"2019-01-18T07:49:27.374704522Z"}
            {"log":"\u0009at org.springframework.security.web.FilterChainProxy.doFilter(FilterChainProxy.java:178)\n","stream":"stdout","time":"2019-01-18T07:49:27.374718459Z"}
            {"log":"\u0009at org.springframework.web.filter.DelegatingFilterProxy.invokeDelegate(DelegatingFilterProxy.java:357)\n","stream":"stdout","time":"2019-01-18T07:49:27.374732919Z"}
            {"log":"\u0009at org.springframework.web.filter.DelegatingFilterProxy.doFilter(DelegatingFilterProxy.java:270)\n","stream":"stdout","time":"2019-01-18T07:49:27.374750799Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.internalDoFilter(ApplicationFilterChain.java:193)\n","stream":"stdout","time":"2019-01-18T07:49:27.374764819Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.doFilter(ApplicationFilterChain.java:166)\n","stream":"stdout","time":"2019-01-18T07:49:27.374778682Z"}
            {"log":"\u0009at org.springframework.web.filter.RequestContextFilter.doFilterInternal(RequestContextFilter.java:99)\n","stream":"stdout","time":"2019-01-18T07:49:27.374792429Z"}
            {"log":"\u0009at org.springframework.web.filter.OncePerRequestFilter.doFilter(OncePerRequestFilter.java:107)\n","stream":"stdout","time":"2019-01-18T07:49:27.374805985Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.internalDoFilter(ApplicationFilterChain.java:193)\n","stream":"stdout","time":"2019-01-18T07:49:27.374819625Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.doFilter(ApplicationFilterChain.java:166)\n","stream":"stdout","time":"2019-01-18T07:49:27.374833335Z"}
            {"log":"\u0009at org.springframework.web.filter.HttpPutFormContentFilter.doFilterInternal(HttpPutFormContentFilter.java:109)\n","stream":"stdout","time":"2019-01-18T07:49:27.374847845Z"}
            {"log":"\u0009at org.springframework.web.filter.OncePerRequestFilter.doFilter(OncePerRequestFilter.java:107)\n","stream":"stdout","time":"2019-01-18T07:49:27.374861925Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.internalDoFilter(ApplicationFilterChain.java:193)\n","stream":"stdout","time":"2019-01-18T07:49:27.37487589Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.doFilter(ApplicationFilterChain.java:166)\n","stream":"stdout","time":"2019-01-18T07:49:27.374890043Z"}
            {"log":"\u0009at org.springframework.web.filter.HiddenHttpMethodFilter.doFilterInternal(HiddenHttpMethodFilter.java:93)\n","stream":"stdout","time":"2019-01-18T07:49:27.374903813Z"}
            {"log":"\u0009at org.springframework.web.filter.OncePerRequestFilter.doFilter(OncePerRequestFilter.java:107)\n","stream":"stdout","time":"2019-01-18T07:49:27.374917793Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.internalDoFilter(ApplicationFilterChain.java:193)\n","stream":"stdout","time":"2019-01-18T07:49:27.374931586Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.doFilter(ApplicationFilterChain.java:166)\n","stream":"stdout","time":"2019-01-18T07:49:27.374946006Z"}
            {"log":"\u0009at org.springframework.boot.actuate.metrics.web.servlet.WebMvcMetricsFilter.filterAndRecordMetrics(WebMvcMetricsFilter.java:117)\n","stream":"stdout","time":"2019-01-18T07:49:27.37496104Z"}
            {"log":"\u0009at org.springframework.boot.actuate.metrics.web.servlet.WebMvcMetricsFilter.doFilterInternal(WebMvcMetricsFilter.java:106)\n","stream":"stdout","time":"2019-01-18T07:49:27.37498773Z"}
            {"log":"\u0009at org.springframework.web.filter.OncePerRequestFilter.doFilter(OncePerRequestFilter.java:107)\n","stream":"stdout","time":"2019-01-18T07:49:27.375003113Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.internalDoFilter(ApplicationFilterChain.java:193)\n","stream":"stdout","time":"2019-01-18T07:49:27.375017063Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.doFilter(ApplicationFilterChain.java:166)\n","stream":"stdout","time":"2019-01-18T07:49:27.37503086Z"}
            {"log":"\u0009at org.springframework.web.filter.CharacterEncodingFilter.doFilterInternal(CharacterEncodingFilter.java:200)\n","stream":"stdout","time":"2019-01-18T07:49:27.3750454Z"}
            {"log":"\u0009at org.springframework.web.filter.OncePerRequestFilter.doFilter(OncePerRequestFilter.java:107)\n","stream":"stdout","time":"2019-01-18T07:49:27.37505928Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.internalDoFilter(ApplicationFilterChain.java:193)\n","stream":"stdout","time":"2019-01-18T07:49:27.37507306Z"}
            {"log":"\u0009at org.apache.catalina.core.ApplicationFilterChain.doFilter(ApplicationFilterChain.java:166)\n","stream":"stdout","time":"2019-01-18T07:49:27.375086726Z"}
            {"log":"\u0009at org.apache.catalina.core.StandardWrapperValve.invoke(StandardWrapperValve.java:198)\n","stream":"stdout","time":"2019-01-18T07:49:27.375100817Z"}
            {"log":"\u0009at org.apache.catalina.core.StandardContextValve.invoke(StandardContextValve.java:96)\n","stream":"stdout","time":"2019-01-18T07:49:27.375115354Z"}
            {"log":"\u0009at org.apache.catalina.authenticator.AuthenticatorBase.invoke(AuthenticatorBase.java:493)\n","stream":"stdout","time":"2019-01-18T07:49:27.375129454Z"}
            {"log":"\u0009at org.apache.catalina.core.StandardHostValve.invoke(StandardHostValve.java:140)\n","stream":"stdout","time":"2019-01-18T07:49:27.375144001Z"}
            {"log":"\u0009at org.apache.catalina.valves.ErrorReportValve.invoke(ErrorReportValve.java:81)\n","stream":"stdout","time":"2019-01-18T07:49:27.375157464Z"}
            {"log":"\u0009at org.apache.catalina.core.StandardEngineValve.invoke(StandardEngineValve.java:87)\n","stream":"stdout","time":"2019-01-18T07:49:27.375170981Z"}
            {"log":"\u0009at org.apache.catalina.connector.CoyoteAdapter.service(CoyoteAdapter.java:342)\n","stream":"stdout","time":"2019-01-18T07:49:27.375184417Z"}
            {"log":"\u0009at org.apache.coyote.http11.Http11Processor.service(Http11Processor.java:800)\n","stream":"stdout","time":"2019-01-18T07:49:27.375198024Z"}
            {"log":"\u0009at org.apache.coyote.AbstractProcessorLight.process(AbstractProcessorLight.java:66)\n","stream":"stdout","time":"2019-01-18T07:49:27.375211594Z"}
            {"log":"\u0009at org.apache.coyote.AbstractProtocol$ConnectionHandler.process(AbstractProtocol.java:806)\n","stream":"stdout","time":"2019-01-18T07:49:27.375225237Z"}
            {"log":"\u0009at org.apache.tomcat.util.net.NioEndpoint$SocketProcessor.doRun(NioEndpoint.java:1498)\n","stream":"stdout","time":"2019-01-18T07:49:27.375239487Z"}
            {"log":"\u0009at org.apache.tomcat.util.net.SocketProcessorBase.run(SocketProcessorBase.java:49)\n","stream":"stdout","time":"2019-01-18T07:49:27.375253464Z"}
            {"log":"\u0009at java.util.concurrent.ThreadPoolExecutor.runWorker(ThreadPoolExecutor.java:1149)\n","stream":"stdout","time":"2019-01-18T07:49:27.375323255Z"}
            {"log":"\u0009at java.util.concurrent.ThreadPoolExecutor$Worker.run(ThreadPoolExecutor.java:624)\n","stream":"stdout","time":"2019-01-18T07:49:27.375345642Z"}
            {"log":"\u0009at org.apache.tomcat.util.threads.TaskThread$WrappingRunnable.run(TaskThread.java:61)\n","stream":"stdout","time":"2019-01-18T07:49:27.375363208Z"}
            {"log":"\u0009at java.lang.Thread.run(Thread.java:748)\n","stream":"stdout","time":"2019-01-18T07:49:27.375377695Z"}
            {"log":"\n","stream":"stdout","time":"2019-01-18T07:49:27.375391335Z"}
            {"log":"\n","stream":"stdout","time":"2019-01-18T07:49:27.375416915Z"}
            {"log":"2019-01-18 07:53:06.419 [               ]  INFO 1 --- [vent-bus.prod-1] c.t.listener.CommonListener              : warehousing Dailywarehousing.daily\n","stream":"stdout","time":"2019-01-18T07:53:06.420527437Z"}
        "#};

        let mut codec = CharacterDelimitedDecoder::new(b'\n');
        let buf = &mut BytesMut::new();

        buf.extend(events.to_string().as_bytes());

        let mut i = 0;
        while codec.decode(buf).unwrap().is_some() {
            i += 1;
        }

        assert_eq!(i, 51);
    }

    #[test]
    fn decode_truncate_oversized() {
        const MAX_LENGTH: usize = 6;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH)
            .with_oversized_action(OversizedAction::Truncate);
        let buf = &mut BytesMut::new();

        buf.put_slice(b"1234567890\n123456\n");

        // Oversized frame is truncated to 6 bytes
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("123456")));
        // Next frame is correctly parsed
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("123456")));
        assert_eq!(codec.decode(buf).unwrap(), None);
    }

    #[test]
    fn decode_truncate_exact_boundary() {
        const MAX_LENGTH: usize = 6;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH)
            .with_oversized_action(OversizedAction::Truncate);
        let buf = &mut BytesMut::new();

        // Exactly at max_length — should be emitted normally, not truncated
        buf.put_slice(b"123456\n");
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("123456")));
        assert_eq!(codec.decode(buf).unwrap(), None);
    }

    #[test]
    fn decode_truncate_next_frame_intact() {
        const MAX_LENGTH: usize = 3;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH)
            .with_oversized_action(OversizedAction::Truncate);
        let buf = &mut BytesMut::new();

        buf.put_slice(b"toolong\nok\nanother_too_long\nfin\n");

        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("too")));
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("ok")));
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("ano")));
        assert_eq!(codec.decode(buf).unwrap(), Some(Bytes::from("fin")));
        assert_eq!(codec.decode(buf).unwrap(), None);
    }

    #[test]
    fn decode_eof_truncate() {
        const MAX_LENGTH: usize = 4;

        let mut codec = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH)
            .with_oversized_action(OversizedAction::Truncate);
        let buf = &mut BytesMut::new();

        // No trailing delimiter — decode_eof should truncate
        buf.put_slice(b"abcdefgh");
        assert_eq!(codec.decode_eof(buf).unwrap(), Some(Bytes::from("abcd")));
        assert_eq!(codec.decode_eof(buf).unwrap(), None);
    }

    #[test]
    fn decode_truncate_mixed_with_drop() {
        const MAX_LENGTH: usize = 6;

        // Default (Drop) behavior — oversized frames are dropped entirely
        let mut codec_drop = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH);
        let buf = &mut BytesMut::new();
        buf.put_slice(b"1234567\n123456\n123412314\n123");

        assert_eq!(codec_drop.decode(buf).unwrap(), Some(Bytes::from("123456")));
        assert_eq!(codec_drop.decode(buf).unwrap(), None);

        // Truncate behavior — oversized frames are truncated
        let mut codec_trunc = CharacterDelimitedDecoder::new_with_max_length(b'\n', MAX_LENGTH)
            .with_oversized_action(OversizedAction::Truncate);
        let buf = &mut BytesMut::new();
        buf.put_slice(b"1234567\n123456\n123412314\n123");

        assert_eq!(
            codec_trunc.decode(buf).unwrap(),
            Some(Bytes::from("123456"))
        );
        assert_eq!(
            codec_trunc.decode(buf).unwrap(),
            Some(Bytes::from("123456"))
        );
        assert_eq!(
            codec_trunc.decode(buf).unwrap(),
            Some(Bytes::from("123412"))
        );
        assert_eq!(codec_trunc.decode(buf).unwrap(), None);
    }
}
