//! Thin, safe wrappers around raw Linux system calls (`mount`, `umount2`,
//! `sync`, `reboot`) with checked `CString` conversion and explicit `SAFETY`
//! invariants.

use std::io;
use std::path::Path;

/// Mount flags matching Linux `MS_*` constants.
pub mod mount_flags {
    pub const NONE: u64 = 0;
    pub const RDONLY: u64 = 1;
    pub const NOSUID: u64 = 2;
    pub const NODEV: u64 = 4;
    pub const NOEXEC: u64 = 8;
}

/// Target system power/reboot transition for [`sync_and_reboot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebootCommand {
    Restart,
    PowerOff,
    Kexec,
}

/// Flush all buffered filesystem caches to backing storage.
pub fn sync_filesystems() {
    #[cfg(target_os = "linux")]
    // SAFETY: `libc::sync` takes no pointers or preconditions and always succeeds.
    unsafe {
        libc::sync();
    }
}

/// Flush filesystem caches and invoke `reboot(2)` with the requested command.
///
/// On non-Linux hosts, returns `Unsupported` without touching host state.
pub fn sync_and_reboot(cmd: RebootCommand) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        sync_filesystems();
        let raw_cmd = match cmd {
            RebootCommand::Restart => libc::LINUX_REBOOT_CMD_RESTART,
            RebootCommand::PowerOff => libc::LINUX_REBOOT_CMD_POWER_OFF,
            RebootCommand::Kexec => libc::LINUX_REBOOT_CMD_KEXEC,
        };
        // SAFETY: `raw_cmd` is one of the valid `LINUX_REBOOT_CMD_*` constants
        // defined by Linux; `libc::reboot` returns -1 with errno set on failure.
        let rc = unsafe { libc::reboot(raw_cmd) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cmd;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "reboot syscall is only supported on Linux",
        ))
    }
}

/// Mount `source` onto `target` with filesystem type `fstype` and `flags`.
///
/// Converts every string with checked `CString::new` so embedded NUL bytes
/// return `InvalidInput` instead of panicking PID 1.
pub fn mount_fs(source: &str, target: &Path, fstype: &str, flags: u64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;

        let c_src =
            CString::new(source).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let c_target = CString::new(target.to_string_lossy().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let c_fs =
            CString::new(fstype).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        // SAFETY: `c_src`, `c_target`, and `c_fs` are valid NUL-terminated C
        // strings alive for the duration of `libc::mount`, and `data` is null.
        let rc = unsafe {
            libc::mount(
                c_src.as_ptr(),
                c_target.as_ptr(),
                c_fs.as_ptr(),
                flags as libc::c_ulong,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (source, target, fstype, flags);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "mounting filesystems is only supported on Linux",
        ))
    }
}

/// Unmount `target` using `umount2(target, 0)`.
pub fn unmount_fs(target: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;

        let c_target = CString::new(target.to_string_lossy().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: `c_target` is a valid NUL-terminated C string alive for the
        // duration of `libc::umount2`.
        let rc = unsafe { libc::umount2(c_target.as_ptr(), 0) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = target;
        Ok(())
    }
}

/// Set the Linux `CLOCK_REALTIME` wall clock (used on RTC-less boards such as
/// Raspberry Pi 5 after SNTP synchronization).
pub fn set_realtime_clock(unix_secs: u64, nanos: u32) -> io::Result<()> {
    if unix_secs == 0 || nanos >= 1_000_000_000 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid wall-clock timestamp",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let tv_sec = libc::time_t::try_from(unix_secs)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "unix_secs out of range"))?;
        let ts = libc::timespec {
            tv_sec,
            tv_nsec: libc::c_long::from(nanos),
        };
        // SAFETY: `ts` is a valid initialized `libc::timespec` alive for the
        // duration of `libc::clock_settime(CLOCK_REALTIME, &ts)`.
        let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (unix_secs, nanos);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "clock_settime is only supported on Linux",
        ))
    }
}

/// Return available non-root filesystem space in bytes for `path` via `statvfs`
/// on Linux, or `Ok(None)` on non-Linux hosts.
pub fn available_fs_bytes(path: &Path) -> io::Result<Option<u64>> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;

        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut st: libc::statvfs =
            // SAFETY: `libc::statvfs` is a plain-old-data C struct where all-zero
            // initialization is valid prior to passing to `libc::statvfs`.
            unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` is a valid NUL-terminated C string and `&mut st`
        // points to writable `libc::statvfs` storage alive for the call.
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let frsize = if st.f_frsize > 0 {
            st.f_frsize as u64
        } else {
            st.f_bsize as u64
        };
        Ok(Some((st.f_bavail as u64).saturating_mul(frsize)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok(None)
    }
}
