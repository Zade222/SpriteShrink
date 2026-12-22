use std::cmp::min;

use sysinfo::System;
use tracing::{debug, warn};

use crate::cli_types::Priority;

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
    let mut system_info = match System::new() {
        Ok(system_info) => system_info,
        Err(error) => {
            warn!(
                "Can't read the available memory, so chunks are kept out of \
                memory, which is slower: {error}"
            );
            return false;
        }
    };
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

/// Lowers this program's priority to `priority`, so that long work leaves
/// the CPU to others. Never raises it: a process started at a lower
/// priority, such as under `nice`, keeps its own.
///
/// Call it before starting any worker threads: on Linux they inherit the
/// priority of the thread that starts them.
///
/// | `priority` | Linux | Windows, whole process |
/// |---|---|---|
/// | `Low` | nice 7 | below normal |
/// | `Lowest` | nice 19 | idle |
/// | `Nice` | that value | as `Low` |
///
/// Other systems ignore it. A failure is only logged, since the work can be
/// done at any priority.
pub fn lower_priority(priority: Priority) {
    if priority == Priority::Normal {
        return;
    }
    #[cfg(windows)]
    if let Priority::Nice(nice) = priority {
        warn!(
            "The priority setting {nice} is a Linux nice value. Using \
            \"low\" instead."
        );
    }
    if let Err(e) = lower_to(priority) {
        debug!("Couldn't lower the priority: {e}");
    }
}

#[cfg(target_os = "linux")]
fn lower_to(priority: Priority) -> std::io::Result<()> {
    use rustix::process::{getpriority_process, setpriority_process};

    let nice = match priority {
        Priority::Normal => return Ok(()),
        Priority::Low => 7,
        Priority::Lowest => 19,
        Priority::Nice(nice) => i32::from(nice),
    };
    //A higher nice value is a lower priority.
    if getpriority_process(None)? < nice {
        setpriority_process(None, nice)?;
    }
    Ok(())
}

#[cfg(windows)]
fn lower_to(priority: Priority) -> std::io::Result<()> {
    use std::io::Error;
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetPriorityClass,
        IDLE_PRIORITY_CLASS, SetPriorityClass,
    };

    let class = match priority {
        Priority::Normal => return Ok(()),
        Priority::Low | Priority::Nice(_) => BELOW_NORMAL_PRIORITY_CLASS,
        Priority::Lowest => IDLE_PRIORITY_CLASS,
    };
    // SAFETY: The call takes no arguments and has no preconditions. The
    // handle it returns is a constant that is never closed.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is the current process's handle, which is always
    // valid and has every access right.
    let current = unsafe { GetPriorityClass(process) };
    if current == 0 {
        return Err(Error::last_os_error());
    }
    //The classes' values aren't in order of priority.
    if current == class || current == IDLE_PRIORITY_CLASS {
        return Ok(());
    }
    // SAFETY: `process` is the current process's handle, which is always
    // valid and has every access right. `class` is one of the documented
    // priority classes.
    if unsafe { SetPriorityClass(process, class) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same signature as on the systems where it can fail"
)]
fn lower_to(_priority: Priority) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    /*Compressing under `nice` stopped with an error: it asked for nice 7
    whatever the process had, and Linux refuses to raise a priority.*/
    #[cfg(target_os = "linux")]
    #[test]
    fn the_priority_is_lowered_but_never_raised() {
        use rustix::process::getpriority_process;

        use super::{Priority, lower_to};

        //A thread of its own: on Linux each has its own nice value.
        std::thread::spawn(|| {
            let start = getpriority_process(None).unwrap();
            for (priority, nice) in [
                (Priority::Normal, start),
                (Priority::Low, start.max(7)),
                (Priority::Nice(12), start.max(12)),
                (Priority::Low, start.max(12)),
                (Priority::Lowest, 19),
                (Priority::Low, 19),
            ] {
                lower_to(priority).unwrap();
                assert_eq!(
                    getpriority_process(None).unwrap(),
                    nice,
                    "{priority:?}"
                );
            }
        })
        .join()
        .unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_priority_is_lowered_but_never_raised() {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetPriorityClass,
            IDLE_PRIORITY_CLASS, SetPriorityClass,
        };

        use super::{Priority, lower_to};

        // SAFETY: The call takes no arguments and has no preconditions.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: `process` is the current process's handle, which is
        // always valid and has every access right.
        let class = || unsafe { GetPriorityClass(process) };
        let start = class();

        for (priority, allowed) in [
            (
                Priority::Low,
                //Idle if the tests were started at idle.
                &[BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS][..],
            ),
            (Priority::Lowest, &[IDLE_PRIORITY_CLASS]),
            (Priority::Low, &[IDLE_PRIORITY_CLASS]),
        ] {
            lower_to(priority).unwrap();
            let class = class();
            assert!(allowed.contains(&class), "{priority:?}: {class:#x}");
        }

        //The class is the whole process's, so the other tests have it too.
        // SAFETY: `process` is the current process's handle, which is
        // always valid and has every access right. `start` is the class it
        // had before.
        assert_ne!(unsafe { SetPriorityClass(process, start) }, 0);
        assert_eq!(class(), start);
    }
}
