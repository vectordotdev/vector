use std::{collections::HashMap, pin::Pin, sync::Arc};

use futures::{Stream, StreamExt};

use crate::{
    config::OutputId,
    event::{
        Event, EventArray, EventContainer, EventMutRef, array::events_into_arrays,
        into_event_stream,
    },
    schema::Definition,
    source_sender::chunk_size_events,
    utilization::{Utilization, UtilizationComponentSender},
};

mod outputs;
#[cfg(feature = "lua")]
pub mod runtime_transform;

pub use outputs::{OutputBuffer, TransformOutputs, TransformOutputsBuf};

/// Transforms execute synchronously over events or asynchronously over a stream.
///
/// Synchronous definitions are shared; execution owns private mutable state.
/// Task transforms act as a coordination or barrier point.
pub enum Transform {
    Synchronous(Arc<dyn ErasedSyncTransform>),
    Task(Box<dyn TaskTransform<EventArray>>),
}

impl Transform {
    /// Create a synchronous transform with no private execution state.
    pub fn stateless(v: impl SyncTransform) -> Self {
        Self::stateful(Stateless(v))
    }

    /// Create a synchronous transform with private execution state.
    pub fn stateful(v: impl StatefulTransform) -> Self {
        Transform::Synchronous(Arc::new(v))
    }

    /// Create a new task transform.
    ///
    /// These tasks are coordinated, and map a stream of some `U` to some other
    /// `T`.
    ///
    /// **Note:** You should prefer to implement [`FunctionTransform`] over this
    /// where possible.
    pub fn task(v: impl TaskTransform<EventArray> + 'static) -> Self {
        Transform::Task(Box::new(v))
    }

    /// Create a new task transform over individual `Event`s.
    ///
    /// These tasks are coordinated, and map a stream of some `U` to some other
    /// `T`.
    ///
    /// **Note:** You should prefer to implement [`FunctionTransform`] over this
    /// where possible.
    ///
    /// # Panics
    ///
    /// TODO
    pub fn event_task(v: impl TaskTransform<Event> + 'static) -> Self {
        Transform::Task(Box::new(WrapEventTask(v)))
    }

    /// Transmute the inner transform into a task transform.
    ///
    /// # Panics
    ///
    /// Panics if the transform is synchronous.
    pub fn into_task(self) -> Box<dyn TaskTransform<EventArray>> {
        match self {
            Transform::Task(t) => t,
            Transform::Synchronous(_) => {
                panic!("Called `Transform::into_task` on something that was not a task variant.")
            }
        }
    }
}

/// Stateless transforms that write to the primary output.
///
/// # Invariants
///
/// * It is an illegal invariant to implement `FunctionTransform` for a
///   `TaskTransform` or vice versa.
pub trait FunctionTransform: Send + Sync + 'static {
    /// Process an event and write any results to the primary output.
    fn transform(&self, output: &mut OutputBuffer, event: Event);
}

/// Transforms that tend to be more complicated runtime style components.
///
/// These require coordination and map a stream of some `T` to some `U`.
///
/// # Invariants
///
/// * It is an illegal invariant to implement `FunctionTransform` for a
///   `TaskTransform` or vice versa.
pub trait TaskTransform<T: EventContainer + 'static>: Send + 'static {
    fn transform(
        self: Box<Self>,
        task: Pin<Box<dyn Stream<Item = T> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = T> + Send>>;

    /// Like [`Self::transform`], with the transform's input not yet measured by `utilization`.
    ///
    /// The topology calls this method. By default, the time `task` is pending counts as wait
    /// time, and the state is resent on an interval to correct late messages from an instance
    /// retiring during a reload.
    ///
    /// Override it if the transform keeps working while its input is pending, e.g. on spawned
    /// tasks. It then reports its own waits through `utilization` from the returned stream's
    /// polls, e.g. by awaiting input with [`UtilizationComponentSender::wait_on`] only when no
    /// work is in flight. To also correct late messages after a reload, it calls
    /// [`UtilizationComponentSender::resend_start_wait`] or
    /// [`UtilizationComponentSender::resend_stop_wait`] on an interval.
    ///
    /// Only [`Transform::task`] calls an override: [`Transform::event_task`] measures the input
    /// of the array stream it adapts.
    fn transform_with_utilization(
        self: Box<Self>,
        task: Pin<Box<dyn Stream<Item = T> + Send>>,
        utilization: UtilizationComponentSender,
    ) -> Pin<Box<dyn Stream<Item = T> + Send>> {
        let key = utilization.component_key().clone();
        self.transform(Box::pin(Utilization::new(utilization, key, task)))
    }

    /// Wrap the transform task to process and emit individual
    /// events. This is used to simplify testing task transforms.
    fn transform_events(
        self: Box<Self>,
        task: Pin<Box<dyn Stream<Item = Event> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Event> + Send>>
    where
        T: From<Event>,
        T::IntoIter: Send,
    {
        self.transform(task.map(Into::into).boxed())
            .flat_map(into_event_stream)
            .boxed()
    }
}

/// Stateless synchronous transforms that can write to multiple outputs.
pub trait SyncTransform: Send + Sync + 'static {
    /// Process an event and write any results to outputs declared by the transform.
    fn transform(&self, event: Event, output: &mut TransformOutputsBuf);
}

impl<T: FunctionTransform> SyncTransform for T {
    fn transform(&self, event: Event, output: &mut TransformOutputsBuf) {
        FunctionTransform::transform(
            self,
            output.primary_buffer.as_mut().expect("no default output"),
            event,
        );
    }
}

/// Synchronous transforms that keep their mutable execution state separate from their definition.
///
/// Inline execution retains state across arrays. Enable concurrent execution only when
/// starting each batch with fresh state preserves the transform's behavior.
pub trait StatefulTransform: Send + Sync + 'static {
    /// Mutable state owned by one execution.
    type State: Send + 'static;

    /// Initialize state once per inline executor or concurrent batch.
    fn new_state(&self) -> Self::State;

    /// Process an event and write any results to outputs declared by the transform.
    fn transform(&self, state: &mut Self::State, event: Event, output: &mut TransformOutputsBuf);

    /// Process an array of events with the current execution state.
    fn transform_all(
        &self,
        state: &mut Self::State,
        events: EventArray,
        output: &mut TransformOutputsBuf,
    ) {
        for event in events.into_events() {
            self.transform(state, event, output);
        }
    }
}

struct Stateless<T>(T);

impl<T: SyncTransform> StatefulTransform for Stateless<T> {
    type State = ();

    fn new_state(&self) {}

    fn transform(&self, (): &mut (), event: Event, output: &mut TransformOutputsBuf) {
        self.0.transform(event, output);
    }
}

/// Object-safe topology interface to a shared synchronous transform definition.
///
/// State remains typed inside the adapter; concurrent execution needs neither a
/// boxed state nor a runtime downcast.
pub trait ErasedSyncTransform: Send + Sync {
    /// Process a whole compute batch with fresh state shared by all its arrays.
    fn transform_batch(&self, arrays: Vec<EventArray>, output: &mut TransformOutputsBuf);

    /// Bind the definition to persistent state for inline execution.
    fn create_executor(self: Arc<Self>) -> Box<dyn SyncTransformExecutor>;
}

impl<T: StatefulTransform> ErasedSyncTransform for T {
    fn transform_batch(&self, arrays: Vec<EventArray>, output: &mut TransformOutputsBuf) {
        let mut state = self.new_state();
        for events in arrays {
            self.transform_all(&mut state, events, output);
        }
    }

    fn create_executor(self: Arc<Self>) -> Box<dyn SyncTransformExecutor> {
        let state = self.new_state();
        Box::new(Executor {
            definition: self,
            state,
        })
    }
}

/// A synchronous transform definition bound to private, persistent execution state.
pub trait SyncTransformExecutor: Send {
    fn transform_all(&mut self, events: EventArray, output: &mut TransformOutputsBuf);
}

struct Executor<T: StatefulTransform> {
    definition: Arc<T>,
    state: T::State,
}

impl<T: StatefulTransform> SyncTransformExecutor for Executor<T> {
    fn transform_all(&mut self, events: EventArray, output: &mut TransformOutputsBuf) {
        self.definition
            .transform_all(&mut self.state, events, output);
    }
}

#[allow(clippy::implicit_hasher)]
/// `event`: The event that will be updated
/// `output_id`: The `output_id` that the current even is being sent to (will be used as the new `parent_id`)
/// `log_schema_definitions`: A mapping of parent `OutputId` to definitions, that will be used to lookup the new runtime definition of the event
pub fn update_runtime_schema_definition(
    mut event: EventMutRef,
    output_id: &Arc<OutputId>,
    log_schema_definitions: &HashMap<OutputId, Arc<Definition>>,
) {
    if let EventMutRef::Log(log) = &mut event {
        if let Some(parent_component_id) = log.metadata().upstream_id() {
            if let Some(definition) = log_schema_definitions.get(parent_component_id) {
                log.metadata_mut().set_schema_definition(definition);
            }
        } else {
            // there is no parent defined. That means this event originated from a component that
            // isn't able to track the source, such as `reduce` or `lua`. In these cases, all of the
            // schema definitions _must_ be the same, so the first one is picked
            if let Some(definition) = log_schema_definitions.values().next() {
                log.metadata_mut().set_schema_definition(definition);
            }
        }
    }
    event.metadata_mut().set_upstream_id(Arc::clone(output_id));
}

struct WrapEventTask<T>(T);

impl<T: TaskTransform<Event> + Send + 'static> TaskTransform<EventArray> for WrapEventTask<T> {
    fn transform(
        self: Box<Self>,
        stream: Pin<Box<dyn Stream<Item = EventArray> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = EventArray> + Send>> {
        // This is an awful lot of boxes
        let stream = stream.flat_map(into_event_stream).boxed();
        // Regroup the events that are already ready into arrays, split on event type changes.
        // `ready_chunks` never waits for more events, so this adds no latency.
        Box::new(self.0)
            .transform(stream)
            .ready_chunks(chunk_size_events())
            .flat_map(|events| futures::stream::iter(events_into_arrays(events, None)))
            .boxed()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::event::{LogEvent, Metric, MetricKind, MetricValue};
    use futures::{SinkExt, channel::mpsc};
    use tokio_test::{assert_pending, assert_ready, task::spawn};

    use std::{
        cell::Cell,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    // Deliberately not Clone; its state is Send but not Sync.
    #[derive(Default)]
    struct ObservedTransform {
        created: AtomicUsize,
        dropped: Arc<AtomicUsize>,
        observations: Mutex<Vec<(usize, usize, usize)>>,
    }

    struct ObservedState {
        id: usize,
        count: Cell<usize>,
        dropped: Arc<AtomicUsize>,
    }

    impl Drop for ObservedState {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl StatefulTransform for ObservedTransform {
        type State = ObservedState;

        fn new_state(&self) -> ObservedState {
            ObservedState {
                id: self.created.fetch_add(1, Ordering::Relaxed),
                count: Cell::new(0),
                dropped: Arc::clone(&self.dropped),
            }
        }

        fn transform(
            &self,
            state: &mut ObservedState,
            event: Event,
            output: &mut TransformOutputsBuf,
        ) {
            state.count.set(state.count.get() + 1);
            self.observations.lock().unwrap().push((
                std::ptr::from_ref(self) as usize,
                state.id,
                state.count.get(),
            ));
            assert_ne!(event.as_log().get_message().unwrap(), &"panic".into());
            output.push(None, event);
        }
    }

    fn outputs() -> TransformOutputsBuf {
        TransformOutputsBuf::new_with_capacity(
            vec![crate::config::TransformOutput::new(
                crate::config::DataType::Log,
                HashMap::new(),
            )],
            1,
        )
    }

    fn event() -> Event {
        LogEvent::from("test").into()
    }

    #[test]
    fn stateless_function_uses_primary_output_in_both_execution_modes() {
        struct Pass;

        impl FunctionTransform for Pass {
            fn transform(&self, output: &mut OutputBuffer, event: Event) {
                output.push(event);
            }
        }

        let Transform::Synchronous(transform) = Transform::stateless(Pass) else {
            panic!("expected a synchronous transform");
        };

        let mut batch_output = outputs();
        transform.transform_batch(vec![event().into(), event().into()], &mut batch_output);
        assert_eq!(batch_output.take_primary().len(), 2);

        let mut inline_output = outputs();
        let mut executor = transform.create_executor();
        executor.transform_all(event().into(), &mut inline_output);
        assert_eq!(inline_output.take_primary().len(), 1);
    }

    #[test]
    fn batch_state_is_fresh_and_inline_state_persists() {
        let definition = Arc::new(ObservedTransform::default());
        let expected_address = Arc::as_ptr(&definition) as usize;
        let shared: Arc<dyn ErasedSyncTransform> = definition.clone();
        let mut output = outputs();
        shared.transform_batch(vec![event().into(), event().into()], &mut output);
        shared.transform_batch(vec![event().into()], &mut output);
        assert_eq!(definition.dropped.load(Ordering::Relaxed), 2);

        let mut executor = shared.create_executor();
        executor.transform_all(event().into(), &mut output);
        executor.transform_all(event().into(), &mut output);
        assert_eq!(definition.created.load(Ordering::Relaxed), 3);
        assert_eq!(definition.dropped.load(Ordering::Relaxed), 2);
        drop(executor);
        assert_eq!(definition.dropped.load(Ordering::Relaxed), 3);
        assert_eq!(output.take_primary().len(), 5);
        assert_eq!(
            *definition.observations.lock().unwrap(),
            [(0, 1), (0, 2), (1, 1), (2, 1), (2, 2)].map(|(id, count)| (
                expected_address,
                id,
                count
            )),
        );
    }

    #[test]
    fn concurrent_batches_share_definition_and_isolate_state() {
        let definition = Arc::new(ObservedTransform::default());
        let expected_address = Arc::as_ptr(&definition) as usize;
        let shared: Arc<dyn ErasedSyncTransform> = definition.clone();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let shared = Arc::clone(&shared);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    shared.transform_batch(vec![event().into()], &mut outputs());
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(definition.created.load(Ordering::Relaxed), 4);
        assert_eq!(definition.dropped.load(Ordering::Relaxed), 4);
        let mut observations = definition.observations.lock().unwrap();
        observations.sort_unstable();
        assert_eq!(
            *observations,
            [0, 1, 2, 3].map(|id| (expected_address, id, 1))
        );
    }

    #[test]
    fn panicking_batch_drops_private_state() {
        let definition = ObservedTransform::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            definition.transform_batch(
                vec![Event::from(LogEvent::from("panic")).into()],
                &mut outputs(),
            );
        }));
        assert!(result.is_err());
        assert_eq!(definition.dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn buffers_output() {
        let mut buf = OutputBuffer::default();
        assert_eq!(buf.len(), 0);
        assert_eq!(buf.0.len(), 0);

        // Push adds a new element
        buf.push(LogEvent::default().into());
        assert_eq!(buf.len(), 1);
        assert_eq!(buf.0.len(), 1);

        // Push of the same type adds to the existing element
        buf.push(LogEvent::default().into());
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.0.len(), 1);

        // Push of a different type adds a new element
        buf.push(
            Metric::new(
                "name",
                MetricKind::Absolute,
                MetricValue::Counter { value: 1.0 },
            )
            .into(),
        );
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.0.len(), 2);

        // And pushing again adds a new element
        buf.push(LogEvent::default().into());
        assert_eq!(buf.len(), 4);
        assert_eq!(buf.0.len(), 3);
    }

    struct PassthroughTask;

    impl TaskTransform<Event> for PassthroughTask {
        fn transform(
            self: Box<Self>,
            task: Pin<Box<dyn Stream<Item = Event> + Send>>,
        ) -> Pin<Box<dyn Stream<Item = Event> + Send>> {
            task
        }
    }

    fn log(message: &str) -> Event {
        LogEvent::from(message).into()
    }

    fn metric(name: &str) -> Event {
        Metric::new(
            name,
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .into()
    }

    fn event_task_output(input: Vec<EventArray>) -> Vec<EventArray> {
        let Transform::Task(task) = Transform::event_task(PassthroughTask) else {
            unreachable!()
        };
        let mut output = spawn(task.transform(futures::stream::iter(input).boxed()));
        let mut arrays = Vec::new();
        while let Some(array) = assert_ready!(output.poll_next()) {
            arrays.push(array);
        }
        arrays
    }

    #[test]
    fn event_task_batches_ready_output() {
        let events: Vec<_> = (0..3).map(|i| log(&i.to_string())).collect();
        let input = events.iter().cloned().map(EventArray::from).collect();
        let arrays = event_task_output(input);
        assert_eq!(arrays.len(), 1);
        assert_eq!(arrays[0].clone().into_events().collect::<Vec<_>>(), events);
    }

    #[test]
    fn event_task_splits_output_on_type_change() {
        let events = vec![log("a"), log("b"), metric("c"), log("d")];
        let input = OutputBuffer::from(events.clone()).0;
        let arrays = event_task_output(input);
        let lens: Vec<_> = arrays.iter().map(EventContainer::len).collect();
        assert_eq!(lens, [2, 1, 1]);
        let output: Vec<_> = arrays
            .into_iter()
            .flat_map(EventArray::into_events)
            .collect();
        assert_eq!(output, events);
    }

    #[test]
    fn event_task_caps_output_array_size() {
        let events: Vec<_> = (0..=2 * chunk_size_events())
            .map(|i| log(&i.to_string()))
            .collect();
        let input = OutputBuffer::from(events).0;
        let lens: Vec<_> = event_task_output(input)
            .iter()
            .map(EventContainer::len)
            .collect();
        assert_eq!(lens, [chunk_size_events(), chunk_size_events(), 1]);
    }

    #[tokio::test]
    async fn event_task_does_not_wait_for_more_output() {
        let (mut tx, rx) = mpsc::channel::<EventArray>(4);
        let Transform::Task(task) = Transform::event_task(PassthroughTask) else {
            unreachable!()
        };
        let mut output = spawn(task.transform(rx.boxed()));
        assert_pending!(output.poll_next());

        tx.send(log("a").into()).await.unwrap();
        let array = assert_ready!(output.poll_next()).expect("stream ended");
        assert_eq!(array.len(), 1);
        assert_pending!(output.poll_next());
    }
}
