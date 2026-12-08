The `json` decoding codec now parses input directly into Vector's internal value type instead of
building an intermediate `serde_json::Value` first, reducing JSON decoding time by roughly 40% in
benchmarks.

authors: Yubinghan1
