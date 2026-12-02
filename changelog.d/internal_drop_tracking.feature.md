Added internal per-component event drop tracking backed by a fixed-size circular buffer,
configurable under `telemetry.drop_tracking` (`enabled`, `resolution_secs`, and `retention_secs`,
disabled by default with 60-second buckets over a 15-minute rolling window).

authors: thomasqueirozb
