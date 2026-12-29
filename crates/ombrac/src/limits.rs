use std::io;

/// Lets this process open as many files as the system allows it to, and returns
/// how many these are.
///
/// Every connection that is relayed takes one. Shells and Docker often start
/// programs with a limit of 1024, which a program may raise by itself. The low
/// limit is only there for programs that use `select()`.
pub fn raise_open_files() -> io::Result<libc::rlim_t> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is valid for the time of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // macOS says that there is no limit, but accepts no more than `OPEN_MAX`.
    #[cfg(target_vendor = "apple")]
    let highest = limit.rlim_max.min(10240);
    #[cfg(not(target_vendor = "apple"))]
    let highest = limit.rlim_max;

    if limit.rlim_cur < highest {
        limit.rlim_cur = highest;
        // SAFETY: as above.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(limit.rlim_cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_files_can_be_open() {
        let limit = raise_open_files().unwrap();
        assert!(limit > 0);
        assert_eq!(raise_open_files().unwrap(), limit, "it is the highest one");
    }
}
