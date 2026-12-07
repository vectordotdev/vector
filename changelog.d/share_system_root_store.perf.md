TLS clients now share one copy of the system CA certificates instead of each loading their own. Every HTTP-based sink and every TLS connection of a socket sink previously kept its own copy, about 1.4 MB of memory each, and each HTTP client builds several of them. Which certificates are trusted does not change, but the system CA certificates are now read once per process: a change to the system bundle applies after a restart rather than on configuration reload.

authors: armleth
