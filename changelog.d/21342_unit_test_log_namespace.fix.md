`vector test` now honors the global `schema.log_namespace` setting when it type checks VRL, so it reports the same errors as `vector validate`. Tests that relied on `.` always being an object with `log_namespace: true` may now need `object!(.)` or similar.

authors: MinhazCodes-R
