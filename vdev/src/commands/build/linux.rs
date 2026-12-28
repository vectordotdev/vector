use std::{env, fs, path::Path, process::Command};

use anyhow::{Context as _, Result, ensure};
use clap::{Args, ValueEnum};

use crate::app::{self, CommandExt as _};

const SMOKE_CONFIG: &str = "/work/tests/data/native-release-smoke.yaml";

/// Build and smoke-test a 64-bit Linux musl release in a native Alpine container.
#[derive(Args, Debug)]
pub struct Cli {
    target: Target,

    /// Container engine to use for the build.
    #[arg(long, value_enum, env = "CONTAINER_TOOL", default_value = "docker")]
    container_tool: ContainerTool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Target {
    #[value(name = "x86_64-unknown-linux-musl")]
    X86_64,
    #[value(name = "aarch64-unknown-linux-musl")]
    Aarch64,
}

impl Target {
    const fn triple(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-unknown-linux-musl",
            Self::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }

    const fn platform(self) -> &'static str {
        match self {
            Self::X86_64 => "linux/amd64",
            Self::Aarch64 => "linux/arm64",
        }
    }

    fn validate_host(self, arch: &str) -> Result<()> {
        ensure!(
            matches!(
                (self, arch.trim()),
                (Self::X86_64, "amd64" | "x86_64") | (Self::Aarch64, "arm64" | "aarch64")
            ),
            "{} requires a native {} build host, got {}",
            self.triple(),
            self.platform(),
            arch.trim(),
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ContainerTool {
    Docker,
    Podman,
}

impl Cli {
    pub fn exec(self) -> Result<()> {
        self.target.validate_host(env::consts::ARCH)?;
        let info_template = match self.container_tool {
            ContainerTool::Docker => "{{.Architecture}}",
            ContainerTool::Podman => "{{.Host.Arch}}",
        };
        let container_arch = self
            .engine()
            .args(["info", "--format", info_template])
            .check_output()?;
        self.target.validate_host(&container_arch)?;

        let triple = self.target.triple();
        let image = format!("vector-native-builder:{triple}");
        let work_dir = Path::new(app::path());
        let manifest = fs::read_to_string(work_dir.join("rust-toolchain.toml"))?;
        let manifest: toml::Value = toml::from_str(&manifest)?;
        let version = manifest
            .get("toolchain")
            .and_then(|toolchain| toolchain.get("channel"))
            .and_then(toml::Value::as_str)
            .context("rust-toolchain.toml must set toolchain.channel")?;
        self.engine()
            .args([
                "build",
                "--pull",
                "--platform",
                self.target.platform(),
                "--file",
                "scripts/environment/Dockerfile.musl",
                "--build-arg",
                &format!("RUST_VERSION={version}"),
                "--build-arg",
                &format!("RUST_TARGET={triple}"),
                "--tag",
                &image,
                ".",
            ])
            .check_run()?;

        // Isolate Alpine artifacts from host and Cross builds. Keep the output
        // under this checkout's target directory.
        let build_dir = format!("target/native-linux/{triple}");
        let target_dir = format!("/work/{build_dir}");
        fs::create_dir_all(work_dir.join(&build_dir))?;
        let compilation = self
            .run(&image, &target_dir)
            .args([
                "cargo",
                "build",
                "--locked",
                "--release",
                "--target",
                triple,
                "--no-default-features",
                "--features",
                &format!("target-{triple}"),
            ])
            .check_run();

        // Restore ownership even if Cargo fails. Read the checkout's ownership
        // inside the container so this also works with rootless engines.
        let ownership = self
            .run(&image, &target_dir)
            .args([
                "sh",
                "-ec",
                r#"chown -R "$(stat -c '%u:%g' /work)" "$CARGO_TARGET_DIR""#,
            ])
            .check_run();
        compilation.and(ownership)?;

        let built = format!("{build_dir}/{triple}/release/vector");
        self.verify(&image, &target_dir, &format!("/work/{built}"))?;
        let release_dir = work_dir.join("target").join(triple).join("release");
        fs::create_dir_all(&release_dir)?;
        fs::copy(work_dir.join(built), release_dir.join("vector"))?;
        Ok(())
    }

    fn engine(&self) -> Command {
        let mut command = Command::new(match self.container_tool {
            ContainerTool::Docker => "docker",
            ContainerTool::Podman => "podman",
        });
        command.in_repo();
        command
    }

    fn run(&self, image: &str, target_dir: &str) -> Command {
        let mut command = self.engine();
        command.args([
            "run",
            "--rm",
            "--platform",
            self.target.platform(),
            "--volume",
            &format!("{}:/work", app::path()),
            "--env",
            &format!("CARGO_TARGET_DIR={target_dir}"),
            "--env",
            "CARGO_INCREMENTAL=0",
            "--env",
            "CFLAGS=-g0 -O3",
            "--env",
            "RUSTFLAGS=-D warnings -C target-feature=+crt-static",
        ]);
        for variable in [
            "CARGO_BUILD_JOBS",
            "VECTOR_VERSION",
            "VECTOR_BUILD_DESC",
            "CHANNEL",
            "JEMALLOC_SYS_WITH_LG_PAGE",
            "JEMALLOC_SYS_WITH_LG_HUGEPAGE",
        ] {
            command.args(["--env", variable]);
        }
        command.arg(image);
        command
    }

    fn verify(&self, image: &str, target_dir: &str, binary: &str) -> Result<()> {
        let headers = self
            .run(image, target_dir)
            .args(["readelf", "-l", binary])
            .check_output()?;
        let dynamic = self
            .run(image, target_dir)
            .args(["readelf", "-d", binary])
            .check_output()?;
        ensure!(
            !headers.contains("INTERP") && !dynamic.contains("(NEEDED)"),
            "musl release binary must be statically linked"
        );
        self.run(image, target_dir)
            .args(["timeout", "-k", "10", "90", binary, "--version"])
            .check_run()?;
        let output = self
            .run(image, target_dir)
            .args([
                "bash",
                "-euo",
                "pipefail",
                "-c",
                r#"printf 'native packaging works\n' | timeout -k 10 90 "$1" --config "$2""#,
                "--",
                binary,
                SMOKE_CONFIG,
            ])
            .check_output()?;
        ensure!(
            output.contains("\"message\":\"NATIVE PACKAGING WORKS\""),
            "Release pipeline did not produce the expected event: {output}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum as _;

    use super::Target;

    #[test]
    fn only_matching_musl_hosts_are_supported() {
        let x86 = Target::from_str("x86_64-unknown-linux-musl", false).unwrap();
        let arm = Target::from_str("aarch64-unknown-linux-musl", false).unwrap();
        assert!(x86.validate_host("amd64").is_ok());
        assert!(arm.validate_host("aarch64").is_ok());
        assert!(arm.validate_host("x86_64").is_err());
        assert!(Target::from_str("armv7-unknown-linux-musleabihf", false).is_err());
        assert!(Target::from_str("aarch64-unknown-linux-gnu", false).is_err());
    }
}
