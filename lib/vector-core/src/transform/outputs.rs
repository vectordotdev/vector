use std::{
    collections::HashMap,
    error,
    future::poll_fn,
    pin::pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};

use smallvec::SmallVec;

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
    control_channel_open: bool,
    events_sent: Registered<EventsSent>,
    log_schema_definitions: HashMap<OutputId, Arc<schema::Definition>>,
    schema_routes: HashMap<OutputId, Arc<OutputId>>,
    output_id: Arc<OutputId>,
}

pub struct TransformOutputs {
    outputs_spec: Vec<config::TransformOutput>,
    primary_output: Option<TransformOutput>,
    named_outputs: HashMap<String, TransformOutput>,
}

impl TransformOutputs {
    pub fn new(
        outputs_in: Vec<config::TransformOutput>,
        component_key: &ComponentKey,
    ) -> (Self, HashMap<Option<String>, fanout::ControlChannel>) {
        let outputs_spec = outputs_in.clone();
        let mut primary_output = None;
        let mut named_outputs = HashMap::new();
        let mut controls = HashMap::new();

        for output in outputs_in {
            let (fanout, control) = Fanout::new(component_key.clone());

            let log_schema_definitions = output
                .log_schema_definitions
                .into_iter()
                .map(|(id, definition)| (id, Arc::new(definition)))
                .collect();

            match output.port {
                None => {
                    primary_output = Some(TransformOutput {
                        fanout,
                        control_channel_open: true,
                        events_sent: register(EventsSent::from(internal_event::Output(Some(
                            DEFAULT_OUTPUT.into(),
                        )))),
                        schema_routes: super::schema_lineage_routes(
                            &OutputId {
                                component: component_key.clone(),
                                port: None,
                            },
                            &log_schema_definitions,
                        ),
                        log_schema_definitions,
                        output_id: Arc::new(OutputId {
                            component: component_key.clone(),
                            port: None,
                        }),
                    });
                    controls.insert(None, control);
                }
                Some(name) => {
                    named_outputs.insert(
                        name.clone(),
                        TransformOutput {
                            fanout,
                            control_channel_open: true,
                            events_sent: register(EventsSent::from(internal_event::Output(Some(
                                name.clone().into(),
                            )))),
                            schema_routes: super::schema_lineage_routes(
                                &OutputId {
                                    component: component_key.clone(),
                                    port: Some(name.clone()),
                                },
                                &log_schema_definitions,
                            ),
                            log_schema_definitions,
                            output_id: Arc::new(OutputId {
                                component: component_key.clone(),
                                port: Some(name.clone()),
                            }),
                        },
                    );
                    controls.insert(Some(name), control);
                }
            }
        }

        let me = Self {
            outputs_spec,
            primary_output,
            named_outputs,
        };

        (me, controls)
    }

    pub fn new_buf_with_capacity(&self, capacity: usize) -> TransformOutputsBuf {
        TransformOutputsBuf::new_with_capacity(self.outputs_spec.clone(), capacity)
    }

    /// Waits for a control message on any output and applies it.
    ///
    /// Outputs otherwise apply control messages only when they send events, so a transform must
    /// call this while it waits for input for removing or pausing a sink to drop its sender
    /// promptly.
    ///
    /// Returns `true` if a message was processed, `false` once every output's control channel is
    /// closed.
    pub async fn recv_control_message(&mut self) -> bool {
        poll_fn(|cx| {
            poll_control_messages(
                self.primary_output
                    .iter_mut()
                    .chain(self.named_outputs.values_mut()),
                cx,
            )
        })
        .await
    }

    /// Sends the events in the buffer to their respective outputs.
    ///
    /// Outputs are sent to one at a time. While one output's send is blocked, the other outputs
    /// keep applying their control messages, so that removing or pausing a sink of one output
    /// drops its sender even while another output is applying backpressure.
    ///
    /// # Errors
    ///
    /// If an error occurs while sending events to their respective output, an error variant will be
    /// returned detailing the cause.
    pub async fn send(
        &mut self,
        buf: &mut TransformOutputsBuf,
    ) -> Result<(), Box<dyn error::Error + Send + Sync>> {
        // Each output is paired with the events to send to it, if any. Outputs without events are
        // kept so that their control messages are still applied.
        let mut outputs = SmallVec::<[PendingOutput<'_>; 2]>::new();
        if let Some(primary) = self.primary_output.as_mut() {
            let Some(buf) = buf.primary_buffer.as_mut() else {
                unreachable!("mismatched outputs");
            };
            outputs.push((buf.take_events(), primary));
        }
        for (key, output) in &mut self.named_outputs {
            outputs.push((
                buf.named_buffers
                    .get_mut(key)
                    .and_then(OutputBuffer::take_events),
                output,
            ));
        }

        for index in 0..outputs.len() {
            let (before, rest) = outputs.split_at_mut(index);
            if let Some(((Some(buf), output), after)) = rest.split_first_mut() {
                Self::send_applying_other_control_messages(buf, output, before, after).await?;
            }
        }
        Ok(())
    }

    /// Sends `buf` to `output`, applying the control messages of the outputs in `before` and
    /// `after` until the send completes.
    ///
    /// The other outputs' control channels are polled only while the send is pending, so a send
    /// that is ready does not scan them. Messages left queued are applied by those outputs' own
    /// sends or by [`Self::recv_control_message`].
    async fn send_applying_other_control_messages<'a>(
        buf: &mut OutputBuffer,
        output: &mut TransformOutput,
        before: &mut [PendingOutput<'a>],
        after: &mut [PendingOutput<'a>],
    ) -> Result<(), Box<dyn error::Error + Send + Sync>> {
        let mut send = pin!(Self::send_single_buffer(buf, output));
        loop {
            tokio::select! {
                biased;

                result = &mut send => return result,
                // Disabled for the rest of this `select!` once every other control channel is
                // closed.
                true = poll_fn(|cx| {
                    poll_control_messages(
                        before.iter_mut().chain(after.iter_mut()).map(|(_, other)| &mut **other),
                        cx,
                    )
                }) => {}
            }
        }
    }

    async fn send_single_buffer(
        buf: &mut OutputBuffer,
        output: &mut TransformOutput,
    ) -> Result<(), Box<dyn error::Error + Send + Sync>> {
        for event in buf.events_mut() {
            super::update_runtime_schema_definition(
                event,
                &output.output_id,
                &output.log_schema_definitions,
                &output.schema_routes,
            );
        }
        let count = buf.len();
        let byte_size = buf.estimated_json_encoded_size_of();
        buf.send(&mut output.fanout).await?;
        output.events_sent.emit(CountByteSize(count, byte_size));
        Ok(())
    }
}

/// An output paired with the events to send to it, if any.
type PendingOutput<'a> = (Option<OutputBuffer>, &'a mut TransformOutput);

/// Polls each of `outputs` with an open control channel for a control message and applies it.
///
/// Returns `Ready(true)` once a message was processed, `Ready(false)` once every output's control
/// channel is closed.
fn poll_control_messages<'a>(
    outputs: impl Iterator<Item = &'a mut TransformOutput>,
    cx: &mut Context<'_>,
) -> Poll<bool> {
    let mut any_open = false;
    for output in outputs.filter(|output| output.control_channel_open) {
        match output.fanout.poll_control_message(cx) {
            Poll::Ready(true) => return Poll::Ready(true),
            Poll::Ready(false) => output.control_channel_open = false,
            Poll::Pending => any_open = true,
        }
    }
    if any_open {
        Poll::Pending
    } else {
        Poll::Ready(false)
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
pub struct OutputBuffer(pub(super) Vec<EventArray>);

impl OutputBuffer {
    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    pub fn push(&mut self, event: Event) {
        // Coalesce multiple pushes of the same type into one array.
        match (event, self.0.last_mut()) {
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
                self.0.push(event.into());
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
        self.0.is_empty()
    }

    /// Takes the events out of this buffer, or returns `None` if it has none to send.
    fn take_events(&mut self) -> Option<Self> {
        (!self.is_empty()).then(|| std::mem::take(self))
    }

    pub fn len(&self) -> usize {
        self.0.iter().map(EventArray::len).sum()
    }

    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    pub fn first(&self) -> Option<EventRef<'_>> {
        self.0.first().and_then(|first| match first {
            EventArray::Logs(l) => l.first().map(Into::into),
            EventArray::Metrics(m) => m.first().map(Into::into),
            EventArray::Traces(t) => t.first().map(Into::into),
        })
    }

    pub fn drain(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.0.drain(..).flat_map(EventArray::into_events)
    }

    /// Applies `f` to each [`EventArray`] currently held by this buffer.
    pub fn for_each_array_mut(&mut self, mut f: impl FnMut(&mut EventArray)) {
        for array in &mut self.0 {
            f(array);
        }
    }

    async fn send(
        &mut self,
        output: &mut Fanout,
    ) -> Result<(), Box<dyn error::Error + Send + Sync>> {
        let send_start = Some(Instant::now());
        for array in std::mem::take(&mut self.0) {
            output.send(array, send_start).await?;
        }

        Ok(())
    }

    fn iter_events(&self) -> impl Iterator<Item = EventRef<'_>> {
        self.0.iter().flat_map(EventArray::iter_events)
    }

    fn events_mut(&mut self) -> impl Iterator<Item = EventMutRef<'_>> {
        self.0.iter_mut().flat_map(EventArray::iter_events_mut)
    }

    pub fn into_events(self) -> impl Iterator<Item = Event> {
        self.0.into_iter().flat_map(EventArray::into_events)
    }
}

impl ByteSizeOf for OutputBuffer {
    fn allocated_bytes(&self) -> usize {
        self.0.iter().map(ByteSizeOf::size_of).sum()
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
        self.0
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
    use std::{collections::HashMap, num::NonZeroUsize, pin::pin, task::Poll};

    use futures::poll;
    use tokio_test::{assert_pending, task::spawn};
    use tracing::Span;
    use vector_buffers::{
        WhenFull,
        topology::{
            builder::TopologyBuilder,
            channel::{BufferReceiver, BufferSender},
        },
    };

    use super::TransformOutputs;
    use crate::{
        config::{ComponentKey, DataType, TransformOutput},
        event::{EventArray, LogEvent},
        fanout::{ControlChannel, ControlMessage},
    };

    const NAMED: &str = "named";

    /// Builds outputs with a primary and a named output, along with their control channels.
    fn primary_and_named_outputs() -> (TransformOutputs, HashMap<Option<String>, ControlChannel>) {
        TransformOutputs::new(
            vec![
                TransformOutput::new(DataType::all_bits(), HashMap::new()),
                TransformOutput::new(DataType::all_bits(), HashMap::new()).with_port(NAMED),
            ],
            &ComponentKey::from("transform"),
        )
    }

    fn single_event_buffer() -> (BufferSender<EventArray>, BufferReceiver<EventArray>) {
        TopologyBuilder::standalone_memory(
            NonZeroUsize::new(1).unwrap(),
            WhenFull::Block,
            &Span::current(),
            None,
            None,
        )
    }

    #[tokio::test]
    async fn recv_control_message_applies_named_output_messages() {
        let (mut outputs, mut controls) = primary_and_named_outputs();
        let (sender, mut receiver) = single_event_buffer();
        let named = &controls[&Some(String::from(NAMED))];
        let sink = ComponentKey::from("sink");
        named
            .send(ControlMessage::Add(sink.clone(), sender))
            .unwrap();
        named.send(ControlMessage::Remove(sink)).unwrap();

        assert!(outputs.recv_control_message().await);
        assert!(outputs.recv_control_message().await);
        assert!(matches!(poll!(pin!(receiver.next())), Poll::Ready(None)));

        drop(controls.remove(&None));
        assert!(matches!(
            poll!(pin!(outputs.recv_control_message())),
            Poll::Pending
        ));

        drop(controls);
        assert!(!outputs.recv_control_message().await);
    }

    #[tokio::test]
    async fn send_removes_named_output_sender_while_primary_is_blocked() {
        assert_send_drops_named_output_sender_while_primary_is_blocked(ControlMessage::Remove)
            .await;
    }

    #[tokio::test]
    async fn send_pauses_named_output_sender_while_primary_is_blocked() {
        assert_send_drops_named_output_sender_while_primary_is_blocked(ControlMessage::Pause).await;
    }

    /// Blocks a send on the primary output, then sends `message` for the named output's sink.
    ///
    /// The named output must apply the message, dropping its sender, before the primary send
    /// completes.
    async fn assert_send_drops_named_output_sender_while_primary_is_blocked(
        message: fn(ComponentKey) -> ControlMessage,
    ) {
        let mut connected = ConnectedOutputs::new().await;

        // The first event fills the primary output's buffer, so the second send blocks.
        let mut buf = connected.outputs.new_buf_with_capacity(1);
        buf.push(None, LogEvent::default().into());
        connected.outputs.send(&mut buf).await.unwrap();
        buf.push(None, LogEvent::default().into());
        let mut send = spawn(connected.outputs.send(&mut buf));
        assert_pending!(send.poll());

        send_control_to_named(&connected.controls, message(ConnectedOutputs::named_sink()));
        assert_pending!(send.poll());
        assert!(matches!(
            poll!(pin!(connected.named_receiver.next())),
            Poll::Ready(None)
        ));
    }

    /// A send that is ready does not poll the other outputs' control channels, so their messages
    /// stay queued until those outputs are polled.
    #[tokio::test]
    async fn ready_send_leaves_other_outputs_control_messages_queued() {
        let mut connected = ConnectedOutputs::new().await;
        send_control_to_named(
            &connected.controls,
            ControlMessage::Remove(ConnectedOutputs::named_sink()),
        );

        let mut buf = connected.outputs.new_buf_with_capacity(1);
        buf.push(None, LogEvent::default().into());
        connected.outputs.send(&mut buf).await.unwrap();
        assert_pending!(spawn(connected.named_receiver.next()).poll());

        assert!(connected.outputs.recv_control_message().await);
        assert!(matches!(
            poll!(pin!(connected.named_receiver.next())),
            Poll::Ready(None)
        ));
    }

    /// Primary and named outputs, each connected to a sink with a single-event buffer.
    struct ConnectedOutputs {
        outputs: TransformOutputs,
        controls: HashMap<Option<String>, ControlChannel>,
        _primary_receiver: BufferReceiver<EventArray>,
        named_receiver: BufferReceiver<EventArray>,
    }

    impl ConnectedOutputs {
        async fn new() -> Self {
            let (mut outputs, controls) = primary_and_named_outputs();
            let (primary_sender, primary_receiver) = single_event_buffer();
            let (named_sender, named_receiver) = single_event_buffer();
            controls[&None]
                .send(ControlMessage::Add(
                    ComponentKey::from("primary_sink"),
                    primary_sender,
                ))
                .unwrap();
            controls[&Some(String::from(NAMED))]
                .send(ControlMessage::Add(Self::named_sink(), named_sender))
                .unwrap();
            assert!(outputs.recv_control_message().await);
            assert!(outputs.recv_control_message().await);
            Self {
                outputs,
                controls,
                _primary_receiver: primary_receiver,
                named_receiver,
            }
        }

        fn named_sink() -> ComponentKey {
            ComponentKey::from("named_sink")
        }
    }

    fn send_control_to_named(
        controls: &HashMap<Option<String>, ControlChannel>,
        message: ControlMessage,
    ) {
        controls[&Some(String::from(NAMED))].send(message).unwrap();
    }
}
