use std::{fmt, str::FromStr};

use chrono::{
    DateTime, Local, Utc,
    format::{Item, StrftimeItems},
};
use tracing_subscriber::fmt::{
    format::Writer,
    time::{FormatTime, SystemTime},
};
use vector_lib::TimeZone;

pub(crate) fn parse_timezone(value: &str) -> Result<TimeZone, &'static str> {
    TimeZone::parse(value)
        .filter(|_| !value.is_empty())
        .ok_or("expected local, UTC or an IANA timezone name")
}

#[derive(Clone, Debug)]
pub struct LogTimeFormat(Vec<Item<'static>>);

impl FromStr for LogTimeFormat {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let items = StrftimeItems::new(value)
            .parse_to_owned()
            .map_err(|_| "invalid strftime format")?;
        // Some valid parsing directives (e.g. %#z) cannot be printed. Propagate
        // fmt::Error here instead of panicking in Display::to_string later.
        let mut sample = String::new();
        DateTime::<Utc>::UNIX_EPOCH
            .format_with_items(items.iter())
            .write_to(&mut sample)
            .map_err(|_| "unsupported strftime output directive")?;
        if sample.is_empty() || sample.chars().any(char::is_control) {
            return Err("expected a non-empty timestamp without control characters");
        }
        Ok(Self(items))
    }
}

#[derive(Default)]
pub(crate) enum LogTimer {
    #[default]
    System,
    Custom(TimeZone, LogTimeFormat),
}

impl LogTimer {
    pub(crate) fn new(zone: Option<TimeZone>, format: Option<LogTimeFormat>) -> Self {
        if zone.is_none() && format.is_none() {
            return Self::System;
        }
        Self::Custom(
            zone.unwrap_or(TimeZone::Named(chrono_tz::UTC)),
            format.unwrap_or_else(|| {
                "%Y-%m-%dT%H:%M:%S%.6f%:z"
                    .parse()
                    .expect("valid log format")
            }),
        )
    }

    fn write_at(
        &self,
        writer: &mut Writer<'_>,
        now: impl FnOnce() -> DateTime<Utc>,
    ) -> fmt::Result {
        let Self::Custom(zone, format) = self else {
            return SystemTime.format_time(writer);
        };
        let now = now();
        match zone {
            TimeZone::Local => now
                .with_timezone(&Local)
                .format_with_items(format.0.iter())
                .write_to(writer),
            TimeZone::Named(tz) => now
                .with_timezone(tz)
                .format_with_items(format.0.iter())
                .write_to(writer),
        }
    }
}

impl FormatTime for LogTimer {
    fn format_time(&self, writer: &mut Writer<'_>) -> fmt::Result {
        self.write_at(writer, Utc::now)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use clap::Parser;
    use tracing_subscriber::fmt::MakeWriter;

    use super::*;
    use crate::cli::Opts;

    fn render(timer: &LogTimer, instant: &str) -> String {
        let mut output = String::new();
        timer
            .write_at(&mut Writer::new(&mut output), || instant.parse().unwrap())
            .unwrap();
        output
    }

    #[test]
    fn log_time_options() {
        let opts = Opts::try_parse_from([
            "vector",
            "--log-timezone",
            "Asia/Shanghai",
            "--log-time-format",
            "%F %T%.6f %Z",
        ])
        .unwrap();
        let timer = LogTimer::new(opts.root.log_timezone, opts.root.log_time_format);
        assert_eq!(
            render(&timer, "2025-12-02T09:15:18.158836Z"),
            "2025-12-02 17:15:18.158836 CST"
        );
        for zone in ["UTC", "local"] {
            assert!(Opts::try_parse_from(["vector", "--log-timezone", zone]).is_ok());
        }
        assert!(Opts::try_parse_from(["vector", "--log-timezone", "Mars/Olympus"]).is_err());
        for format in ["%", "%Q", "%#z", "%F%n%T", "%F\r%T", ""] {
            assert!(Opts::try_parse_from(["vector", "--log-time-format", format]).is_err());
        }
    }

    #[test]
    fn log_time_defaults_and_dst() {
        assert!(matches!(LogTimer::new(None, None), LogTimer::System));
        let utc = LogTimer::new(None, Some("%F %T %Z".parse().unwrap()));
        let before = "2025-03-09T06:59:59Z";
        assert_eq!(render(&utc, before), "2025-03-09 06:59:59 UTC");
        let eastern = LogTimer::new(Some(parse_timezone("America/New_York").unwrap()), None);
        assert_eq!(render(&eastern, before), "2025-03-09T01:59:59.000000-05:00");
        assert_eq!(
            render(&eastern, "2025-03-09T07:00:00Z"),
            "2025-03-09T03:00:00.000000-04:00"
        );
    }

    #[test]
    fn log_time_console_rendering() {
        static OUTPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        let writer = || OUTPUT.make_writer();
        let timer = || LogTimer::new(None, Some(r#""%Z"\clock"#.parse().unwrap()));
        let expected = r#""UTC"\clock"#;
        let log = || tracing::info!("startup");
        let text = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_timer(timer())
            .with_writer(writer)
            .finish();
        tracing::subscriber::with_default(text, log);
        let bytes = std::mem::take(&mut *OUTPUT.lock().unwrap());
        assert!(std::str::from_utf8(&bytes).unwrap().starts_with(expected));

        let json = tracing_subscriber::fmt()
            .json()
            .flatten_event(true)
            .with_timer(timer())
            .with_writer(writer)
            .finish();
        tracing::subscriber::with_default(json, log);
        let bytes = OUTPUT.lock().unwrap();
        let line = bytes.strip_suffix(b"\n").unwrap();
        assert!(!line.contains(&b'\n'));
        let event: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(event["timestamp"], expected);
    }
}
