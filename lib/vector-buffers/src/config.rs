use std::{
    fmt,
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser::SerializeMap as _};
use snafu::{ResultExt, Snafu};
use tracing::Span;
use vector_common::{config::ComponentKey, finalization::Finalizable};
use vector_config::configurable_component;

use crate::{
    Bufferable, WhenFull,
    topology::{
        builder::{TopologyBuilder, TopologyError},
        channel::{BufferReceiver, BufferSender},
    },
    variants::{DiskV2Buffer, MemoryBuffer},
};

#[derive(Debug, Snafu)]
pub enum BufferBuildError {
    #[snafu(display("the configured buffer type requires `data_dir` be specified"))]
    RequiresDataDir,
    #[snafu(display("error occurred when building buffer: {}", source))]
    FailedToBuildTopology { source: TopologyError },
}

#[derive(Deserialize, Serialize)]
enum BufferConfigKind {
    #[serde(rename = "memory")]
    Memory,
    #[serde(rename = "disk")]
    DiskV2,
    #[serde(rename = "overflow")]
    Overflow,
}

const ALL_FIELDS: [&str; 6] = [
    "type",
    "max_events",
    "max_size",
    "when_full",
    "memory",
    "disk",
];

struct BufferConfigVisitor;

impl BufferConfigVisitor {
    fn visit_map_impl<'de, A>(mut map: A) -> Result<BufferConfig, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        let mut kind: Option<BufferConfigKind> = None;
        let mut max_events: Option<NonZeroUsize> = None;
        let mut max_size: Option<NonZeroU64> = None;
        let mut when_full: Option<WhenFull> = None;
        let mut memory: Option<MemoryBufferSize> = None;
        let mut disk: Option<DiskBufferSize> = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "type" => {
                    if kind.is_some() {
                        return Err(de::Error::duplicate_field("type"));
                    }
                    kind = Some(map.next_value()?);
                }
                "max_events" => {
                    if max_events.is_some() {
                        return Err(de::Error::duplicate_field("max_events"));
                    }
                    max_events = Some(map.next_value()?);
                }
                "max_size" => {
                    if max_size.is_some() {
                        return Err(de::Error::duplicate_field("max_size"));
                    }
                    max_size = Some(map.next_value()?);
                }
                "when_full" => {
                    if when_full.is_some() {
                        return Err(de::Error::duplicate_field("when_full"));
                    }
                    when_full = Some(map.next_value()?);
                }
                "memory" => {
                    if memory.is_some() {
                        return Err(de::Error::duplicate_field("memory"));
                    }
                    memory = Some(map.next_value()?);
                }
                "disk" => {
                    if disk.is_some() {
                        return Err(de::Error::duplicate_field("disk"));
                    }
                    disk = Some(map.next_value()?);
                }
                other => {
                    return Err(de::Error::unknown_field(other, &ALL_FIELDS));
                }
            }
        }
        let kind = kind.unwrap_or(BufferConfigKind::Memory);
        let when_full = when_full.unwrap_or_default();
        if !matches!(kind, BufferConfigKind::Overflow) {
            if memory.is_some() {
                return Err(de::Error::unknown_field(
                    "memory",
                    &["type", "max_events", "max_size", "when_full"],
                ));
            }
            if disk.is_some() {
                return Err(de::Error::unknown_field(
                    "disk",
                    &["type", "max_events", "max_size", "when_full"],
                ));
            }
        }
        match kind {
            BufferConfigKind::Memory => {
                let size = parse_memory_size(max_events, max_size)?;
                Ok(BufferConfig::Memory { size, when_full })
            }
            BufferConfigKind::DiskV2 => {
                if max_events.is_some() {
                    return Err(de::Error::unknown_field(
                        "max_events",
                        &["type", "max_size", "when_full"],
                    ));
                }
                Ok(BufferConfig::DiskV2 {
                    max_size: max_size.ok_or_else(|| de::Error::missing_field("max_size"))?,
                    when_full,
                })
            }
            BufferConfigKind::Overflow => {
                if max_events.is_some() || max_size.is_some() {
                    return Err(de::Error::custom(
                        "overflow buffer limits must be configured in `memory` and `disk`",
                    ));
                }
                Ok(BufferConfig::Overflow {
                    memory: memory.ok_or_else(|| de::Error::missing_field("memory"))?,
                    disk: disk.ok_or_else(|| de::Error::missing_field("disk"))?,
                    when_full,
                })
            }
        }
    }
}

impl<'de> de::Visitor<'de> for BufferConfigVisitor {
    type Value = BufferConfig;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a buffer object with type `memory`, `disk`, or `overflow`; buffer lists are no longer supported")
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: de::MapAccess<'de>,
    {
        BufferConfigVisitor::visit_map_impl(map)
    }
}

impl<'de> Deserialize<'de> for BufferConfig {
    fn deserialize<D>(deserializer: D) -> Result<BufferConfig, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(BufferConfigVisitor)
    }
}

/// # Panics
///
/// Never panics; the value 500 is non-zero.
#[must_use]
pub const fn memory_buffer_default_max_events() -> NonZeroUsize {
    NonZeroUsize::new(500).expect("500 is non-zero")
}

/// Disk usage configuration for disk-backed buffers.
#[derive(Debug)]
pub struct DiskUsage {
    id: ComponentKey,
    data_dir: PathBuf,
    max_size: NonZeroU64,
}

impl DiskUsage {
    /// Creates a new `DiskUsage` with the given usage configuration.
    #[must_use]
    pub fn new(id: ComponentKey, data_dir: PathBuf, max_size: NonZeroU64) -> Self {
        Self {
            id,
            data_dir,
            max_size,
        }
    }

    /// Gets the component key for the component this buffer is attached to.
    #[must_use]
    pub fn id(&self) -> &ComponentKey {
        &self.id
    }

    /// Gets the maximum size, in bytes, that this buffer can consume on disk.
    #[must_use]
    pub fn max_size(&self) -> u64 {
        self.max_size.get()
    }

    /// Gets the data directory path that this buffer will store its files on disk.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        self.data_dir.as_path()
    }
}

/// Enumeration to define exactly what terms the bounds of the buffer is expressed in: length, or
/// `byte_size`.
#[configurable_component(no_deser)]
#[serde(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryBufferSize {
    // Try max_size before the default max_events form so an explicit byte limit is coerced.
    // Doc string is duplicated here as a workaround due to a name collision with the `max_size`
    // field with the DiskV2 variant of `BufferConfig`.
    /// The maximum allowed amount of allocated memory the buffer can hold.
    MaxSize(#[configurable(metadata(docs::type_unit = "bytes"))] NonZeroUsize),

    /// The maximum number of events allowed in the buffer.
    #[configurable(metadata(serde::optional_tag = "max_events"))]
    MaxEvents(#[serde(default = "memory_buffer_default_max_events")] NonZeroUsize),
}

// Nested YAML enums otherwise serialize as tags (for example, `!max_events 500`).
fn serialize_memory_size<S: Serializer>(
    size: &MemoryBufferSize,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(1))?;
    match size {
        MemoryBufferSize::MaxSize(value) => map.serialize_entry("max_size", value)?,
        MemoryBufferSize::MaxEvents(value) => map.serialize_entry("max_events", value)?,
    }
    map.end()
}

impl<'de> Deserialize<'de> for MemoryBufferSize {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Limits {
            max_events: Option<NonZeroUsize>,
            max_size: Option<NonZeroU64>,
        }
        let limits = Limits::deserialize(deserializer)?;
        parse_memory_size(limits.max_events, limits.max_size)
    }
}

fn parse_memory_size<E: de::Error>(
    max_events: Option<NonZeroUsize>,
    max_size: Option<NonZeroU64>,
) -> Result<MemoryBufferSize, E> {
    match (max_events, max_size) {
        (Some(_), Some(_)) => Err(E::custom(
            "only one of `max_events` and `max_size` can be configured for memory",
        )),
        (_, Some(max_size)) => usize::try_from(max_size.get())
            .map(|size| {
                MemoryBufferSize::MaxSize(NonZeroUsize::new(size).expect("size is nonzero"))
            })
            .map_err(|_| E::custom(format!("`max_size` must be <= {}", usize::MAX))),
        (max_events, None) => Ok(MemoryBufferSize::MaxEvents(
            max_events.unwrap_or_else(memory_buffer_default_max_events),
        )),
    }
}

/// The capacity of the disk portion of an overflow buffer.
#[configurable_component]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DiskBufferSize {
    /// The maximum size of the buffer on disk.
    ///
    /// Must be at least ~256 megabytes (268435488 bytes).
    #[configurable(
        validation(range(min = 268435488)),
        metadata(docs::type_unit = "bytes")
    )]
    pub max_size: NonZeroU64,
}

/// Configures the buffering behavior for a sink.
///
/// Use a memory buffer, a disk buffer, or a memory buffer that overflows to disk.
#[configurable_component(no_deser)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "type")]
#[configurable(
    title = "Configures the buffering behavior for this sink.",
    metadata(docs::enum_tag_description = "The type of buffer to use."),
    description = "Use a memory buffer, a disk buffer, or a memory buffer that overflows to disk. See the [Buffering Model](/docs/architecture/buffering-model/) for details."
)]
pub enum BufferConfig {
    /// A buffer stage backed by an in-memory channel provided by `tokio`.
    ///
    /// This is more performant, but less durable. Data will be lost if Vector is restarted
    /// forcefully or crashes.
    #[configurable(title = "Events are buffered in memory.")]
    // BufferConfigVisitor defaults a missing type to memory.
    #[configurable(metadata(serde::optional_tag = "type"))]
    Memory {
        /// The terms around how to express buffering limits, can be in size or `bytes_size`.
        #[serde(flatten)]
        size: MemoryBufferSize,

        #[serde(default)]
        when_full: WhenFull,
    },

    /// A buffer stage backed by disk.
    ///
    /// This is less performant, but more durable. Data that has been synchronized to disk will not
    /// be lost if Vector is restarted forcefully or crashes.
    ///
    /// Data is synchronized to disk every 500ms.
    #[configurable(title = "Events are buffered on disk.")]
    #[serde(rename = "disk")]
    DiskV2 {
        /// The maximum size of the buffer on disk.
        ///
        /// Must be at least ~256 megabytes (268435488 bytes).
        #[configurable(
            validation(range(min = 268435488)),
            metadata(docs::type_unit = "bytes")
        )]
        max_size: NonZeroU64,

        #[serde(default)]
        when_full: WhenFull,
    },

    /// Buffers in memory and writes to disk when memory is full.
    ///
    /// Both buffers are read concurrently, so event ordering is not guaranteed.
    #[configurable(title = "Events are buffered in memory and overflow to disk.")]
    Overflow {
        /// The capacity of the memory buffer.
        #[serde(serialize_with = "serialize_memory_size")]
        memory: MemoryBufferSize,

        /// The capacity of the disk buffer.
        disk: DiskBufferSize,

        /// Behavior when the disk buffer is full.
        #[serde(default)]
        when_full: WhenFull,
    },
}

impl BufferConfig {
    /// Gets the metadata around disk usage by the buffer, if supported.
    ///
    /// For buffer types that write to disk, `Some(value)` is returned with their usage metadata,
    /// such as maximum size and data directory path.
    ///
    /// Otherwise, `None` is returned.
    #[must_use]
    pub fn disk_usage(
        &self,
        global_data_dir: Option<PathBuf>,
        id: &ComponentKey,
    ) -> Option<DiskUsage> {
        // All disk-backed buffers require the global data directory to be specified, and
        // non-disk-backed buffers do not require it to be set... so if it's not set here, we ignore
        // it because either:
        // - it's a non-disk-backed buffer, in which case we can just ignore, or
        // - this method is being called at a point before we actually check that a global data
        //   directory is specified because we have a disk buffer present
        //
        // Since we're not able to emit/surface errors about a lack of a global data directory from
        // where this method is called, we simply return `None` to let it reach the code that _does_
        // emit/surface those errors... and once those errors are fixed, this code can return valid
        // disk usage information, which will then be validated and emit any errors for _that_
        // aspect.
        match global_data_dir {
            None => None,
            Some(global_data_dir) => match self {
                Self::Memory { .. } => None,
                Self::DiskV2 { max_size, .. }
                | Self::Overflow {
                    disk: DiskBufferSize { max_size },
                    ..
                } => {
                    let data_dir = crate::variants::disk_v2::get_disk_v2_data_dir_path(
                        &global_data_dir,
                        id.id(),
                    );

                    Some(DiskUsage::new(id.clone(), data_dir, *max_size))
                }
            },
        }
    }

    /// Returns whether this buffer uses disk storage.
    #[must_use]
    pub fn has_disk_stage(&self) -> bool {
        !matches!(self, Self::Memory { .. })
    }

    /// The buffer type used for instrumentation.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Memory { .. } => "memory",
            Self::DiskV2 { .. } => "disk",
            Self::Overflow { .. } => "overflow",
        }
    }

    /// Builds the buffer sender and receiver.
    ///
    /// # Errors
    ///
    /// Returns an error if disk storage requires a missing data directory or a buffer cannot be opened.
    pub async fn build<T>(
        &self,
        data_dir: Option<PathBuf>,
        buffer_id: String,
        span: Span,
    ) -> Result<(BufferSender<T>, BufferReceiver<T>), BufferBuildError>
    where
        T: Bufferable + Clone + Finalizable,
    {
        match *self {
            Self::Memory { size, when_full } => {
                TopologyBuilder::new(MemoryBuffer::new(size), when_full)
                    .build(buffer_id, span)
                    .await
            }
            Self::DiskV2 {
                max_size,
                when_full,
            } => {
                let data_dir = data_dir.ok_or(BufferBuildError::RequiresDataDir)?;
                TopologyBuilder::new(
                    DiskV2Buffer::new(buffer_id.clone(), data_dir, max_size),
                    when_full,
                )
                .build(buffer_id, span)
                .await
            }
            Self::Overflow {
                memory,
                disk,
                when_full,
            } => {
                let data_dir = data_dir.ok_or(BufferBuildError::RequiresDataDir)?;
                crate::topology::overflow::build(
                    memory,
                    DiskV2Buffer::new(buffer_id.clone(), data_dir, disk.max_size),
                    when_full,
                    buffer_id,
                    span,
                )
                .await
            }
        }
        .context(FailedToBuildTopologySnafu)
    }
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self::Memory {
            size: MemoryBufferSize::MaxEvents(memory_buffer_default_max_events()),
            when_full: WhenFull::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU64, NonZeroUsize};

    use tracing::Span;
    use vector_common::config::ComponentKey;

    use super::{BufferBuildError, BufferConfig, DiskBufferSize, MemoryBufferSize};
    use crate::{WhenFull, test::SizedRecord};

    fn parse(source: &str) -> BufferConfig {
        serde_yaml::from_str(source).unwrap()
    }

    #[test]
    fn single_buffer_defaults_and_limits_are_preserved() {
        assert_eq!(parse("{}"), BufferConfig::default());
        assert_eq!(parse("type: memory"), BufferConfig::default());
        assert_eq!(
            parse("max_events: 100"),
            BufferConfig::Memory {
                size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(100).unwrap()),
                when_full: WhenFull::Block,
            }
        );
        assert_eq!(
            parse("max_size: 4096\nwhen_full: drop_newest"),
            BufferConfig::Memory {
                size: MemoryBufferSize::MaxSize(NonZeroUsize::new(4096).unwrap()),
                when_full: WhenFull::DropNewest,
            }
        );
        assert_eq!(
            parse("type: disk\nmax_size: 268435488"),
            BufferConfig::DiskV2 {
                max_size: NonZeroU64::new(268_435_488).unwrap(),
                when_full: WhenFull::Block,
            }
        );
    }

    #[test]
    fn overflow_defaults_and_roundtrip() {
        for (limits, size) in [
            (
                "{}",
                MemoryBufferSize::MaxEvents(NonZeroUsize::new(500).unwrap()),
            ),
            (
                "{ max_events: 100 }",
                MemoryBufferSize::MaxEvents(NonZeroUsize::new(100).unwrap()),
            ),
            (
                "{ max_size: 4096 }",
                MemoryBufferSize::MaxSize(NonZeroUsize::new(4096).unwrap()),
            ),
        ] {
            for policy in ["block", "drop_newest"] {
                let config = parse(&format!(
                    "type: overflow\nmemory: {limits}\ndisk: {{ max_size: 268435488 }}\nwhen_full: {policy}"
                ));
                assert_eq!(
                    config,
                    BufferConfig::Overflow {
                        memory: size,
                        disk: DiskBufferSize {
                            max_size: NonZeroU64::new(268_435_488).unwrap()
                        },
                        when_full: if policy == "block" {
                            WhenFull::Block
                        } else {
                            WhenFull::DropNewest
                        },
                    }
                );
                assert_eq!(parse(&serde_yaml::to_string(&config).unwrap()), config);
                assert_eq!(
                    serde_json::from_value::<BufferConfig>(serde_json::to_value(&config).unwrap())
                        .unwrap(),
                    config
                );
            }
        }
        assert_eq!(
            parse("type: overflow\nmemory: {}\ndisk: { max_size: 268435488 }"),
            parse("type: overflow\nmemory: {}\ndisk: { max_size: 268435488 }\nwhen_full: block")
        );
    }

    #[test]
    fn rejects_lists_including_former_memory_to_disk_layout() {
        for source in [
            "[]",
            "- type: memory",
            "- type: memory\n  when_full: overflow\n- type: disk\n  max_size: 268435488",
            "- type: disk\n  max_size: 268435488\n- type: memory",
            "- type: memory\n- type: memory\n- type: disk\n  max_size: 268435488",
        ] {
            assert!(
                serde_yaml::from_str::<BufferConfig>(source).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn rejects_invalid_limits_fields_and_legacy_policy() {
        for source in [
            "",
            "foo: 314",
            "max_size: 100\nmax_events: 42",
            "type: disk",
            "type: disk\nmax_size: 268435488\nmax_events: 1",
            "type: memory\nwhen_full: overflow",
            "type: disk\nmax_size: 268435488\nwhen_full: overflow",
            "type: overflow\nmemory: {}",
            "type: overflow\ndisk: { max_size: 268435488 }",
            "type: overflow\nmemory: {}\ndisk: {}",
            "type: overflow\nmemory: { max_events: 1, max_size: 100 }\ndisk: { max_size: 268435488 }",
            "type: overflow\nmemory: { max_events: 0 }\ndisk: { max_size: 268435488 }",
            "type: overflow\nmemory: { max_size: 0 }\ndisk: { max_size: 268435488 }",
            "type: overflow\nmemory: {}\ndisk: { max_size: 0 }",
            "type: overflow\nmemory: { when_full: block }\ndisk: { max_size: 268435488 }",
            "type: overflow\nmemory: {}\ndisk: { max_size: 268435488, when_full: block }",
            "type: overflow\nmemory: { type: disk }\ndisk: { max_size: 268435488 }",
            "type: overflow\nmemory: {}\ndisk: { max_size: 268435488 }\nwhen_full: overflow",
            "type: overflow\nmemory: {}\ndisk: { max_size: 268435488 }\nmax_events: 10",
            "type: memory\nmemory: {}",
            "type: memory\ndisk: { max_size: 268435488 }",
            "type: overflow\nmemory: {}\nmemory: {}\ndisk: { max_size: 268435488 }",
        ] {
            assert!(
                serde_yaml::from_str::<BufferConfig>(source).is_err(),
                "{source}"
            );
        }
    }

    #[tokio::test]
    async fn overflow_requires_data_dir() {
        let config = parse("type: overflow\nmemory: {}\ndisk: { max_size: 268435488 }");
        assert!(matches!(
            config
                .build::<SizedRecord>(None, "test".into(), Span::none())
                .await,
            Err(BufferBuildError::RequiresDataDir)
        ));
    }

    #[test]
    fn overflow_and_disk_use_the_same_storage_path_and_capacity() {
        let id = ComponentKey::from("sink");
        let dir = Some(std::path::PathBuf::from("/tmp/data"));
        let overflow = parse("type: overflow\nmemory: {}\ndisk: { max_size: 268435488 }");
        let disk = parse("type: disk\nmax_size: 268435488");
        let overflow_usage = overflow.disk_usage(dir.clone(), &id).unwrap();
        let disk_usage = disk.disk_usage(dir.clone(), &id).unwrap();
        assert_eq!(overflow_usage.data_dir(), disk_usage.data_dir());
        assert_eq!(overflow_usage.max_size(), disk_usage.max_size());
        assert_eq!(overflow_usage.id(), &id);
        assert!(overflow.has_disk_stage());
        assert!(overflow.disk_usage(None, &id).is_none());
        assert!(!BufferConfig::default().has_disk_stage());
        assert!(BufferConfig::default().disk_usage(dir, &id).is_none());
    }
}
