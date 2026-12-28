use std::{path::PathBuf, sync::OnceLock};

pub(super) mod cgroups;
mod tcp;

// Preserve the tracing target used before root setup moved into this module.
const LOG_TARGET: &str = "vector::sources::host_metrics";

pub(super) struct LinuxRoots {
    pub(super) procfs: PathBuf,
    pub(super) sysfs: PathBuf,
}

pub(super) fn init_roots() -> &'static LinuxRoots {
    static ROOTS: OnceLock<LinuxRoots> = OnceLock::new();

    ROOTS.get_or_init(|| {
        let procfs = if let Some(root) = std::env::var_os("PROCFS_ROOT") {
            info!(target: LOG_TARGET, message = "PROCFS_ROOT is set in envvars. Using custom for procfs.", custom = ?root);
            let root = PathBuf::from(root);
            // Keep the remaining heim collectors on the configured root during the migration.
            heim::os::linux::set_procfs_root(root.clone());
            root
        } else {
            info!(target: LOG_TARGET, "PROCFS_ROOT is unset. Using default '/proc' for procfs root.");
            PathBuf::from("/proc")
        };

        let sysfs = if let Some(root) = std::env::var_os("SYSFS_ROOT") {
            info!(target: LOG_TARGET, message = "SYSFS_ROOT is set in envvars. Using custom for sysfs.", custom = ?root);
            let root = PathBuf::from(root);
            heim::os::linux::set_sysfs_root(root.clone());
            root
        } else {
            info!(target: LOG_TARGET, "SYSFS_ROOT is unset. Using default '/sys' for sysfs root.");
            PathBuf::from("/sys")
        };

        LinuxRoots { procfs, sysfs }
    })
}
