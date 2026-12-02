//! The labels Vector's recorder adds to metrics from the current tracing span.

use std::sync::{Arc, Mutex};

use metrics::{
    Counter, Gauge, Histogram, Key, KeyName, Label, Level, Metadata, Recorder, SharedString, Unit,
};
use metrics_tracing_context::TracingContextLayer;
use metrics_util::layers::Layer;

use super::label_filter::VectorLabelFilter;

static METADATA: Metadata<'static> =
    Metadata::new(module_path!(), Level::INFO, Some(module_path!()));

/// Returns the labels Vector's metrics recorder would add to a metric registered now, from the
/// current span: component tags such as `component_id`, and fields registered with
/// [`register_extra_span_field!`](crate::register_extra_span_field).
///
/// Metrics registered through Vector's recorder get these automatically. This is for code that
/// keeps its own metric storage and reports to Vector's registry later, outside the span.
#[must_use]
pub fn current_span_labels() -> Vec<Label> {
    let registered = Arc::new(Mutex::new(None));
    // `metrics-tracing-context` only exposes span labels by adding them to keys as they're
    // registered, so register one through it and read the labels back.
    let _ = TracingContextLayer::new(VectorLabelFilter)
        .layer(KeyCapture(Arc::clone(&registered)))
        .register_counter(&Key::from_static_name("span_labels"), &METADATA);
    let key = registered
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    key.map(|key| key.labels().cloned().collect())
        .unwrap_or_default()
}

/// A recorder that keeps the key it's asked to register.
struct KeyCapture(Arc<Mutex<Option<Key>>>);

impl Recorder for KeyCapture {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(key.clone());
        Counter::noop()
    }

    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }

    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

#[cfg(test)]
mod tests {
    use metrics_tracing_context::MetricsLayer;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    fn labels() -> Vec<(String, String)> {
        let mut labels: Vec<_> = current_span_labels()
            .into_iter()
            .map(|label| (label.key().to_string(), label.value().to_string()))
            .collect();
        labels.sort();
        labels
    }

    #[test]
    fn returns_the_span_labels_vector_keeps() {
        let subscriber = tracing_subscriber::registry().with(MetricsLayer::new());
        tracing::subscriber::with_default(subscriber, || {
            assert!(labels().is_empty(), "no span");

            let span = tracing::info_span!(
                "transform",
                component_id = "throttle",
                component_kind = "transform",
                component_type = "throttle",
                unrelated = "dropped",
            );
            let _entered = span.enter();
            assert_eq!(
                labels(),
                [
                    ("component_id".to_string(), "throttle".to_string()),
                    ("component_kind".to_string(), "transform".to_string()),
                    ("component_type".to_string(), "throttle".to_string()),
                ]
            );
        });
    }
}
