# Native 64-bit musl release builds

Publish builds its x86-64 and ARM64 musl archives in Alpine containers on
matching GitHub-hosted runners. The workflow runs GitHub Actions on the runner
and runs the compiler inside the container. Both builds use the repository's
Rust toolchain and existing release features.

Build on a host of the matching architecture with Docker or Podman.

```bash
cargo vdev build linux x86_64-unknown-linux-musl
cargo vdev build linux aarch64-unknown-linux-musl --container-tool podman
```

The command checks that the binary is statically linked, runs `vector --version`,
and exercises a stdin, remap, and console pipeline. It puts the verified binary
at `target/<target>/release/vector`, where the existing archive packaging can
consume it. ARM32 uses Cross, and the 64-bit GNU release jobs use AlmaLinux.

For a custom build, select the branch in **Run workflow** for **Custom Builds**
or **Publish**. Use `skip_publish` in **Publish** to build and upload workflow
artifacts without publishing them. The `/ci-run-packaging` review command builds
the reviewed commit with publishing disabled.
