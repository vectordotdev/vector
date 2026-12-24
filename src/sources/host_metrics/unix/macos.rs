use std::io;

use super::super::{MetricsBuffer, host::record_host_metrics};

pub(in crate::sources::host_metrics) fn host_metrics(output: &mut MetricsBuffer) {
    record_host_metrics(output, uptime(), boot_time());
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Expose fractional system uptime as a floating-point gauge."
)]
fn uptime() -> io::Result<f64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: The output points to an initialized timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &raw mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(time.tv_sec as f64 + time.tv_nsec as f64 / 1_000_000_000.0)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Expose the Unix boot timestamp as a floating-point gauge."
)]
fn boot_time() -> io::Result<f64> {
    let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut time = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut length = std::mem::size_of_val(&time);
    // SAFETY: The MIB has two elements and the output buffer is one timeval.
    let result = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            (&raw mut time).cast(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if length != std::mem::size_of_val(&time) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid sysctl boot time",
        ));
    }
    Ok(time.tv_sec as f64 + f64::from(time.tv_usec) / 1_000_000.0)
}
