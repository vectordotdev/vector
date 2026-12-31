`vector test` now honors the global `schema.log_namespace` setting, so it type checks VRL and treats test inputs the same way a running topology does. Tests written against the old behavior with `log_namespace: true` may need changes, such as `object!(.)` instead of `object(.)`.

This also fixes a panic in Vector namespace configs where a `remap` transform reads from one that replaces the event with a value that is not an object.

authors: MinhazCodes-R
