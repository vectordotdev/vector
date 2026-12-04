use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
    time::Duration,
};

use chrono::{DateTime, Local};
use ratatui::{
    layout::Size,
    style::{Color, Style},
    text::Span,
    widgets::ListState,
};
use regex::Regex;
use tokio::sync::{mpsc, watch};
use vector_common::internal_event::DEFAULT_OUTPUT;

use vector_common::config::ComponentKey;

use crate::dashboard::columns;

type IdentifiedMetric = (ComponentKey, i64);

pub use vector_common::internal_event::InternalMetricKind;

#[derive(Debug, Clone)]
pub struct MetricInfo {
    pub name: String,
    pub kind: InternalMetricKind,
}

#[derive(Debug, Clone)]
pub struct SentEventsMetric {
    pub key: ComponentKey,
    pub total: i64,
    pub outputs: HashMap<String, i64>,
}

#[derive(Debug)]
pub enum EventType {
    InitializeState(State),
    UptimeChanged(f64),
    ReceivedBytesTotals(Vec<IdentifiedMetric>),
    /// Throughput values already normalized to per-second by the server
    ReceivedBytesThroughputs(Vec<IdentifiedMetric>),
    ReceivedEventsTotals(Vec<IdentifiedMetric>),
    /// Throughput values already normalized to per-second by the server
    ReceivedEventsThroughputs(Vec<IdentifiedMetric>),
    SentBytesTotals(Vec<IdentifiedMetric>),
    /// Throughput values already normalized to per-second by the server
    SentBytesThroughputs(Vec<IdentifiedMetric>),
    // Identified overall metric + output-specific metrics
    SentEventsTotals(Vec<SentEventsMetric>),
    /// Throughput values already normalized to per-second by the server
    SentEventsThroughputs(Vec<SentEventsMetric>),
    ErrorsTotals(Vec<IdentifiedMetric>),
    #[cfg(unix)]
    AllocatedBytes(Vec<IdentifiedMetric>),
    ComponentAdded(ComponentRow),
    ComponentRemoved(ComponentKey),
    ConnectionUpdated(ConnectionStatus),
}

#[derive(Debug)]
pub enum UiEventType {
    // Scroll up (-) or down (+). Also passes the window size for correct max scroll calculation.
    Scroll(isize, Size),
    // Scroll up (-) or down (+) by a whole page. Also passes the window size for page size and max scroll calculation.
    ScrollPage(isize, Size),
    // Toggles help window. Also closes other windows.
    ToggleHelp,
    // Toggles sort menu. Also closes other windows.
    ToggleSortMenu,
    // Toggles sort direction.
    ToggleSortDirection,
    // Change sort selection up (-) or down (+).
    SortSelection(isize),
    // Change sort selection to a specific column.
    SortByColumn(SortColumn),
    // Confirms current sort selection.
    SortConfirmation,
    // Toggles filter menu. Also closes other windows.
    ToggleFilterMenu,
    // Change filter column selection left (-) or right (+).
    FilterColumnSelection(isize),
    // Adds input to filter string.
    FilterInput(char),
    // Removes a character from the end of the filter string.
    FilterBackspace,
    // Confirms current filter selection.
    FilterConfirmation,
}

#[derive(Debug, Copy, Clone)]
pub enum ConnectionStatus {
    // Initial state
    Pending,
    // Underlying web socket connection has dropped. Includes the delay between
    // reconnect attempts
    Disconnected(u64),
    // Connection is working
    Connected(DateTime<Local>),
}

impl ConnectionStatus {
    #[must_use]
    pub fn as_ui_spans(&self) -> Vec<Span<'_>> {
        match self {
            Self::Pending => vec![Span::styled(
                "Connecting...",
                Style::default().fg(Color::Yellow),
            )],
            Self::Disconnected(delay) => vec![
                Span::styled("Disconnected", Style::default().fg(Color::Red)),
                Span::from(format!(" (reconnecting every {} seconds)", delay / 1000)),
            ],
            Self::Connected(since) => vec![
                Span::styled("Connected", Style::default().fg(Color::Green)),
                Span::from(format!(" (since {})", since.format("%F %r %Z"))),
            ],
        }
    }
}

#[derive(Debug, Clone)]
pub struct State {
    pub connection_status: ConnectionStatus,
    pub uptime: Duration,
    pub components: BTreeMap<ComponentKey, ComponentRow>,
    pub sort_state: SortState,
    pub filter_state: FilterState,
    pub ui: UiState,
    /// Set to `true` once we receive the first `AllocatedBytes` event,
    /// indicating the connected Vector instance has allocation tracing active.
    #[cfg(unix)]
    pub allocation_tracing_active: bool,
    /// All metrics registered on the connected Vector instance, populated once
    /// per connection via `GetCapabilities`.
    pub available_metrics: Vec<MetricInfo>,
}

#[derive(Debug, Clone, Copy)]
pub enum SortColumn {
    Id = 0,
    Kind = 1,
    Type = 2,
    EventsIn = 3,
    EventsInTotal = 4,
    BytesIn = 5,
    BytesInTotal = 6,
    EventsOut = 7,
    EventsOutTotal = 8,
    BytesOut = 9,
    BytesOutTotal = 10,
    Errors = 11,
    #[cfg(unix)]
    MemoryUsed = 12,
}

#[derive(Debug, Default, Clone, Copy)]
pub enum FilterColumn {
    #[default]
    Id = 0,
    Kind = 1,
    Type = 2,
}

impl SortColumn {
    #[must_use]
    pub fn matches_header(&self, header: &str) -> bool {
        match self {
            SortColumn::Id => header == columns::ID,
            SortColumn::Kind => header == columns::KIND,
            SortColumn::Type => header == columns::TYPE,
            SortColumn::EventsIn | SortColumn::EventsInTotal => header == columns::EVENTS_IN,
            SortColumn::BytesIn | SortColumn::BytesInTotal => header == columns::BYTES_IN,
            SortColumn::EventsOut | SortColumn::EventsOutTotal => header == columns::EVENTS_OUT,
            SortColumn::BytesOut | SortColumn::BytesOutTotal => header == columns::BYTES_OUT,
            SortColumn::Errors => header == columns::ERRORS,
            #[cfg(unix)]
            SortColumn::MemoryUsed => header == columns::MEMORY_USED,
        }
    }

    #[must_use]
    pub fn items() -> Vec<&'static str> {
        vec![
            columns::ID,
            columns::KIND,
            columns::TYPE,
            columns::EVENTS_IN,
            columns::EVENTS_IN_TOTAL,
            columns::BYTES_IN,
            columns::BYTES_IN_TOTAL,
            columns::EVENTS_OUT,
            columns::EVENTS_OUT_TOTAL,
            columns::BYTES_OUT,
            columns::BYTES_OUT_TOTAL,
            columns::ERRORS,
            #[cfg(unix)]
            columns::MEMORY_USED,
        ]
    }
}

impl FilterColumn {
    #[must_use]
    pub fn matches_header(&self, header: &str) -> bool {
        match self {
            FilterColumn::Id => header == columns::ID,
            FilterColumn::Kind => header == columns::KIND,
            FilterColumn::Type => header == columns::TYPE,
        }
    }

    #[must_use]
    pub fn items() -> Vec<&'static str> {
        vec![columns::ID, columns::KIND, columns::TYPE]
    }
}

impl From<usize> for SortColumn {
    fn from(value: usize) -> Self {
        match value {
            1 => SortColumn::Kind,
            2 => SortColumn::Type,
            3 => SortColumn::EventsIn,
            4 => SortColumn::EventsInTotal,
            5 => SortColumn::BytesIn,
            6 => SortColumn::BytesInTotal,
            7 => SortColumn::EventsOut,
            8 => SortColumn::EventsOutTotal,
            9 => SortColumn::BytesOut,
            10 => SortColumn::BytesOutTotal,
            11 => SortColumn::Errors,
            #[cfg(unix)]
            12 => SortColumn::MemoryUsed,
            _ => SortColumn::Id,
        }
    }
}

impl From<usize> for FilterColumn {
    fn from(value: usize) -> Self {
        match value {
            1 => FilterColumn::Kind,
            2 => FilterColumn::Type,
            _ => FilterColumn::Id,
        }
    }
}

impl FromStr for SortColumn {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some((index, _)) = Self::items()
            .iter()
            .enumerate()
            .find(|(_, item)| item.eq_ignore_ascii_case(s))
        {
            Ok(index.into())
        } else {
            Err("Unknown sort field".to_string())
        }
    }
}

impl FromStr for FilterColumn {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some((index, _)) = Self::items()
            .iter()
            .enumerate()
            .find(|(_, item)| item.eq_ignore_ascii_case(s))
        {
            Ok(index.into())
        } else {
            Err("Unknown filter field".to_string())
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct SortState {
    pub column: Option<SortColumn>,
    pub reverse: bool,
}

#[derive(Debug, Default, Clone)]
pub struct FilterState {
    pub column: FilterColumn,
    pub pattern: Option<Regex>,
}

#[derive(Debug, Default, Clone)]
pub struct UiState {
    pub scroll: usize,
    pub help_visible: bool,
    pub sort_visible: bool,
    pub sort_menu_state: ListState,
    pub filter_visible: bool,
    pub filter_menu_state: FilterMenuState,
}

#[derive(Debug, Clone)]
pub struct FilterMenuState {
    pub input: String,
    pub column_selection: ListState,
}

impl Default for FilterMenuState {
    fn default() -> Self {
        Self {
            input: String::new(),
            column_selection: ListState::default().with_selected(Some(0)),
        }
    }
}

impl UiState {
    /// Returns the height of components display box in rows, based on provided [`Size`].
    /// Calculates by deducting rows used for header and footer.
    #[must_use]
    pub fn components_box_height(area: Size) -> u16 {
        // Currently hardcoded (10 is the number of rows the header and footer take up)
        area.height.saturating_sub(10)
    }

    /// Returns the maximum scroll value
    #[must_use]
    pub fn max_scroll(area: Size, components_count: usize) -> usize {
        components_count.saturating_sub(Self::components_box_height(area).into())
    }

    /// Changes current scroll by provided diff in rows. Uses [`Size`] to limit scroll,
    /// so that scrolling down is possible until the last component is visible.
    pub fn scroll(&mut self, diff: isize, area: Size, components_count: usize) {
        let max_scroll = Self::max_scroll(area, components_count);
        self.scroll = self.scroll.saturating_add_signed(diff);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
    }

    /// Changes current scroll by provided diff in pages. Uses [`Size`] to limit scroll,
    /// and to calculate number of rows a page contains.
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_possible_wrap,
        reason = "Vector targets have pointers wide enough to represent terminal dimensions."
    )]
    pub fn scroll_page(&mut self, diff: isize, area: Size, components_count: usize) {
        self.scroll(
            diff * (Self::components_box_height(area) as isize),
            area,
            components_count,
        );
    }
}

impl State {
    #[must_use]
    pub fn new(components: BTreeMap<ComponentKey, ComponentRow>) -> Self {
        Self {
            connection_status: ConnectionStatus::Pending,
            uptime: Duration::from_secs(0),
            components,
            ui: UiState::default(),
            sort_state: SortState::default(),
            filter_state: FilterState::default(),
            #[cfg(unix)]
            allocation_tracing_active: false,
            available_metrics: Vec::new(),
        }
    }

    pub fn apply_sort_state_to_ui(&mut self) {
        self.ui
            .sort_menu_state
            .select(self.sort_state.column.map(|c| c as usize));
    }

    pub fn apply_filter_state_to_ui(&mut self) {
        self.ui
            .filter_menu_state
            .column_selection
            .select(Some(self.filter_state.column as usize));
        self.ui.filter_menu_state.input = self
            .filter_state
            .pattern
            .as_ref()
            .map_or_else(String::new, |r| r.as_str().to_string());
    }
}

pub type EventTx = mpsc::Sender<EventType>;
pub type EventRx = mpsc::Receiver<EventType>;
pub type UiEventRx = mpsc::Receiver<UiEventType>;
pub type UiEventTx = mpsc::Sender<UiEventType>;
pub type StateRx = watch::Receiver<State>;

#[derive(Debug, Clone, Default)]
pub struct OutputMetrics {
    pub sent_events_total: i64,
    pub sent_events_throughput_sec: i64,
}

impl From<i64> for OutputMetrics {
    fn from(sent_events_total: i64) -> Self {
        Self {
            sent_events_total,
            sent_events_throughput_sec: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ComponentRow {
    pub key: ComponentKey,
    pub kind: String,
    pub component_type: String,
    pub outputs: HashMap<String, OutputMetrics>,
    pub received_bytes_total: i64,
    pub received_bytes_throughput_sec: i64,
    pub received_events_total: i64,
    pub received_events_throughput_sec: i64,
    pub sent_bytes_total: i64,
    pub sent_bytes_throughput_sec: i64,
    pub sent_events_total: i64,
    pub sent_events_throughput_sec: i64,
    #[cfg(unix)]
    pub allocated_bytes: i64,
    pub errors: i64,
}

impl ComponentRow {
    /// Note, we ignore `outputs` if it only contains [`DEFAULT_OUTPUT`] to avoid
    /// redundancy with information shown in the overall component row
    #[must_use]
    pub fn has_displayable_outputs(&self) -> bool {
        self.outputs.len() > 1
            || (self.outputs.len() == 1 && !self.outputs.contains_key(DEFAULT_OUTPUT))
    }
}

/// Takes the receiver `EventRx` and `UiEventRx` channels, and returns a `StateRx` state receiver. This
/// represents the single destination for handling subscriptions and returning 'immutable' state
/// for re-rendering the dashboard. This approach uses channels vs. mutexes.
/// UI and other events are handled separately, to ensure one doesn't block the other.
#[must_use]
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::too_many_lines,
    reason = "Keep the existing dashboard layout and event handling together during the lint rollout."
)]
pub fn updater(mut event_rx: EventRx, mut ui_event_rx: UiEventRx, mut state: State) -> StateRx {
    let (tx, rx) = watch::channel(state.clone());

    vector_common::spawn_in_current_span(async move {
        loop {
            tokio::select! {
                biased;

                // Higher priority for UI events, to prevent visible freezes
                Some(event_type) = ui_event_rx.recv() => {
                    handle_ui_event(event_type, &mut state);
                },

                ev = event_rx.recv() => {
                    if let Some(event_type) = ev {
                        match event_type {
                            EventType::InitializeState(new_state) => {
                                let old_state = state;
                                state = new_state;
                                // Keep filters, sort and UI states
                                state.filter_state = old_state.filter_state;
                                state.sort_state = old_state.sort_state;
                                state.ui = old_state.ui;
                            }
                            EventType::ReceivedBytesTotals(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.received_bytes_total = v;
                                    }
                                }
                            }
                            EventType::ReceivedBytesThroughputs(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.received_bytes_throughput_sec = v;
                                    }
                                }
                            }
                            EventType::ReceivedEventsTotals(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.received_events_total = v;
                                    }
                                }
                            }
                            EventType::ReceivedEventsThroughputs(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.received_events_throughput_sec = v;
                                    }
                                }
                            }
                            EventType::SentBytesTotals(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.sent_bytes_total = v;
                                    }
                                }
                            }
                            EventType::SentBytesThroughputs(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.sent_bytes_throughput_sec = v;
                                    }
                                }
                            }
                            EventType::SentEventsTotals(rows) => {
                                for m in rows {
                                    if let Some(r) = state.components.get_mut(&m.key) {
                                        r.sent_events_total = m.total;
                                        for (id, v) in m.outputs {
                                            r.outputs
                                                .entry(id)
                                                .or_insert_with(OutputMetrics::default)
                                                .sent_events_total = v;
                                        }
                                    }
                                }
                            }
                            EventType::SentEventsThroughputs(rows) => {
                                for m in rows {
                                    if let Some(r) = state.components.get_mut(&m.key) {
                                        r.sent_events_throughput_sec = m.total;
                                        for (id, v) in m.outputs {
                                            r.outputs
                                                .entry(id)
                                                .or_insert_with(OutputMetrics::default)
                                                .sent_events_throughput_sec = v;
                                        }
                                    }
                                }
                            }
                            EventType::ErrorsTotals(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.errors = v;
                                    }
                                }
                            }
                            #[cfg(unix)]
                            EventType::AllocatedBytes(rows) => {
                                for (key, v) in rows {
                                    if let Some(r) = state.components.get_mut(&key) {
                                        r.allocated_bytes = v;
                                    }
                                }
                            }
                            EventType::ComponentAdded(c) => {
                                _ = state.components.insert(c.key.clone(), c);
                            }
                            EventType::ComponentRemoved(key) => {
                                _ = state.components.remove(&key);
                            }
                            EventType::ConnectionUpdated(status) => {
                                state.connection_status = status;
                            }
                            EventType::UptimeChanged(uptime) => {
                                state.uptime = Duration::from_secs_f64(uptime);
                            }
                        }
                    } else {
                        break;
                    }
                },

            }

            // Send updated map to listeners
            _ = tx.send(state.clone());
        }
    });

    rx
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::needless_pass_by_value,
    reason = "UI events are consumed once by the state updater."
)]
fn handle_ui_event(event: UiEventType, state: &mut State) {
    match event {
        UiEventType::Scroll(diff, area) => {
            state.ui.scroll(diff, area, state.components.len());
        }
        UiEventType::ScrollPage(diff, area) => {
            state.ui.scroll_page(diff, area, state.components.len());
        }
        UiEventType::ToggleHelp => {
            state.ui.help_visible = !state.ui.help_visible;
            if state.ui.help_visible {
                state.ui.sort_visible = false;
                state.ui.filter_visible = false;
            }
        }
        UiEventType::ToggleSortMenu => {
            state.ui.sort_visible = !state.ui.sort_visible;
            if state.ui.sort_visible {
                state.apply_sort_state_to_ui();
                state.ui.help_visible = false;
                state.ui.filter_visible = false;
            }
        }
        UiEventType::ToggleSortDirection => state.sort_state.reverse = !state.sort_state.reverse,
        UiEventType::SortSelection(diff) => {
            let next = state.ui.sort_menu_state.selected().map_or(0, |s| {
                s.saturating_add_signed(diff)
                    .min(SortColumn::items().len() - 1)
            });
            state.ui.sort_menu_state.select(Some(next));
        }
        UiEventType::SortByColumn(col) => state.sort_state.column = Some(col),
        UiEventType::SortConfirmation => {
            if let Some(selected) = state.ui.sort_menu_state.selected() {
                state.sort_state.column = Some(selected.into());
            }
            state.ui.sort_visible = false;
        }
        UiEventType::ToggleFilterMenu => {
            state.ui.filter_visible = !state.ui.filter_visible;
            if state.ui.filter_visible {
                state.apply_filter_state_to_ui();
                state.ui.help_visible = false;
                state.ui.sort_visible = false;
            }
        }
        UiEventType::FilterColumnSelection(diff) => {
            let next = state
                .ui
                .filter_menu_state
                .column_selection
                .selected()
                .map_or(0, |s| {
                    s.saturating_add_signed(diff)
                        .min(FilterColumn::items().len() - 1)
                });
            state
                .ui
                .filter_menu_state
                .column_selection
                .select(Some(next));
        }
        UiEventType::FilterInput(c) => {
            state.ui.filter_menu_state.input.push(c);
        }
        UiEventType::FilterBackspace => {
            let _ = state.ui.filter_menu_state.input.pop();
        }
        UiEventType::FilterConfirmation => {
            if state.ui.filter_menu_state.input.is_empty() {
                state.filter_state.pattern = None;
            } else {
                // display errors (https://github.com/vectordotdev/vector/issues/24620)?
                state.filter_state.pattern = Regex::new(&state.ui.filter_menu_state.input).ok();
            }
            if let Some(selected) = state.ui.filter_menu_state.column_selection.selected() {
                state.filter_state.column = selected.into();
            }
            state.ui.filter_visible = false;
        }
    }
}
