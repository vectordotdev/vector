//! The `logstash` sink delivers log events to Logstash Beats inputs over Lumberjack v2.

mod compression;
mod config;
mod protocol;
mod service;
mod sink;

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "logstash-integration-tests"))]
mod integration_tests;

use snafu::Snafu;

pub use config::LogstashConfig;

use crate::{dns::DnsError, tls::TlsError};

#[derive(Debug, Snafu)]
enum LogstashSinkError {
    #[snafu(display("Unable to resolve DNS: {}", source))]
    Dns { source: DnsError },

    #[snafu(display("No addresses returned."))]
    NoAddresses,

    #[snafu(display("Connect error: {}", source))]
    Connect { source: TlsError },

    #[snafu(display("Timed out connecting to the receiver."))]
    ConnectTimeout,

    #[snafu(display("Failed to send window: {}", source))]
    Send { source: std::io::Error },

    #[snafu(display("Timed out sending window."))]
    SendTimeout,

    #[snafu(display("No ACK received within `ack_timeout_secs`."))]
    AckTimeout,

    #[snafu(display("Connection closed before the window was acknowledged."))]
    ConnectionClosed,

    #[snafu(display("Failed to read ACK: {}", source))]
    ReadAck { source: protocol::AckDecodeError },

    #[snafu(display(
        "ACK for sequence number {} is outside the pending window ending at {}.",
        seq,
        last_seq
    ))]
    UnexpectedAck { seq: u32, last_seq: u32 },
}
