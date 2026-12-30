use std::fmt::Write as _;

use super::{
    EventRef, FixedOffset, Hash, Item, Metric, OwnedTargetPath, RE, StrftimeItems,
    TemplateParseError, TemplateRenderingError, Utc, Value, log_schema, parse_target_path,
};

/// Pre-classified metric field selector, avoiding string comparisons and
/// `strip_prefix("tags.")` on every rendered event.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum MetricFieldKey {
    Name,
    Namespace,
    Tag(Box<str>),
    Other,
}

impl MetricFieldKey {
    fn from_key(key: &str) -> Self {
        match key {
            "name" => Self::Name,
            "namespace" => Self::Namespace,
            _ => match key.strip_prefix("tags.") {
                Some(tag) => Self::Tag(tag.into()),
                None => Self::Other,
            },
        }
    }

    #[inline]
    fn lookup<'a>(&self, metric: &'a Metric) -> Option<&'a str> {
        match self {
            Self::Name => Some(metric.name()),
            Self::Namespace => metric.namespace(),
            Self::Tag(tag_key) => metric.tags().and_then(|tags| tags.get(tag_key)),
            Self::Other => None,
        }
    }
}

/// A compiled event field reference storing its pre-parsed target path and
/// pre-classified metric selector alongside the raw key for error reporting
/// and inspection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct FieldRef {
    pub(super) key: Box<str>,
    pub(super) target_path: OwnedTargetPath,
    pub(super) metric_key: MetricFieldKey,
}

/// One part of the template string after parsing.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Part {
    /// A literal piece of text to be copied verbatim into the output.
    Literal(Box<str>),
    /// A literal piece of text containing a time format string.
    Strftime(ParsedStrftime),
    /// A reference to the source event, to be copied from the relevant field or tag.
    Reference(FieldRef),
}

// Wrap the parsed time formatter in order to provide `impl Hash` and some convenience functions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct ParsedStrftime(Box<[Item<'static>]>);

impl ParsedStrftime {
    fn parse(fmt: &str) -> Result<Self, TemplateParseError> {
        Ok(Self(
            StrftimeItems::new(fmt)
                .map(|item| match item {
                    // Box the references so they outlive the reference
                    Item::Space(space) => Item::OwnedSpace(space.into()),
                    Item::Literal(lit) => Item::OwnedLiteral(lit.into()),
                    // And copy all the others
                    Item::Fixed(f) => Item::Fixed(f),
                    Item::Numeric(num, pad) => Item::Numeric(num, pad),
                    Item::Error => Item::Error,
                    Item::OwnedSpace(space) => Item::OwnedSpace(space),
                    Item::OwnedLiteral(lit) => Item::OwnedLiteral(lit),
                })
                .map(|item| {
                    matches!(item, Item::Error)
                        .then(|| Err(TemplateParseError::StrftimeError))
                        .unwrap_or(Ok(item))
                })
                .collect::<Result<Vec<_>, _>>()?
                .into(),
        ))
    }

    fn is_dynamic(&self) -> bool {
        self.0.iter().any(|item| match item {
            Item::Fixed(_) | Item::Numeric(_, _) => true,
            Item::Error
            | Item::Space(_)
            | Item::OwnedSpace(_)
            | Item::Literal(_)
            | Item::OwnedLiteral(_) => false,
        })
    }

    fn as_items(&self) -> impl Iterator<Item = &Item<'static>> + Clone {
        self.0.iter()
    }

    pub(super) fn reserve_size(&self) -> usize {
        self.0
            .iter()
            .map(|item| match item {
                Item::Literal(lit) => lit.len(),
                Item::OwnedLiteral(lit) => lit.len(),
                Item::Space(space) => space.len(),
                Item::OwnedSpace(space) => space.len(),
                Item::Error => 0,
                Item::Numeric(_, _) | Item::Fixed(_) => 4,
            })
            .sum()
    }
}

pub(super) fn parse_literal(src: &str) -> Result<Part, TemplateParseError> {
    let parsed = ParsedStrftime::parse(src)?;
    Ok(if parsed.is_dynamic() {
        Part::Strftime(parsed)
    } else {
        Part::Literal(src.into())
    })
}

// Pre-parse the template string into a series of parts to be filled in at render time.
pub(super) fn parse_template(src: &str) -> Result<Vec<Part>, TemplateParseError> {
    let mut last_end = 0;
    let mut parts = Vec::new();
    for cap in RE.captures_iter(src) {
        let all = cap.get(0).expect("Capture 0 is always defined");
        if all.start() > last_end {
            #[expect(
                clippy::string_slice,
                reason = "indices come from regex match positions, always char boundaries"
            )]
            parts.push(parse_literal(&src[last_end..all.start()])?);
        }

        let path = cap[1].trim();
        let target_path =
            parse_target_path(path).map_err(|_| TemplateParseError::InvalidPathSyntax {
                path: path.to_owned(),
            })?;
        let metric_key = MetricFieldKey::from_key(path);

        parts.push(Part::Reference(FieldRef {
            key: path.into(),
            target_path,
            metric_key,
        }));
        last_end = all.end();
    }
    if src.len() > last_end {
        #[expect(
            clippy::string_slice,
            reason = "last_end comes from a regex match end position, always a char boundary"
        )]
        parts.push(parse_literal(&src[last_end..])?);
    }

    Ok(parts)
}

/// Write a `Value` directly into `out`, avoiding temporary `String` allocations
/// for scalar values (`Integer`, `Float`, `Boolean`, `Null`, `Regex`, valid UTF-8 `Bytes`/`String`).
#[inline]
fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::Bytes(_) | Value::String(_) => {
            if let Some(s) = value.to_str_lossy() {
                out.push_str(&s);
            }
        }
        Value::Regex(regex) => out.push_str(regex.as_str()),
        Value::Integer(num) => {
            write!(out, "{num}").expect("writing to String is infallible");
        }
        Value::Float(num) => {
            write!(out, "{num}").expect("writing to String is infallible");
        }
        Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Null => out.push_str("<null>"),
        Value::Timestamp(_) | Value::Object(_) | Value::Array(_) => {
            out.push_str(&value.to_string_lossy());
        }
    }
}

/// Format an event timestamp directly into `out` without allocating an intermediate `String`.
#[inline]
fn write_timestamp(
    out: &mut String,
    items: &ParsedStrftime,
    event: EventRef<'_>,
    tz_offset: Option<FixedOffset>,
) {
    let timestamp = match event {
        EventRef::Log(log) => log.get_timestamp().and_then(Value::as_timestamp).copied(),
        EventRef::Metric(metric) => metric.timestamp(),
        EventRef::Trace(trace) => {
            log_schema()
                .timestamp_key_target_path()
                .and_then(|timestamp_key| {
                    trace
                        .get(timestamp_key)
                        .and_then(Value::as_timestamp)
                        .copied()
                })
        }
    }
    .unwrap_or_else(Utc::now);

    match tz_offset {
        Some(offset) => {
            write!(
                out,
                "{}",
                timestamp
                    .with_timezone(&offset)
                    .format_with_items(items.as_items())
            )
            .expect("formatting strftime items into String should not fail");
        }
        None => {
            write!(
                out,
                "{}",
                timestamp
                    .with_timezone(&Utc)
                    .format_with_items(items.as_items())
            )
            .expect("formatting strftime items into String should not fail");
        }
    }
}

/// Render pre-parsed template parts into a single `String`.
pub(super) fn render_parts(
    parts: &[Part],
    reserve_size: usize,
    tz_offset: Option<FixedOffset>,
    event: EventRef<'_>,
) -> Result<String, TemplateRenderingError> {
    let mut missing_keys = Vec::new();
    let mut out = String::with_capacity(reserve_size);
    for part in parts {
        match part {
            Part::Literal(lit) => out.push_str(lit),
            Part::Strftime(items) => {
                write_timestamp(&mut out, items, event, tz_offset);
            }
            Part::Reference(field) => match event {
                EventRef::Log(log) => match log.get(&field.target_path) {
                    Some(v) => write_value(&mut out, v),
                    None => missing_keys.push(field.key.as_ref().to_owned()),
                },
                EventRef::Metric(metric) => match field.metric_key.lookup(metric) {
                    Some(s) => out.push_str(s),
                    None => missing_keys.push(field.key.as_ref().to_owned()),
                },
                EventRef::Trace(trace) => match trace.get(&field.target_path) {
                    Some(v) => write_value(&mut out, v),
                    None => missing_keys.push(field.key.as_ref().to_owned()),
                },
            },
        }
    }
    if missing_keys.is_empty() {
        Ok(out)
    } else {
        Err(TemplateRenderingError::MissingKeys { missing_keys })
    }
}
