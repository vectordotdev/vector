`vector test` now honors the global `schema.log_namespace` setting when it type checks VRL, so it reports the same errors as `vector validate`. Tests that relied on `.` always being an object with `log_namespace: true` may now need `object!(.)` or similar.

This also fixes a panic in Vector namespace configs where a `remap` transform reads from one that replaces the event with a value that is not an object.

authors: MinhazCodes-R
