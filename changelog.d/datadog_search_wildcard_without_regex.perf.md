The `datadog_search` condition no longer runs a regex to match wildcards at the start or end of a value, such as `@field:*foo*`, `@field:foo*`, `@field:*foo` or `host:web-*`. It compares plain strings instead, which lowers CPU usage and removes regex cache-pool contention when several threads evaluate the same condition. Matching results are unchanged, and wildcards in the middle of a value still use a regex.

authors: armleth
