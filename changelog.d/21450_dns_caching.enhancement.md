Vector now caches DNS lookups in-process, using the system resolver configuration (`/etc/resolv.conf`, `/etc/hosts`) and honouring the TTL of each DNS record. This greatly reduces the number of DNS queries sent by sinks that open connections frequently (for example `vector`, `loki`, `splunk_hec`). Set the `VECTOR_DNS_CACHE=false` environment variable to restore the previous behaviour of calling `getaddrinfo` for every connection.

authors: manavadariakevin
