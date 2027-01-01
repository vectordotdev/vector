#![allow(missing_docs)]
use std::{
    net::{IpAddr, Ipv4Addr, ToSocketAddrs},
    sync::OnceLock,
};

use hickory_resolver::TokioResolver;
use snafu::ResultExt;
use tokio::task::spawn_blocking;

/// Resolved addresses for a name.
pub struct LookupIp(std::vec::IntoIter<IpAddr>);

#[derive(Debug, Clone, Copy)]
pub(super) struct Resolver;

/// Process-wide caching resolver, shared by every sink/connection.
///
/// `None` means caching is disabled (via `VECTOR_DNS_CACHE`) or the system
/// resolver configuration could not be read; in that case every lookup goes
/// through libc `getaddrinfo`, exactly as before.
static CACHING_RESOLVER: OnceLock<Option<TokioResolver>> = OnceLock::new();

fn caching_disabled() -> bool {
    std::env::var("VECTOR_DNS_CACHE")
        .map(|v| {
            matches!(
                v.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(false)
}

fn build_caching_resolver() -> Option<TokioResolver> {
    if caching_disabled() {
        info!(message = "DNS cache disabled, using system getaddrinfo for every lookup.");
        return None;
    }

    // `builder_tokio` reads the system configuration: /etc/resolv.conf on Unix
    // (nameservers, search, ndots, timeout, attempts) or the registry on Windows.
    // Default options keep /etc/hosts support and do NOT override record TTLs,
    // so cached entries live exactly as long as the DNS answer says.
    match TokioResolver::builder_tokio() {
        Ok(mut builder) => {
            // Max number of distinct queries kept in the cache (LRU).
            builder.options_mut().cache_size = 1024;
            match builder.build() {
                Ok(resolver) => {
                    debug!(message = "Using caching DNS resolver from system configuration.");
                    Some(resolver)
                }
                Err(error) => {
                    warn!(
                        message = "Unable to build caching DNS resolver, falling back to getaddrinfo without caching.",
                        %error
                    );
                    None
                }
            }
        }
        Err(error) => {
            warn!(
                message = "Unable to read system DNS configuration, falling back to getaddrinfo without caching.",
                %error
            );
            None
        }
    }
}

fn caching_resolver() -> Option<&'static TokioResolver> {
    CACHING_RESOLVER
        .get_or_init(build_caching_resolver)
        .as_ref()
}

impl Resolver {
    pub(crate) async fn lookup_ip(self, name: String) -> Result<LookupIp, DnsError> {
        // https://tools.ietf.org/html/rfc6761#section-6.3
        if name == "localhost" {
            // Not all operating systems support `localhost` as IPv6 `::1`, so
            // we resolve it to its IPv4 value.
            return Ok(LookupIp(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].into_iter()));
        }

        // Strip IPv6 brackets: "[::1]" -> "::1"
        let name_ref = name
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&name);

        // IP literals never need DNS.
        if let Ok(ip) = name_ref.parse::<IpAddr>() {
            return Ok(LookupIp(vec![ip].into_iter()));
        }

        if let Some(resolver) = caching_resolver() {
            match resolver.lookup_ip(name_ref).await {
                Ok(lookup) => {
                    let addrs: Vec<IpAddr> = lookup.iter().collect();
                    if !addrs.is_empty() {
                        return Ok(LookupIp(addrs.into_iter()));
                    }
                }
                // On failure, fall back to getaddrinfo so names that only
                // resolve via other NSS sources (mDNS, LDAP, ...) keep working.
                Err(error) => {
                    debug!(
                        message = "Caching DNS resolver failed, falling back to getaddrinfo.",
                        name = %name_ref,
                        %error
                    );
                }
            }
        }

        Self::lookup_ip_getaddrinfo(name_ref.to_owned()).await
    }

    /// Legacy path: libc getaddrinfo, no caching.
    async fn lookup_ip_getaddrinfo(name: String) -> Result<LookupIp, DnsError> {
        // A port is needed for `to_socket_addrs`; it's discarded afterwards.
        // `9` is the well-known discard port.
        let dummy_port = 9;
        let addrs = spawn_blocking(move || (name.as_str(), dummy_port).to_socket_addrs())
            .await
            .context(JoinSnafu)?
            .context(UnableLookupSnafu)?
            .map(|addr| addr.ip())
            .collect::<Vec<_>>();
        Ok(LookupIp(addrs.into_iter()))
    }
}

impl Iterator for LookupIp {
    type Item = IpAddr;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

#[derive(Debug, snafu::Snafu)]
pub enum DnsError {
    #[snafu(display("Unable to resolve name: {}", source))]
    UnableLookup { source: tokio::io::Error },
    #[snafu(display("Failed to join with resolving future: {}", source))]
    JoinError { source: tokio::task::JoinError },
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::Resolver;

    async fn resolve(name: &str) -> Vec<IpAddr> {
        Resolver
            .lookup_ip(name.to_owned())
            .await
            .expect("lookup should succeed")
            .collect()
    }

    #[tokio::test]
    async fn resolve_example() {
        assert!(!resolve("example.com").await.is_empty());
    }

    #[tokio::test]
    async fn resolve_example_twice() {
        // Second lookup is served from the cache; both must return addresses.
        assert!(!resolve("example.com").await.is_empty());
        assert!(!resolve("example.com").await.is_empty());
    }

    #[tokio::test]
    async fn resolve_localhost() {
        assert_eq!(
            resolve("localhost").await,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
        );
    }

    #[tokio::test]
    async fn resolve_ipv4() {
        assert_eq!(
            resolve("10.0.4.0").await,
            vec![IpAddr::V4(Ipv4Addr::new(10, 0, 4, 0))]
        );
    }

    #[tokio::test]
    async fn resolve_ipv6() {
        assert_eq!(resolve("::1").await, vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]);
    }

    #[tokio::test]
    async fn resolve_bracketed_ipv6() {
        assert_eq!(
            resolve("[::1]").await,
            vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]
        );
    }
}
