HTTP and OpenTelemetry HTTP sinks can now refresh bearer tokens obtained through
an exec secrets backend. The backend can return a refresh time or an expiry, and
Vector shares one refresh worker across sinks that use the same secret.

authors: pront
