use std::{collections::HashMap, error, sync::Arc, time::Instant};

use vector_common::{
    EventDataEq,
    byte_size_of::ByteSizeOf,
    internal_event::{
        self, CountByteSize, DEFAULT_OUTPUT, EventsSent, InternalEventHandle as _, Registered,
        register,
    },
    json_size::JsonSize,
};

use crate::{
    config,
    config::{ComponentKey, OutputId},
    event::{EstimatedJsonEncodedSizeOf, Event, EventArray, EventContainer, EventMutRef, EventRef},
    fanout::{self, Fanout},
    schema,
};

struct TransformOutput {
    fanout: Fanout,
    events_sent: Registered<EventsSent>,
}

struct OutputSchema {
    log_schema_definitions: HashMap<OutputId, Arc<schema::Definition>>,
    output_id: Arc<OutputId>,
}

impl OutputSchema {
    /// Sets the schema definition of the events in `buf` and returns their size.
    fn prepare(&self, buf: &mut OutputBuffer) -> JsonSize {
        for event in buf.events_mut() {
            super::update_runtime_schema_definition(
                event,
                &self.output_id,
                &self.log_schema_definitions,
            );
        }
        buf.estimated_json_encoded_size_of()
    }
}

/// Prepares transform outputs for sending: sets the events' schema definition and measures
/// them.
///
/// [`TransformOutputs::send`] does this itself for buffers that were not prepared. Preparing
/// them beforehand, from the task that ran the transform, takes this per-event work off the
/// task that sends to downstream components, which is shared by all concurrent transform
/// invocations.
#[derive(Clone)]
pub struct OutputsPreparer(Arc<OutputSchemas>);

struct OutputSchemas {
    primary: Option<OutputSchema>,
    named: HashMap<String, OutputSchema>,
}

impl OutputsPreparer {
    /// # Panics
    ///
    /// Panics if `buf` was not created for the same outputs.
    pub fn prepare(&self, buf: &mut TransformOutputsBuf) {
        if let Some(schema) = &self.0.primary {
            let Some(buf) = buf.primary_buffer.as_mut() else {
                unreachable!("mismatched outputs");
            };
            buf.prepared_size = Some(schema.prepare(buf));
        }
        for (key, buf) in &mut buf.named_buffers {
            let Some(schema) = self.0.named.get(key) else {
                unreachable!("unknown output");
            };
            buf.prepared_size = Some(schema.prepare(buf));
        }
    }
}

pub struct TransformOutputs {
    outputs_spec: Vec<config::TransformOutput>,
    primary_output: Option<TransformOutput>,
    named_outputs: HashMap<String, TransformOutput>,
    preparer: OutputsPreparer,
}

impl TransformOutputs {
    pub fn new(
        outputs_in: Vec<config::TransformOutput>,
        component_key: &ComponentKey,
    ) -> (Self, HashMap<Option<String>, fanout::ControlChannel>) {
        let outputs_spec = outputs_in.clone();
        let mut primary_output = None;
        let mut primary_schema = None;
        let mut named_outputs = HashMap::new();
        let mut named_schemas = HashMap::new();
        let mut controls = HashMap::new();

        for output in outputs_in {
            let (fanout, control) = Fanout::new(component_key.clone());

            let schema = OutputSchema {
                log_schema_definitions: output
                    .log_schema_definitions
                    .into_iter()
                    .map(|(id, definition)| (id, Arc::new(definition)))
                    .collect(),
                output_id: Arc::new(OutputId {
                    component: component_key.clone(),
                    port: output.port.clone(),
                }),
            };

            match output.port {
                None => {
                    primary_output = Some(TransformOutput {
                        fanout,
                        events_sent: register(EventsSent::from(internal_event::Output(Some(
                            DEFAULT_OUTPUT.into(),
                        )))),
                    });
                    primary_schema = Some(schema);
                    controls.insert(None, control);
                }
                Some(name) => {
                    named_outputs.insert(
                        name.clone(),
                        TransformOutput {
                            fanout,
                            events_sent: register(EventsSent::from(internal_event::Output(Some(
                                name.clone().into(),
                            )))),
                        },
                    );
                    named_schemas.insert(name.clone(), schema);
                    controls.insert(Some(name), control);
                }
            }
        }

        let me = Self {
            outputs_spec,
            primary_output,
            named_outputs,
            preparer: OutputsPreparer(Arc::new(OutputSchemas {
                primary: primary_schema,
                named: named_schemas,
            })),
        };

        (me, controls)
    }

    pub fn new_buf_with_capacity(&self, capacity: usize) -> TransformOutputsBuf {
        TransformOutputsBuf::new_with_capacity(self.outputs_spec.clone(), capacity)
    }

    pub fn preparer(&self) -> OutputsPreparer {
        self.preparer.clone()
    }

    /// Sends the events in the buffer to their respective outputs, preparing them first unless
    /// that was done with [`OutputsPreparer::prepare`].
    ///
    /// # Errors
    ///
    /// If an error occurs while sending events to their respective output, an error variant will be
    /// returned detailing the cause.
    pub async fn send(
        &mut self,
        buf: &mut TransformOutputsBuf,
    ) -> Result<(), Box<dyn error::Error + Send + Sync>> {
        let schemas = &self.preparer.0;
        if let Some(primary) = self.primary_output.as_mut() {
            let (Some(buf), Some(schema)) = (buf.primary_buffer.as_mut(), &schemas.primary) else {
                unreachable!("mismatched outputs");
            };
            Self::send_single_buffer(buf, primary, schema).await?;
        }
        for (key, buf) in &mut buf.named_buffers {
            let (Some(output), Some(schema)) =
                (self.named_outputs.get_mut(key), schemas.named.get(key))
            else {
                unreachable!("unknown output");
            };
            Self::send_single_buffer(buf, output, schema).await?;
        }
        Ok(())
    }

    async fn send_single_buffer(
        buf: &mut OutputBuffer,
        output: &mut TransformOutput,
        schema: &OutputSchema,
    ) -> Result<(), Box<dyn error::Error + Send + Sync>> {
        let count = buf.len();
        let byte_size = match buf.prepared_size.take() {
            Some(size) => size,
            None => schema.prepare(buf),
        };
        buf.send(&mut output.fanout).await?;
        output.events_sent.emit(CountByteSize(count, byte_size));
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct TransformOutputsBuf {
    pub(super) primary_buffer: Option<OutputBuffer>,
    pub(super) named_buffers: HashMap<String, OutputBuffer>,
}

impl TransformOutputsBuf {
    pub fn new_with_capacity(outputs_in: Vec<config::TransformOutput>, capacity: usize) -> Self {
        let mut primary_buffer = None;
        let mut named_buffers = HashMap::new();

        for output in outputs_in {
            match output.port {
                None => {
                    primary_buffer = Some(OutputBuffer::with_capacity(capacity));
                }
                Some(name) => {
                    named_buffers.insert(name, OutputBuffer::default());
                }
            }
        }

        Self {
            primary_buffer,
            named_buffers,
        }
    }

    /// Adds a new event to the named output buffer.
    ///
    /// # Panics
    ///
    /// Panics if there is no output with the given name.
    pub fn push(&mut self, name: Option<&str>, event: Event) {
        match name {
            Some(name) => self.named_buffers.get_mut(name),
            None => self.primary_buffer.as_mut(),
        }
        .expect("unknown output")
        .push(event);
    }

    /// Drains the default output buffer.
    ///
    /// # Panics
    ///
    /// Panics if there is no default output.
    pub fn drain(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.primary_buffer
            .as_mut()
            .expect("no default output")
            .drain()
    }

    /// Drains the named output buffer.
    ///
    /// # Panics
    ///
    /// Panics if there is no output with the given name.
    pub fn drain_named(&mut self, name: &str) -> impl Iterator<Item = Event> + '_ {
        self.named_buffers
            .get_mut(name)
            .expect("unknown output")
            .drain()
    }

    /// Takes the default output buffer.
    ///
    /// # Panics
    ///
    /// Panics if there is no default output.
    pub fn take_primary(&mut self) -> OutputBuffer {
        std::mem::take(self.primary_buffer.as_mut().expect("no default output"))
    }

    pub fn take_all_named(&mut self) -> HashMap<String, OutputBuffer> {
        std::mem::take(&mut self.named_buffers)
    }

    /// Applies `f` to each [`EventArray`] currently buffered in this outputs buffer.
    ///
    /// This is useful for cross-cutting instrumentation (e.g. latency timestamp propagation)
    /// that needs mutable access to the buffered arrays before they are sent.
    pub fn for_each_array_mut(&mut self, mut f: impl FnMut(&mut EventArray)) {
        if let Some(primary) = self.primary_buffer.as_mut() {
            primary.for_each_array_mut(&mut f);
        }
        for buf in self.named_buffers.values_mut() {
            buf.for_each_array_mut(&mut f);
        }
    }
}

impl ByteSizeOf for TransformOutputsBuf {
    fn allocated_bytes(&self) -> usize {
        self.primary_buffer.size_of()
            + self
                .named_buffers
                .values()
                .map(ByteSizeOf::size_of)
                .sum::<usize>()
    }
}

#[derive(Debug, Default, Clone)]
pub struct OutputBuffer {
    pub(super) arrays: Vec<EventArray>,
    /// Size of `arrays`, set by [`OutputsPreparer::prepare`] and cleared when events are added or
    /// removed.
    prepared_size: Option<JsonSize>,
}

impl OutputBuffer {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            arrays: Vec::with_capacity(capacity),
            prepared_size: None,
        }
    }

    pub fn push(&mut self, event: Event) {
        self.prepared_size = None;
        // Coalesce multiple pushes of the same type into one array.
        match (event, self.arrays.last_mut()) {
            (Event::Log(log), Some(EventArray::Logs(logs))) => {
                logs.push(log);
            }
            (Event::Metric(metric), Some(EventArray::Metrics(metrics))) => {
                metrics.push(metric);
            }
            (Event::Trace(trace), Some(EventArray::Traces(traces))) => {
                traces.push(trace);
            }
            (event, _) => {
                self.arrays.push(event.into());
            }
        }
    }

    pub fn append(&mut self, events: &mut Vec<Event>) {
        for event in events.drain(..) {
            self.push(event);
        }
    }

    pub fn extend(&mut self, events: impl Iterator<Item = Event>) {
        for event in events {
            self.push(event);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.arrays.is_empty()
    }

    pub fn len(&self) -> usize {
        self.arrays.iter().map(EventArray::len).sum()
    }

    pub fn capacity(&self) -> usize {
        self.arrays.capacity()
    }

    pub fn first(&self) -> Option<EventRef<'_>> {
        self.arrays.first().and_then(|first| match first {
            EventArray::Logs(l) => l.first().map(Into::into),
            EventArray::Metrics(m) => m.first().map(Into::into),
            EventArray::Traces(t) => t.first().map(Into::into),
        })
    }

    pub fn drain(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.prepared_size = None;
        self.arrays.drain(..).flat_map(EventArray::into_events)
    }

    /// Applies `f` to each [`EventArray`] currently held by this buffer.
    ///
    /// `f` must not change the events' data: a size measured by [`OutputsPreparer::prepare`] is
    /// kept.
    pub fn for_each_array_mut(&mut self, mut f: impl FnMut(&mut EventArray)) {
        for array in &mut self.arrays {
            f(array);
        }
    }

    async fn send(
        &mut self,
        output: &mut Fanout,
    ) -> Result<(), Box<dyn error::Error + Send + Sync>> {
        let send_start = Some(Instant::now());
        self.prepared_size = None;
        for array in std::mem::take(&mut self.arrays) {
            output.send(array, send_start).await?;
        }

        Ok(())
    }

    fn iter_events(&self) -> impl Iterator<Item = EventRef<'_>> {
        self.arrays.iter().flat_map(EventArray::iter_events)
    }

    fn events_mut(&mut self) -> impl Iterator<Item = EventMutRef<'_>> {
        self.arrays.iter_mut().flat_map(EventArray::iter_events_mut)
    }

    pub fn into_events(self) -> impl Iterator<Item = Event> {
        self.arrays.into_iter().flat_map(EventArray::into_events)
    }
}

impl ByteSizeOf for OutputBuffer {
    fn allocated_bytes(&self) -> usize {
        self.arrays.iter().map(ByteSizeOf::size_of).sum()
    }
}

impl EventDataEq<Vec<Event>> for OutputBuffer {
    fn event_data_eq(&self, other: &Vec<Event>) -> bool {
        struct Comparator<'a>(EventRef<'a>);

        impl PartialEq<&Event> for Comparator<'_> {
            fn eq(&self, that: &&Event) -> bool {
                self.0.event_data_eq(that)
            }
        }

        self.iter_events().map(Comparator).eq(other.iter())
    }
}

impl EstimatedJsonEncodedSizeOf for OutputBuffer {
    fn estimated_json_encoded_size_of(&self) -> JsonSize {
        self.arrays
            .iter()
            .map(EstimatedJsonEncodedSizeOf::estimated_json_encoded_size_of)
            .sum()
    }
}

impl From<Vec<Event>> for OutputBuffer {
    fn from(events: Vec<Event>) -> Self {
        let mut result = Self::default();
        result.extend(events.into_iter());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::LogEvent;

    #[test]
    fn prepared_size_is_kept_until_events_are_added() {
        let key = ComponentKey::from("transform");
        let (outputs, _controls) = TransformOutputs::new(
            vec![config::TransformOutput::new(
                config::DataType::Log,
                HashMap::new(),
            )],
            &key,
        );
        let mut buf = outputs.new_buf_with_capacity(1);
        buf.push(None, LogEvent::from("hello").into());

        outputs.preparer().prepare(&mut buf);
        let primary = buf.primary_buffer.as_ref().unwrap();
        assert_eq!(
            primary.prepared_size,
            Some(primary.estimated_json_encoded_size_of())
        );
        let Some(EventRef::Log(log)) = primary.first() else {
            panic!("expected a log event");
        };
        assert_eq!(log.metadata().upstream_id(), Some(&OutputId::from(key)));

        buf.push(None, LogEvent::from("world").into());
        assert_eq!(buf.primary_buffer.as_ref().unwrap().prepared_size, None);
    }
}
