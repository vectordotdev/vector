#![deny(missing_docs)]

use std::{
    borrow::Cow,
    collections::HashMap,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use vector_lib::codecs::OversizedAction;
use vector_lib::{
    config::LogNamespace,
    internal_event::{ComponentEventsDropped, INTENTIONAL, emit},
    lookup::OwnedTargetPath,
    stream::expiration_map::{Emitter, map_with_expiration},
};
use vrl::owned_value_path;

use crate::{
    event,
    event::{Event, LogEvent, Value},
    internal_events::{KubernetesMergedLineTooBigError, KubernetesMergedLineTruncated},
    sources::kubernetes_logs::{
        path_helpers::parse_container_log_path, transform_utils::get_message_path,
    },
};

/// The key we use for `file` field.
const FILE_KEY: &str = "file";

const EXPIRATION_TIME: Duration = Duration::from_secs(30);

const TRUNCATED_SUFFIX: &[u8] = b"..TRUNCATED";

struct PartialEventMergeState {
    buckets: HashMap<Bytes, Bucket>,
    maybe_max_merged_line_bytes: Option<usize>,
    oversized_action: OversizedAction,
}

impl PartialEventMergeState {
    fn add_event(
        &mut self,
        event: LogEvent,
        file: &Bytes,
        message_path: &OwnedTargetPath,
        expiration_time: Duration,
    ) {
        if let Some(bucket) = self.buckets.get_mut(file) {
            if bucket.exceeds_max_merged_line_limit {
                if !bucket.truncated {
                    emit(ComponentEventsDropped::<INTENTIONAL> {
                        count: 1,
                        reason: "Partial event arrived after merged line exceeded max_merged_line_bytes limit.",
                    });
                }
                return;
            }

            let Some(new_value) = event.get(message_path).and_then(Value::as_bytes) else {
                return;
            };

            let Some(mut message) = bucket.take_message(message_path) else {
                return;
            };

            // Append in place: rebuilding the merged message from scratch on every partial
            // event copies the whole accumulated message each time.
            message.extend_from_slice(new_value);

            if let Some(max_merged_line_bytes) = self.maybe_max_merged_line_bytes
                && message.len() > max_merged_line_bytes
            {
                bucket.exceeds_max_merged_line_limit = true;
                match self.oversized_action {
                    OversizedAction::Drop => {
                        emit(KubernetesMergedLineTooBigError {
                            event: &Value::Bytes(new_value.clone()),
                            configured_limit: max_merged_line_bytes,
                            encountered_size_so_far: message.len(),
                        });
                        // Return before the accumulator is stored: the previous behaviour
                        // emptied the bucket's message here, and keeping the over-limit
                        // buffer would retain it until the bucket is removed or expires.
                        return;
                    }
                    OversizedAction::Truncate => {
                        let original_size = message.len();
                        if max_merged_line_bytes >= TRUNCATED_SUFFIX.len() {
                            message.truncate(max_merged_line_bytes - TRUNCATED_SUFFIX.len());
                            message.extend_from_slice(TRUNCATED_SUFFIX);
                        } else {
                            message.truncate(max_merged_line_bytes);
                        }
                        bucket.truncated = true;
                        emit(KubernetesMergedLineTruncated {
                            configured_limit: max_merged_line_bytes,
                            original_size,
                        });
                    }
                }
            }

            bucket.message = Some(message);
        } else {
            let mut event = event;
            let mut exceeds_max_merged_line_limit = false;
            let mut truncated = false;

            if let Some(event_bytes) = event.get(message_path).and_then(Value::as_bytes)
                && let Some(max_merged_line_bytes) = self.maybe_max_merged_line_bytes
                && event_bytes.len() > max_merged_line_bytes
            {
                exceeds_max_merged_line_limit = true;
                match self.oversized_action {
                    OversizedAction::Drop => {
                        emit(KubernetesMergedLineTooBigError {
                            event: &Value::Bytes(event_bytes.clone()),
                            configured_limit: max_merged_line_bytes,
                            encountered_size_so_far: event_bytes.len(),
                        });
                    }
                    OversizedAction::Truncate => {
                        let original_size = event_bytes.len();
                        let mut truncated_bytes = BytesMut::from(event_bytes.as_ref());
                        if max_merged_line_bytes >= TRUNCATED_SUFFIX.len() {
                            truncated_bytes
                                .truncate(max_merged_line_bytes - TRUNCATED_SUFFIX.len());
                            truncated_bytes.extend_from_slice(TRUNCATED_SUFFIX);
                        } else {
                            truncated_bytes.truncate(max_merged_line_bytes);
                        }
                        truncated = true;
                        event.insert(message_path, Value::Bytes(truncated_bytes.freeze()));
                        emit(KubernetesMergedLineTruncated {
                            configured_limit: max_merged_line_bytes,
                            original_size,
                        });
                    }
                }
            }

            self.buckets.insert(
                file.clone(),
                Bucket {
                    event,
                    message: None,
                    expiration: Instant::now() + expiration_time,
                    exceeds_max_merged_line_limit,
                    truncated,
                },
            );
        }
    }

    const fn should_emit(bucket: &Bucket) -> bool {
        !bucket.exceeds_max_merged_line_limit || bucket.truncated
    }

    fn remove_event(&mut self, file: &Bytes, message_path: &OwnedTargetPath) -> Option<LogEvent> {
        self.buckets
            .remove(file)
            .filter(Self::should_emit)
            .map(|bucket| bucket.into_event(message_path))
    }

    fn emit_expired_events(
        &mut self,
        emitter: &mut Emitter<LogEvent>,
        message_path: &OwnedTargetPath,
    ) {
        let now = Instant::now();

        for (_, bucket) in self
            .buckets
            .extract_if(|_, bucket| now >= bucket.expiration)
        {
            if Self::should_emit(&bucket) {
                emitter.emit(bucket.into_event(message_path));
            }
        }
    }

    fn flush_events(&mut self, emitter: &mut Emitter<LogEvent>, message_path: &OwnedTargetPath) {
        for (_, bucket) in self.buckets.drain() {
            if Self::should_emit(&bucket) {
                emitter.emit(bucket.into_event(message_path));
            }
        }
    }
}

struct Bucket {
    event: LogEvent,
    /// Accumulated message of the partial events merged into this bucket, if any. Until the
    /// first merge the message field of `event` holds the message and is left untouched.
    message: Option<BytesMut>,
    expiration: Instant,
    exceeds_max_merged_line_limit: bool,
    truncated: bool,
}

impl Bucket {
    /// Take the accumulated message, seeding it from the event's own message field the first
    /// time a partial event is merged into the bucket. Returns `None`, leaving the event
    /// untouched, when the message field is missing or not bytes.
    fn take_message(&mut self, message_path: &OwnedTargetPath) -> Option<BytesMut> {
        if let Some(message) = self.message.take() {
            return Some(message);
        }
        // Replace the field in place: removing it would shift the following elements when
        // the message path indexes into an array. `into_event` overwrites the placeholder.
        let value = self.event.get_mut(message_path)?;
        let message = BytesMut::from(value.as_bytes()?.as_ref());
        *value = Value::Null;
        Some(message)
    }

    /// Materialize the accumulated message into the event.
    fn into_event(mut self, message_path: &OwnedTargetPath) -> LogEvent {
        if let Some(message) = self.message {
            self.event
                .insert(message_path, Value::Bytes(message.freeze()));
        }
        self.event
    }
}

/// Merges partial events from a stream, with support for size limits and oversized behavior.
pub(super) fn merge_partial_events(
    stream: impl Stream<Item = Event> + 'static,
    log_namespace: LogNamespace,
    maybe_max_merged_line_bytes: Option<usize>,
    oversized_action: OversizedAction,
) -> impl Stream<Item = Event> {
    merge_partial_events_with_custom_expiration(
        stream,
        log_namespace,
        EXPIRATION_TIME,
        maybe_max_merged_line_bytes,
        oversized_action,
    )
}

fn merge_partial_events_with_custom_expiration(
    stream: impl Stream<Item = Event> + 'static,
    log_namespace: LogNamespace,
    expiration_time: Duration,
    maybe_max_merged_line_bytes: Option<usize>,
    oversized_action: OversizedAction,
) -> impl Stream<Item = Event> {
    let partial_flag_path = match log_namespace {
        LogNamespace::Vector => {
            OwnedTargetPath::metadata(owned_value_path!(super::Config::NAME, event::PARTIAL))
        }
        LogNamespace::Legacy => OwnedTargetPath::event(owned_value_path!(event::PARTIAL)),
    };

    let file_path = match log_namespace {
        LogNamespace::Vector => {
            OwnedTargetPath::metadata(owned_value_path!(super::Config::NAME, FILE_KEY))
        }
        LogNamespace::Legacy => OwnedTargetPath::event(owned_value_path!(FILE_KEY)),
    };

    let state = PartialEventMergeState {
        buckets: HashMap::new(),
        maybe_max_merged_line_bytes,
        oversized_action,
    };

    let message_path = get_message_path(log_namespace);

    let message_path_for_expiration = message_path.clone();
    let message_path_for_flush = message_path.clone();

    map_with_expiration(
        state,
        stream.map(Event::into_log),
        Duration::from_secs(1),
        move |state: &mut PartialEventMergeState,
              event: LogEvent,
              emitter: &mut Emitter<LogEvent>| {
            // called for each event
            let is_partial = event
                .get(&partial_flag_path)
                .and_then(Value::as_boolean)
                .unwrap_or(false);

            // Buckets stay keyed by the lossy UTF-8 rendering of the `file` field, as
            // before, so that values which rendered identically still share a bucket. Use
            // the field's own bytes when they are already valid UTF-8 (no allocation) and
            // only allocate when the lossy conversion changes the bytes.
            let file = event
                .get(&file_path)
                .and_then(|value| match (value.as_bytes(), value.to_str_lossy()) {
                    (Some(bytes), Some(Cow::Borrowed(_))) => Some(bytes.clone()),
                    (_, Some(Cow::Owned(lossy))) => Some(Bytes::from(lossy)),
                    _ => None,
                })
                .unwrap_or_default();

            // Rotations of one container attempt share the same assembly key.
            let file = parse_container_log_path(&file)
                .map(|path| path.attempt.to_owned())
                .unwrap_or(file);

            state.add_event(event, &file, &message_path, expiration_time);
            if !is_partial && let Some(log_event) = state.remove_event(&file, &message_path) {
                emitter.emit(log_event);
            }
        },
        move |state: &mut PartialEventMergeState, emitter: &mut Emitter<LogEvent>| {
            // check for expired events
            state.emit_expired_events(emitter, &message_path_for_expiration);
        },
        move |state: &mut PartialEventMergeState, emitter: &mut Emitter<LogEvent>| {
            // the source is ending, flush all pending events
            state.flush_events(emitter, &message_path_for_flush);
        },
    )
    // LogEvent -> Event
    .map(Into::into)
}

#[cfg(test)]
mod test {
    use vector_lib::event::LogEvent;
    use vrl::{event_path, metadata_path, value};

    use super::*;

    fn bucket(event: LogEvent) -> Bucket {
        Bucket {
            event,
            message: None,
            expiration: Instant::now(),
            exceeds_max_merged_line_limit: false,
            truncated: false,
        }
    }

    #[test]
    fn merging_into_array_element_preserves_siblings() {
        let path = OwnedTargetPath::event(owned_value_path!("payload", 0));

        let mut merged = bucket(LogEvent::from(value!({"payload": ["hello ", "keep"]})));
        let mut message = merged.take_message(&path).unwrap();
        message.extend_from_slice(b"world");
        merged.message = Some(message);
        assert_eq!(
            merged.into_event(&path).value(),
            &value!({"payload": ["hello world", "keep"]})
        );

        let mut non_bytes = bucket(LogEvent::from(value!({"payload": [1, "keep"]})));
        assert!(non_bytes.take_message(&path).is_none());
        assert_eq!(
            non_bytes.into_event(&path).value(),
            &value!({"payload": [1, "keep"]})
        );
    }

    #[tokio::test]
    async fn merge_single_event_legacy() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);

        let input_stream = futures::stream::iter([e_1.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            None,
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("test message 1"))
        );
    }

    #[tokio::test]
    async fn merge_single_event_legacy_exceeds_max_merged_line_limit() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);

        let input_stream = futures::stream::iter([e_1.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(1),
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 0);
    }

    #[tokio::test]
    async fn merge_record_across_rotated_files() {
        for namespace in [LogNamespace::Legacy, LogNamespace::Vector] {
            let (partial_path, file_path, stream_path) = match namespace {
                LogNamespace::Legacy => (
                    event_path!("_partial"),
                    event_path!(FILE_KEY),
                    event_path!("stream"),
                ),
                LogNamespace::Vector => (
                    metadata_path!("kubernetes_logs", "_partial"),
                    metadata_path!("kubernetes_logs", FILE_KEY),
                    metadata_path!("kubernetes_logs", "stream"),
                ),
            };
            let message_path = get_message_path(namespace);
            let mut prefix = LogEvent::default();
            prefix.insert(&message_path, "hello ");
            prefix.insert(partial_path, true);
            prefix.insert(
                file_path,
                "/var/log/pods/ns_pod_uid/container/0.log.20261124-190000",
            );
            prefix.insert(stream_path, "stdout");

            let mut suffix = LogEvent::default();
            suffix.insert(&message_path, "world");
            suffix.insert(file_path, "/var/log/pods/ns_pod_uid/container/0.log");
            suffix.insert(stream_path, "stdout");

            let output: Vec<Event> = merge_partial_events(
                futures::stream::iter([prefix.into(), suffix.into()]),
                namespace,
                Some(11),
                OversizedAction::Drop,
            )
            .collect()
            .await;

            assert_eq!(output.len(), 1);
            assert_eq!(
                output[0].as_log().get(&message_path),
                Some(&value!("hello world"))
            );
            assert_eq!(
                output[0].as_log().get(file_path),
                Some(&value!(
                    "/var/log/pods/ns_pod_uid/container/0.log.20261124-190000"
                ))
            );
        }
    }

    #[tokio::test]
    async fn rotated_records_keep_container_attempts_separate() {
        for namespace in [LogNamespace::Legacy, LogNamespace::Vector] {
            let (partial_path, file_path, stream_path) = match namespace {
                LogNamespace::Legacy => (
                    event_path!("_partial"),
                    event_path!(FILE_KEY),
                    event_path!("stream"),
                ),
                LogNamespace::Vector => (
                    metadata_path!("kubernetes_logs", "_partial"),
                    metadata_path!("kubernetes_logs", FILE_KEY),
                    metadata_path!("kubernetes_logs", "stream"),
                ),
            };
            let message_path = get_message_path(namespace);
            let events = [
                ("out-", "0.log.20261124-190000", "stdout", true),
                ("restart", "1.log", "stdout", false),
                ("done", "0.log", "stdout", false),
            ]
            .map(|(message, filename, stream, partial)| {
                let mut event = LogEvent::default();
                event.insert(&message_path, message);
                event.insert(
                    file_path,
                    format!("/var/log/pods/ns_pod_uid/container/{filename}"),
                );
                event.insert(stream_path, stream);
                event.insert(partial_path, partial);
                Event::from(event)
            });
            let output: Vec<Event> = merge_partial_events(
                futures::stream::iter(events),
                namespace,
                None,
                OversizedAction::Drop,
            )
            .collect()
            .await;

            assert_eq!(
                output
                    .iter()
                    .map(|event| event.as_log().get(&message_path))
                    .collect::<Vec<_>>(),
                vec![Some(&value!("restart")), Some(&value!("out-done"))]
            );
        }
    }

    #[tokio::test]
    async fn merge_multiple_events_legacy() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("test message 2");
        e_2.insert(event_path!("foo2"), 1);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            None,
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("test message 1test message 2"))
        );
    }

    #[tokio::test]
    async fn merge_multiple_events_legacy_exceeds_max_merged_line_limit() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("test message 2");
        e_2.insert(event_path!("foo2"), 1);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        // 24 > length of first message but less than the two combined
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(24),
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 0);
    }

    #[tokio::test]
    async fn multiple_events_flush_legacy() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("test message 2");
        e_2.insert(event_path!("foo2"), 1);
        e_1.insert(event_path!("_partial"), true);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            None,
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("test message 1test message 2"))
        );
    }

    #[tokio::test]
    async fn multiple_events_flush_legacy_exceeds_max_merged_line_limit() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("test message 2");
        e_2.insert(event_path!("foo2"), 1);
        e_1.insert(event_path!("_partial"), true);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        // 24 > length of first message but less than the two combined
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(24),
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 0);
    }

    #[tokio::test]
    async fn multiple_events_expire_legacy() {
        let mut e_1 = LogEvent::from("test message");
        e_1.insert(event_path!(FILE_KEY), "foo1");
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("test message");
        e_2.insert(event_path!(FILE_KEY), "foo2");
        e_1.insert(event_path!("_partial"), true);

        // and input stream that never ends
        let input_stream =
            futures::stream::iter([e_1.into(), e_2.into()]).chain(futures::stream::pending());

        let output_stream = merge_partial_events_with_custom_expiration(
            input_stream,
            LogNamespace::Legacy,
            Duration::from_secs(1),
            None,
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.take(2).collect().await;
        assert_eq!(output.len(), 2);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("test message"))
        );
        assert_eq!(
            output[1].as_log().get(event_path!("message")),
            Some(&value!("test message"))
        );
    }

    #[tokio::test]
    async fn merge_single_event_vector_namespace() {
        let mut e_1 = LogEvent::from(value!("test message 1"));
        e_1.insert(
            vrl::metadata_path!(super::super::Config::NAME, FILE_KEY),
            "foo1",
        );

        let input_stream = futures::stream::iter([e_1.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Vector,
            None,
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!()),
            Some(&value!("test message 1"))
        );
        assert_eq!(
            output[0]
                .as_log()
                .get(metadata_path!("kubernetes_logs", "file")),
            Some(&value!("foo1"))
        );
    }

    #[tokio::test]
    async fn merge_multiple_events_vector_namespace() {
        let mut e_1 = LogEvent::from(value!("test message 1"));
        e_1.insert(
            vrl::metadata_path!(super::super::Config::NAME, "_partial"),
            true,
        );
        e_1.insert(
            vrl::metadata_path!(super::super::Config::NAME, FILE_KEY),
            "foo1",
        );

        let mut e_2 = LogEvent::from(value!("test message 2"));
        e_2.insert(
            vrl::metadata_path!(super::super::Config::NAME, FILE_KEY),
            "foo1",
        );

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Vector,
            None,
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!()),
            Some(&value!("test message 1test message 2"))
        );
        assert_eq!(
            output[0]
                .as_log()
                .get(metadata_path!("kubernetes_logs", "file")),
            Some(&value!("foo1"))
        );
    }

    #[tokio::test]
    async fn truncate_single_event_exceeding_limit() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);

        let input_stream = futures::stream::iter([e_1.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(4),
            OversizedAction::Truncate,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("test"))
        );
    }

    #[tokio::test]
    async fn truncate_emits_suffix_when_limit_equals_suffix_len() {
        // When the limit equals TRUNCATED_SUFFIX.len(), the marker still fits and
        // must be emitted instead of the first N bytes of content.
        let mut e_1 = LogEvent::from("test message that exceeds the limit");
        e_1.insert(event_path!("foo"), 1);

        let input_stream = futures::stream::iter([e_1.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(TRUNCATED_SUFFIX.len()),
            OversizedAction::Truncate,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("..TRUNCATED"))
        );
    }

    #[tokio::test]
    async fn truncate_merged_emits_suffix_when_limit_equals_suffix_len() {
        let mut e_1 = LogEvent::from("aaaa");
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("bbbbbbbbbbbb");
        e_2.insert(event_path!("foo"), 1);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        // Combined "aaaabbbbbbbbbbbb" (16 bytes) exceeds limit == suffix len (11)
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(TRUNCATED_SUFFIX.len()),
            OversizedAction::Truncate,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("..TRUNCATED"))
        );
    }

    #[tokio::test]
    async fn truncate_merged_events_exceeding_limit() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("test message 2");
        e_2.insert(event_path!("foo2"), 1);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        // 20 > "test message 1" (14 bytes) but < combined (28 bytes)
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(20),
            OversizedAction::Truncate,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("test mess..TRUNCATED"))
        );
    }

    #[tokio::test]
    async fn truncate_does_not_affect_events_within_limit() {
        let mut e_1 = LogEvent::from("short");
        e_1.insert(event_path!("foo"), 1);

        let input_stream = futures::stream::iter([e_1.into()]);
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(100),
            OversizedAction::Truncate,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("short"))
        );
    }

    #[tokio::test]
    async fn truncate_discards_further_partials() {
        let mut e_1 = LogEvent::from("aaaa");
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("bbbb");
        e_2.insert(event_path!("_partial"), true);

        // Third event completes the merge — but e_2 should have been discarded
        let mut e_3 = LogEvent::from("cccc");
        e_3.insert(event_path!("foo"), 1);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into(), e_3.into()]);
        // Limit at 6: "aaaa" (4) + "bbbb" (4) = 8 > 6, triggers truncation at merge
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(6),
            OversizedAction::Truncate,
        );

        let output: Vec<Event> = output_stream.collect().await;
        // The truncated event is emitted when e_3 (non-partial) completes the sequence
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("aaaabb"))
        );
    }

    #[tokio::test]
    async fn truncate_flush_emits_truncated_events() {
        let mut e_1 = LogEvent::from("test message 1");
        e_1.insert(event_path!("foo"), 1);
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("test message 2");
        e_2.insert(event_path!("foo2"), 1);
        e_2.insert(event_path!("_partial"), true);

        let input_stream = futures::stream::iter([e_1.into(), e_2.into()]);
        // Combined exceeds limit — truncated but emitted on flush
        let output_stream = merge_partial_events(
            input_stream,
            LogNamespace::Legacy,
            Some(20),
            OversizedAction::Truncate,
        );

        let output: Vec<Event> = output_stream.collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("test mess..TRUNCATED"))
        );
    }

    /// In Drop mode the over-limit accumulator must not be stored back into the bucket:
    /// it would stay alive until the bucket is removed or expires.
    #[test]
    fn drop_mode_releases_the_oversized_accumulator() {
        let file = Bytes::from("file");
        let message_path = get_message_path(LogNamespace::Legacy);
        let mut state = PartialEventMergeState {
            buckets: HashMap::new(),
            maybe_max_merged_line_bytes: Some(6),
            oversized_action: OversizedAction::Drop,
        };

        let mut e_1 = LogEvent::from("aaaa");
        e_1.insert(event_path!(FILE_KEY), file.clone());
        e_1.insert(event_path!("_partial"), true);
        state.add_event(e_1, &file, &message_path, EXPIRATION_TIME);

        let mut e_2 = LogEvent::from("bbbb");
        e_2.insert(event_path!(FILE_KEY), file.clone());
        e_2.insert(event_path!("_partial"), true);
        state.add_event(e_2, &file, &message_path, EXPIRATION_TIME);

        let bucket = state.buckets.get(&file).expect("bucket exists");
        assert!(bucket.exceeds_max_merged_line_limit);
        assert!(
            bucket.message.is_none(),
            "the over-limit accumulator must be released"
        );
    }

    /// A partial run that expires is emitted as one event with the merged message.
    #[tokio::test]
    async fn merged_partials_expire_as_single_event_legacy() {
        let mut e_1 = LogEvent::from("hello ");
        e_1.insert(event_path!(FILE_KEY), "file");
        e_1.insert(event_path!("_partial"), true);

        let mut e_2 = LogEvent::from("world");
        e_2.insert(event_path!(FILE_KEY), "file");
        e_2.insert(event_path!("_partial"), true);

        // and input stream that never ends
        let input_stream =
            futures::stream::iter([e_1.into(), e_2.into()]).chain(futures::stream::pending());

        let output_stream = merge_partial_events_with_custom_expiration(
            input_stream,
            LogNamespace::Legacy,
            Duration::from_secs(1),
            None,
            OversizedAction::Drop,
        );

        let output: Vec<Event> = output_stream.take(1).collect().await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].as_log().get(event_path!("message")),
            Some(&value!("hello world"))
        );
    }
}
