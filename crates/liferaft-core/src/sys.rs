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

/// Outcome of [`ensure_safe_pid1_stdio`], reporting whether stdout (fd 1) or
/// stderr (fd 2) had to be rebound away from a broken console (for example a
/// phantom `uart:unknown` `ttyS0` returning `EIO` on AMD Ryzen bare-metal hosts).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StdioRecovery {
    pub stdout_rebound: Option<&'static str>,
    pub stderr_rebound: Option<&'static str>,
}

/// Write `s` to `writer` and flush, silently swallowing I/O errors (`EIO`,
/// `EPIPE`, etc.) so PID 1 never panics (`exitcode=0x00006500`) if a console
/// or serial device becomes unavailable.
pub fn write_lossy(writer: &mut impl io::Write, s: &str) {
    let _ = writer.write_all(s.as_bytes());
    let _ = writer.flush();
}

/// Write formatted arguments followed by a newline to `writer`, silently
/// swallowing I/O errors (`EIO`, `EPIPE`, etc.) so PID 1 never panics.
pub fn writeln_lossy(writer: &mut impl io::Write, args: std::fmt::Arguments<'_>) {
    let mut line = String::new();
    let _ = std::fmt::Write::write_fmt(&mut line, args);
    line.push('\n');
    write_lossy(writer, &line);
}

#[cfg(target_os = "linux")]
fn probe_fd_writable(fd: libc::c_int) -> bool {
    let newline: [u8; 1] = [b'\n'];
    // SAFETY: `newline` is a valid 1-byte stack buffer alive for `libc::write`.
    let rc = unsafe { libc::write(fd, newline.as_ptr().cast(), 1) };
    if rc >= 0 {
        return true;
    }
    matches!(
        io::Error::last_os_error().raw_os_error(),
        Some(e) if e == libc::EINTR || e == libc::EAGAIN || e == libc::EWOULDBLOCK
    )
}

#[cfg(target_os = "linux")]
fn open_writable_console_fd(path: &str, nonblock: bool) -> Option<libc::c_int> {
    use std::ffi::CString;

    let c_path = CString::new(path).ok()?;
    let mut flags = libc::O_WRONLY | libc::O_NOCTTY | libc::O_CLOEXEC;
    if nonblock {
        flags |= libc::O_NONBLOCK;
    }
    // SAFETY: `c_path` is a valid NUL-terminated C string alive across `libc::open`.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        return None;
    }
    if path != "/dev/null" && !probe_fd_writable(fd) {
        // SAFETY: `fd` is a valid open descriptor returned by `libc::open`.
        unsafe {
            libc::close(fd);
        }
        return None;
    }
    Some(fd)
}

#[cfg(target_os = "linux")]
fn rebind_fd_to_fallback(target_fd: libc::c_int) -> Option<&'static str> {
    const FALLBACKS: [&str; 3] = ["/dev/tty0", "/dev/kmsg", "/dev/null"];
    for candidate in FALLBACKS {
        if let Some(new_fd) = open_writable_console_fd(candidate, false) {
            // SAFETY: `new_fd` is a valid open descriptor and `target_fd` is
            // 1 or 2 (`STDOUT_FILENO` / `STDERR_FILENO`); `dup2` clears
            // `FD_CLOEXEC` on `target_fd`.
            let rc = unsafe { libc::dup2(new_fd, target_fd) };
            if new_fd != target_fd {
                // SAFETY: `new_fd` is distinct from `target_fd` and open.
                unsafe {
                    libc::close(new_fd);
                }
            }
            if rc >= 0 {
                return Some(candidate);
            }
        }
    }
    None
}

/// Probe PID 1 stdout (fd 1) and stderr (fd 2) on Linux; if writing returns an
/// error such as `EIO` (for example on hosts whose BIOS exposes a phantom
/// `uart:unknown` `ttyS0`), rebind the broken descriptor to `/dev/tty0`,
/// `/dev/kmsg`, or `/dev/null` in that order.
pub fn ensure_safe_pid1_stdio() -> StdioRecovery {
    #[cfg(target_os = "linux")]
    {
        let mut recovery = StdioRecovery::default();
        if !probe_fd_writable(libc::STDOUT_FILENO) {
            recovery.stdout_rebound = rebind_fd_to_fallback(libc::STDOUT_FILENO);
        }
        if !probe_fd_writable(libc::STDERR_FILENO) {
            recovery.stderr_rebound = rebind_fd_to_fallback(libc::STDERR_FILENO);
        }
        recovery
    }
    #[cfg(not(target_os = "linux"))]
    {
        StdioRecovery::default()
    }
}

/// Return `true` when open file descriptor `fd` refers to the same character
/// device or inode as `path` (used to avoid mirroring duplicate banners to a
/// console that is already stdout).
pub fn fd_matches_device(fd: i32, path: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;

        let Ok(c_path) = CString::new(path) else {
            return false;
        };
        // SAFETY: `libc::stat` is POD and safe to zero-initialize.
        let mut st_fd: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `libc::stat` is POD and safe to zero-initialize.
        let mut st_path: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `&mut st_fd` is valid writable storage for `fstat`.
        if unsafe { libc::fstat(fd, &mut st_fd) } != 0 {
            return false;
        }
        // SAFETY: `c_path` is NUL-terminated and `&mut st_path` is valid writable storage.
        if unsafe { libc::stat(c_path.as_ptr(), &mut st_path) } != 0 {
            return false;
        }
        let fd_is_chr = (st_fd.st_mode & libc::S_IFMT) == libc::S_IFCHR;
        let path_is_chr = (st_path.st_mode & libc::S_IFMT) == libc::S_IFCHR;
        if fd_is_chr && path_is_chr {
            st_fd.st_rdev == st_path.st_rdev
        } else {
            st_fd.st_dev == st_path.st_dev && st_fd.st_ino == st_path.st_ino
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, path);
        false
    }
}

/// Parse the primary `/dev/console` backing device name from Linux's
/// `/sys/class/tty/console/active` contents (Linux binds `/dev/console` to the
/// *last* whitespace-delimited token, e.g. `"ttyS0 tty0\n"` -> `"tty0"`).
pub fn parse_primary_active_console(active_contents: &str) -> Option<&str> {
    active_contents.split_whitespace().last()
}

/// Return `true` when stdout (fd 1) already targets `dev_path` (either directly
/// via `fstat`/`stat`, or indirectly via `/dev/console` when
/// `/sys/class/tty/console/active` ends with `dev_path`'s basename).
pub fn stdout_targets_device(dev_path: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        if fd_matches_device(libc::STDOUT_FILENO, dev_path) {
            return true;
        }
        if fd_matches_device(libc::STDOUT_FILENO, "/dev/console") {
            let expected = dev_path.rsplit('/').next().unwrap_or(dev_path);
            if let Ok(active) = std::fs::read_to_string("/sys/class/tty/console/active") {
                return parse_primary_active_console(&active) == Some(expected);
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dev_path;
        false
    }
}

/// Default architecture serial console path for optional secondary mirroring.
pub const fn default_serial_console_path() -> Option<&'static str> {
    #[cfg(target_arch = "x86_64")]
    {
        Some("/dev/ttyS0")
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some("/dev/ttyAMA0")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        None
    }
}

/// Probe whether the architecture's primary serial UART (`/dev/ttyS0` on
/// `x86_64`, `/dev/ttyAMA0` on `aarch64`) is distinct from stdout and accepts
/// writes without `EIO`.
///
/// Returns `Some(path)` on QEMU `-nographic` and physical servers with real
/// UARTs/SOL, and `None` when stdout is already that UART or when the UART is
/// phantom/unwired (e.g. `uart:unknown` returning `EIO`).
pub fn probe_writable_serial_console() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        let dev = default_serial_console_path()?;
        if stdout_targets_device(dev) {
            return None;
        }
        let fd = open_writable_console_fd(dev, true)?;
        // SAFETY: `fd` is a valid open descriptor returned by `open_writable_console_fd`.
        unsafe {
            libc::close(fd);
        }
        Some(dev)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingWriter {
        kind: io::ErrorKind,
        raw_errno: Option<i32>,
    }

    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            if let Some(code) = self.raw_errno {
                Err(io::Error::from_raw_os_error(code))
            } else {
                Err(io::Error::new(self.kind, "simulated console failure"))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if let Some(code) = self.raw_errno {
                Err(io::Error::from_raw_os_error(code))
            } else {
                Err(io::Error::new(self.kind, "simulated flush failure"))
            }
        }
    }

    #[test]
    fn unit_lossy_stdio_never_panics_on_eio_or_epipe() {
        let mut eio_sink = FailingWriter {
            kind: io::ErrorKind::Other,
            raw_errno: Some(5), // POSIX EIO
        };
        write_lossy(&mut eio_sink, "hello");
        writeln_lossy(
            &mut eio_sink,
            format_args!("[LIFERAFT] READY arch={}", "x86_64"),
        );

        let mut epipe_sink = FailingWriter {
            kind: io::ErrorKind::BrokenPipe,
            raw_errno: None,
        };
        write_lossy(&mut epipe_sink, "banner");
        writeln_lossy(&mut epipe_sink, format_args!("status={}", 200));

        let mut ok_buf = Vec::new();
        writeln_lossy(&mut ok_buf, format_args!("ok {}", 42));
        assert_eq!(ok_buf, b"ok 42\n");
    }

    #[test]
    fn unit_parse_primary_active_console_picks_last_device() {
        assert_eq!(parse_primary_active_console("ttyS0 tty0\n"), Some("tty0"));
        assert_eq!(parse_primary_active_console("tty0 ttyS0\n"), Some("ttyS0"));
        assert_eq!(parse_primary_active_console("ttyAMA0\n"), Some("ttyAMA0"));
        assert_eq!(parse_primary_active_console("   \n"), None);
    }
}
