#[cfg(feature = "sources-utils-net-tcp")]
mod tcp;
#[cfg(feature = "sources-utils-net-udp")]
mod udp;

use std::{fmt, net::SocketAddr};

use snafu::Snafu;
use vector_lib::configurable::configurable_component;

#[cfg(feature = "sources-utils-net-tcp")]
pub use self::tcp::{
    MAX_IN_FLIGHT_EVENTS_TARGET, TcpNullAcker, TcpSource, TcpSourceAck, TcpSourceAcker,
    build_tls_client_metadata, request_limiter::RequestLimiter, try_bind_tcp_listener,
};
#[cfg(feature = "sources-utils-net-udp")]
pub use self::udp::try_bind_udp_socket;
use crate::config::{Protocol, Resource};

#[derive(Clone, Debug, Eq, PartialEq, Snafu)]
pub enum SocketListenAddrParseError {
    #[snafu(display("Unable to parse as socket address"))]
    SocketAddrParse,
    #[snafu(display("# after \"systemd\" must be a valid integer"))]
    UsizeParse,
    #[snafu(display("Systemd indices start from 1, found 0"))]
    OneBased,
    // last case evaluated must explain all valid formats accepted
    #[snafu(display("Must be a valid IPv4/IPv6 address with port, or start with \"systemd\""))]
    UnableToParse,
}

/// The socket address to listen for connections on, or `systemd{#N}` to use the Nth socket passed by
/// systemd socket activation.
///
/// If a socket address is used, it _must_ include a port.
//
// `SocketListenAddr` is valid for any socket based source, such as `fluent` and `logstash`.
//  Socket activation is just a way for the program to get a socket for listening on.
//  Systemd can open the port, if it is a privileged number. That way the program does not
//  need to worry about dropping ports.
//  This is particularly common in non-containerized environments.
#[configurable_component]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[serde(untagged)]
#[serde(try_from = "String", into = "String")]
#[configurable(metadata(docs::examples = "0.0.0.0:9000"))]
#[configurable(metadata(docs::examples = "systemd"))]
#[configurable(metadata(docs::examples = "systemd#3"))]
pub enum SocketListenAddr {
    /// An IPv4/IPv6 address and port.
    SocketAddr(SocketAddr),

    /// A file descriptor identifier that is given from, and managed by, the socket activation feature of `systemd`.
    SystemdFd(usize),
}

impl SocketListenAddr {
    const fn as_resource(self, protocol: Protocol) -> Resource {
        match self {
            Self::SocketAddr(addr) => match protocol {
                Protocol::Tcp => Resource::tcp(addr),
                Protocol::Udp => Resource::udp(addr),
            },
            Self::SystemdFd(fd_offset) => Resource::SystemFdOffset(fd_offset),
        }
    }

    /// Gets this listen address as a `Resource`, specifically for TCP.
    #[cfg(feature = "sources-utils-net-tcp")]
    #[must_use]
    pub const fn as_tcp_resource(self) -> Resource {
        self.as_resource(Protocol::Tcp)
    }

    /// Gets this listen address as a `Resource`, specifically for UDP.
    #[cfg(feature = "sources-utils-net-udp")]
    #[must_use]
    pub const fn as_udp_resource(self) -> Resource {
        self.as_resource(Protocol::Udp)
    }
}

impl fmt::Display for SocketListenAddr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::SocketAddr(addr) => addr.fmt(f),
            Self::SystemdFd(offset) => write!(f, "systemd socket #{offset}"),
        }
    }
}

impl From<SocketAddr> for SocketListenAddr {
    fn from(addr: SocketAddr) -> Self {
        Self::SocketAddr(addr)
    }
}

impl From<usize> for SocketListenAddr {
    fn from(fd: usize) -> Self {
        Self::SystemdFd(fd)
    }
}

impl TryFrom<String> for SocketListenAddr {
    type Error = SocketListenAddrParseError;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        // first attempt to parse the string into a SocketAddr directly
        if let Ok(socket_addr) = input.parse::<SocketAddr>() {
            Ok(socket_addr.into())
        } else {
            let fd: usize = match input.as_str() {
                "systemd" => Ok(0),
                s if let Some(rest) = s.strip_prefix("systemd#") => rest
                    .parse::<usize>()
                    .map_err(|_| Self::Error::UsizeParse)?
                    .checked_sub(1)
                    .ok_or(Self::Error::OneBased),

                // otherwise fail
                _ => Err(Self::Error::UnableToParse),
            }?;

            Ok(fd.into())
        }
    }
}

impl From<SocketListenAddr> for String {
    fn from(addr: SocketListenAddr) -> String {
        match addr {
            SocketListenAddr::SocketAddr(addr) => addr.to_string(),
            SocketListenAddr::SystemdFd(fd) => {
                if fd == 0 {
                    "systemd".to_owned()
                } else {
                    format!("systemd#{fd}")
                }
            }
        }
    }
}

#[cfg(any(feature = "sources-utils-net-tcp", feature = "sources-utils-net-udp"))]
pub(crate) fn shared_listenfd() -> &'static std::sync::Mutex<listenfd::ListenFd> {
    static LISTENFD: std::sync::OnceLock<std::sync::Mutex<listenfd::ListenFd>> =
        std::sync::OnceLock::new();
    LISTENFD.get_or_init(|| std::sync::Mutex::new(listenfd::ListenFd::from_env()))
}

#[cfg(test)]
mod test {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    use serde::Deserialize;

    use super::SocketListenAddr;

    #[derive(Debug, Deserialize)]
    struct Config {
        addr: SocketListenAddr,
    }

    #[test]
    fn parse_socket_listen_addr_success() {
        let test: Config = serde_yaml::from_str(r#"addr: "127.1.2.3:1234""#).unwrap();
        assert_eq!(
            test.addr,
            SocketListenAddr::SocketAddr(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(127, 1, 2, 3),
                1234,
            )))
        );
        let test: Config = serde_yaml::from_str(r#"addr: "systemd""#).unwrap();
        assert_eq!(test.addr, SocketListenAddr::SystemdFd(0));
        let test: Config = serde_yaml::from_str(r#"addr: "systemd#3""#).unwrap();
        assert_eq!(test.addr, SocketListenAddr::SystemdFd(2));
    }

    #[test]
    fn parse_socket_listen_addr_fail() {
        // no port specified
        let test: Result<Config, serde_yaml::Error> = serde_yaml::from_str(r#"addr: "127.1.2.3""#);
        assert!(test.is_err());

        // systemd fd indexing should be one based not zero.
        // the user should leave off the {#N} to get the fd 0.
        let test: Result<Config, serde_yaml::Error> = serde_yaml::from_str(r#"addr: "systemd#0""#);
        assert!(test.is_err());

        // typo
        let test: Result<Config, serde_yaml::Error> = serde_yaml::from_str(r#"addr: "system""#);
        assert!(test.is_err());
    }

    #[cfg(all(
        unix,
        feature = "sources-utils-net-tcp",
        feature = "sources-utils-net-udp"
    ))]
    #[tokio::test]
    async fn fixed_socket_binds_do_not_consume_systemd_env() {
        use std::{
            net::{IpAddr, Ipv4Addr},
            process::Command,
        };
        use vector_lib::tls::MaybeTlsSettings;

        use super::{try_bind_tcp_listener, try_bind_udp_socket};

        const SUBPROCESS_ENV: &str = "VECTOR_TEST_SYSTEMD_LISTENFD_SUBPROCESS";

        if std::env::var_os(SUBPROCESS_ENV).is_none() {
            let exe = std::env::current_exe().expect("failed to locate test binary");
            let output = Command::new("/bin/sh")
                .arg("-c")
                .arg(r#"export LISTEN_PID=$$ LISTEN_FDS=2; exec "$@""#)
                .arg("sh")
                .arg(exe)
                .arg("--exact")
                .arg("sources::util::net::test::fixed_socket_binds_do_not_consume_systemd_env")
                .arg("--nocapture")
                .env(SUBPROCESS_ENV, "1")
                .output()
                .expect("failed to spawn isolated test subprocess");

            assert!(
                output.status.success(),
                "subprocess failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let expected_pid = std::process::id().to_string();
        assert_eq!(
            std::env::var("LISTEN_PID").ok().as_deref(),
            Some(expected_pid.as_str())
        );
        assert_eq!(std::env::var("LISTEN_FDS").ok().as_deref(), Some("2"));

        let addr =
            SocketListenAddr::SocketAddr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));

        if let Err(error) =
            try_bind_tcp_listener(addr, &MaybeTlsSettings::Raw(()), None, None).await
        {
            panic!("TCP bind failed: {error}");
        }
        if let Err(error) = try_bind_udp_socket(addr).await {
            panic!("UDP bind failed: {error}");
        }

        assert_eq!(
            std::env::var("LISTEN_PID").ok().as_deref(),
            Some(expected_pid.as_str())
        );
        assert_eq!(std::env::var("LISTEN_FDS").ok().as_deref(), Some("2"));
    }
}
