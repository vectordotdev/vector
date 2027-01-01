Templates that contain time format specifiers on both sides of a field reference, such as an `aws_s3` sink
`key_prefix` of `logs/%Y/%m/%d/%H/{{ type }}.%Y%m%d_%H`, now render every time specifier from the same
instant. Previously, when an event had no timestamp, each segment read the current time separately, so a
key rendered at a second, minute, hour, or day boundary could mix two times, for example
`.../12/web.20261026_13`.

authors: huryszm
