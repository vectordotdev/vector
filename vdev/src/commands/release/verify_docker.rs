use std::{
    fs,
    io::{Seek as _, Write as _},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, bail, ensure};

use crate::app::{self, CommandExt as _};

const CONFIG: &str = "/etc/vector/native-release-smoke.yaml";
const EMULATOR: &str = "/ci-qemu-arm-static";

/// Check the entry point and run a smoke pipeline in a locally loaded release image.
#[derive(clap::Args, Debug)]
pub(super) struct Cli {
    image: String,
    #[arg(long)]
    base: String,
    #[arg(long, default_value = "")]
    platform: String,
}

impl Cli {
    pub(super) fn exec(self) -> Result<()> {
        self.run().args([&self.image, "--version"]).check_run()?;
        self.smoke(None)?;

        if self.platform == "linux/arm/v6" {
            let binary = match self.base.as_str() {
                "alpine" => "/usr/local/bin/vector",
                "debian" => "/usr/bin/vector",
                base => bail!("No ARMv6 runtime test for {base}"),
            };
            let directory = tempfile::tempdir()?;
            let emulator = extract_emulator(directory.path())?;
            self.smoke(Some((&emulator, binary)))?;
        }

        info!("Release image smoke checks passed for {}", self.image);
        Ok(())
    }

    fn run(&self) -> Command {
        let mut command = Command::new("timeout");
        command
            .in_repo()
            .args(["-k", "10", "90", "docker", "run", "--rm"]);
        if !self.platform.is_empty() {
            command.args(["--platform", &self.platform]);
        }
        command
    }

    fn smoke(&self, emulation: Option<(&Path, &str)>) -> Result<()> {
        let mut command = self.run();
        command.args([
            "-i",
            "--volume",
            &format!(
                "{}/tests/data/native-release-smoke.yaml:{CONFIG}:ro",
                app::path()
            ),
        ]);
        if let Some((emulator, _)) = emulation {
            command.args([
                "--volume",
                &format!("{}:{EMULATOR}:ro", emulator.display()),
                "--entrypoint",
                EMULATOR,
            ]);
        }
        command.arg(&self.image);
        if let Some((_, binary)) = emulation {
            command.args(["-cpu", "arm1176", binary]);
        }
        command.args(["--config", CONFIG]);

        let mut input = tempfile::tempfile()?;
        input.write_all(b"native packaging works\n")?;
        input.rewind()?;
        let output = command.stdin(input).check_output()?;
        ensure!(
            output.contains(r#""message":"NATIVE PACKAGING WORKS""#),
            "Release image smoke pipeline did not produce the expected message: {output}"
        );
        Ok(())
    }
}

fn extract_emulator(directory: &Path) -> Result<PathBuf> {
    // Extract the emulator without installing it or registering binfmt handlers.
    Command::new("apt-get")
        .current_dir(directory)
        .args(["download", "qemu-user-static"])
        .check_run()?;
    let package = fs::read_dir(directory)?
        .find_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension()? == "deb").then_some(path)
        })
        .context("Expected a qemu-user-static package download")?;
    let extracted = directory.join("extracted");
    Command::new("dpkg-deb")
        .arg("--extract")
        .arg(package)
        .arg(&extracted)
        .check_run()?;
    let emulator = extracted.join("usr/bin/qemu-arm-static");
    ensure!(
        emulator.is_file(),
        "Missing qemu-arm-static in downloaded package"
    );
    Ok(emulator)
}
