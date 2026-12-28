use std::{
    collections::HashMap,
    future::poll_fn,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

#[cfg(not(test))]
use std::time::Instant;

#[cfg(test)]
use mock_instant::global::Instant;

use futures::{Stream, StreamExt};
use metrics::Gauge;
use pin_project::pin_project;
use tokio::{
    sync::mpsc::{Receiver, Sender, channel},
    time::{self, interval, interval_at},
};
use tokio_stream::wrappers::IntervalStream;
use vector_common::{id::ComponentKey, shutdown::ShutdownSignal, stats};

const UTILIZATION_EMITTER_DURATION: Duration = Duration::from_secs(5);

/// Stream wrappers used to approximate component utilization from poll timing.
///
/// Current model:
///
///
#[pin_project]
pub struct Utilization<S> {
    intervals: IntervalStream,
    timer_tx: UtilizationComponentSender,
    component_key: ComponentKey,
    inner: S,
}

impl<S> Utilization<S> {
    /// Output-side utilization wrapper for task transforms.
    ///
    /// Measures the time after the wrapped stream yields an item until downstream
    /// polls it again.
    #[must_use]
    pub fn new(
        timer_tx: UtilizationComponentSender,
        component_key: ComponentKey,
        inner: S,
    ) -> Self {
        Self {
            intervals: IntervalStream::new(interval_at(
                time::Instant::now() + UTILIZATION_EMITTER_DURATION,
                UTILIZATION_EMITTER_DURATION,
            )),
            timer_tx,
            component_key,
            inner,
        }
    }

    /// Consumes this wrapper and returns the inner stream.
    ///
    /// This can't be constant because destructors can't be run in a const context, and we're
    /// discarding `IntervalStream`/`Timer` when we call this.
    #[must_use]
    pub fn into_inner(self) -> S {
        self.inner
    }

    /// Returns a mutable reference to the inner stream.
    pub const fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }
}

impl<S> Stream for Utilization<S>
where
    S: Stream + Unpin,
{
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Measures the time the inner stream spends pending. Nothing is sent
        // when it is ready right away.
        //
        // On each interval tick the current state is resent even if unchanged:
        // another instance with the same component key, e.g. one retiring
        // during a reload, may have sent a late message that contradicts it.
        // The interval also wakes an idle component for this.
        let this = self.project();
        // Poll until pending so that the next tick is armed and wakes this task.
        let mut tick = false;
        while this.intervals.poll_next_unpin(cx).is_ready() {
            tick = true;
        }
        let result = this.inner.poll_next_unpin(cx);
        match (result.is_pending(), tick) {
            (true, true) => this.timer_tx.resend_start_wait(),
            (true, false) => this.timer_tx.start_wait(),
            (false, true) => this.timer_tx.resend_stop_wait(),
            (false, false) => this.timer_tx.stop_wait(),
        }
        result
    }
}

pub(crate) struct Timer {
    overall_start: Instant,
    span_start: Instant,
    waiting: bool,
    total_wait: Duration,
    ewma: stats::Ewma,
    gauge: Gauge,
    #[cfg(debug_assertions)]
    component_id: Arc<str>,
}

/// A simple, specialized timer for tracking spans of waiting vs not-waiting
/// time and reporting a smoothed estimate of utilization.
///
/// This implementation uses the idea of spans and reporting periods. Spans are
/// a period of time spent entirely in one state, aligning with state
/// transitions but potentially more granular.  Reporting periods are expected
/// to be of uniform length and used to aggregate span data into time-weighted
/// averages.
impl Timer {
    pub(crate) fn new(gauge: Gauge, #[cfg(debug_assertions)] component_id: Arc<str>) -> Self {
        Self {
            overall_start: Instant::now(),
            span_start: Instant::now(),
            waiting: false,
            total_wait: Duration::new(0, 0),
            ewma: stats::Ewma::new(0.9),
            gauge,
            #[cfg(debug_assertions)]
            component_id,
        }
    }

    /// Begin a new span representing time spent waiting
    pub(crate) fn start_wait(&mut self, at: Instant) {
        if !self.waiting {
            // Clamp start time in case of a late message
            self.end_span(at.max(self.overall_start));
            self.waiting = true;
        }
    }

    /// Complete the current waiting span and begin a non-waiting span
    pub(crate) fn stop_wait(&mut self, at: Instant) {
        if self.waiting {
            // Clamp stop time in case of a late message
            self.end_span(at.max(self.overall_start));
            self.waiting = false;
        }
    }

    /// Meant to be called on a regular interval, this method calculates wait
    /// ratio since the last time it was called and reports the resulting
    /// utilization average.
    pub(crate) fn update_utilization(&mut self) {
        // End the current span so it can be accounted for, but do not change
        // whether or not we're in the waiting state. This way the next span
        // inherits the correct status.
        let now = Instant::now();
        self.end_span(now);

        let total_duration = now.duration_since(self.overall_start);
        let wait_ratio = self.total_wait.as_secs_f64() / total_duration.as_secs_f64();
        let utilization = 1.0 - wait_ratio;

        self.ewma.update(utilization);
        let avg = self.ewma.average().unwrap_or(f64::NAN);
        let avg_rounded = (avg * 10000.0).round() / 10000.0; // 4 digit precision
        self.gauge.set(avg_rounded);

        // Reset overall statistics for the next reporting period.
        self.overall_start = now;
        self.total_wait = Duration::new(0, 0);

        #[cfg(debug_assertions)]
        debug!(component_id = %self.component_id, utilization = %avg_rounded, internal_log_rate_limit = false);
    }

    fn end_span(&mut self, at: Instant) {
        if self.waiting {
            // `at` can be before span start here, the result will be clamped to 0
            // because `duration_since` returns zero if `at` is before span start
            self.total_wait += at.duration_since(self.span_start);
        }
        self.span_start = at;
    }
}

#[derive(Debug)]
enum UtilizationTimerMessage {
    StartWait(ComponentKey, Instant),
    StopWait(ComponentKey, Instant),
}

#[derive(Clone)]
pub struct UtilizationComponentSender {
    component_key: ComponentKey,
    timer_tx: Sender<UtilizationTimerMessage>,
    /// Shared by all clones so that input and output sides of a component and its
    /// [`BusyGuard`]s agree on it.
    state: Arc<WaitState>,
}

/// The component is reported waiting when its own task waits and no [`BusyGuard`] is alive.
///
/// Guards may be dropped on other threads than the component's task.
#[derive(Default)]
struct WaitState {
    /// Serializes sends, so that a thread cannot send a state that another one has since changed.
    send_lock: Mutex<()>,
    /// Last wait state successfully sent. Only written under `send_lock`.
    sent_waiting: AtomicBool,
    /// Whether the component's own task waits, on input or on downstream.
    task_waiting: AtomicBool,
    /// Number of live [`BusyGuard`]s.
    busy: AtomicUsize,
}

impl UtilizationComponentSender {
    /// Records that this component has started waiting.
    ///
    /// If the channel is full or closed, the message is dropped and logged at debug level.
    /// Returns whether the message was sent.
    pub fn try_send_start_wait(&self) -> bool {
        self.timer_tx
            .try_send(UtilizationTimerMessage::StartWait(
                self.component_key.clone(),
                Instant::now(),
            ))
            .inspect_err(|err| {
                debug!(component_id = ?self.component_key, error = ?err, "Couldn't send utilization start wait message.");
            })
            .is_ok()
    }

    /// Records that this component has stopped waiting.
    ///
    /// If the channel is full or closed, the message is dropped and logged at debug level.
    /// Returns whether the message was sent.
    pub fn try_send_stop_wait(&self) -> bool {
        self.timer_tx
            .try_send(UtilizationTimerMessage::StopWait(
                self.component_key.clone(),
                Instant::now(),
            ))
            .inspect_err(|err| {
                debug!(component_id = ?self.component_key, error = ?err, "Couldn't send utilization stop wait message.");
            })
            .is_ok()
    }

    /// Records that the component's task has started waiting. The component is reported waiting
    /// only once no [`BusyGuard`] is alive. Sends only on change; a dropped message is retried on
    /// the next call.
    pub fn start_wait(&self) {
        self.set_task_waiting(true, false);
    }

    /// Like [`Self::start_wait`], but sends the resulting state even if unchanged, to correct
    /// the emitter's state. A dropped message leaves the state unchanged.
    fn resend_start_wait(&self) {
        self.set_task_waiting(true, true);
    }

    /// Like [`Self::stop_wait`], but sends `StopWait` even if not waiting, to correct the
    /// emitter's state. A dropped message leaves the state unchanged.
    fn resend_stop_wait(&self) {
        self.set_task_waiting(false, true);
    }

    /// Records that the component's task has stopped waiting. Sends only on change; a dropped
    /// message is retried on the next call.
    pub fn stop_wait(&self) {
        self.set_task_waiting(false, false);
    }

    fn set_task_waiting(&self, waiting: bool, resend: bool) {
        if self.state.task_waiting.load(Ordering::Relaxed) != waiting {
            self.state.task_waiting.store(waiting, Ordering::SeqCst);
        }
        self.sync(resend);
    }

    fn should_wait(&self) -> bool {
        self.state.task_waiting.load(Ordering::SeqCst)
            && self.state.busy.load(Ordering::SeqCst) == 0
    }

    /// Sends the current wait state if it differs from the last one sent, or if `resend`.
    ///
    /// Callers update `task_waiting` or `busy` before calling this. All accesses are `SeqCst`, so
    /// for an update racing with another thread's send, either the sender rereads the update
    /// after its send, or the updater sees the new `sent_waiting` and takes the lock to correct
    /// it.
    fn sync(&self, mut resend: bool) {
        if !resend && self.should_wait() == self.state.sent_waiting.load(Ordering::SeqCst) {
            return;
        }
        let _lock = self
            .state
            .send_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            let waiting = self.should_wait();
            if !resend && waiting == self.state.sent_waiting.load(Ordering::SeqCst) {
                return;
            }
            let sent = if waiting {
                self.try_send_start_wait()
            } else {
                self.try_send_stop_wait()
            };
            if !sent {
                return;
            }
            self.state.sent_waiting.store(waiting, Ordering::SeqCst);
            resend = false;
        }
    }

    /// Returns a tracker for work this component runs outside its own task.
    #[must_use]
    pub fn tracker(&self) -> UtilizationTracker {
        UtilizationTracker(Some(Arc::new(self.clone())))
    }

    /// Awaits `future`, recording the time it spends pending as wait time.
    ///
    /// Nothing is sent if `future` is ready on its first poll.
    pub async fn wait_on<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        poll_fn(|cx| match future.as_mut().poll(cx) {
            Poll::Ready(output) => {
                self.stop_wait();
                Poll::Ready(output)
            }
            Poll::Pending => {
                self.start_wait();
                Poll::Pending
            }
        })
        .await
    }
}

/// Reports work a component runs outside its own task, e.g. on spawned tasks, as busy time.
///
/// Without it, the `utilization` gauge only sees the component's task, which reads as waiting
/// while it awaits input even if work it handed off is still running.
///
/// The default tracker is not attached to any component and records nothing.
#[derive(Clone, Default)]
pub struct UtilizationTracker(Option<Arc<UtilizationComponentSender>>);

impl UtilizationTracker {
    /// Marks the component busy until the returned guard is dropped, whatever its task does.
    pub fn busy(&self) -> BusyGuard {
        if let Some(sender) = &self.0
            && sender.state.busy.fetch_add(1, Ordering::SeqCst) == 0
        {
            sender.sync(false);
        }
        BusyGuard(self.0.clone())
    }
}

/// Keeps a component busy while alive. See [`UtilizationTracker::busy`].
#[must_use = "the component is busy only while the guard is alive"]
pub struct BusyGuard(Option<Arc<UtilizationComponentSender>>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if let Some(sender) = &self.0
            && sender.state.busy.fetch_sub(1, Ordering::SeqCst) == 1
        {
            sender.sync(false);
        }
    }
}

/// Registry for components sending utilization data.
///
/// Cloning this is cheap and does not clone the underlying data.
#[derive(Clone)]
pub struct UtilizationRegistry {
    timers: Arc<Mutex<HashMap<ComponentKey, Timer>>>,
    timer_tx: Sender<UtilizationTimerMessage>,
}

impl UtilizationRegistry {
    /// Adds a new component to this utilization metric emitter.
    ///
    /// Returns a sender which can be used to send utilization information back to the emitter.
    ///
    /// # Panics
    ///
    /// Panics if the timer mutex is poisoned.
    #[must_use]
    pub fn add_component(&self, key: ComponentKey, gauge: Gauge) -> UtilizationComponentSender {
        self.timers.lock().expect("mutex poisoned").insert(
            key.clone(),
            Timer::new(
                gauge,
                #[cfg(debug_assertions)]
                key.id().into(),
            ),
        );
        UtilizationComponentSender {
            timer_tx: self.timer_tx.clone(),
            component_key: key,
            state: Arc::default(),
        }
    }

    /// Removes a component from this utilization metric emitter.
    ///
    /// # Panics
    ///
    /// Panics if the timer mutex is poisoned.
    pub fn remove_component(&self, key: &ComponentKey) {
        self.timers.lock().expect("mutex poisoned").remove(key);
    }
}

pub struct UtilizationEmitter {
    timers: Arc<Mutex<HashMap<ComponentKey, Timer>>>,
    timer_rx: Receiver<UtilizationTimerMessage>,
}

impl UtilizationEmitter {
    /// Creates an emitter and the registry components use to report wait spans.
    #[must_use]
    pub fn new() -> (Self, UtilizationRegistry) {
        let (timer_tx, timer_rx) = channel(4096);
        let timers = Arc::new(Mutex::new(HashMap::default()));
        (
            Self {
                timers: Arc::clone(&timers),
                timer_rx,
            },
            UtilizationRegistry { timers, timer_tx },
        )
    }

    fn handle_message(&self, message: UtilizationTimerMessage) {
        let mut timers = self.timers.lock().expect("mutex poisoned");
        // Timer could be removed in the registry while message is still in the queue
        match message {
            UtilizationTimerMessage::StartWait(key, at) => {
                if let Some(timer) = timers.get_mut(&key) {
                    timer.start_wait(at);
                }
            }
            UtilizationTimerMessage::StopWait(key, at) => {
                if let Some(timer) = timers.get_mut(&key) {
                    timer.stop_wait(at);
                }
            }
        }
    }

    /// Drives utilization updates until `shutdown` resolves or the timer channel closes.
    ///
    /// # Panics
    ///
    /// Panics if the timer mutex is poisoned.
    pub async fn run_utilization(mut self, mut shutdown: ShutdownSignal) {
        let mut intervals = IntervalStream::new(interval(UTILIZATION_EMITTER_DURATION));
        loop {
            tokio::select! {
                message = self.timer_rx.recv() => {
                    match message {
                        Some(message) => self.handle_message(message),
                        None => break,
                    }
                },

                Some(_) = intervals.next() => {
                    for timer in self.timers.lock().expect("mutex poisoned").values_mut() {
                        timer.update_utilization();
                    }
                },

                _ = &mut shutdown => {
                    break
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mock_instant::global::MockClock;
    use serial_test::serial;
    use strum::IntoEnumIterator;
    use vector_common::{gauge, internal_event::GaugeName};

    use super::*;
    use crate::event::{EventArray, LogEvent};

    /// Helper function to reset mock clock and create a timer at T=100
    fn setup_timer() -> Timer {
        // Set mock clock to T=100
        MockClock::set_time(Duration::from_secs(100));

        Timer::new(
            gauge!(GaugeName::iter().next().unwrap()),
            #[cfg(debug_assertions)]
            "test_component".into(),
        )
    }

    const TOLERANCE: f64 = 0.01;

    /// Helper function to assert utilization is approximately equal to expected value
    /// and within valid bounds [0, 1]
    fn assert_approx_eq(actual: f64, expected: f64, description: &str) {
        assert!(
            (0.0..=1.0).contains(&actual),
            "Utilization {actual} is outside [0, 1]"
        );
        assert!(
            (actual - expected).abs() < TOLERANCE,
            "Expected utilization {description}, got {actual}"
        );
    }

    #[test]
    #[serial]
    fn test_utilization_in_bounds_on_late_start() {
        let mut timer = setup_timer();

        MockClock::advance(Duration::from_secs(5));

        timer.update_utilization();

        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, 1.0, "near 1.0 (never waiting)");

        // Late message for start wait
        timer.start_wait(Instant::now() - Duration::from_secs(1));
        MockClock::advance(Duration::from_secs(5));

        timer.update_utilization();
        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, 0.1, "~0.1");
    }

    #[test]
    #[serial]
    fn test_utilization_in_bounds_on_late_stop() {
        let mut timer = setup_timer();

        MockClock::advance(Duration::from_secs(5));

        timer.waiting = true;
        timer.update_utilization();

        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, 0.0, "near 0 (always waiting)");

        // Late message for stop wait
        timer.stop_wait(Instant::now() - Duration::from_secs(4));
        MockClock::advance(Duration::from_secs(5));

        timer.update_utilization();
        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, 0.9, "~0.9");
    }

    #[test]
    #[serial]
    fn test_normal_utilization_within_bounds() {
        let mut timer = setup_timer();

        // Timer created at T=100. Advance 1 second and start waiting
        MockClock::advance(Duration::from_secs(1));
        timer.start_wait(Instant::now());

        // Advance 2 seconds while waiting (T=101 to T=103)
        MockClock::advance(Duration::from_secs(2));
        timer.stop_wait(Instant::now());

        // Advance 2 more seconds (not waiting), then report (T=103 to T=105)
        MockClock::advance(Duration::from_secs(2));
        timer.update_utilization();

        // total_wait = 2 seconds, total_duration = 5 seconds (T=100 to T=105)
        // wait_ratio = 2/5 = 0.4, utilization = 1.0 - 0.4 = 0.6
        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, 0.6, "~0.6");
    }

    #[test]
    #[serial]
    fn test_always_waiting_utilization() {
        let mut timer = setup_timer();

        // Timer created at T=100. Start waiting immediately
        timer.start_wait(Instant::now());

        // Advance 5 seconds while waiting (T=100 to T=105)
        MockClock::advance(Duration::from_secs(5));
        timer.update_utilization();

        // We waited the entire time: total_wait = 5s, total_duration = 5s
        // wait_ratio = 1.0, utilization = 0.0
        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, 0.0, "near 0 (always waiting)");
    }

    #[test]
    #[serial]
    fn test_never_waiting_utilization() {
        let mut timer = setup_timer();

        // Advance 5 seconds without waiting (T=100 to T=105)
        MockClock::advance(Duration::from_secs(5));
        timer.update_utilization();

        // Never waited: total_wait = 0, total_duration = 5s
        // wait_ratio = 0.0, utilization = 1.0
        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, 1.0, "near 1.0 (never waiting)");
    }

    /// End-to-end test exercising the `Utilization` (input) wrapper and the
    /// fanout send wait with a mock task transform, wired up the same way
    /// `build_task_transform` does in the builder.
    ///
    /// Pipeline: channel → Utilization(input) → transform → Fanout → 1-event buffer
    ///
    /// Timeline:
    ///   T=100..103  waiting for input       (3s wait)
    ///   T=103..105  transform processing    (2s work)
    ///   T=105..107  transform processing    (2s work)
    ///   T=107..110  blocked on downstream   (3s wait)
    ///   T=110..112  transform processing    (2s work)
    #[tokio::test]
    #[serial]
    async fn test_task_transform_utilization_end_to_end() {
        use std::num::NonZeroUsize;

        use futures::{SinkExt, channel::mpsc as futures_mpsc};
        use tokio_test::{assert_pending, task::spawn};
        use tracing::Span;
        use vector_buffers::{WhenFull, topology::builder::TopologyBuilder};

        use crate::fanout::Fanout;

        MockClock::set_time(Duration::from_secs(100));

        let (mut emitter, registry) = UtilizationEmitter::new();
        let key = ComponentKey::from("test_transform");

        let sender = registry.add_component(key.clone(), gauge!(GaugeName::Utilization));
        let output_sender = sender.clone();

        let (mut input_tx, input_rx) = futures_mpsc::channel::<EventArray>(10);
        let (buffer_tx, mut buffer_rx) = TopologyBuilder::standalone_memory(
            NonZeroUsize::new(1).unwrap(),
            WhenFull::Block,
            &Span::current(),
            None,
            None,
        );
        let (mut fanout, _control) = Fanout::new(key.clone());
        fanout.add(ComponentKey::from("downstream"), buffer_tx);

        let input_wrapped = Utilization::new(sender, key.clone(), input_rx);
        // Mock transform: passes events through, taking 2s for each.
        let transform_output = input_wrapped
            .map(|events| {
                MockClock::advance(Duration::from_secs(2));
                events
            })
            .map(|events| (events, std::time::Instant::now()));
        let mut task = spawn(fanout.send_stream(transform_output, output_sender));

        // -- Phase 1: no input available --
        assert_pending!(task.poll());
        MockClock::advance(Duration::from_secs(3));
        // T=103: 3s of input wait → util = 0.0.
        check_timer_utilization(&mut emitter, &key, 0.0, "0.0 (phase 1: all input wait)");

        // -- Phase 2: one event, the send to the empty buffer does not block --
        input_tx.send(LogEvent::default().into()).await.unwrap();
        assert_pending!(task.poll());
        // T=105: 2s of work, then waiting for input again → util = 1.0.
        // EWMA: 0.9×1.0 + 0.1×0.0 = 0.9
        check_timer_utilization(&mut emitter, &key, 0.9, "0.9 (phase 2: all work)");

        // -- Phase 3: the buffer is full, so the send blocks --
        input_tx.send(LogEvent::default().into()).await.unwrap();
        assert_pending!(task.poll());
        MockClock::advance(Duration::from_secs(3));
        // T=110: 2s of work, then 3s blocked on downstream → util = 0.4.
        // EWMA: 0.9×0.4 + 0.1×0.9 = 0.45
        check_timer_utilization(&mut emitter, &key, 0.45, "0.45 (phase 3: downstream wait)");

        // -- Phase 4: downstream drains, the blocked send completes --
        input_tx.send(LogEvent::default().into()).await.unwrap();
        assert!(buffer_rx.next().await.is_some());
        assert_pending!(task.poll());
        // T=112: 2s of work on the next event, whose send blocks again → util = 1.0.
        // EWMA: 0.9×1.0 + 0.1×0.45 = 0.945
        check_timer_utilization(
            &mut emitter,
            &key,
            0.945,
            "0.945 (phase 4: work after unblock)",
        );
    }

    /// Input that is always ready sends no utilization messages, a pending
    /// input sends one `StartWait` and one `StopWait` once ready.
    #[tokio::test(start_paused = true)]
    #[serial]
    async fn test_input_utilization_messages() {
        use futures::{SinkExt, channel::mpsc as futures_mpsc};

        let (mut emitter, registry) = UtilizationEmitter::new();
        let key = ComponentKey::from("test_component");
        let sender = registry.add_component(key.clone(), gauge!(GaugeName::Utilization));

        let (mut input_tx, input_rx) = futures_mpsc::channel::<EventArray>(10);
        let mut input = Utilization::new(sender, key, input_rx);
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        for _ in 0..3 {
            input_tx.send(LogEvent::default().into()).await.unwrap();
        }
        for _ in 0..3 {
            assert!(Pin::new(&mut input).poll_next(&mut cx).is_ready());
        }
        assert!(emitter.timer_rx.try_recv().is_err());

        assert!(Pin::new(&mut input).poll_next(&mut cx).is_pending());
        assert!(Pin::new(&mut input).poll_next(&mut cx).is_pending());
        input_tx.send(LogEvent::default().into()).await.unwrap();
        assert!(Pin::new(&mut input).poll_next(&mut cx).is_ready());

        let messages: Vec<_> = std::iter::from_fn(|| emitter.timer_rx.try_recv().ok()).collect();
        assert!(matches!(
            messages.as_slice(),
            [
                UtilizationTimerMessage::StartWait(..),
                UtilizationTimerMessage::StopWait(..),
            ]
        ));
    }

    /// A `StopWait` dropped because the channel is full is sent on the next call.
    #[test]
    fn test_dropped_stop_wait_is_retried() {
        let (mut emitter, registry) = UtilizationEmitter::new();
        let sender = registry.add_component(
            ComponentKey::from("test_component"),
            gauge!(GaugeName::Utilization),
        );

        sender.start_wait();
        while sender.try_send_start_wait() {}
        sender.stop_wait();

        while emitter.timer_rx.try_recv().is_ok() {}
        sender.stop_wait();
        assert!(matches!(
            emitter.timer_rx.try_recv(),
            Ok(UtilizationTimerMessage::StopWait(..))
        ));
        sender.stop_wait();
        assert!(emitter.timer_rx.try_recv().is_err());
    }

    /// An idle input is woken by its interval and resends `StartWait`, so a
    /// late `StopWait` from another instance with the same key, e.g. one
    /// retiring during a reload, does not leave the component marked busy.
    #[tokio::test(start_paused = true)]
    #[serial]
    async fn test_idle_input_reasserts_wait_on_tick() {
        use futures::channel::mpsc as futures_mpsc;
        use tokio_test::{assert_pending, task::spawn};

        let (mut emitter, registry) = UtilizationEmitter::new();
        let key = ComponentKey::from("test_sink");
        let sender = registry.add_component(key.clone(), gauge!(GaugeName::Utilization));
        let retiring = sender.clone();

        let (_input_tx, input_rx) = futures_mpsc::channel::<EventArray>(10);
        let mut input = spawn(Utilization::new(sender, key.clone(), input_rx));

        assert_pending!(input.poll_next());
        assert!(is_waiting(&mut emitter, &key));

        for _ in 0..2 {
            retiring.try_send_stop_wait();
            assert!(!is_waiting(&mut emitter, &key));

            tokio::time::advance(UTILIZATION_EMITTER_DURATION).await;
            assert!(input.is_woken());
            assert_pending!(input.poll_next());
            assert!(is_waiting(&mut emitter, &key));
        }
    }

    /// A resent `StartWait` dropped because the channel is full keeps the
    /// component waiting, so a later `stop_wait` still sends `StopWait`.
    #[test]
    fn test_dropped_resend_keeps_wait_state() {
        let (mut emitter, registry) = UtilizationEmitter::new();
        let sender = registry.add_component(
            ComponentKey::from("test_component"),
            gauge!(GaugeName::Utilization),
        );

        sender.start_wait();
        while sender.try_send_start_wait() {}
        sender.resend_start_wait();

        while emitter.timer_rx.try_recv().is_ok() {}
        sender.stop_wait();
        assert!(matches!(
            emitter.timer_rx.try_recv(),
            Ok(UtilizationTimerMessage::StopWait(..))
        ));
    }

    /// A busy input resends `StopWait` on its interval tick, so a late
    /// `StartWait` from another instance with the same key does not leave the
    /// component marked idle.
    #[tokio::test(start_paused = true)]
    #[serial]
    async fn test_busy_input_reasserts_stop_on_tick() {
        use futures::{SinkExt, channel::mpsc as futures_mpsc};
        use tokio_test::{assert_ready, task::spawn};

        let (mut emitter, registry) = UtilizationEmitter::new();
        let key = ComponentKey::from("test_sink");
        let sender = registry.add_component(key.clone(), gauge!(GaugeName::Utilization));
        let retiring = sender.clone();

        let (mut input_tx, input_rx) = futures_mpsc::channel::<EventArray>(10);
        let mut input = spawn(Utilization::new(sender, key.clone(), input_rx));

        retiring.try_send_start_wait();
        assert!(is_waiting(&mut emitter, &key));

        input_tx.send(LogEvent::default().into()).await.unwrap();
        assert_ready!(input.poll_next());
        assert!(is_waiting(&mut emitter, &key));

        tokio::time::advance(UTILIZATION_EMITTER_DURATION).await;
        input_tx.send(LogEvent::default().into()).await.unwrap();
        assert_ready!(input.poll_next());
        assert!(!is_waiting(&mut emitter, &key));
    }

    /// Work tracked by [`BusyGuard`]s counts as busy while the input waits, until the last
    /// guard drops. An interval tick while busy resends `StopWait`.
    ///
    /// Timeline:
    ///   T=100..102  input waits, two guards alive  (2s work)
    ///   T=102..103  input waits, one guard alive   (1s work)
    ///   T=103..105  input waits, no guard          (2s wait)
    #[tokio::test(start_paused = true)]
    #[serial]
    async fn test_busy_guard_defers_input_wait() {
        use futures::channel::mpsc as futures_mpsc;
        use tokio_test::{assert_pending, task::spawn};

        MockClock::set_time(Duration::from_secs(100));

        let (mut emitter, registry) = UtilizationEmitter::new();
        let key = ComponentKey::from("test_transform");
        let sender = registry.add_component(key.clone(), gauge!(GaugeName::Utilization));
        let retiring = sender.clone();
        let tracker = sender.tracker();

        let (_input_tx, input_rx) = futures_mpsc::channel::<EventArray>(10);
        let mut input = spawn(Utilization::new(sender, key.clone(), input_rx));

        let first = tracker.busy();
        let second = tracker.busy();
        assert_pending!(input.poll_next());
        assert!(!is_waiting(&mut emitter, &key));

        retiring.try_send_start_wait();
        tokio::time::advance(UTILIZATION_EMITTER_DURATION).await;
        assert_pending!(input.poll_next());
        assert!(!is_waiting(&mut emitter, &key));

        MockClock::advance(Duration::from_secs(2));
        drop(first);
        assert!(!is_waiting(&mut emitter, &key));

        MockClock::advance(Duration::from_secs(1));
        drop(second);
        assert!(is_waiting(&mut emitter, &key));

        MockClock::advance(Duration::from_secs(2));
        check_timer_utilization(&mut emitter, &key, 0.6, "0.6 (3s busy, 2s wait)");
    }

    /// Guards taken and dropped concurrently on several threads leave the emitter in the
    /// component's final state, in both directions.
    #[test]
    fn test_concurrent_guards_end_in_final_state() {
        let (mut emitter, registry) = UtilizationEmitter::new();
        let key = ComponentKey::from("test_transform");
        let sender = registry.add_component(key.clone(), gauge!(GaugeName::Utilization));
        let tracker = sender.tracker();
        sender.start_wait();

        for hold_last in [true, false] {
            let held = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            for _ in 0..100 {
                                drop(tracker.busy());
                            }
                            hold_last.then(|| tracker.busy())
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .collect::<Vec<_>>()
            });
            assert_eq!(is_waiting(&mut emitter, &key), !hold_last);
            drop(held);
            assert!(is_waiting(&mut emitter, &key));
        }
    }

    fn is_waiting(emitter: &mut UtilizationEmitter, key: &ComponentKey) -> bool {
        drain_emitter_messages(emitter);
        emitter.timers.lock().expect("mutex poisoned")[key].waiting
    }

    /// Work a task transform does on its own, e.g. on a timer while its input
    /// is idle, ends the input wait.
    ///
    /// Timeline:
    ///   T=100..103  waiting for input       (3s wait)
    ///   T=103..105  timer-driven work       (2s work)
    #[tokio::test]
    #[serial]
    async fn test_task_transform_timer_output_ends_wait() {
        use futures::{
            SinkExt,
            channel::mpsc as futures_mpsc,
            stream::{PollNext, select_with_strategy},
        };
        use std::num::NonZeroUsize;

        use tokio_test::{assert_pending, task::spawn};
        use tracing::Span;
        use vector_buffers::{WhenFull, topology::builder::TopologyBuilder};

        use crate::fanout::Fanout;

        MockClock::set_time(Duration::from_secs(100));

        let (mut emitter, registry) = UtilizationEmitter::new();
        let key = ComponentKey::from("test_transform");
        let sender = registry.add_component(key.clone(), gauge!(GaugeName::Utilization));

        let (_input_tx, input_rx) = futures_mpsc::channel::<EventArray>(10);
        let (mut timer_tx, timer_rx) = futures_mpsc::channel::<EventArray>(10);
        let input = Utilization::new(sender.clone(), key.clone(), input_rx);
        // Timer output is polled first and produced without polling input.
        let timer_output = timer_rx.map(|events| {
            MockClock::advance(Duration::from_secs(2));
            events
        });
        let transform_output = select_with_strategy(timer_output, input, |()| PollNext::Left)
            .map(|events| (events, std::time::Instant::now()));
        let (mut fanout, _control) = Fanout::new(key.clone());
        let (buffer_tx, _buffer_rx) = TopologyBuilder::standalone_memory(
            NonZeroUsize::new(10).unwrap(),
            WhenFull::Block,
            &Span::current(),
            None,
            None,
        );
        fanout.add(ComponentKey::from("downstream"), buffer_tx);
        let mut task = spawn(fanout.send_stream(transform_output, sender));

        assert_pending!(task.poll());
        MockClock::advance(Duration::from_secs(3));
        timer_tx.send(LogEvent::default().into()).await.unwrap();
        assert_pending!(task.poll());
        // T=105: 3s wait, 2s work → util = 0.4.
        check_timer_utilization(&mut emitter, &key, 0.4, "0.4 (timer-driven work)");
    }

    /// Drain pending timer messages and assert the current EWMA utilization
    /// for a single reporting period.
    fn check_timer_utilization(
        emitter: &mut UtilizationEmitter,
        key: &ComponentKey,
        expected: f64,
        description: &str,
    ) {
        drain_emitter_messages(emitter);
        let mut timers = emitter.timers.lock().expect("mutex poisoned");
        let timer = timers.get_mut(key).expect("timer should exist");
        timer.update_utilization();
        let avg = timer.ewma.average().unwrap();
        assert_approx_eq(avg, expected, description);
    }

    /// Drain all pending messages from the emitter's channel into the timers,
    /// simulating what `run_utilization` does in a loop.
    fn drain_emitter_messages(emitter: &mut UtilizationEmitter) {
        while let Ok(message) = emitter.timer_rx.try_recv() {
            emitter.handle_message(message);
        }
    }
}
