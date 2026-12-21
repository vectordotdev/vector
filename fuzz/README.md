# Fuzzing

The `native_event` target passes arbitrary bytes through `NativeDeserializer`,
covering protobuf decoding and conversion into Vector log, metric, and trace
events. Decode errors are expected; panics and sanitizer failures are bugs.

Install a nightly Rust toolchain and `cargo-fuzz`:

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --version 0.13.2 --locked
```

From the repository root, run a bounded session. Disable the production release
profile's fat LTO to reduce build time and linker memory use:

```sh
mkdir -p fuzz/corpus/native_event
CARGO_PROFILE_RELEASE_LTO=false cargo +nightly fuzz run native_event \
  fuzz/corpus/native_event fuzz/seeds/native_event -- \
  -max_total_time=60 -max_len=65536 -timeout=10
```

The checked-in seeds cover log, metric, and trace event arrays, nested values,
and a missing event variant. Generated corpus entries and failure artifacts stay
in the ignored `fuzz/corpus/` and `fuzz/artifacts/` directories. Reproduce a
failure by passing its artifact path to `cargo +nightly fuzz run native_event`.

The CI workflow runs with AddressSanitizer on Linux. On Apple Silicon, the macOS
linker may fail with `initializer pointer has no target`; use Linux for ASAN runs
if this occurs.
