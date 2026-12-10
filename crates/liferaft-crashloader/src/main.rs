use liferaft_core::cpio::{build_newc_archive, CpioFile};
use liferaft_core::esp::{
    discover_esp_device_with_retry, find_uki_in_esp, find_uki_in_existing_mounts, mount_vfat_ro,
    unmount_path,
};
use liferaft_core::kexec::{
    build_crash_cmdline, crash_reserved_bytes, is_crash_kernel_loaded, kexec_file_load_crash,
};
use liferaft_core::uki::extract_uki;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
const PREINIT_EMBEDDED_UKI: &str = "/liferaft-crash.efi";

#[derive(Debug, Default)]
struct Args {
    uki_path: Option<PathBuf>,
    esp_device: Option<PathBuf>,
    esp_mount: PathBuf,
    context_json: Option<String>,
    extra_cmdline: Vec<String>,
    keep_mounted: bool,
    allow_crash_test: bool,
    verify_and_crash_test: bool,
}

#[derive(Debug, Serialize)]
struct DefaultCrashContext {
    armed_by: &'static str,
    arch: &'static str,
    uki_path: String,
    source_os: String,
    source_cmdline: String,
    crash_reserved_bytes: u64,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        esp_mount: PathBuf::from("/run/liferaft-esp"),
        ..Args::default()
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--uki-path" => {
                let v = it.next().ok_or("--uki-path requires a value")?;
                args.uki_path = Some(PathBuf::from(v));
            }
            "--esp-device" => {
                let v = it.next().ok_or("--esp-device requires a value")?;
                args.esp_device = Some(PathBuf::from(v));
            }
            "--esp-mount" => {
                let v = it.next().ok_or("--esp-mount requires a value")?;
                args.esp_mount = PathBuf::from(v);
            }
            "--context-json" => {
                let v = it.next().ok_or("--context-json requires a value")?;
                args.context_json = Some(v);
            }
            "--extra-cmdline" => {
                let v = it.next().ok_or("--extra-cmdline requires a value")?;
                args.extra_cmdline.push(v);
            }
            "--keep-mounted" => {
                args.keep_mounted = true;
            }
            "--allow-crash-test" => {
                args.allow_crash_test = true;
            }
            "--verify-and-crash-test" => {
                args.verify_and_crash_test = true;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: liferaft-crashloader [--uki-path PATH] [--esp-device DEV] [--esp-mount DIR] [--context-json JSON] [--extra-cmdline ARGS] [--keep-mounted] [--allow-crash-test] [--verify-and-crash-test]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(args)
}

fn main() {
    if is_preinit_invocation() {
        run_preinit();
        return;
    }

    if let Err(err) = run() {
        eprintln!("[LIFERAFT-CRASHLOADER] ERROR {err}");
        std::process::exit(1);
    }
}

fn is_preinit_invocation() -> bool {
    let argv0 = std::env::args().next().unwrap_or_default();
    argv0.ends_with("liferaft-preinit")
}

/// PID 1 pre-init entrypoint (`rdinit=/liferaft-preinit`) injected by
/// `liferaft-agent` at kexec time. Arms `KEXEC_FILE_ON_CRASH` before the target
/// OS init drops `CAP_SYS_BOOT`, cleans up all temporary files/mounts, and
/// hands PID 1 seamlessly to `/init`.
#[cfg(target_os = "linux")]
fn run_preinit() {
    use std::ffi::CString;
    use std::io::Write;

    let created_proc = !Path::new("/proc").exists();
    let created_sys = !Path::new("/sys").exists();
    let _ = mount_pseudo("proc", "/proc", "proc");
    let _ = mount_pseudo("sysfs", "/sys", "sysfs");

    println!("[LIFERAFT-CRASHLOADER] PREINIT pid=1 arming crash kernel before /init");

    let uki_override = if Path::new(PREINIT_EMBEDDED_UKI).exists() {
        Some(PathBuf::from(PREINIT_EMBEDDED_UKI))
    } else {
        None
    };

    let args = Args {
        uki_path: uki_override,
        esp_mount: PathBuf::from("/run/liferaft-esp"),
        ..Args::default()
    };

    if let Err(err) = run_with_args(&args) {
        eprintln!(
            "[LIFERAFT-CRASHLOADER] WARN preinit arm failed (continuing boot to /init): {err}"
        );
    }

    // Reclaim initramfs RAM immediately before the target OS /init starts.
    let _ = std::fs::remove_file(PREINIT_EMBEDDED_UKI);
    let _ = std::fs::remove_file("/liferaft-preinit");

    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();

    let _ = unmount_path(Path::new("/sys"));
    let _ = unmount_path(Path::new("/proc"));
    if created_sys {
        let _ = std::fs::remove_dir("/sys");
    }
    if created_proc {
        let _ = std::fs::remove_dir("/proc");
    }

    let init_path = CString::new("/init").unwrap();
    let argv = [init_path.as_ptr(), std::ptr::null()];
    unsafe {
        libc::execv(init_path.as_ptr(), argv.as_ptr());
    }
    let err = std::io::Error::last_os_error();
    eprintln!("[LIFERAFT-CRASHLOADER] ERROR execv(/init) failed: {err}");
    std::process::exit(1);
}

#[cfg(not(target_os = "linux"))]
fn run_preinit() {
    eprintln!("[LIFERAFT-CRASHLOADER] ERROR preinit mode is only supported on Linux");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn mount_pseudo(src: &str, target: &str, fstype: &str) -> Result<(), String> {
    use std::ffi::CString;
    let _ = std::fs::create_dir_all(target);
    let c_src = CString::new(src).unwrap();
    let c_target = CString::new(target).unwrap();
    let c_fs = CString::new(fstype).unwrap();
    let rc = unsafe {
        libc::mount(
            c_src.as_ptr(),
            c_target.as_ptr(),
            c_fs.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if args.verify_and_crash_test {
        let loaded = is_crash_kernel_loaded()
            .map_err(|e| format!("failed to read /sys/kernel/kexec_crash_loaded: {e}"))?;
        if !loaded {
            return Err(
                "expected crash kernel already armed by preinit (kexec_crash_loaded == 0)"
                    .to_string(),
            );
        }
        let reserved = crash_reserved_bytes().unwrap_or(0);
        println!(
            "[LIFERAFT-CRASHLOADER] VERIFIED_ARMED_IN_USERSPACE kexec_crash_loaded=1 crash_reserved_bytes={reserved}"
        );
        if cmdline_has_flag("liferaft.crash_test=1") {
            trigger_sysrq_crash()?;
        }
        return Ok(());
    }

    run_with_args(&args)?;

    if args.allow_crash_test && cmdline_has_flag("liferaft.crash_test=1") {
        trigger_sysrq_crash()?;
    }

    Ok(())
}

fn run_with_args(args: &Args) -> Result<(), String> {
    let reserved = crash_reserved_bytes()
        .map_err(|e| format!("failed to read /sys/kernel/kexec_crash_size: {e}"))?;
    if reserved == 0 {
        return Err(
            "no crashkernel memory reserved (/sys/kernel/kexec_crash_size == 0); boot with crashkernel=..."
                .to_string(),
        );
    }
    println!("[LIFERAFT-CRASHLOADER] RESERVED crash_reserved_bytes={reserved}");

    let mut mounted_here: Option<PathBuf> = None;
    let uki_path = if let Some(p) = args.uki_path.clone() {
        p
    } else if let Some(existing) = find_uki_in_existing_mounts() {
        existing
    } else {
        let dev = match args.esp_device.clone() {
            Some(d) => d,
            None => discover_esp_device_with_retry(10, 500)
                .ok_or_else(|| "could not locate GPT EFI System Partition device".to_string())?,
        };
        println!(
            "[LIFERAFT-CRASHLOADER] MOUNT_ESP dev={} mount={}",
            dev.display(),
            args.esp_mount.display()
        );
        mount_vfat_ro(&dev, &args.esp_mount)?;
        mounted_here = Some(args.esp_mount.clone());
        find_uki_in_esp(&args.esp_mount).ok_or_else(|| {
            format!(
                "no liferaft UKI found under {}/EFI/Linux",
                args.esp_mount.display()
            )
        })?
    };

    let result = arm_from_uki(&uki_path, reserved, args);

    if let Some(mp) = mounted_here {
        if !args.keep_mounted {
            let _ = unmount_path(&mp);
        }
    }

    result
}

fn cmdline_has_flag(flag: &str) -> bool {
    std::fs::read_to_string("/proc/cmdline")
        .map(|s| s.split_whitespace().any(|tok| tok == flag))
        .unwrap_or(false)
}

fn trigger_sysrq_crash() -> Result<(), String> {
    use std::io::Write;
    println!("[LIFERAFT-CRASHLOADER] TRIGGERING_KERNEL_PANIC (sysrq c)");
    let _ = std::io::stdout().flush();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let _ = std::fs::write("/proc/sys/kernel/sysrq", b"1");
    std::fs::write("/proc/sysrq-trigger", b"c")
        .map_err(|e| format!("failed to write /proc/sysrq-trigger: {e}"))?;
    Ok(())
}

fn arm_from_uki(uki_path: &Path, reserved: u64, args: &Args) -> Result<(), String> {
    let pe_bytes = std::fs::read(uki_path)
        .map_err(|e| format!("failed to read UKI {}: {e}", uki_path.display()))?;
    let uki = extract_uki(&pe_bytes).map_err(|e| format!("failed to extract UKI: {e}"))?;

    let extra_refs: Vec<&str> = args.extra_cmdline.iter().map(String::as_str).collect();
    let crash_cmdline = build_crash_cmdline(&uki.cmdline, &extra_refs);

    let context_bytes = match &args.context_json {
        Some(raw) => raw.as_bytes().to_vec(),
        None => {
            let ctx = DefaultCrashContext {
                armed_by: "liferaft-crashloader",
                arch: std::env::consts::ARCH,
                uki_path: uki_path.display().to_string(),
                source_os: detect_source_os(),
                source_cmdline: std::fs::read_to_string("/proc/cmdline")
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                crash_reserved_bytes: reserved,
            };
            serde_json::to_vec_pretty(&ctx).unwrap_or_else(|_| b"{}".to_vec())
        }
    };

    let overlay_cpio = build_newc_archive(&[CpioFile {
        path: "etc/liferaft/crash-context.json",
        mode: 0o644,
        data: &context_bytes,
    }]);

    let initrd_len = uki.initrd.len();
    let overlay_len = overlay_cpio.len();
    let normalized_kernel_len =
        kexec_file_load_crash(uki.linux, &[uki.initrd, overlay_cpio], &crash_cmdline)
            .map_err(|e| format!("kexec_file_load(KEXEC_FILE_ON_CRASH) failed: {e}"))?;

    let loaded = is_crash_kernel_loaded()
        .map_err(|e| format!("failed to read /sys/kernel/kexec_crash_loaded: {e}"))?;
    if !loaded {
        return Err("SYS_kexec_file_load succeeded but kexec_crash_loaded != 1".to_string());
    }

    println!(
        "[LIFERAFT-CRASHLOADER] ARMED uki={} normalized_kernel_bytes={} initrd_bytes={} overlay_bytes={} crash_reserved_bytes={} kexec_crash_loaded=1 cmdline={}",
        uki_path.display(),
        normalized_kernel_len,
        initrd_len,
        overlay_len,
        reserved,
        crash_cmdline
    );
    Ok(())
}

fn detect_source_os() -> String {
    if let Ok(osrel) = std::fs::read_to_string("/etc/os-release") {
        for line in osrel.lines() {
            if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                return v.trim_matches('"').to_string();
            }
        }
    }
    if Path::new("/sbin/init").exists() && Path::new("/etc/talos-release").exists() {
        return "Talos Linux".to_string();
    }
    std::fs::read_to_string("/proc/version")
        .unwrap_or_else(|_| "unknown-linux".to_string())
        .trim()
        .to_string()
}
