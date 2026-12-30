use super::{
    EventRef, FixedOffset, Hash, Item, Metric, RE, StrftimeItems, TemplateParseError, Utc, Value,
    log_schema, parse_target_path,
};

/// One part of the template string after parsing.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Part {
    /// A literal piece of text to be copied verbatim into the output.
    Literal(String),
    /// A literal piece of text containing a time format string.
    Strftime(ParsedStrftime),
    /// A reference to the source event, to be copied from the relevant field or tag.
    Reference(String),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum TemplateMode {
    #[default]
    Standard,
    Uri,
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
                Item::Numeric(_, _) | Item::Fixed(_) => 2,
            })
            .sum()
    }
}

fn parse_literal_with_mode(src: &str, mode: TemplateMode) -> Result<Part, TemplateParseError> {
    let escaped;
    let fmt = match mode {
        TemplateMode::Standard => src,
        TemplateMode::Uri => {
            escaped = escape_uri_percent_encoding(src);
            &escaped
        }
    };

    let parsed = ParsedStrftime::parse(fmt)?;

    Ok(if parsed.is_dynamic() {
        Part::Strftime(parsed)
    } else {
        // URI parsing doubles percent signs so Chrono treats encoded bytes
        // and escaped percents as literals. For a static segment there is no
        // formatting step at render time, so store the normalized literal
        // rather than the original source.
        Part::Literal(match mode {
            TemplateMode::Standard => src.to_owned(),
            TemplateMode::Uri => fmt.replace("%%", "%"),
        })
    })
}

fn is_chrono_directive(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    match chars.peek().copied() {
        Some('.' | ':' | '#') => {
            chars.next();
            matches!(chars.next(), Some('f' | 'z'))
        }
        Some(
            '%' | 'a' | 'A' | 'b' | 'B' | 'c' | 'd' | 'D' | 'e' | 'F' | 'f' | 'G' | 'g' | 'H' | 'I'
            | 'j' | 'k' | 'l' | 'M' | 'm' | 'n' | 'p' | 'P' | 'r' | 'R' | 'S' | 's' | 't' | 'T'
            | 'u' | 'U' | 'V' | 'w' | 'W' | 'x' | 'X' | 'Y' | 'y' | 'Z' | 'z',
        ) => true,
        _ => false,
    }
}

fn is_fractional_second_directive(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    matches!(
        (chars.next(), chars.next()),
        (Some('3' | '6' | '9'), Some('f'))
    )
}

fn count_consecutive_uri_percent_encoded_bytes(
    chars: &std::iter::Peekable<std::str::Chars<'_>>,
) -> usize {
    let mut lookahead = chars.clone();
    let mut count = 0;

    loop {
        let (Some(first), Some(second)) = (lookahead.next(), lookahead.next()) else {
            break;
        };

        if !first.is_ascii_hexdigit() || !second.is_ascii_hexdigit() {
            break;
        }

        count += 1;

        if lookahead.next_if_eq(&'%').is_none() {
            break;
        }
    }

    count
}

fn escape_uri_percent_encoding(src: &str) -> String {
    let mut output = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '%' {
            output.push(ch);
            continue;
        }

        let mut lookahead = chars.clone();

        // Preserve escaped percent signs, e.g. %%20.
        if lookahead.peek() == Some(&'%') {
            output.push_str("%%");
            chars.next();
            continue;
        }

        // A single %3f, %6f, or %9f is a Chrono fractional-second
        // directive. When it is part of a consecutive run of percent-encoded
        // bytes, treat it as URI data instead (for example, %C3%9F).
        let encoded_byte_count = count_consecutive_uri_percent_encoded_bytes(&chars);
        if encoded_byte_count == 1 {
            let mut lookahead = chars.clone();
            if is_fractional_second_directive(&mut lookahead) {
                output.push('%');
                continue;
            }
        }

        // Preserve complete URI percent-encoded bytes before checking
        // other Chrono directives, e.g. %C3%A9, %C3%9F, and %A9.
        if encoded_byte_count > 0 {
            for index in 0..encoded_byte_count {
                if index > 0 {
                    chars.next();
                }
                let first = chars.next().expect("encoded byte has two digits");
                let second = chars.next().expect("encoded byte has two digits");
                output.push_str("%%");
                output.push(first);
                output.push(second);
            }
            continue;
        }

        // Keep other valid Chrono directives unchanged.
        let mut lookahead = chars.clone();
        if is_chrono_directive(&mut lookahead) {
            output.push('%');
            continue;
        }

        output.push('%');
    }

    output
}

// Pre-parse the template string into a series of parts to be filled in at render time.
pub(super) fn parse_template(src: &str) -> Result<Vec<Part>, TemplateParseError> {
    parse_template_with_mode(src, TemplateMode::Standard)
}

pub(super) fn parse_uri_template(src: &str) -> Result<Vec<Part>, TemplateParseError> {
    parse_template_with_mode(src, TemplateMode::Uri)
}

fn parse_template_with_mode(
    src: &str,
    mode: TemplateMode,
) -> Result<Vec<Part>, TemplateParseError> {
    let mut last_end = 0;
    let mut parts = Vec::new();

    for cap in RE.captures_iter(src) {
        let all = cap.get(0).expect("Capture 0 is always defined");

        if all.start() > last_end {
            #[expect(
                clippy::string_slice,
                reason = "indices come from regex match positions, always char boundaries"
            )]
            parts.push(parse_literal_with_mode(&src[last_end..all.start()], mode)?);
        }

        let path = cap[1].trim().to_owned();

        // This checks the syntax, but doesn't yet store it for use later.
        // See: https://github.com/vectordotdev/vector/issues/14864
        if parse_target_path(&path).is_err() {
            return Err(TemplateParseError::InvalidPathSyntax { path });
        }

        parts.push(Part::Reference(path));
        last_end = all.end();
    }

    if src.len() > last_end {
        #[expect(
            clippy::string_slice,
            reason = "last_end comes from a regex match end position, always a char boundary"
        )]
        parts.push(parse_literal_with_mode(&src[last_end..], mode)?);
    }

    Ok(parts)
}

pub(super) fn validate_uri_static_segments(src: &str) -> bool {
    let mut last_end = 0;

    for cap in RE.captures_iter(src) {
        let matched = cap.get(0).expect("Capture 0 is always defined");

        let Some(segment) = src.get(last_end..matched.start()) else {
            return false;
        };

        if contains_unsafe_uri_sequence(segment) {
            return false;
        }

        last_end = matched.end();
    }

    let Some(remaining) = src.get(last_end..) else {
        return false;
    };

    !contains_unsafe_uri_sequence(remaining)
}

fn contains_unsafe_uri_sequence(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();

    lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%25")
        || segment.contains('\\')
}

pub(super) fn render_metric_field<'a>(key: &str, metric: &'a Metric) -> Option<&'a str> {
    match key {
        "name" => Some(metric.name()),
        "namespace" => metric.namespace(),
        _ if let Some(tag_key) = key.strip_prefix("tags.") => {
            metric.tags().and_then(|tags| tags.get(tag_key))
        }
        _ => None,
    }
}

pub(super) fn render_timestamp(
    items: &ParsedStrftime,
    event: EventRef<'_>,
    tz_offset: Option<FixedOffset>,
) -> String {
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
        Some(offset) => timestamp
            .with_timezone(&offset)
            .format_with_items(items.as_items())
            .to_string(),
        None => timestamp
            .with_timezone(&chrono::Utc)
            .format_with_items(items.as_items())
            .to_string(),
    }
}
