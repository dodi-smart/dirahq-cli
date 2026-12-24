//! Keep standard output for one JSON object.
//!
//! The commands `dira onboard` runs print for people, and so do the programs
//! they start. With `--json` all of that goes to standard error.

/// While this lives, whatever this process or its children write to standard
/// output goes to standard error.
pub(crate) struct StdoutToStderr {
    #[cfg(unix)]
    saved: std::os::fd::OwnedFd,
    #[cfg(windows)]
    saved: windows_sys::Win32::Foundation::HANDLE,
}

impl StdoutToStderr {
    #[cfg(unix)]
    pub(crate) fn start() -> std::io::Result<Self> {
        use std::io::Write;
        use std::os::fd::AsFd;
        std::io::stdout().flush()?;
        let saved = std::io::stdout().as_fd().try_clone_to_owned()?;
        // SAFETY: dup2 on this process's own standard descriptors.
        if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { saved })
    }

    #[cfg(windows)]
    pub(crate) fn start() -> std::io::Result<Self> {
        use std::io::Write;
        use windows_sys::Win32::System::Console::{
            GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        };
        std::io::stdout().flush()?;
        // SAFETY: reads and replaces this process's own standard handles. Rust's
        // stdout asks for the handle on every write.
        unsafe {
            let saved = GetStdHandle(STD_OUTPUT_HANDLE);
            if SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE)) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { saved })
        }
    }
}

impl Drop for StdoutToStderr {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: as in `start`; `saved` is open until the end of this drop.
            unsafe { libc::dup2(self.saved.as_raw_fd(), libc::STDOUT_FILENO) };
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Console::{SetStdHandle, STD_OUTPUT_HANDLE};
            // SAFETY: as in `start`; the handle was this process's own.
            unsafe { SetStdHandle(STD_OUTPUT_HANDLE, self.saved) };
        }
    }
}
