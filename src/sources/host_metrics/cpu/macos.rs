use std::{ffi::CStr, io, mem, ptr, slice};

use mach2::{
    kern_return::KERN_SUCCESS, mach_init::mach_host_self, mach_port::mach_port_deallocate,
    traps::mach_task_self, vm::mach_vm_deallocate,
};

use super::CpuTimes;

fn check_mach(status: libc::kern_return_t, operation: &'static str) -> io::Result<()> {
    if status == KERN_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{operation} failed with Mach status {status}"
        )))
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Preserve the existing floating-point conversion from CPU ticks to seconds."
)]
pub(super) fn times() -> io::Result<Vec<CpuTimes>> {
    const STATES: usize = 4;

    // SAFETY: The clock selector takes no pointer arguments.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks <= 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The accessors return this task and its host send right.
    let (task, host) = unsafe { (mach_task_self(), mach_host_self()) };

    let mut processors = 0;
    let mut info = ptr::null_mut();
    let mut entries = 0;
    // SAFETY: The output pointers are valid for one result each.
    let status = unsafe {
        libc::host_processor_info(
            host,
            libc::PROCESSOR_CPU_LOAD_INFO,
            &raw mut processors,
            &raw mut info,
            &raw mut entries,
        )
    };
    // SAFETY: The call is finished with the host send right.
    let release_host = unsafe { mach_port_deallocate(task, host) };
    check_mach(status, "host_processor_info")?;

    let len = entries as usize;
    let result = if info.is_null() || len != processors as usize * STATES {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Mach CPU load information",
        ))
    } else {
        // SAFETY: On success Mach provides entries initialized 32-bit counters. Casting to
        // unsigned preserves the bit pattern of Mach's processor_cpu_load_info counters.
        let counters = unsafe { slice::from_raw_parts(info.cast::<u32>(), len) };
        Ok(counters
            .as_chunks::<STATES>()
            .0
            .iter()
            .map(|cpu| CpuTimes {
                user: f64::from(cpu[libc::CPU_STATE_USER as usize]) / ticks as f64,
                system: f64::from(cpu[libc::CPU_STATE_SYSTEM as usize]) / ticks as f64,
                idle: f64::from(cpu[libc::CPU_STATE_IDLE as usize]) / ticks as f64,
            })
            .collect())
    };
    if !info.is_null() {
        // SAFETY: The array was allocated by Mach in this task and is no longer borrowed.
        let release = unsafe {
            mach_vm_deallocate(
                task,
                info.addr() as u64,
                (len * mem::size_of::<u32>()) as u64,
            )
        };
        check_mach(release, "mach_vm_deallocate")?;
    }
    check_mach(release_host, "mach_port_deallocate")?;
    result
}

pub(super) fn count(name: &CStr) -> io::Result<usize> {
    let mut count = 0u32;
    let mut len = mem::size_of_val(&count);
    // SAFETY: The name is null-terminated and the output buffer can hold one u32.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut count).cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    if len != mem::size_of_val(&count) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid sysctl CPU count",
        ));
    }
    Ok(count as usize)
}
