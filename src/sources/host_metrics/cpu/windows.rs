use std::{io, mem};

use windows::{
    Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SystemProcessorPerformanceInformation,
    },
    Win32::{
        Foundation::STATUS_SUCCESS,
        System::{
            Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount},
            WindowsProgramming::SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
        },
    },
};

use super::CpuTimes;

pub(super) fn logical_count() -> io::Result<usize> {
    // SAFETY: The selector requests the total from all processor groups.
    let count = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    if count == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(count as usize)
}

pub(super) fn times() -> io::Result<Vec<CpuTimes>> {
    let mut processors =
        vec![SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default(); logical_count()?];
    let capacity = mem::size_of_val(processors.as_slice());
    let capacity = u32::try_from(capacity).map_err(io::Error::other)?;
    let mut written = 0u32;

    // SAFETY: The buffer is aligned and sized in bytes for the native processor records.
    let status = unsafe {
        NtQuerySystemInformation(
            SystemProcessorPerformanceInformation,
            processors.as_mut_ptr().cast(),
            capacity,
            &raw mut written,
        )
    };
    if status != STATUS_SUCCESS {
        return Err(io::Error::other(format!(
            "NtQuerySystemInformation failed with status {:#010x}",
            status.0,
        )));
    }
    let entry_size = mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
    let written_count = written as usize / entry_size;
    if !(written as usize).is_multiple_of(entry_size) || written > capacity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid processor performance information length",
        ));
    }
    processors.truncate(written_count);
    Ok(processors.iter().map(cpu_times).collect())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Preserve the existing floating-point conversion from CPU ticks to seconds."
)]
fn cpu_times(processor: &SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION) -> CpuTimes {
    const TICKS_PER_SECOND: f64 = 10_000_000.0;
    let idle = processor.IdleTime as f64 / TICKS_PER_SECOND;
    CpuTimes {
        idle,
        // Windows includes idle time in the kernel field.
        system: processor.KernelTime as f64 / TICKS_PER_SECOND - idle,
        user: processor.UserTime as f64 / TICKS_PER_SECOND,
    }
}

#[cfg(test)]
mod tests {
    use super::{CpuTimes, SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION, cpu_times};

    #[test]
    fn converts_cumulative_cpu_times() {
        let processor = SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION {
            IdleTime: 25_000_000,
            KernelTime: 60_000_000,
            UserTime: 75_000_000,
            ..Default::default()
        };
        assert_eq!(
            cpu_times(&processor),
            CpuTimes {
                idle: 2.5,
                system: 3.5,
                user: 7.5,
            },
        );
    }
}
