use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::{Debug, Write as _},
    sync::Arc,
};

use bytes::{BufMut as _, BytesMut};
use chrono::{DateTime, SecondsFormat, SubsecRound as _, Utc};
use lookup::lookup_v2::ConfigTargetPath;
use strum::FromRepr;
use tokio_util::codec::Encoder;
use tracing::debug;
use vector_config::configurable_component;
use vector_core::{
    config::DataType,
    event::{Event, LogEvent, Value},
    schema,
};
use vrl::value::ObjectMap;
use vrl::{event_path, metadata_path};

/// Config used to build a `SyslogSerializer`.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(default)]
pub struct SyslogSerializerConfig {
    /// Options for the Syslog serializer.
    pub syslog: SyslogSerializerOptions,
}

impl SyslogSerializerConfig {
    /// Build the `SyslogSerializer` from this configuration.
    #[must_use]
    pub fn build(&self) -> SyslogSerializer {
        SyslogSerializer::new(self)
    }

    /// The data type of events that are accepted by `SyslogSerializer`.
    #[must_use]
    pub fn input_type(&self) -> DataType {
        DataType::Log
    }

    /// The schema required by the serializer.
    #[must_use]
    pub fn schema_requirement(&self) -> schema::Requirement {
        schema::Requirement::empty()
    }
}

/// Syslog serializer options.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SyslogSerializerOptions {
    /// RFC to use for formatting.
    rfc: SyslogRFC,
    /// Path to a field in the event to use for the facility. Defaults to "user".
    facility: Option<ConfigTargetPath>,
    /// Path to a field in the event to use for the severity. Defaults to "informational".
    severity: Option<ConfigTargetPath>,
    /// Path to a field in the event to use for the app name.
    ///
    /// If not provided, the encoder checks for a semantic "service" field.
    /// If that is also missing, it defaults to "vector".
    app_name: Option<ConfigTargetPath>,
    /// Path to a field in the event to use for the proc ID.
    proc_id: Option<ConfigTargetPath>,
    /// Path to a field in the event to use for the msg ID.
    msg_id: Option<ConfigTargetPath>,
}

/// Header values before RFC-specific sanitization and defaulting.
pub struct SyslogHeader<'a> {
    /// Wire format for this message.
    pub rfc: SyslogRFC,
    /// Facility name or code.
    pub facility: Option<Cow<'a, Value>>,
    /// Severity name or code.
    pub severity: Option<Cow<'a, Value>>,
    /// Application name.
    pub app_name: Option<Cow<'a, str>>,
    /// Process identifier.
    pub proc_id: Option<Cow<'a, str>>,
    /// Message identifier.
    pub msg_id: Option<Cow<'a, str>>,
}

/// Resolves header fields from codec paths or sink-specific templates.
pub trait SyslogHeaderRenderer: Debug + Send + Sync {
    /// Resolve the configured values for one log event.
    fn render<'a>(&self, log: &'a LogEvent) -> SyslogHeader<'a>;
}

impl SyslogHeaderRenderer for SyslogSerializerOptions {
    fn render<'a>(&self, log: &'a LogEvent) -> SyslogHeader<'a> {
        let get = |path: &Option<ConfigTargetPath>| path.as_ref().and_then(|p| log.get(p));
        let text = |path| get(path).map(Value::to_string_lossy);
        SyslogHeader {
            rfc: self.rfc,
            facility: get(&self.facility).map(Cow::Borrowed),
            severity: get(&self.severity).map(Cow::Borrowed),
            app_name: text(&self.app_name),
            proc_id: text(&self.proc_id),
            msg_id: text(&self.msg_id),
        }
    }
}

/// Serializer that converts an `Event` to bytes using the Syslog format.
#[derive(Debug, Clone)]
pub struct SyslogSerializer {
    headers: Arc<dyn SyslogHeaderRenderer>,
    use_source_structured_data: bool,
}

impl SyslogSerializer {
    /// Creates a new `SyslogSerializer`.
    #[must_use]
    pub fn new(conf: &SyslogSerializerConfig) -> Self {
        Self::with_headers(conf.syslog.clone())
    }

    /// Create a serializer with a custom header renderer.
    #[must_use]
    pub fn with_headers(headers: impl SyslogHeaderRenderer + 'static) -> Self {
        Self {
            headers: Arc::new(headers),
            use_source_structured_data: false,
        }
    }

    /// Let the dedicated syslog sink forward RFC 5424 structured data from the
    /// namespaced syslog source. Other sinks may have filtered the event and
    /// must not implicitly transmit source metadata.
    #[must_use]
    pub fn with_source_structured_data(mut self) -> Self {
        self.use_source_structured_data = true;
        self
    }
}

impl Encoder<Event> for SyslogSerializer {
    type Error = vector_common::Error;

    fn encode(&mut self, event: Event, buffer: &mut BytesMut) -> Result<(), Self::Error> {
        let Event::Log(log_event) = event else {
            return Err("Syslog serializer only supports log events.".into());
        };

        let header = self.headers.render(&log_event);
        let syslog_message =
            ConfigDecanter::new(&log_event, self.use_source_structured_data).decant_config(header);
        let encoded = syslog_message.encode();
        buffer.put_slice(encoded.as_bytes());

        Ok(())
    }
}

struct ConfigDecanter<'a> {
    log: &'a LogEvent,
    use_source_structured_data: bool,
}

impl<'a> ConfigDecanter<'a> {
    fn new(log: &'a LogEvent, use_source_structured_data: bool) -> Self {
        Self {
            log,
            use_source_structured_data,
        }
    }

    fn decant_config(&self, header: SyslogHeader<'a>) -> SyslogMessage<'a> {
        let mut app_name = header.app_name.unwrap_or_else(|| {
            self.log
                .get_by_meaning("service")
                .map_or(Cow::Borrowed("vector"), Value::to_string_lossy)
        });
        let mut proc_id = header.proc_id;
        let mut msg_id = header.msg_id;
        let hostname = self.log.get_host().map(Value::to_string_lossy);

        match header.rfc {
            SyslogRFC::Rfc3164 => {
                // RFC 3164: the TAG (app_name and proc_id) must be printable
                // US-ASCII without spaces, since a space terminates the TAG on
                // most receivers. RFC 3164 has no NILVALUE, so an app_name
                // that is empty after sanitization falls back to the default.
                app_name = sanitize_printusascii_field(app_name, RFC3164_TAG_MAX_LENGTH)
                    .unwrap_or(Cow::Borrowed("vector"));
                proc_id = proc_id
                    .and_then(|pid| sanitize_printusascii_field(pid, RFC3164_TAG_MAX_LENGTH));
            }
            SyslogRFC::Rfc5424 => {
                app_name = sanitize_printusascii_field(app_name, APP_NAME_MAX_LENGTH)
                    .unwrap_or(Cow::Borrowed(NIL_VALUE));
                proc_id =
                    proc_id.and_then(|pid| sanitize_printusascii_field(pid, PROC_ID_MAX_LENGTH));
                msg_id = msg_id.and_then(|mid| sanitize_printusascii_field(mid, MSG_ID_MAX_LENGTH));
            }
        }
        let hostname =
            hostname.and_then(|host| sanitize_printusascii_field(host, HOSTNAME_MAX_LENGTH));

        SyslogMessage {
            rfc: header.rfc,
            pri: Pri {
                facility: header
                    .facility
                    .as_deref()
                    .and_then(parse_facility)
                    .unwrap_or_default(),
                severity: header
                    .severity
                    .as_deref()
                    .and_then(parse_severity)
                    .unwrap_or_default(),
            },
            timestamp: self.get_timestamp(),
            hostname,
            tag: Tag {
                app_name,
                proc_id,
                msg_id,
            },
            structured_data: self.get_structured_data(header.rfc),
            message: self.get_payload(),
        }
    }

    fn get_structured_data(&self, rfc: SyslogRFC) -> Option<StructuredData> {
        let fields = self.log.get(event_path!("structured_data"));
        match rfc {
            SyslogRFC::Rfc3164 => {
                // This format cannot transmit structured data. Check for its
                // presence without cloning, flattening, or renaming fields.
                if matches!(fields, Some(Value::Object(map)) if !map.is_empty()) {
                    debug!(
                        "Structured data present but ignored - RFC 3164 does not support structured data. Consider using RFC 5424 instead."
                    );
                }
                None
            }
            // Check for an explicit value before checking its type. An empty
            // object or null must suppress the original source metadata.
            SyslogRFC::Rfc5424 => fields
                .or_else(|| self.source_structured_data())?
                .as_object()
                .map(StructuredData::from),
        }
    }

    fn source_structured_data(&self) -> Option<&Value> {
        if !self.use_source_structured_data {
            return None;
        }
        let source = self.log.get(metadata_path!("vector", "source_type"))?;
        if source.as_bytes()? != "syslog" {
            return None;
        }
        self.log.get(metadata_path!("syslog", "structured_data"))
    }

    fn get_timestamp(&self) -> DateTime<Utc> {
        if let Some(Value::Timestamp(timestamp)) = self.log.get_timestamp() {
            return *timestamp;
        }
        Utc::now()
    }

    fn get_payload(&self) -> Cow<'a, str> {
        self.log
            .get_message()
            .map_or(Cow::Borrowed(""), Value::to_string_lossy)
    }
}

const NIL_VALUE: &str = "-";
const SYSLOG_V1: &str = "1";
const RFC3164_TAG_MAX_LENGTH: usize = 32;
const HOSTNAME_MAX_LENGTH: usize = 255;
const APP_NAME_MAX_LENGTH: usize = 48;
const PROC_ID_MAX_LENGTH: usize = 128;
const MSG_ID_MAX_LENGTH: usize = 32;
const SD_NAME_MAX_LENGTH: usize = 32;

/// Replaces invalid characters with `replacement`
#[inline]
fn sanitize_with<F>(s: &str, is_valid: F, replacement: char) -> Cow<'_, str>
where
    F: Fn(char) -> bool,
{
    match s.char_indices().find(|(_, c)| !is_valid(*c)) {
        None => Cow::Borrowed(s), // All valid, zero allocation
        Some((first_invalid_idx, _)) => {
            let mut result = String::with_capacity(s.len());
            let (valid_prefix, remainder) = s.split_at(first_invalid_idx);
            result.push_str(valid_prefix);
            for c in remainder.chars() {
                result.push(if is_valid(c) { c } else { replacement });
            }

            Cow::Owned(result)
        }
    }
}

/// Sanitize a PRINTUSASCII header field, replacing spaces and control
/// characters with underscores and returning `None` for empty fields.
#[inline]
fn sanitize_printusascii_field(s: Cow<'_, str>, max_chars: usize) -> Option<Cow<'_, str>> {
    if s.is_empty() {
        return None;
    }
    // After sanitization every character is a single ASCII byte.
    let mut clean = match sanitize_with(&s, |c| c.is_ascii_graphic(), '_') {
        Cow::Borrowed(_) => s,
        Cow::Owned(owned) => Cow::Owned(owned),
    };
    match &mut clean {
        Cow::Borrowed(text) => *text = text.get(..max_chars).unwrap_or(text),
        Cow::Owned(text) => text.truncate(max_chars),
    }
    Some(clean)
}

fn is_sd_name_char(c: char) -> bool {
    c.is_ascii_graphic() && !matches!(c, '=' | ']' | '"')
}

fn is_valid_sd_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= SD_NAME_MAX_LENGTH && name.chars().all(is_sd_name_char)
}

/// Replace characters forbidden in SD-IDs and PARAM-NAMEs by RFC 5424.
fn sanitize_name(name: &str) -> Cow<'_, str> {
    sanitize_with(name, is_sd_name_char, '_')
}

/// Escape PARAM-VALUE according to RFC 5424
fn escape_sd_value(s: &str) -> Cow<'_, str> {
    let needs_escaping = s.chars().any(|c| matches!(c, '\\' | '"' | ']'));

    if !needs_escaping {
        return Cow::Borrowed(s);
    }

    let mut result = String::with_capacity(s.len() + 10);
    for ch in s.chars() {
        match ch {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            ']' => result.push_str("\\]"),
            _ => result.push(ch),
        }
    }

    Cow::Owned(result)
}

/// Safely truncate a string to a maximum number of characters (not bytes!)
/// This avoids panics when truncating at a multi-byte UTF-8 character boundary
/// Optimized to iterate only through necessary characters (not the entire string)
fn truncate_chars(s: &mut String, max_chars: usize) {
    if let Some((byte_idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(byte_idx);
    }
}

fn truncate_to_string(s: Cow<'_, str>, max_chars: usize) -> String {
    let mut s = s.into_owned();
    truncate_chars(&mut s, max_chars);
    s
}

fn sanitize_sd_name(name: &str) -> Option<String> {
    let sanitized = truncate_to_string(sanitize_name(name), SD_NAME_MAX_LENGTH);

    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

/// Joins an already-sanitized leaf name onto a (possibly empty) dotted prefix,
/// keeping the result within `SD_NAME_MAX_LENGTH` characters. The prefix is
/// truncated rather than the leaf so that sibling keys under a long path stay
/// distinguishable.
fn join_sd_name(prefix: &str, leaf: String) -> String {
    if prefix.is_empty() {
        return leaf;
    }

    let prefix_budget = SD_NAME_MAX_LENGTH.saturating_sub(leaf.chars().count() + 1);
    if prefix_budget == 0 {
        return leaf;
    }

    let mut joined = prefix.to_owned();
    truncate_chars(&mut joined, prefix_budget);
    joined.push('.');
    joined.push_str(&leaf);
    joined
}

/// Preserve the entire enterprise ID, including sub-identifiers (RFC 5424 §7.2.2).
/// Parameter names do not have this convention.
fn split_sd_id(id: &str) -> (&str, &str) {
    if let Some((local, enterprise)) = id.split_once('@')
        && !local.is_empty()
        && enterprise
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        id.split_at(local.len())
    } else {
        (id, "")
    }
}

/// When even the numeric suffix cannot fit, use the entire local part as a
/// compact identifier. Never borrow bytes from the enterprise ID.
fn compact_local_name(mut index: usize, limit: usize) -> Option<String> {
    // All printable local-name characters except '"', '=', ']' and the '@' separator.
    const DIGITS: &[u8] = concat!(
        "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
        r"!#$%&'()*+,-./:;<>?[\^_`{|}~",
    )
    .as_bytes();

    let mut name = String::new();
    while index > 0 {
        if name.len() == limit {
            return None;
        }
        // Bijective numbering starts at 1 and includes '0' at every position.
        index -= 1;
        name.push(char::from(DIGITS[index % DIGITS.len()]));
        index /= DIGITS.len();
    }
    Some(name)
}

/// A set of SD-IDs for one message, or parameter names for one element.
#[derive(Default)]
struct SdFields<V> {
    values: BTreeMap<String, V>,
    // Names with the same visible stem and enterprise ID share a sequence
    // for each suffix width. More stems can converge at _10, _100, etc.
    next_suffix: BTreeMap<(String, usize), usize>,
}

impl<V> SdFields<V> {
    fn insert(&mut self, mut name: String, enterprise: &str, value: V) {
        let limit = SD_NAME_MAX_LENGTH.saturating_sub(enterprise.len());
        if limit == 0 {
            debug!("Dropping SD-ID with no room for a local name.");
            return;
        }

        // Sanitized names and enterprise numbers are ASCII, so byte offsets are safe.
        name.truncate(limit);
        let stem_len = name.len();
        name.push_str(enterprise);
        if self.values.contains_key(&name) {
            name.truncate(stem_len);
            let mut index = 1;
            loop {
                let suffix = format!("_{index}");
                if suffix.len() > limit {
                    let Some(candidate) = self.next_compact_name(enterprise, limit) else {
                        debug!("Dropping SD-ID after exhausting compact local names.");
                        return;
                    };
                    name = candidate;
                    break;
                }
                name.truncate(limit - suffix.len());
                let group = (format!("{name}{enterprise}"), suffix.len());
                let next = self.next_suffix.entry(group).or_insert(index);
                if *next > index {
                    // Jump over occupied numbers and recompute the prefix if
                    // the jump changed the number of digits.
                    index = *next;
                    continue;
                }
                *next += 1;

                let candidate = format!("{name}{suffix}{enterprise}");
                // A literal name may already occupy a generated slot.
                if !self.values.contains_key(&candidate) {
                    name = candidate;
                    break;
                }
                index += 1;
            }
        }

        self.values.insert(name, value);
    }

    fn next_compact_name(&mut self, enterprise: &str, limit: usize) -> Option<String> {
        // Width zero is a separate sequence, so trying _1 through _9 first
        // does not skip the first nine compact names when two bytes fit.
        let next = self
            .next_suffix
            .entry((enterprise.to_owned(), 0))
            .or_insert(1);
        while let Some(mut name) = compact_local_name(*next, limit) {
            *next += 1;
            name.push_str(enterprise);
            if !self.values.contains_key(&name) {
                return Some(name);
            }
        }
        None
    }
}

/// Resolves a facility or severity from an event value.
///
/// Accepts integers, numeric strings, and case-insensitive names, converting the
/// value to a string at most once and without allocating for valid UTF-8 bytes.
fn parse_syslog_code<T: Copy>(
    value: &Value,
    from_repr: fn(usize) -> Option<T>,
    names: &[(&str, T)],
) -> Option<T> {
    if let Value::Integer(n) = value {
        return usize::try_from(*n).ok().and_then(from_repr);
    }

    let raw = value.to_string_lossy();
    let name = raw.trim();
    if let Ok(n) = name.parse::<usize>() {
        return from_repr(n);
    }

    names
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, code)| *code)
}

const FACILITY_NAMES: &[(&str, Facility)] = &[
    ("kern", Facility::Kern),
    ("kernel", Facility::Kern),
    ("user", Facility::User),
    ("mail", Facility::Mail),
    ("daemon", Facility::Daemon),
    ("auth", Facility::Auth),
    ("syslog", Facility::Syslog),
    ("lpr", Facility::Lpr),
    ("news", Facility::News),
    ("uucp", Facility::Uucp),
    ("cron", Facility::Cron),
    ("authpriv", Facility::Authpriv),
    ("auth-priv", Facility::Authpriv),
    ("auth_priv", Facility::Authpriv),
    ("ftp", Facility::Ftp),
    ("ntp", Facility::Ntp),
    ("security", Facility::Security),
    ("audit", Facility::Security),
    ("log-alert", Facility::LogAlert),
    ("log_alert", Facility::LogAlert),
    ("alert", Facility::LogAlert),
    ("console", Facility::LogAlert),
    ("solaris-cron", Facility::SolarisCron),
    ("solaris_cron", Facility::SolarisCron),
    ("clockd", Facility::SolarisCron),
    ("local0", Facility::Local0),
    ("local1", Facility::Local1),
    ("local2", Facility::Local2),
    ("local3", Facility::Local3),
    ("local4", Facility::Local4),
    ("local5", Facility::Local5),
    ("local6", Facility::Local6),
    ("local7", Facility::Local7),
];

const SEVERITY_NAMES: &[(&str, Severity)] = &[
    ("emergency", Severity::Emergency),
    ("emerg", Severity::Emergency),
    ("panic", Severity::Emergency),
    ("alert", Severity::Alert),
    ("critical", Severity::Critical),
    ("crit", Severity::Critical),
    ("error", Severity::Error),
    ("err", Severity::Error),
    ("warning", Severity::Warning),
    ("warn", Severity::Warning),
    ("notice", Severity::Notice),
    ("informational", Severity::Informational),
    ("info", Severity::Informational),
    ("debug", Severity::Debug),
];

fn parse_facility(value: &Value) -> Option<Facility> {
    parse_syslog_code(value, Facility::from_repr, FACILITY_NAMES)
}

fn parse_severity(value: &Value) -> Option<Severity> {
    parse_syslog_code(value, Severity::from_repr, SEVERITY_NAMES)
}

/// The syslog RFC standard to use for formatting.
#[configurable_component]
#[derive(PartialEq, Clone, Copy, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyslogRFC {
    /// The legacy RFC3164 syslog format.
    Rfc3164,
    /// The modern RFC5424 syslog format.
    #[default]
    Rfc5424,
}

#[derive(Default, Debug)]
struct SyslogMessage<'a> {
    rfc: SyslogRFC,
    pri: Pri,
    timestamp: DateTime<Utc>,
    hostname: Option<Cow<'a, str>>,
    tag: Tag<'a>,
    structured_data: Option<StructuredData>,
    message: Cow<'a, str>,
}

impl SyslogMessage<'_> {
    fn encode(&self) -> String {
        let mut result = String::with_capacity(256);

        write!(result, "<{}>", self.pri.prival()).expect("write to String never fails");

        if self.rfc == SyslogRFC::Rfc5424 {
            result.push_str(SYSLOG_V1);
            result.push(' ');
        }

        match self.rfc {
            SyslogRFC::Rfc3164 => {
                write!(result, "{} ", self.timestamp.format("%b %e %H:%M:%S"))
                    .expect("write to String never fails");
            }
            SyslogRFC::Rfc5424 => {
                result.push_str(
                    &self
                        .timestamp
                        .round_subsecs(6)
                        .to_rfc3339_opts(SecondsFormat::Micros, true),
                );
                result.push(' ');
            }
        }

        result.push_str(self.hostname.as_deref().unwrap_or(NIL_VALUE));
        result.push(' ');

        match self.rfc {
            SyslogRFC::Rfc3164 => {
                self.tag.write_rfc_3164(&mut result);

                if !self.message.is_empty() {
                    result.push(' ');
                    result.push_str(&Self::sanitize_rfc3164_message(&self.message));
                }
            }
            SyslogRFC::Rfc5424 => {
                self.tag.write_rfc_5424(&mut result);
                result.push(' ');

                match &self.structured_data {
                    Some(sd) => sd.write_to(&mut result),
                    None => result.push_str(NIL_VALUE),
                }

                if !self.message.is_empty() {
                    result.push(' ');
                    result.push_str(&self.message);
                }
            }
        }

        result
    }

    fn sanitize_rfc3164_message(message: &str) -> Cow<'_, str> {
        sanitize_with(message, |ch| (' '..='~').contains(&ch), ' ')
    }
}

#[derive(Default, Debug)]
struct Tag<'a> {
    app_name: Cow<'a, str>,
    proc_id: Option<Cow<'a, str>>,
    msg_id: Option<Cow<'a, str>>,
}

impl Tag<'_> {
    fn write_rfc_3164(&self, output: &mut String) {
        // The sanitized fields are ASCII. Keep the entire [proc_id] suffix
        // only when it leaves room for at least one app character and ':'.
        let proc_id = self
            .proc_id
            .as_deref()
            .filter(|pid| pid.len() + "[]:".len() < RFC3164_TAG_MAX_LENGTH);
        let suffix_len = proc_id.map_or(1, |pid| pid.len() + "[]:".len());
        let limit = RFC3164_TAG_MAX_LENGTH - suffix_len;
        output.push_str(self.app_name.get(..limit).unwrap_or(&self.app_name));
        if let Some(pid) = proc_id {
            output.push('[');
            output.push_str(pid);
            output.push(']');
        }
        output.push(':');
    }

    fn write_rfc_5424(&self, output: &mut String) {
        output.push_str(&self.app_name);
        output.push(' ');
        output.push_str(self.proc_id.as_deref().unwrap_or(NIL_VALUE));
        output.push(' ');
        output.push_str(self.msg_id.as_deref().unwrap_or(NIL_VALUE));
    }
}

type StructuredDataMap = BTreeMap<String, BTreeMap<String, String>>;
#[derive(Debug, Default)]
struct StructuredData {
    elements: StructuredDataMap,
}

impl StructuredData {
    fn write_to(&self, output: &mut String) {
        if self.elements.is_empty() {
            output.push_str(NIL_VALUE);
            return;
        }

        for (sd_id, params) in &self.elements {
            output.push('[');
            output.push_str(sd_id);
            for (key, value) in params {
                output.push(' ');
                output.push_str(key);
                output.push_str("=\"");
                output.push_str(&escape_sd_value(value));
                output.push('"');
            }
            output.push(']');
        }
    }
}

impl From<&ObjectMap> for StructuredData {
    fn from(fields: &ObjectMap) -> Self {
        let mut elements = SdFields::default();
        let mut pending = Vec::new();

        // Reserve literal IDs before assigning aliases. Borrow the input so
        // we only copy the keys and values retained in the output.
        for (id, value) in fields {
            if is_valid_sd_name(id) {
                elements
                    .values
                    .insert(id.as_str().to_owned(), sd_params(value));
            } else {
                pending.push((id, value));
            }
        }

        for (id, value) in pending {
            let (local, enterprise) = split_sd_id(id);
            let Some(name) = sanitize_sd_name(local) else {
                debug!("Dropping structured-data element whose SD-ID is empty after sanitization.");
                continue;
            };

            elements.insert(name, enterprise, sd_params(value));
        }

        Self {
            elements: elements.values,
        }
    }
}

fn sd_params(value: &Value) -> BTreeMap<String, String> {
    let Value::Object(obj) = value else {
        return BTreeMap::from([("value".to_owned(), value.to_string_lossy().into_owned())]);
    };

    // Literal parameters also take priority over flattened paths and aliases.
    let mut params = SdFields::default();
    let mut pending = Vec::new();
    for (key, value) in obj {
        if !matches!(value, Value::Object(_)) && is_valid_sd_name(key) {
            params
                .values
                .insert(key.as_str().to_owned(), sd_param_value(value));
        } else {
            pending.push((key, value));
        }
    }
    for (key, value) in pending {
        flatten_param(key, value, "", &mut params);
    }
    params.values
}

fn sd_param_value(value: &Value) -> String {
    match value {
        Value::Array(arr) => serde_json::to_string(arr).unwrap_or_else(|_| format!("{arr:?}")),
        scalar => scalar.to_string_lossy().into_owned(),
    }
}

fn flatten_param(key: &str, value: &Value, prefix: &str, result: &mut SdFields<String>) {
    let name = sanitize_sd_name(key).map(|leaf| join_sd_name(prefix, leaf));
    if let Value::Object(children) = value {
        // An unnamed object contributes no path segment, but its children
        // can still have valid names. Unnamed leaves cannot be encoded.
        let prefix = name.as_deref().unwrap_or(prefix);
        for (key, child) in children {
            flatten_param(key, child, prefix, result);
        }
    } else if let Some(name) = name {
        result.insert(name, "", sd_param_value(value));
    }
}

#[derive(Default, Debug)]
struct Pri {
    facility: Facility,
    severity: Severity,
}

impl Pri {
    // The last paragraph describes how to compose the enums into `PRIVAL`:
    // https://datatracker.ietf.org/doc/html/rfc5424#section-6.2.1
    fn prival(&self) -> u8 {
        (self.facility as u8 * 8) + self.severity as u8
    }
}

/// Syslog facility
///
/// Facility and severity names (including aliases) are resolved at runtime by
/// `parse_facility`/`parse_severity`, which are the single source of truth for
/// recognized spellings.
#[derive(Default, Debug, FromRepr, Copy, Clone, PartialEq, Eq)]
#[configurable_component]
pub enum Facility {
    /// Kern
    Kern = 0,
    /// User
    #[default]
    User = 1,
    /// Mail
    Mail = 2,
    /// Daemon
    Daemon = 3,
    /// Auth
    Auth = 4,
    /// Syslog
    Syslog = 5,
    /// Lpr
    Lpr = 6,
    /// News
    News = 7,
    /// Uucp
    Uucp = 8,
    /// Cron
    Cron = 9,
    /// Authpriv
    Authpriv = 10,
    /// Ftp
    Ftp = 11,
    /// Ntp
    Ntp = 12,
    /// Security
    Security = 13,
    /// Log alert
    LogAlert = 14,
    /// `SolarisCron`
    SolarisCron = 15,
    /// Local0
    Local0 = 16,
    /// Local1
    Local1 = 17,
    /// Local2
    Local2 = 18,
    /// Local3
    Local3 = 19,
    /// Local4
    Local4 = 20,
    /// Local5
    Local5 = 21,
    /// Local6
    Local6 = 22,
    /// Local7
    Local7 = 23,
}

/// Syslog severity
#[derive(Default, Debug, FromRepr, Copy, Clone, PartialEq, Eq)]
#[configurable_component]
pub enum Severity {
    /// Emergency
    Emergency = 0,
    /// Alert
    Alert = 1,
    /// Critical
    Critical = 2,
    /// Error
    Error = 3,
    /// Warning
    Warning = 4,
    /// Notice
    Notice = 5,
    /// Informational
    #[default]
    Informational = 6,
    /// Debug
    Debug = 7,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::BytesMut;
    use chrono::NaiveDate;
    use vector_core::config::LogNamespace;
    use vector_core::event::Event::Metric;
    use vector_core::event::{Event, MetricKind, MetricValue, StatisticKind};
    use vrl::path::parse_target_path;
    use vrl::prelude::Kind;
    use vrl::{btreemap, event_path, value};

    use super::*;
    use crate::{SyslogDeserializerConfig, decoding::format::Deserializer as _};

    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Keep the existing owned-argument API during the lint rollout."
    )]
    fn run_encode(config: SyslogSerializerConfig, event: Event) -> String {
        let mut serializer = SyslogSerializer::new(&config);
        let mut buffer = BytesMut::new();
        serializer.encode(event, &mut buffer).unwrap();
        String::from_utf8(buffer.to_vec()).unwrap()
    }

    fn create_simple_log() -> LogEvent {
        create_simple_log_with_message("original message")
    }

    // Sets the message at construction time instead of overwriting the
    // literal "message" field afterwards: the decoder tests in this crate
    // mutate the process-global log schema's message key, so path-based
    // message overrides race with them under parallel test execution.
    fn create_simple_log_with_message(message: &str) -> LogEvent {
        let mut log = LogEvent::from(message);
        log.insert(
            event_path!("timestamp"),
            NaiveDate::from_ymd_opt(2025, 8, 28)
                .unwrap()
                .and_hms_micro_opt(18, 30, 00, 123_456)
                .unwrap()
                .and_local_timezone(Utc)
                .unwrap(),
        );
        log.insert(event_path!("host"), "test-host.com");
        log
    }

    fn create_test_log() -> LogEvent {
        let mut log = create_simple_log();
        log.insert(event_path!("app"), "my-app");
        log.insert(event_path!("pid"), "12345");
        log.insert(event_path!("mid"), "req-abc-789");
        log.insert(event_path!("fac"), "daemon"); //3
        log.insert(event_path!("sev"), Value::from(2u8)); // Critical
        log.insert(
            event_path!("structured_data"),
            value!({"metrics": {"retries": 3}}),
        );
        log
    }

    #[test]
    fn test_rfc5424_defaults() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();
        let log = create_simple_log();
        let output = run_encode(config, Event::Log(log));
        let expected =
            "<14>1 2025-08-28T18:30:00.123456Z test-host.com vector - - - original message";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_rfc5424_all_fields() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            app_name = ".app"
            proc_id = ".pid"
            msg_id = ".mid"
            facility = ".fac"
            severity = ".sev"
        "#,
        )
        .unwrap();
        let log = create_test_log();
        let output = run_encode(config, Event::Log(log));
        let expected = "<26>1 2025-08-28T18:30:00.123456Z test-host.com my-app 12345 req-abc-789 [metrics retries=\"3\"] original message";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_rfc3164_all_fields() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc3164"
            facility = ".fac"
            severity = ".sev"
            app_name = ".app"
            proc_id = ".pid"
        "#,
        )
        .unwrap();
        let log = create_test_log();
        let output = run_encode(config, Event::Log(log));
        // RFC 3164 does not support structured data, so it's ignored
        let expected = "<26>Aug 28 18:30:00 test-host.com my-app[12345]: original message";
        assert_eq!(output, expected);
    }

    #[test]
    fn only_rfc5424_prepares_structured_data() {
        let log = create_test_log();
        let decanter = ConfigDecanter::new(&log, false);
        assert!(decanter.get_structured_data(SyslogRFC::Rfc3164).is_none());
        let data = decanter.get_structured_data(SyslogRFC::Rfc5424).unwrap();
        assert_eq!(data.elements["metrics"]["retries"], "3");
    }

    #[test]
    fn numeric_priorities_cover_every_facility_and_severity() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            facility = ".fac"
            severity = ".sev"
            "#,
        )
        .unwrap();

        for pri in 0_u8..=191 {
            let (facility, severity) = (pri / 8, pri % 8);
            let expected = format!("<{pri}>1 ");
            for (fac, sev) in [
                (Value::from(facility), Value::from(severity)),
                (
                    Value::from(facility.to_string()),
                    Value::from(severity.to_string()),
                ),
            ] {
                let mut log = create_simple_log();
                log.insert(event_path!("fac"), fac);
                log.insert(event_path!("sev"), sev);
                let output = run_encode(config.clone(), Event::Log(log));
                assert!(
                    output.starts_with(&expected),
                    "expected {expected}, got {output}"
                );
            }
        }
    }

    #[test]
    fn out_of_range_priorities_are_rejected() {
        for value in [Value::from(-1), Value::from(24), Value::from("24")] {
            assert_eq!(parse_facility(&value), None);
        }
        for value in [Value::from(-1), Value::from(8), Value::from("8")] {
            assert_eq!(parse_severity(&value), None);
        }
    }

    #[test]
    fn named_priorities_and_aliases_are_case_insensitive() {
        for (name, expected) in [
            ("kern", Facility::Kern),
            ("kernel", Facility::Kern),
            ("daemon", Facility::Daemon),
            ("DAEMON", Facility::Daemon),
            ("audit", Facility::Security),
            ("alert", Facility::LogAlert),
            ("log-alert", Facility::LogAlert),
            ("clockd", Facility::SolarisCron),
            ("local7", Facility::Local7),
        ] {
            let value = Value::from(name);
            assert_eq!(parse_facility(&value), Some(expected), "{name}");
        }

        for (name, expected) in [
            ("emerg", Severity::Emergency),
            ("emergency", Severity::Emergency),
            ("panic", Severity::Emergency),
            ("EMERG", Severity::Emergency),
            ("CRIT", Severity::Critical),
            ("crit", Severity::Critical),
            ("critical", Severity::Critical),
            ("CRITICAL", Severity::Critical),
            ("err", Severity::Error),
            ("error", Severity::Error),
            ("warn", Severity::Warning),
            ("warning", Severity::Warning),
            ("info", Severity::Informational),
            ("informational", Severity::Informational),
        ] {
            let value = Value::from(name);
            assert_eq!(parse_severity(&value), Some(expected), "{name}");
        }
    }

    #[test]
    fn missing_priority_fields_use_defaults() {
        let options = r#"facility = ".missing""#;
        let config = toml::from_str::<SyslogSerializerOptions>(options).unwrap();
        let log = create_simple_log();
        let decanter = ConfigDecanter::new(&log, false);
        let message = decanter.decant_config(config.render(&log));
        assert_eq!(message.pri.facility, Facility::User);
        assert_eq!(message.pri.severity, Severity::Informational);
    }

    #[test]
    fn test_pri_aliases_from_syslog_decoder_names() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        facility = ".facility"
        severity = ".severity"
    "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(event_path!("facility"), "audit");
        log.insert(event_path!("severity"), "info");
        let output = run_encode(config.clone(), Event::Log(log));
        assert!(output.starts_with("<110>1"), "unexpected PRI: {output}");

        let mut log = create_simple_log();
        log.insert(event_path!("facility"), "clockd");
        log.insert(event_path!("severity"), "err");
        let output = run_encode(config.clone(), Event::Log(log));
        assert!(output.starts_with("<123>1"), "unexpected PRI: {output}");

        let mut log = create_simple_log();
        log.insert(event_path!("facility"), "3");
        log.insert(event_path!("severity"), "2");
        let output = run_encode(config, Event::Log(log));
        assert!(output.starts_with("<26>1"), "unexpected PRI: {output}");
    }

    #[test]
    fn test_rfc3164_sanitization() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc3164"
    "#,
        )
        .unwrap();

        //newline, tab, unicode
        let log = create_simple_log_with_message("A\nB\tC, Привіт D, E\u{0007}F");

        let output = run_encode(config, Event::Log(log));
        let expected_message = "A B C,        D, E F";
        assert!(output.ends_with(expected_message));
    }

    #[test]
    fn test_rfc5424_field_truncation() {
        let long_string = "vector".repeat(50);

        let mut log = create_simple_log();
        log.insert(event_path!("long_app_name"), long_string.clone());
        log.insert(event_path!("long_proc_id"), long_string.clone());
        log.insert(event_path!("long_msg_id"), long_string);

        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        app_name = ".long_app_name"
        proc_id = ".long_proc_id"
        msg_id = ".long_msg_id"
    "#,
        )
        .unwrap();

        let decanter = ConfigDecanter::new(&log, false);
        let message = decanter.decant_config(config.syslog.render(&log));

        assert_eq!(message.tag.app_name.len(), 48);
        assert_eq!(message.tag.proc_id.unwrap().len(), 128);
        assert_eq!(message.tag.msg_id.unwrap().len(), 32);
    }

    #[test]
    fn header_truncation_borrows_clean_text_and_sanitizes_before_slicing() {
        assert!(matches!(
            sanitize_printusascii_field(Cow::Borrowed("abcdef"), 3),
            Some(Cow::Borrowed("abc"))
        ));
        for text in [Cow::Borrowed("ab😀d"), Cow::Owned("ab😀d".to_owned())] {
            assert_eq!(sanitize_printusascii_field(text, 3).as_deref(), Some("ab_"));
        }
    }

    #[test]
    fn test_rfc5424_header_field_sanitization() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        app_name = ".app"
        proc_id = ".proc"
        msg_id = ".msg"
    "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(event_path!("host"), "bad host\n😀");
        log.insert(event_path!("app"), "my app\n");
        log.insert(event_path!("proc"), "proc\tid");
        log.insert(event_path!("msg"), "msg id\u{0007}");

        let output = run_encode(config, Event::Log(log));
        let expected = "<14>1 2025-08-28T18:30:00.123456Z bad_host__ my_app_ proc_id msg_id_ - original message";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_rfc5424_empty_header_fields_use_nilvalue() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        app_name = ".app"
        proc_id = ".proc"
        msg_id = ".msg"
    "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(event_path!("host"), "");
        log.insert(event_path!("app"), "");
        log.insert(event_path!("proc"), "");
        log.insert(event_path!("msg"), "");

        let output = run_encode(config, Event::Log(log));
        let expected = "<14>1 2025-08-28T18:30:00.123456Z - - - - - original message";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_rfc3164_hostname_sanitization() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc3164"
    "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(event_path!("host"), "bad host\n😀");

        let output = run_encode(config, Event::Log(log));
        let expected = "<14>Aug 28 18:30:00 bad_host__ vector: original message";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_rfc3164_tag_truncation() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc3164"
        facility = "user"
        severity = "notice"
        app_name = ".app_name"
        proc_id = ".proc_id"
    "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("app_name"),
            "this-is-a-very-very-long-application-name",
        );
        log.insert(event_path!("proc_id"), "1234567890");

        let output = run_encode(config.clone(), Event::Log(log));
        // The app_name is truncated so that "[proc_id]:" stays intact and the
        // whole tag fits in 32 characters.
        let expected_tag = " this-is-a-very-very[1234567890]: ";
        assert!(output.contains(expected_tag), "got: {output}");

        // Without a proc_id the app_name itself is truncated to fit.
        let mut log = create_simple_log();
        log.insert(
            event_path!("app_name"),
            "this-is-a-very-very-long-application-name",
        );
        let output = run_encode(config, Event::Log(log));
        let expected_tag = " this-is-a-very-very-long-applic: ";
        assert!(output.contains(expected_tag), "got: {output}");
    }

    #[test]
    fn rfc3164_keeps_a_complete_pid_only_if_one_app_character_fits() {
        let longest = format!("a[{}]:", "7".repeat(28));
        for (length, expected) in [(28, longest.as_str()), (29, "app:")] {
            let tag = Tag {
                app_name: "app".into(),
                proc_id: Some("7".repeat(length).into()),
                msg_id: None,
            };
            let mut output = String::new();
            tag.write_rfc_3164(&mut output);
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn test_rfc3164_tag_oversized_proc_id_dropped() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc3164"
        app_name = ".app_name"
        proc_id = ".proc_id"
    "#,
        )
        .unwrap();

        // "[proc_id]:" alone cannot fit in the 32-char tag, so the proc_id is
        // dropped entirely instead of being truncated into a wrong value.
        let mut log = create_simple_log();
        log.insert(event_path!("app_name"), "myapp");
        log.insert(event_path!("proc_id"), "a".repeat(30));

        let output = run_encode(config.clone(), Event::Log(log));
        assert!(output.contains(" myapp: "), "got: {output}");
        assert!(!output.contains('['), "got: {output}");

        // An empty proc_id is treated as absent rather than emitting "[]".
        let mut log = create_simple_log();
        log.insert(event_path!("app_name"), "myapp");
        log.insert(event_path!("proc_id"), "");

        let output = run_encode(config, Event::Log(log));
        assert!(output.contains(" myapp: "), "got: {output}");
        assert!(!output.contains('['), "got: {output}");
    }

    #[test]
    fn test_rfc3164_tag_space_sanitization() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc3164"
        app_name = ".app"
    "#,
        )
        .unwrap();

        // A space would terminate the TAG early on most receivers.
        let mut log = create_simple_log();
        log.insert(event_path!("app"), "my app");

        let output = run_encode(config, Event::Log(log));
        assert!(output.contains(" my_app: "), "got: {output}");
    }

    #[test]
    fn test_rfc3164_empty_app_name_falls_back_to_default() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc3164"
        app_name = ".app"
    "#,
        )
        .unwrap();

        // RFC 3164 has no NILVALUE; an empty app_name must not produce a bare
        // ":" tag.
        let mut log = create_simple_log();
        log.insert(event_path!("app"), "");

        let output = run_encode(config, Event::Log(log));
        assert!(output.contains(" vector: "), "got: {output}");
    }

    #[test]
    fn test_rfc3164_empty_message_no_trailing_space() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc3164"
    "#,
        )
        .unwrap();

        let log = create_simple_log_with_message("");

        let output = run_encode(config, Event::Log(log));
        let expected = "<14>Aug 28 18:30:00 test-host.com vector:";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_rfc5424_missing_fields() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        app_name = ".app"  # configured path, but not in log
        proc_id = ".pid"   # configured path, but not in log
        msg_id = ".mid"    # configured path, but not in log
    "#,
        )
        .unwrap();

        let log = create_simple_log();
        let output = run_encode(config, Event::Log(log));

        let expected =
            "<14>1 2025-08-28T18:30:00.123456Z test-host.com vector - - - original message";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_invalid_parsing_fallback() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        facility = ".fac"
        severity = ".sev"
    "#,
        )
        .unwrap();

        let mut log = create_simple_log();

        log.insert(event_path!("fac"), "");
        log.insert(event_path!("sev"), "invalid_severity_name");

        let output = run_encode(config, Event::Log(log));

        let expected_pri = "<14>";
        assert!(output.starts_with(expected_pri));

        let expected_suffix = "vector - - - original message";
        assert!(output.ends_with(expected_suffix));
    }

    #[test]
    fn test_rfc5424_empty_message_and_sd() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        app_name = ".app"
        proc_id = ".pid"
        msg_id = ".mid"
    "#,
        )
        .unwrap();

        let mut log = create_simple_log_with_message("");
        log.insert(event_path!("structured_data"), value!({}));

        let output = run_encode(config, Event::Log(log));
        let expected = "<14>1 2025-08-28T18:30:00.123456Z test-host.com vector - - -";
        assert_eq!(output, expected);
    }

    #[test]
    fn test_non_log_event_rejected() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
    "#,
        )
        .unwrap();

        let metric_event = Metric(vector_core::event::Metric::new(
            "metric1",
            MetricKind::Incremental,
            MetricValue::Distribution {
                samples: vector_core::samples![10.0 => 1],
                statistic: StatisticKind::Histogram,
            },
        ));

        let mut serializer = SyslogSerializer::new(&config);
        let mut buffer = BytesMut::new();

        let result = serializer.encode(metric_event, &mut buffer);

        assert!(result.is_err());
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_minimal_event() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r"
        [syslog]
    ",
        )
        .unwrap();
        let log = LogEvent::from("");

        let output = run_encode(config, Event::Log(log));
        let expected_suffix = "vector - - -";
        assert!(output.starts_with("<14>1"));
        assert!(output.ends_with(expected_suffix));
    }

    #[test]
    fn test_app_name_meaning_fallback() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
        [syslog]
        rfc = "rfc5424"
        severity = ".sev"
        app_name = ".nonexistent"
    "#,
        )
        .unwrap();

        let mut log = LogEvent::default();
        log.insert(event_path!("syslog", "service"), "meaning-app");

        let schema = schema::Definition::new_with_default_metadata(
            Kind::object(btreemap! {
                "syslog" => Kind::object(btreemap! {
                    "service" => Kind::bytes(),
                })
            }),
            [LogNamespace::Vector],
        );
        let schema = schema.with_meaning(parse_target_path("syslog.service").unwrap(), "service");
        let mut event = Event::from(log);
        event
            .metadata_mut()
            .set_schema_definition(&Arc::new(schema));

        let output = run_encode(config, event);
        assert!(output.contains("meaning-app - -"));
    }

    #[test]
    fn vector_syslog_source_round_trip() {
        let input = concat!(
            "<165>1 2025-08-28T18:30:00.123456Z host.example gateway 42 ID47 ",
            r#"[request@32473 id="abc"][trace@32473 span="xyz"] forwarded"#
        );
        let source = SyslogDeserializerConfig::from_source("syslog");
        let namespace = LogNamespace::Vector;
        let mut events = source.build().parse(input.into(), namespace).unwrap();
        assert_eq!(events.len(), 1);
        let mut event = events.pop().unwrap();
        let log = event.as_mut_log();
        namespace.insert_standard_vector_source_metadata(log, "syslog", Utc::now());
        let schema = source
            .schema_definition(namespace)
            .with_standard_vector_source_metadata();
        event
            .metadata_mut()
            .set_schema_definition(&Arc::new(schema));

        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            facility = "%syslog.facility"
            severity = "%syslog.severity"
            proc_id = "%syslog.procid"
            msg_id = "%syslog.msgid"
            "#,
        )
        .unwrap();
        let mut sink = config.build().with_source_structured_data();
        let mut buffer = BytesMut::new();
        sink.encode(event.clone(), &mut buffer).unwrap();
        assert_eq!(&buffer[..], input.as_bytes());

        // Existing codec users only forward structured data on the event.
        assert_eq!(
            run_encode(config, event),
            "<165>1 2025-08-28T18:30:00.123456Z host.example gateway 42 ID47 - forwarded"
        );
    }

    #[test]
    fn explicit_structured_data_overrides_syslog_source_metadata() {
        let mut log = create_simple_log();
        log.insert(metadata_path!("vector", "source_type"), "syslog");
        log.insert(
            metadata_path!("syslog", "structured_data"),
            value!({"original": {"id": "abc"}}),
        );
        for (field, expected) in [
            (value!({"edited": {"id": "xyz"}}), r#"[edited id="xyz"]"#),
            (Value::Object(ObjectMap::new()), "-"),
            (Value::Null, "-"),
        ] {
            log.insert(event_path!("structured_data"), field);
            let mut output = String::new();
            ConfigDecanter::new(&log, true)
                .get_structured_data(SyslogRFC::Rfc5424)
                .unwrap_or_default()
                .write_to(&mut output);
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn source_structured_data_is_scoped_to_namespaced_syslog_and_rfc5424() {
        let mut log = create_simple_log();
        log.insert(
            metadata_path!("syslog", "structured_data"),
            value!({"request": {"id": "abc"}}),
        );
        log.insert(event_path!("source_type"), "syslog");
        let has_data = |log: &LogEvent, rfc| {
            ConfigDecanter::new(log, true)
                .get_structured_data(rfc)
                .is_some()
        };
        assert!(!has_data(&log, SyslogRFC::Rfc5424));
        log.insert(metadata_path!("vector", "source_type"), "socket");
        assert!(!has_data(&log, SyslogRFC::Rfc5424));
        log.insert(metadata_path!("vector", "source_type"), "syslog");
        assert!(!has_data(&log, SyslogRFC::Rfc3164));
        assert!(has_data(&log, SyslogRFC::Rfc5424));
        log.insert(
            metadata_path!("vector", "source_type"),
            Value::Bytes(bytes::Bytes::from_static(b"syslog")),
        );
        assert!(has_data(&log, SyslogRFC::Rfc5424));
    }

    #[test]
    fn structured_data_escapes_only_reserved_value_characters() {
        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({"audit@32473": {"detail": "a\\b\"c]d", "text": "café"}}),
        );

        let output = run_encode(SyslogSerializerConfig::default(), Event::Log(log));
        let expected = r#"[audit@32473 detail="a\\b\"c\]d" text="café"] original message"#;
        assert!(output.ends_with(expected), "{output}");
    }

    #[test]
    fn test_structured_data_with_scalars() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({"simple_string": "hello", "simple_number": 42}),
        );

        let output = run_encode(config, Event::Log(log));
        assert!(output.contains(r#"[simple_number value="42"]"#));
        assert!(output.contains(r#"[simple_string value="hello"]"#));
    }

    #[test]
    fn test_structured_data_with_nested_objects() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "meta": {
                    "request": {
                        "id": "abc-123",
                        "method": "GET"
                    },
                    "user": "bob"
                }
            }),
        );

        let output = run_encode(config, Event::Log(log));
        assert!(output.contains(r#"[meta request.id="abc-123" request.method="GET" user="bob"]"#));
    }

    #[test]
    fn test_structured_data_with_arrays() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "data": {
                    "tags": ["tag1", "tag2", "tag3"]
                }
            }),
        );

        let output = run_encode(config, Event::Log(log));
        // Arrays should be JSON-encoded and escaped
        assert!(output.contains(r#"[data tags="[\"tag1\",\"tag2\",\"tag3\"\]"]"#));
    }

    #[test]
    fn test_structured_data_complex_nested() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "tracking": {
                    "session": {
                        "user": {
                            "id": "123",
                            "name": "alice"
                        },
                        "duration_ms": 5000
                    }
                }
            }),
        );

        let output = run_encode(config, Event::Log(log));
        assert!(output.contains(r#"session.duration_ms="5000""#));
        assert!(output.contains(r#"session.user.id="123""#));
        assert!(output.contains(r#"session.user.name="alice""#));
    }

    #[test]
    fn test_structured_data_sanitization() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "my id": {  // SD-ID with space - should be sanitized to my_id
                    "user=name": "alice",  // PARAM-NAME with = - should be sanitized to user_name
                    "foo]bar": "value1",   // PARAM-NAME with ] - should be sanitized to foo_bar
                    "has\"quote": "value2" // PARAM-NAME with " - should be sanitized to has_quote
                }
            }),
        );

        let output = run_encode(config, Event::Log(log));
        // All invalid characters should be replaced with _
        assert!(output.contains("[my_id"));
        assert!(output.contains(r#"foo_bar="value1""#));
        assert!(output.contains(r#"has_quote="value2""#));
        assert!(output.contains(r#"user_name="alice""#));
    }

    #[test]
    fn private_sd_ids_keep_the_enterprise_number() {
        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "app name@32473": {"id": "first"},
                "app_name@32473": {"id": "second"},
                "abcdefghijklmnopqrstuvwxyzXYZ@32473": {"id": "long"},
                "abcdefghijklmnopqrstuvwxyzZZZ@32473": {"id": "longer"}
            }),
        );

        let output = run_encode(SyslogSerializerConfig::default(), Event::Log(log));
        assert!(output.contains(r#"[app_name@32473 id="second"]"#));
        assert!(output.contains(r#"[app_name_1@32473 id="first"]"#));
        assert!(output.contains(r#"[abcdefghijklmnopqrstuvwxyz@32473 id="long"]"#));
        assert!(output.contains(r#"[abcdefghijklmnopqrstuvwx_1@32473 id="longer"]"#));
    }

    #[test]
    fn dotted_sd_ids_keep_all_sub_identifiers() {
        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "app name@32473.1": {"id": "first"},
                "app_name@32473.1": {"id": "second"},
                "abcdefghijklmnopqrstuvwxA@32473.1": {"id": "long"},
                "abcdefghijklmnopqrstuvwxB@32473.1": {"id": "longer"}
            }),
        );

        let output = run_encode(SyslogSerializerConfig::default(), Event::Log(log));
        assert!(output.contains(r#"[app_name@32473.1 id="second"]"#));
        assert!(output.contains(r#"[app_name_1@32473.1 id="first"]"#));
        assert!(output.contains(r#"[abcdefghijklmnopqrstuvwx@32473.1 id="long"]"#));
        assert!(output.contains(r#"[abcdefghijklmnopqrstuv_1@32473.1 id="longer"]"#));
    }

    #[test]
    fn literal_sd_ids_and_params_keep_their_original_values() {
        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "abcdefghijklmnopqrstuvwx+@32473.1": {"id": "shortened"},
                "abcdefghijklmnopqrstuvwx@32473.1": {"id": "literal"},
                "abcdefghijklmnopqrstuv_1@32473.1": {"id": "reserved"},
                "meta": {
                    "app name": "sanitized",
                    "app_name": "literal",
                    "user": {"id": "nested"},
                    "user.id": "flat"
                }
            }),
        );

        let output = run_encode(SyslogSerializerConfig::default(), Event::Log(log));
        assert!(output.contains(r#"[abcdefghijklmnopqrstuvwx@32473.1 id="literal"]"#));
        assert!(output.contains(r#"[abcdefghijklmnopqrstuv_1@32473.1 id="reserved"]"#));
        assert!(output.contains(r#"[abcdefghijklmnopqrstuv_2@32473.1 id="shortened"]"#));
        assert!(output.contains(r#"app_name="literal" app_name_1="sanitized""#));
        assert!(output.contains(r#"user.id="flat" user.id_1="nested""#));
    }

    #[test]
    fn dotted_sd_ids_with_one_byte_for_the_local_name() {
        let enterprise = "@32473.123456789.123456789.1234";
        let mut fields = SdFields::default();
        for i in 0..90 {
            fields.insert(format!("app{i}"), enterprise, i);
        }

        assert_eq!(fields.values.len(), 90);
        assert_eq!(fields.values[&format!("a{enterprise}")], 0);
        assert_eq!(fields.values[&format!("0{enterprise}")], 1);
        for name in fields.values.keys() {
            assert!(is_valid_sd_name(name));
            assert_eq!(name.len(), SD_NAME_MAX_LENGTH);
            assert!(name.ends_with(enterprise));
        }

        // No more legal local characters, or no room for one at all.
        fields.insert("app".to_owned(), enterprise, 90);
        fields.insert("app".to_owned(), &format!("{enterprise}5"), 91);
        assert_eq!(fields.values.len(), 90);
    }

    #[test]
    fn compact_sd_ids_start_at_zero_after_numeric_suffixes() {
        let enterprise = "@32473.123456789.123456789.123";
        let mut fields = SdFields::default();
        for i in 0..11 {
            fields.insert(format!("app{i}"), enterprise, i);
        }

        assert_eq!(fields.values[&format!("ap{enterprise}")], 0);
        assert_eq!(fields.values[&format!("_9{enterprise}")], 9);
        assert_eq!(fields.values[&format!("0{enterprise}")], 10);
    }

    #[test]
    fn colliding_names_resume_after_occupied_suffixes() {
        let mut fields = SdFields::default();
        fields.insert("app_1".to_owned(), "@32473", 0);
        for i in 1..=10_000 {
            fields.insert("app".to_owned(), "@32473", i);
        }

        assert_eq!(fields.values.len(), 10_001);
        assert_eq!(fields.values["app@32473"], 1);
        assert_eq!(fields.values["app_1@32473"], 0);
        assert_eq!(fields.values["app_2@32473"], 2);
        assert_eq!(fields.values["app_10000@32473"], 10_000);
    }

    #[test]
    fn long_names_share_counters_by_visible_prefix() {
        const ALPHABET: &[u8] =
            b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ!#$%&()*+-";
        let prefix = "x".repeat(30);
        let mut fields = SdFields::default();
        for i in 0..5_000 {
            let a = char::from(ALPHABET[i / ALPHABET.len()]);
            let b = char::from(ALPHABET[i % ALPHABET.len()]);
            let name = format!("{prefix}{a}{b}");
            fields.insert(name.clone(), "", i);
            fields.insert(name, "", i);
        }

        assert_eq!(fields.values.len(), 10_000);
        // One shared cursor per suffix width, rather than one per input name.
        assert_eq!(fields.next_suffix.len(), 4);
        assert_eq!(fields.values[&format!("{prefix}_1")], 0);
        assert_eq!(fields.values[&format!("{}_5000", "x".repeat(27))], 4_999);
    }

    #[test]
    fn suffixes_share_a_sequence_when_their_prefixes_converge() {
        let prefix = "x".repeat(29);
        let mut fields = SdFields::default();
        fields.insert(format!("{prefix}_10"), "", "literal");
        for leaf in ["a", "b"] {
            for _ in 0..11 {
                fields.insert(format!("{prefix}{leaf}yz"), "", leaf);
            }
        }

        // Each stem can use _1 through _9. At two digits the distinguishing
        // character no longer fits, and _10 belongs to the literal field.
        assert_eq!(fields.values.len(), 23);
        assert_eq!(fields.values[&format!("{prefix}a_9")], "a");
        assert_eq!(fields.values[&format!("{prefix}b_9")], "b");
        assert_eq!(fields.values[&format!("{prefix}_10")], "literal");
        assert_eq!(fields.values[&format!("{prefix}_11")], "a");
        assert_eq!(fields.values[&format!("{prefix}_12")], "b");
    }

    #[test]
    fn empty_object_keys_preserve_children_and_share_parameter_counters() {
        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "meta": {
                    "": {"request_id": "abc"},
                    "request_id": "def",
                    "nested": {"": {"": {"key": "value"}}}
                },
                "other": {"request_id": "ghi"}
            }),
        );

        let output = run_encode(SyslogSerializerConfig::default(), Event::Log(log));
        assert!(output.contains(r#"nested.key="value""#));
        assert!(output.contains(r#"request_id="def""#));
        assert!(output.contains(r#"request_id_1="abc""#));
        assert!(output.contains(r#"[other request_id="ghi"]"#));
    }

    #[test]
    fn test_structured_data_sd_id_length_limit() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {
                    "key": "value"
                }
            }),
        );

        let output = run_encode(config, Event::Log(log));
        let expected_id = "a".repeat(32);
        assert!(output.contains(&format!("[{expected_id}")));
        assert!(!output.contains(&format!("[{}", "a".repeat(50))));
    }

    #[test]
    fn test_structured_data_param_name_length_limit_and_collision() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "metrics": {
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": "first",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab": "second",
                }
            }),
        );

        let output = run_encode(config, Event::Log(log));
        let truncated_key = "a".repeat(32);
        let deduped_key = format!("{}_1", "a".repeat(30));
        assert!(output.contains(&format!(r#"{truncated_key}="first""#)));
        assert!(output.contains(&format!(r#"{deduped_key}="second""#)));
        assert!(!output.contains(&"a".repeat(50)));
    }

    #[test]
    fn test_structured_data_long_prefix_preserves_leaf_names() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        // A nested prefix at the 32-char PARAM-NAME limit: the prefix is
        // truncated instead of the leaf, so sibling keys stay distinguishable.
        let long_prefix = "a".repeat(32);
        let leaf: ObjectMap = [("x".into(), Value::from(1)), ("y".into(), Value::from(2))]
            .into_iter()
            .collect();
        let nested: ObjectMap = [(long_prefix.into(), Value::Object(leaf))]
            .into_iter()
            .collect();
        let sd: ObjectMap = [("el".into(), Value::Object(nested))].into_iter().collect();

        let mut log = create_simple_log();
        log.insert(event_path!("structured_data"), Value::Object(sd));

        let output = run_encode(config, Event::Log(log));
        let truncated_prefix = "a".repeat(30);
        assert!(
            output.contains(&format!(r#"{truncated_prefix}.x="1""#)),
            "got: {output}"
        );
        assert!(
            output.contains(&format!(r#"{truncated_prefix}.y="2""#)),
            "got: {output}"
        );
    }

    #[test]
    fn test_structured_data_prefix_truncation_collision_deduped() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        // Two distinct prefixes that only differ past the truncation point
        // collide after joining; the dedup suffix must keep both params.
        let prefix_a = "a".repeat(32);
        let prefix_b = format!("{}b", "a".repeat(31));
        let leaf_a: ObjectMap = [("v".into(), Value::from(1))].into_iter().collect();
        let leaf_b: ObjectMap = [("v".into(), Value::from(2))].into_iter().collect();
        let nested: ObjectMap = [
            (prefix_a.into(), Value::Object(leaf_a)),
            (prefix_b.into(), Value::Object(leaf_b)),
        ]
        .into_iter()
        .collect();
        let sd: ObjectMap = [("el".into(), Value::Object(nested))].into_iter().collect();

        let mut log = create_simple_log();
        log.insert(event_path!("structured_data"), Value::Object(sd));

        let output = run_encode(config, Event::Log(log));
        let truncated = "a".repeat(30);
        assert!(
            output.contains(&format!(r#"{truncated}.v="1""#)),
            "got: {output}"
        );
        assert!(
            output.contains(&format!(r#"{truncated}_1="2""#)),
            "got: {output}"
        );
    }

    #[test]
    fn test_structured_data_empty_names_are_skipped() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        log.insert(
            event_path!("structured_data"),
            value!({
                "": {
                    "ignored": "value"
                },
                "valid": {
                    "": "also ignored",
                    "kept": "yes"
                }
            }),
        );

        let output = run_encode(config, Event::Log(log));
        assert!(output.contains(r#"[valid kept="yes"]"#));
        assert!(!output.contains("ignored"));
        assert!(!output.contains("also ignored"));
    }

    #[test]
    fn test_utf8_safe_truncation() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc5424"
            app_name = ".app"
            proc_id = ".proc"
            msg_id = ".msg"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        // Create fields with UTF-8 characters (emoji, Cyrillic, etc.) each emoji is 4 bytes
        log.insert(
            event_path!("app"),
            "app_😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
        );
        log.insert(
            event_path!("proc"),
            "процес_😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
        );
        log.insert(event_path!("msg"), "довге_повідомлення ");

        log.insert(
            event_path!("structured_data"),
            value!({
                "_😀_дуже_довге_значення_більше_тридцати_двух_символів": {
                    "_😀_": "value"
                }
            }),
        );
        let output = run_encode(config, Event::Log(log));
        assert!(output.starts_with("<14>1"));
        assert!(output.contains("app_"));

        let expected_sd_id: String = "_".repeat(32);
        assert!(output.contains(&format!("[{expected_sd_id}")));
    }

    #[test]
    fn test_rfc3164_ascii_sanitization() {
        let config = toml::from_str::<SyslogSerializerConfig>(
            r#"
            [syslog]
            rfc = "rfc3164"
            app_name = ".app"
            proc_id = ".proc"
        "#,
        )
        .unwrap();

        let mut log = create_simple_log();
        // Use non-ASCII characters in app_name and proc_id
        log.insert(event_path!("app"), "my_app_😀_тест");
        log.insert(event_path!("proc"), "процес_123");

        let output = run_encode(config, Event::Log(log));

        assert!(output.starts_with("<14>"));
        assert!(output.contains("my_app_____"));
        assert!(output.contains("[_______123]:"));

        assert!(!output.contains("😀"));
        assert!(!output.contains("тест"));
        assert!(!output.contains("процес"));
    }
}
