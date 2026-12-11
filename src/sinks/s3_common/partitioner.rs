use vector_lib::{
    event::Event,
    partition::{PartitionDecision, Partitioner},
    sink::PreparationError,
};

use crate::{
    sinks::util::partitioner::{render_key_with_fallback, render_partition_value},
    template::ConfinedTemplate,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct S3PartitionKey {
    pub key_prefix: String,
    pub ssekms_key_id: Option<String>,
}

/// Partitions items based on the generated key for the given event.
///
/// If the template was built with a confinement check (via
/// [`Template::confine`][crate::template::Template::confine]),
/// keys that escape the base prefix are dropped as intentional security discards.
pub struct S3KeyPartitioner {
    key_prefix_template: ConfinedTemplate,
    ssekms_key_id_template: Option<ConfinedTemplate>,
    dead_letter_key_prefix: Option<String>,
}

impl S3KeyPartitioner {
    #[must_use]
    pub const fn new(
        key_prefix_template: ConfinedTemplate,
        ssekms_key_id_template: Option<ConfinedTemplate>,
        dead_letter_key_prefix: Option<String>,
    ) -> Self {
        Self {
            key_prefix_template,
            ssekms_key_id_template,
            dead_letter_key_prefix,
        }
    }
}

impl Partitioner for S3KeyPartitioner {
    type Item = Event;
    type Key = S3PartitionKey;
    type Error = crate::template::TemplateRenderingError;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let PartitionDecision::Route(key_prefix) = render_key_with_fallback(
            &self.key_prefix_template,
            item,
            self.dead_letter_key_prefix.as_deref(),
        )?
        else {
            return Ok(PartitionDecision::Discard);
        };

        let ssekms_key_id = if let Some(template) = &self.ssekms_key_id_template {
            let PartitionDecision::Route(key_id) =
                render_partition_value(template.render_string(item), "ssekms_key_id")?
            else {
                return Ok(PartitionDecision::Discard);
            };
            Some(key_id)
        } else {
            None
        };

        Ok(PartitionDecision::Route(S3PartitionKey {
            key_prefix,
            ssekms_key_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use vector_lib::{config::log_schema, event::LogEvent};
    use vrl::event_path;

    use super::*;
    use crate::template::{ConfinementConfig, Template};

    /// A `key_prefix` with strftime specifiers on both sides of a `{{ field }}`
    /// reference must render every strftime part from the same instant, even when
    /// the event has no timestamp and rendering falls back to the current time.
    /// Otherwise a key rendered across an hour boundary can mix two hours, e.g.
    /// `.../12/aws.web.log.20261026_13`.
    #[test]
    fn key_prefix_strftime_parts_share_fallback_time() {
        let key_prefix = Template::try_from("logs/%H%M%S%9f/aws.{{ type }}.log.%H%M%S%9f")
            .unwrap()
            .confine(&ConfinementConfig::default(), "aws_s3", "key_prefix")
            .unwrap();
        let partitioner = S3KeyPartitioner::new(key_prefix, None, None);

        let mut event = Event::Log(LogEvent::from("hello world"));
        event
            .as_mut_log()
            .remove(log_schema().timestamp_key_target_path().unwrap());
        event.as_mut_log().insert(event_path!("type"), "web");

        for _ in 0..10_000 {
            let PartitionDecision::Route(key) = partitioner.partition(&event).unwrap() else {
                panic!("key prefix was unexpectedly discarded");
            };
            let (first, second) = key
                .key_prefix
                .strip_prefix("logs/")
                .and_then(|rest| rest.split_once("/aws.web.log."))
                .expect("unexpected key prefix shape");
            assert_eq!(
                first, second,
                "key prefix mixed two times: {}",
                key.key_prefix
            );
        }
    }
}
