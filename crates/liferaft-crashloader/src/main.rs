use liferaft_core::cpio::{build_newc_archive, CpioFile};

/// Non-panicking replacement for `std::println!` so `rdinit=/liferaft-preinit`
/// (PID 1) never panics on `EIO`/`EPIPE` if the target kernel cmdline ends in a
/// phantom serial UART (e.g. `uart:unknown` `ttyS0` on AMD Ryzen bare metal).
macro_rules! println {
    () => {
        liferaft_core::sys::writeln_lossy(&mut std::io::stdout().lock(), format_args!(""))
    };
    ($($arg:tt)*) => {
        liferaft_core::sys::writeln_lossy(&mut std::io::stdout().lock(), format_args!($($arg)*))
    };
}

/// Non-panicking replacement for `std::eprintln!` inside `liferaft-crashloader`.
macro_rules! eprintln {
    () => {
        liferaft_core::sys::writeln_lossy(&mut std::io::stderr().lock(), format_args!(""))
    };
    ($($arg:tt)*) => {
        liferaft_core::sys::writeln_lossy(&mut std::io::stderr().lock(), format_args!($($arg)*))
    };
}
use liferaft_core::esp::{
    discover_esp_device_with_retry, find_uki_in_esp, find_uki_in_existing_mounts, mount_vfat_ro,
    unmount_path,
};
use liferaft_core::kexec::{
    adjust_cmdline_for_dtb, build_crash_cmdline, crash_reserved_bytes, is_crash_kernel_loaded,
    kexec_file_load_crash,
};
use liferaft_core::uki::extract_uki;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
const PREINIT_EMBEDDED_UKI: &str = "/liferaft-crash.efi";

const USAGE: &str = "Usage: liferaft-crashloader [--uki-path PATH] [--esp-device DEV] [--esp-mount DIR] [--context-json JSON] [--extra-cmdline ARGS] [--keep-mounted] [--allow-crash-test] [--verify-and-crash-test]";

#[derive(Debug, Default, PartialEq, Eq)]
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

#[derive(Debug, PartialEq, Eq)]
enum ParseAction {
    Run(Args),
    Help,
}

#[cfg(target_os = "linux")]
const PREINIT_BOOT_META_PATH: &str = "/liferaft-boot-meta.json";

#[derive(Debug, Default, serde::Deserialize)]
struct PreinitBootMeta {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    mac: Option<String>,
}

#[derive(Debug, Serialize)]
struct DefaultCrashContext {
    armed_by: &'static str,
    arch: &'static str,
    uki_path: String,
    source_os: String,
    source_cmdline: String,
    kernel_release: String,
    kernel_version: String,
    crash_reserved_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
}

fn parse_args_from<I, S>(iter: I) -> Result<ParseAction, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = Args {
        esp_mount: PathBuf::from("/run/liferaft-esp"),
        ..Args::default()
    };
    let mut it = iter.into_iter().map(Into::into);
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
            "--help" | "-h" => return Ok(ParseAction::Help),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(ParseAction::Run(args))
}

fn parse_args() -> Result<Args, String> {
    match parse_args_from(std::env::args().skip(1))? {
        ParseAction::Run(args) => Ok(args),
        ParseAction::Help => {
            println!("{USAGE}");
            std::process::exit(0);
        }
    }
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

fn is_preinit_argv0(argv0: &str) -> bool {
    argv0.ends_with("liferaft-preinit")
}

fn is_preinit_invocation() -> bool {
    let argv0 = std::env::args().next().unwrap_or_default();
    is_preinit_argv0(&argv0)
}

/// PID 1 pre-init entrypoint (`rdinit=/liferaft-preinit`) injected by
/// `liferaft-agent` at kexec time. Arms `KEXEC_FILE_ON_CRASH` before the target
/// OS init drops `CAP_SYS_BOOT`, cleans up all temporary files/mounts, and
/// hands PID 1 seamlessly to `/init`.
#[cfg(target_os = "linux")]
fn run_preinit() {
    use std::io::Write;

    let created_proc = !Path::new("/proc").exists();
    let created_sys = !Path::new("/sys").exists();
    let _ = mount_pseudo("proc", "/proc", "proc");
    let _ = mount_pseudo("sysfs", "/sys", "sysfs");
    let _ = liferaft_core::sys::ensure_safe_pid1_stdio();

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
    let _ = std::fs::remove_file(PREINIT_BOOT_META_PATH);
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

    let init_path = c"/init";
    let argv = [init_path.as_ptr(), std::ptr::null()];
    // SAFETY: `init_path` is a static NUL-terminated C string and `argv` is a
    // valid NUL-terminated pointer array alive across `libc::execv`.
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
    let _ = std::fs::create_dir_all(target);
    liferaft_core::sys::mount_fs(
        src,
        Path::new(target),
        fstype,
        liferaft_core::sys::mount_flags::NONE,
    )
    .map_err(|e| e.to_string())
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

fn cmdline_has_flag_in(cmdline: &str, flag: &str) -> bool {
    cmdline.split_whitespace().any(|tok| tok == flag)
}

fn cmdline_has_flag(flag: &str) -> bool {
    std::fs::read_to_string("/proc/cmdline")
        .map(|s| cmdline_has_flag_in(&s, flag))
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
    let live_fdt = std::fs::read("/sys/firmware/fdt").ok();
    let crash_cmdline =
        build_effective_crash_cmdline(&uki.cmdline, &extra_refs, live_fdt.as_deref());

    let source_cmdline = std::fs::read_to_string("/proc/cmdline")
        .unwrap_or_default()
        .trim()
        .to_string();
    let kernel_release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_string();
    let kernel_version = std::fs::read_to_string("/proc/version")
        .unwrap_or_default()
        .trim()
        .to_string();
    let boot_meta = read_preinit_boot_meta();
    let context_bytes = build_crash_context_bytes(
        uki_path,
        reserved,
        args.context_json.as_deref(),
        detect_source_os(),
        source_cmdline,
        kernel_release,
        kernel_version,
        boot_meta,
    );
    let overlay_cpio = build_crash_overlay_cpio(&context_bytes);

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

fn build_effective_crash_cmdline(
    uki_cmdline: &str,
    extra_args: &[&str],
    live_fdt: Option<&[u8]>,
) -> String {
    let base = build_crash_cmdline(uki_cmdline, extra_args);
    match live_fdt {
        Some(fdt) => adjust_cmdline_for_dtb(&base, fdt),
        None => base,
    }
}

fn read_preinit_boot_meta() -> PreinitBootMeta {
    #[cfg(target_os = "linux")]
    let path = Path::new(PREINIT_BOOT_META_PATH);
    #[cfg(not(target_os = "linux"))]
    let path = Path::new("/liferaft-boot-meta.json");

    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PreinitBootMeta>(&raw).ok())
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn build_crash_context_bytes(
    uki_path: &Path,
    reserved: u64,
    context_override: Option<&str>,
    source_os: String,
    source_cmdline: String,
    kernel_release: String,
    kernel_version: String,
    boot_meta: PreinitBootMeta,
) -> Vec<u8> {
    match context_override {
        Some(raw) => raw.as_bytes().to_vec(),
        None => {
            let ctx = DefaultCrashContext {
                armed_by: "liferaft-crashloader",
                arch: std::env::consts::ARCH,
                uki_path: uki_path.display().to_string(),
                source_os,
                source_cmdline,
                kernel_release,
                kernel_version,
                crash_reserved_bytes: reserved,
                host: boot_meta.host,
                target: boot_meta.target,
                mac: boot_meta.mac,
            };
            serde_json::to_vec_pretty(&ctx).unwrap_or_else(|_| b"{}".to_vec())
        }
    }
}

fn build_crash_overlay_cpio(context_bytes: &[u8]) -> Vec<u8> {
    build_newc_archive(&[CpioFile {
        path: "etc/liferaft/crash-context.json",
        mode: 0o644,
        data: context_bytes,
    }])
}

fn detect_source_os_from(
    os_release: Option<&str>,
    has_talos_files: bool,
    proc_version: Option<&str>,
) -> String {
    if let Some(osrel) = os_release {
        for line in osrel.lines() {
            if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                return v.trim_matches('"').to_string();
            }
        }
    }
    if has_talos_files {
        return "Talos Linux".to_string();
    }
    proc_version.unwrap_or("unknown-linux").trim().to_string()
}

fn detect_source_os() -> String {
    let os_release = std::fs::read_to_string("/etc/os-release").ok();
    let has_talos_files =
        Path::new("/sbin/init").exists() && Path::new("/etc/talos-release").exists();
    let proc_version = std::fs::read_to_string("/proc/version").ok();
    detect_source_os_from(
        os_release.as_deref(),
        has_talos_files,
        proc_version.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_defaults_and_all_flags() {
        let defaults = parse_args_from::<[&str; 0], &str>([]).expect("defaults");
        assert_eq!(
            defaults,
            ParseAction::Run(Args {
                uki_path: None,
                esp_device: None,
                esp_mount: PathBuf::from("/run/liferaft-esp"),
                context_json: None,
                extra_cmdline: Vec::new(),
                keep_mounted: false,
                allow_crash_test: false,
                verify_and_crash_test: false,
            })
        );

        let full = parse_args_from([
            "--uki-path",
            "/boot/efi/EFI/Linux/liferaft.efi",
            "--esp-device",
            "/dev/nvme0n1p1",
            "--esp-mount",
            "/mnt/esp",
            "--context-json",
            r#"{"node":"n1"}"#,
            "--extra-cmdline",
            "console=ttyAMA0,115200",
            "--extra-cmdline",
            "debug",
            "--keep-mounted",
            "--allow-crash-test",
            "--verify-and-crash-test",
        ])
        .expect("full args");

        assert_eq!(
            full,
            ParseAction::Run(Args {
                uki_path: Some(PathBuf::from("/boot/efi/EFI/Linux/liferaft.efi")),
                esp_device: Some(PathBuf::from("/dev/nvme0n1p1")),
                esp_mount: PathBuf::from("/mnt/esp"),
                context_json: Some(r#"{"node":"n1"}"#.to_string()),
                extra_cmdline: vec!["console=ttyAMA0,115200".to_string(), "debug".to_string()],
                keep_mounted: true,
                allow_crash_test: true,
                verify_and_crash_test: true,
            })
        );
    }

    #[test]
    fn parse_args_handles_help_and_rejects_missing_or_unknown_flags() {
        assert_eq!(parse_args_from(["--help"]).unwrap(), ParseAction::Help);
        assert_eq!(parse_args_from(["-h"]).unwrap(), ParseAction::Help);

        for flag in [
            "--uki-path",
            "--esp-device",
            "--esp-mount",
            "--context-json",
            "--extra-cmdline",
        ] {
            let err = parse_args_from([flag]).unwrap_err();
            assert!(
                err.contains("requires a value"),
                "expected missing-value error for {flag}, got: {err}"
            );
        }

        let unknown = parse_args_from(["--bogus"]).unwrap_err();
        assert!(unknown.contains("unknown argument: --bogus"));
    }

    #[test]
    fn preinit_argv0_and_cmdline_flag_matching_are_exact() {
        assert!(is_preinit_argv0("/liferaft-preinit"));
        assert!(is_preinit_argv0("liferaft-preinit"));
        assert!(!is_preinit_argv0("/usr/bin/liferaft-crashloader"));
        assert!(!is_preinit_argv0(""));

        let cmdline = "console=ttyS0 liferaft.crash_test=10 crashkernel=512M";
        assert!(!cmdline_has_flag_in(cmdline, "liferaft.crash_test=1"));
        assert!(cmdline_has_flag_in(cmdline, "crashkernel=512M"));
        assert!(cmdline_has_flag_in(
            "root=/dev/vda2 liferaft.crash_test=1 quiet",
            "liferaft.crash_test=1"
        ));
        assert!(!cmdline_has_flag_in("", "liferaft.crash_test=1"));
    }

    #[test]
    fn detect_source_os_respects_precedence_and_fallbacks() {
        let osrel = "NAME=\"Talos\"\nPRETTY_NAME=\"Talos (v1.9.5)\"\nID=talos\n";
        assert_eq!(
            detect_source_os_from(Some(osrel), true, Some("Linux 6.12")),
            "Talos (v1.9.5)"
        );

        let unquoted = "PRETTY_NAME=CustomOS\n";
        assert_eq!(
            detect_source_os_from(Some(unquoted), false, None),
            "CustomOS"
        );

        assert_eq!(
            detect_source_os_from(Some("NAME=NoPretty\n"), true, Some("Linux 6.12")),
            "Talos Linux"
        );

        assert_eq!(
            detect_source_os_from(None, false, Some("  Linux version 6.12.1  \n")),
            "Linux version 6.12.1"
        );

        assert_eq!(detect_source_os_from(None, false, None), "unknown-linux");
    }

    #[test]
    fn builds_default_and_override_crash_context_and_newc_overlay() {
        let default_bytes = build_crash_context_bytes(
            Path::new("/liferaft-crash.efi"),
            536_870_912,
            None,
            "Talos Linux".to_string(),
            "console=ttyAMA0,115200 crashkernel=512M".to_string(),
            "6.18.65-talos".to_string(),
            "Linux version 6.18.65-talos".to_string(),
            PreinitBootMeta {
                host: Some("thinkpad-t490s".to_string()),
                target: Some("talos-v1.14.7".to_string()),
                mac: Some("aa:bb:cc:dd:ee:ff".to_string()),
            },
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&default_bytes).expect("valid default crash context JSON");
        assert_eq!(parsed["armed_by"], "liferaft-crashloader");
        assert_eq!(parsed["kernel_release"], "6.18.65-talos");
        assert_eq!(parsed["kernel_version"], "Linux version 6.18.65-talos");
        assert_eq!(parsed["host"], "thinkpad-t490s");
        assert_eq!(parsed["target"], "talos-v1.14.7");
        assert_eq!(parsed["mac"], "aa:bb:cc:dd:ee:ff");
        assert_eq!(parsed["arch"], std::env::consts::ARCH);
        assert_eq!(parsed["uki_path"], "/liferaft-crash.efi");
        assert_eq!(parsed["source_os"], "Talos Linux");
        assert_eq!(
            parsed["source_cmdline"],
            "console=ttyAMA0,115200 crashkernel=512M"
        );
        assert_eq!(parsed["crash_reserved_bytes"], 536_870_912u64);

        let custom = r#"{"reason":"drill"}"#;
        let override_bytes = build_crash_context_bytes(
            Path::new("/liferaft-crash.efi"),
            1024,
            Some(custom),
            "ignored".to_string(),
            "ignored".to_string(),
            "ignored".to_string(),
            "ignored".to_string(),
            PreinitBootMeta::default(),
        );
        assert_eq!(override_bytes, custom.as_bytes());

        let cpio = build_crash_overlay_cpio(&override_bytes);
        assert!(cpio.starts_with(b"070701"));
        assert!(cpio
            .windows(b"etc/liferaft/crash-context.json".len())
            .any(|w| w == b"etc/liferaft/crash-context.json"));
        assert!(
            cpio.windows(custom.len()).any(|w| w == custom.as_bytes()),
            "CPIO archive must contain crash context payload"
        );
        assert!(cpio
            .windows(b"TRAILER!!!".len())
            .any(|w| w == b"TRAILER!!!"));
    }

    #[test]
    fn arm_from_uki_reports_missing_and_invalid_uki_files() {
        let args = Args::default();
        let missing = std::env::temp_dir().join(format!(
            "liferaft-crashloader-missing-{}.efi",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        let err = arm_from_uki(&missing, 512 * 1024 * 1024, &args).unwrap_err();
        assert!(err.contains("failed to read UKI"));

        let bogus = std::env::temp_dir().join(format!(
            "liferaft-crashloader-bogus-{}.efi",
            std::process::id()
        ));
        std::fs::write(&bogus, b"not-a-pe-uki").unwrap();
        let err = arm_from_uki(&bogus, 512 * 1024 * 1024, &args).unwrap_err();
        let _ = std::fs::remove_file(&bogus);
        assert!(err.contains("failed to extract UKI"));
    }

    #[test]
    fn effective_crash_cmdline_appends_clk_ignore_unused_for_rp1_nexus_sbsa_uart() {
        // Without live FDT, crash cmdline is unchanged.
        let no_fdt =
            build_effective_crash_cmdline("console=tty0 console=ttyAMA0,115200", &[], None);
        assert!(!no_fdt.contains("clk_ignore_unused"));
        assert!(no_fdt.contains("liferaft.mode=crash"));

        // Invalid/non-matching FDT leaves crash cmdline unchanged.
        let non_fdt = build_effective_crash_cmdline(
            "console=tty0 console=ttyAMA0,115200",
            &[],
            Some(b"nope"),
        );
        assert_eq!(non_fdt, no_fdt);

        // Minimal FDT with rp1_nexus -> rp1 -> serial@30000 (arm,sbsa-uart, status=okay).
        fn push_u32(buf: &mut Vec<u8>, v: u32) {
            buf.extend_from_slice(&v.to_be_bytes());
        }
        fn pad4(buf: &mut Vec<u8>) {
            while !buf.len().is_multiple_of(4) {
                buf.push(0);
            }
        }
        fn push_node_begin(buf: &mut Vec<u8>, name: &[u8]) {
            push_u32(buf, 1); // FDT_BEGIN_NODE
            buf.extend_from_slice(name);
            buf.push(0);
            pad4(buf);
        }
        fn push_prop(buf: &mut Vec<u8>, strings: &mut Vec<u8>, name: &[u8], val: &[u8]) {
            let nameoff = strings.len() as u32;
            strings.extend_from_slice(name);
            strings.push(0);
            push_u32(buf, 3); // FDT_PROP
            push_u32(buf, val.len() as u32);
            push_u32(buf, nameoff);
            buf.extend_from_slice(val);
            pad4(buf);
        }
        let mut dt_struct = Vec::new();
        let mut dt_strings = Vec::new();
        push_node_begin(&mut dt_struct, b"");
        push_node_begin(&mut dt_struct, b"rp1_nexus");
        push_node_begin(&mut dt_struct, b"rp1");
        push_node_begin(&mut dt_struct, b"serial@30000");
        push_prop(
            &mut dt_struct,
            &mut dt_strings,
            b"compatible",
            b"arm,sbsa-uart\0",
        );
        push_prop(&mut dt_struct, &mut dt_strings, b"status", b"okay\0");
        for _ in 0..4 {
            push_u32(&mut dt_struct, 2); // FDT_END_NODE
        }
        push_u32(&mut dt_struct, 9); // FDT_END

        let header_size = 40u32;
        let mem_rsvmap_size = 16u32;
        let off_mem_rsvmap = header_size;
        let off_dt_struct = off_mem_rsvmap + mem_rsvmap_size;
        let off_dt_strings = off_dt_struct + dt_struct.len() as u32;
        let totalsize = off_dt_strings + dt_strings.len() as u32;

        let mut fdt = Vec::with_capacity(totalsize as usize);
        for v in [
            0xd00d_feed,
            totalsize,
            off_dt_struct,
            off_dt_strings,
            off_mem_rsvmap,
            17,
            16,
            0,
            dt_strings.len() as u32,
            dt_struct.len() as u32,
        ] {
            push_u32(&mut fdt, v);
        }
        fdt.extend_from_slice(&[0u8; 16]);
        fdt.extend_from_slice(&dt_struct);
        fdt.extend_from_slice(&dt_strings);

        let with_sbsa =
            build_effective_crash_cmdline("console=tty0 console=ttyAMA0,115200", &[], Some(&fdt));
        assert!(
            with_sbsa
                .split_whitespace()
                .any(|t| t == "clk_ignore_unused"),
            "expected clk_ignore_unused for rp1_nexus arm,sbsa-uart, got: {with_sbsa}"
        );
    }
}
