The `http_server` source now reloads file-backed TLS certificates, private keys, and CA
certificates when `--watch-config` is enabled. Existing connections continue with the TLS session
they already negotiated. If updated TLS files cannot be loaded, the source keeps using the active
certificates.

authors: Vineet0197
