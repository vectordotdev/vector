The `vector` and `opentelemetry` sources now close connections that reach `keepalive.max_connection_age_secs` gracefully, with an HTTP/2 GOAWAY frame.
In-flight requests finish and clients open a new connection for later requests.
Previously the server stopped reading from the connection, so requests in flight or sent at that moment failed, and OTLP exporters that do not retry dropped data.
`max_connection_age_grace_secs` now sets how long in-flight requests may continue after the GOAWAY before the server closes the connection.
It defaults to 30 seconds, so every connection is closed by age + grace at the latest, including clients that stop responding or never complete their TLS or HTTP/2 handshake.

authors: nicholasklem
