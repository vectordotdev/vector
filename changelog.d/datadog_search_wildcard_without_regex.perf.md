The `datadog_search` condition no longer uses a regex for wildcards at the start or end of a value, such as `@field:*foo*`, which lowers CPU usage when several threads evaluate it.

authors: armleth
