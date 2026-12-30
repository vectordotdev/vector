The `geoip` and `mmdb` enrichment tables now enforce decode limits and stricter validation when
reading MaxMind DB files to prevent excessive CPU and memory use from crafted databases. Single
record lookups are capped at 65,536 decoded values and 2 MiB of strings and bytes, and malformed
custom MMDB files are rejected when opened or queried.

authors: thomasqueirozb
