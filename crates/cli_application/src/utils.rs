use std::{cmp::min};

use sysinfo::System;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use thread_priority::{ThreadPriority, set_current_thread_priority};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use thread_priority::ThreadPriorityValue;
#[cfg(target_os = "windows")]
use thread_priority::WinAPIThreadPriority;
use tracing::{debug};

use crate::{error_handling::CliError};

/// Determines whether compression should keep the unique chunks in memory,
/// or keep only where each was found and read it again from the inputs.
///
/// This function assesses the trade-off between performance and memory usage.
/// Keeping chunks in memory is faster but requires enough available RAM to
/// hold all unique chunk data. Reading them again from the inputs is slower
/// but supports processing datasets much larger than the available memory.
///
/// The decision is made based on a heuristic: it checks if 80% of the
/// system's currently available memory is greater than the total size of the
/// input data plus a conservative buffer. This buffer accounts for the
/// overhead of other data structures used during the compression pipeline,
/// such as the file manifest and various temporary collections.
///
/// # Arguments
///
/// * `input_data_size`: The total combined size in bytes of all files to be
///   processed.
///
/// # Returns
///
/// * `true` if there is likely sufficient memory to keep the chunks in
///   memory.
/// * `false` if it is safer to read them again from the inputs to avoid
///   potential out-of-memory errors.
pub fn process_in_memory_check(input_data_size: u64) -> bool {
    /*Only the memory figures are read: refreshing everything reads every
    process's /proc entries, tens of thousands of reads on a busy system.*/
    let mut system_info = System::new();
    system_info.refresh_memory();

    let free_mem = system_info.available_memory();

    let needed = input_data_size
        .saturating_add(min(input_data_size, u64::from(u32::MAX)))
        .saturating_add(u64::from(u32::MAX / 4));
    /*80% of the available memory, in integers: u128 can't overflow from
    u64 sizes, and floats would need casts that lose precision.*/
    if u128::from(free_mem) * 4 / 5 > u128::from(needed) {
        debug!("Processing in memory.");
        true
    } else {
        debug!("Keeping chunks out of memory.");
        false
    }
}

pub fn set_priority() -> Result<(), CliError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let priority = ThreadPriority::Crossplatform(
        //30 is within the 0..=99 the crate accepts.
        ThreadPriorityValue::try_from(30_u8)
            .map_err(CliError::InternalError)?,
    );

    #[cfg(target_os = "windows")]
    let priority = ThreadPriority::Os(WinAPIThreadPriority::BelowNormal.into());

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    ))]
    set_current_thread_priority(priority)?;

    Ok(())
}
