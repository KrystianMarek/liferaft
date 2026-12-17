use crate::console::print_console_banner;
use crate::state::{AgentStatus, NetworkStatus, PreparedWifi};
use liferaft_core::esp::{
    esp_for_readonly_config, normalize_mac_address, render_wpa_supplicant_conf, BootMediaStatus,
    BootedEsp, EspBootstrapConfig,
};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(crate) fn parse_proc_cmdline() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(raw) = std::fs::read_to_string("/proc/cmdline") else {
        return map;
    };
    for tok in raw.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else {
            map.insert(tok.to_string(), "1".to_string());
        }
    }
    map
}

pub(crate) fn list_wired_ifaces() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n != "lo"
                && Path::new(&format!("/sys/class/net/{n}/device")).exists()
                && !Path::new(&format!("/sys/class/net/{n}/wireless")).exists()
        })
        .collect();
    names.sort();
    names
}

pub(crate) fn list_wireless_ifaces() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n != "lo" && Path::new(&format!("/sys/class/net/{n}/wireless")).exists())
        .collect();
    names.sort();
    names
}

pub(crate) fn prepare_wifi_config(esp_cfg: &EspBootstrapConfig) -> Option<PreparedWifi> {
    let (content, ssid_label) = if let Some(ref raw) = esp_cfg.raw_wpa_supplicant_conf {
        (raw.clone(), esp_cfg.wifi.as_ref().map(|w| w.ssid.clone()))
    } else {
        let wifi = esp_cfg.wifi.as_ref()?;
        (render_wpa_supplicant_conf(wifi), Some(wifi.ssid.clone()))
    };

    let _ = std::fs::create_dir_all("/run/wpa_supplicant");
    let conf_path = "/run/wpa_supplicant.conf";
    if let Err(e) = std::fs::write(conf_path, content) {
        eprintln!("[LIFERAFT] WARN failed to write {conf_path}: {e}");
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(conf_path, std::fs::Permissions::from_mode(0o600));
    }
    Some(PreparedWifi {
        conf_path: conf_path.to_string(),
        ssid_label,
    })
}

pub(crate) fn iface_has_carrier(iface: &str) -> bool {
    if let Ok(c) = std::fs::read_to_string(format!("/sys/class/net/{iface}/carrier")) {
        if c.trim() == "1" {
            return true;
        }
    }
    if let Ok(op) = std::fs::read_to_string(format!("/sys/class/net/{iface}/operstate")) {
        if op.trim() == "up" {
            return true;
        }
    }
    false
}

pub(crate) fn read_iface_mac(iface: &str) -> Option<String> {
    let addr = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    let mac = addr.trim().to_string();
    if !mac.is_empty() && mac != "00:00:00:00:00:00" {
        Some(mac)
    } else {
        None
    }
}

pub(crate) fn read_iface_ipv4(iface: &str) -> Option<String> {
    let out = Command::new("/bin/busybox")
        .args(["ip", "-o", "-4", "addr", "show", "dev", iface])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        while let Some(tok) = parts.next() {
            if tok == "inet" {
                if let Some(cidr) = parts.next() {
                    return Some(cidr.split('/').next().unwrap_or(cidr).to_string());
                }
            }
        }
    }
    None
}

pub(crate) fn detect_primary_mac() -> Option<String> {
    let mut wired = list_wired_ifaces();
    wired.sort_by_key(|i| {
        (
            read_iface_ipv4(i).is_none(),
            !iface_has_carrier(i),
            i.clone(),
        )
    });
    for iface in &wired {
        if read_iface_ipv4(iface).is_some() || iface_has_carrier(iface) {
            if let Some(mac) = read_iface_mac(iface) {
                return Some(mac);
            }
        }
    }
    let mut wireless = list_wireless_ifaces();
    wireless.sort_by_key(|i| {
        (
            read_iface_ipv4(i).is_none(),
            !iface_has_carrier(i),
            i.clone(),
        )
    });
    for iface in &wireless {
        if read_iface_ipv4(iface).is_some() || iface_has_carrier(iface) {
            if let Some(mac) = read_iface_mac(iface) {
                return Some(mac);
            }
        }
    }
    for iface in wired.into_iter().chain(wireless) {
        if let Some(mac) = read_iface_mac(&iface) {
            return Some(mac);
        }
    }
    None
}

fn apply_static_ipv4(
    iface: &str,
    ip_cidr: &str,
    gateway: Option<&str>,
    dns: Option<&str>,
    mode: &str,
    wifi_ssid: Option<String>,
) -> NetworkStatus {
    let _ = Command::new("/bin/busybox")
        .args(["ip", "addr", "flush", "dev", iface])
        .status();
    let _ = Command::new("/bin/busybox")
        .args(["ip", "addr", "add", ip_cidr, "dev", iface])
        .status();
    let gw = gateway.or_else(|| {
        if ip_cidr.starts_with("10.0.2.") {
            Some("10.0.2.2")
        } else {
            None
        }
    });
    if let Some(gw_ip) = gw {
        let _ = Command::new("/bin/busybox")
            .args([
                "ip", "route", "replace", "default", "via", gw_ip, "dev", iface,
            ])
            .status();
    }
    if let Some(dns_ip) = dns {
        let _ = std::fs::write("/etc/resolv.conf", format!("nameserver {dns_ip}\n"));
    }
    let mac = read_iface_mac(iface);
    let ipv4 = Some(ip_cidr.split('/').next().unwrap_or(ip_cidr).to_string());
    println!(
        "[LIFERAFT] NET_UP iface={iface} mac={} mode={mode} ip={ip_cidr}",
        mac.as_deref().unwrap_or("unknown")
    );
    NetworkStatus {
        iface: Some(iface.to_string()),
        mac,
        ipv4,
        mode: mode.to_string(),
        wifi_ssid,
        wifi_detail: None,
    }
}

fn run_udhcpc(iface: &str, tries: &str, interval: &str) -> bool {
    Command::new("/bin/busybox")
        .args([
            "udhcpc",
            "-i",
            iface,
            "-n",
            "-q",
            "-t",
            tries,
            "-T",
            interval,
            "-s",
            "/etc/udhcpc.script",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn process_is_alive(pid: &str) -> bool {
    let trimmed = pid.trim();
    !trimmed.is_empty()
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && Path::new(&format!("/proc/{trimmed}")).exists()
}

/// Extract a concise, non-secret summary line from `wpa_supplicant` logs or stderr.
/// Never returns any line that mentions credential fields (`psk`, `passphrase`, `password`, etc.).
pub(crate) fn sanitize_wifi_log_summary(raw: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    let is_sensitive = |lower: &str| {
        lower.contains("psk")
            || lower.contains("passphrase")
            || lower.contains("password")
            || lower.contains("sae_password")
            || lower.contains("network_key")
            || lower.contains("netowrk_key")
    };
    let truncate_line = |s: &str| -> String {
        let compact = s.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out = String::new();
        for ch in compact.chars() {
            if out.len() + ch.len_utf8() > 96 {
                out.push_str("...");
                break;
            }
            out.push(ch);
        }
        out
    };
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if is_sensitive(&lower) {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(truncate_line(trimmed));
        }
        if trimmed.contains("CTRL-EVENT-")
            || trimmed.contains("nl80211:")
            || trimmed.contains("Failed")
            || trimmed.contains("Trying to associate")
            || trimmed.contains("Associated with")
            || trimmed.contains("Authentication with")
            || trimmed.contains("WPA:")
            || trimmed.contains("No network")
            || trimmed.contains("Could not")
            || trimmed.contains("ioctl")
        {
            return Some(truncate_line(trimmed));
        }
    }
    fallback
}

fn read_wpa_log_summary(log_path: &str) -> Option<String> {
    std::fs::read_to_string(log_path)
        .ok()
        .and_then(|s| sanitize_wifi_log_summary(&s))
}

fn connect_wifi(
    wifi: &PreparedWifi,
    static_ip: Option<&str>,
    gateway: Option<&str>,
    dns: Option<&str>,
) -> Result<NetworkStatus, (Option<String>, String)> {
    if !Path::new("/usr/sbin/wpa_supplicant").exists() {
        eprintln!("[LIFERAFT] WARN Wi-Fi configured but /usr/sbin/wpa_supplicant is not present");
        return Err((None, "wpa-binary-missing".to_string()));
    }

    if Path::new("/usr/sbin/rfkill").exists() {
        let _ = Command::new("/usr/sbin/rfkill")
            .args(["unblock", "all"])
            .status();
    }

    // Wait briefly for async firmware load (e.g. iwlwifi + iwlmvm) to register wlan*
    let mut wlans = Vec::new();
    for _ in 0..32 {
        wlans = list_wireless_ifaces();
        if !wlans.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    if wlans.is_empty() {
        eprintln!("[LIFERAFT] WARN Wi-Fi configured but no wireless interface appeared");
        return Err((None, "no-wlan-iface".to_string()));
    }

    let iface = wlans[0].clone();
    let pid_file = "/run/wpa_supplicant.pid";
    let log_file = "/run/wpa_supplicant.log";

    let existing_pid = std::fs::read_to_string(pid_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|p| process_is_alive(p));

    if !(existing_pid.is_some() && iface_has_carrier(&iface)) {
        println!(
            "[LIFERAFT] WIFI_CONNECTING iface={iface} ssid={}",
            wifi.ssid_label.as_deref().unwrap_or("custom-wpa")
        );
        let _ = Command::new("/bin/busybox")
            .args(["ip", "link", "set", &iface, "up"])
            .status();

        if let Some(old_pid) = existing_pid {
            let _ = Command::new("/bin/busybox")
                .args(["kill", &old_pid])
                .status();
            thread::sleep(Duration::from_millis(200));
        }
        let _ = std::fs::remove_file(format!("/run/wpa_supplicant/{iface}"));
        let _ = std::fs::remove_file(log_file);

        let launch = Command::new("/usr/sbin/wpa_supplicant")
            .args([
                "-B",
                "-i",
                &iface,
                "-c",
                &wifi.conf_path,
                "-D",
                "nl80211",
                "-P",
                pid_file,
                "-f",
                log_file,
            ])
            .output();
        match launch {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = String::from_utf8_lossy(&out.stdout);
                let summary = sanitize_wifi_log_summary(&format!("{stdout}\n{stderr}"))
                    .or_else(|| read_wpa_log_summary(log_file))
                    .unwrap_or_else(|| format!("exit={}", out.status));
                let detail = format!("wpa-start-failed: {summary}");
                eprintln!("[LIFERAFT] WARN wpa_supplicant failed to start on {iface}: {summary}");
                return Err((Some(iface), detail));
            }
            Err(e) => {
                let detail = format!("wpa-exec-failed: {e}");
                eprintln!("[LIFERAFT] WARN wpa_supplicant exec failed on {iface}: {e}");
                return Err((Some(iface), detail));
            }
        }

        let mut associated = false;
        let mut exited_early = false;
        for step in 0..50 {
            if iface_has_carrier(&iface) {
                associated = true;
                break;
            }
            if step >= 4 {
                let alive = std::fs::read_to_string(pid_file)
                    .ok()
                    .is_some_and(|p| process_is_alive(&p));
                if !alive {
                    exited_early = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(500));
        }
        if !associated {
            let reason = read_wpa_log_summary(log_file);
            let prefix = if exited_early {
                "wpa-exited"
            } else {
                "assoc-timeout"
            };
            let detail = match reason {
                Some(r) => format!("{prefix}: {r}"),
                None => prefix.to_string(),
            };
            eprintln!("[LIFERAFT] WARN Wi-Fi did not associate on {iface} ({detail})");
            return Err((Some(iface), detail));
        }
        println!(
            "[LIFERAFT] WIFI_ASSOCIATED iface={iface} ssid={}",
            wifi.ssid_label.as_deref().unwrap_or("custom-wpa")
        );
    }

    if let Some(ip_cidr) = static_ip {
        return Ok(apply_static_ipv4(
            &iface,
            ip_cidr,
            gateway,
            dns,
            "wifi-static",
            wifi.ssid_label.clone(),
        ));
    }

    if run_udhcpc(&iface, "6", "2") {
        let mac = read_iface_mac(&iface);
        let ipv4 = read_iface_ipv4(&iface);
        println!(
            "[LIFERAFT] NET_UP iface={iface} mac={} mode=wifi-dhcp ssid={} ip={}",
            mac.as_deref().unwrap_or("unknown"),
            wifi.ssid_label.as_deref().unwrap_or("custom-wpa"),
            ipv4.as_deref().unwrap_or("unknown")
        );
        return Ok(NetworkStatus {
            iface: Some(iface),
            mac,
            ipv4,
            mode: "wifi-dhcp".to_string(),
            wifi_ssid: wifi.ssid_label.clone(),
            wifi_detail: None,
        });
    }

    eprintln!("[LIFERAFT] WARN Wi-Fi associated on {iface} but DHCP did not obtain a lease");
    Err((Some(iface), "associated-no-dhcp".to_string()))
}

pub(crate) fn resolve_readonly_config_esp<F>(
    crash_mode: bool,
    boot_media: &BootMediaStatus,
    crash_esp_probe: F,
) -> Option<BootedEsp>
where
    F: FnOnce() -> Option<BootedEsp>,
{
    if crash_mode {
        crash_esp_probe()
    } else {
        esp_for_readonly_config(boot_media).cloned()
    }
}

/// Discover wired NICs, bring newly appearing interfaces up, and keep
/// re-scanning on every carrier-wait tick so late-arriving USB Ethernet
/// adapters (e.g. RTL8153 after crash-kernel `reset_devices`) are not
/// masked by an already-present unplugged onboard PCI NIC.
pub(crate) fn discover_wired_ifaces_with_carrier<FL, FU, FC, FS>(
    probe_steps: usize,
    carrier_steps: usize,
    mut list_ifaces: FL,
    mut bring_up: FU,
    mut has_carrier: FC,
    mut sleep_ms: FS,
) -> Vec<String>
where
    FL: FnMut() -> Vec<String>,
    FU: FnMut(&str),
    FC: FnMut(&str) -> bool,
    FS: FnMut(u64),
{
    let mut wired = Vec::new();
    for _ in 0..probe_steps {
        wired = list_ifaces();
        if !wired.is_empty() {
            break;
        }
        sleep_ms(200);
    }

    let mut brought_up = std::collections::BTreeSet::new();
    for iface in &wired {
        if brought_up.insert(iface.clone()) {
            bring_up(iface);
        }
    }

    for step in 0..carrier_steps {
        let latest = list_ifaces();
        for iface in &latest {
            if brought_up.insert(iface.clone()) {
                bring_up(iface);
            }
        }
        if !latest.is_empty() {
            wired = latest;
        }
        if wired.iter().any(|i| has_carrier(i)) {
            break;
        }
        if step + 1 < carrier_steps {
            sleep_ms(250);
        }
    }

    wired
}

/// Number of 250ms ticks to wait for any wired NIC to assert carrier before
/// falling back to the first enumerated interface. 2.5GbE PHYs (e.g. Realtek
/// RTL8125 via `r8169`) can take 3.5-4.5s to finish firmware load + link
/// auto-negotiation, so normal wired and USB boots allow 24 ticks (~6.0s)
/// while still breaking out immediately once any port reports carrier.
pub(crate) fn wired_carrier_wait_steps(
    is_usb_bootstrap: bool,
    crash_mode: bool,
    has_wifi: bool,
) -> usize {
    if crash_mode {
        if has_wifi {
            24
        } else {
            32
        }
    } else if is_usb_bootstrap {
        24
    } else if has_wifi {
        16
    } else {
        24
    }
}

/// Filter discovered wired interfaces by an optional pinned MAC address.
///
/// - When `pinned_mac` is `None`, all wired interfaces are returned unchanged.
/// - When `pinned_mac` is `Some(raw)`, only interfaces whose MAC normalizes to
///   the canonical target MAC are returned. Malformed or unmatched MACs return
///   an empty list so callers fail closed instead of binding an unintended NIC.
pub(crate) fn select_wired_ifaces_for_mac<FM>(
    wired: Vec<String>,
    pinned_mac: Option<&str>,
    mut read_mac: FM,
) -> Vec<String>
where
    FM: FnMut(&str) -> Option<String>,
{
    let Some(raw_pin) = pinned_mac else {
        return wired;
    };
    let Ok(target_mac) = normalize_mac_address(raw_pin) else {
        return Vec::new();
    };
    wired
        .into_iter()
        .filter(|iface| {
            read_mac(iface)
                .and_then(|m| normalize_mac_address(&m).ok())
                .is_some_and(|m| m == target_mac)
        })
        .collect()
}

pub(crate) fn configure_network(
    static_ip: Option<&str>,
    gateway: Option<&str>,
    dns: Option<&str>,
    pinned_mac: Option<&str>,
    is_usb_bootstrap: bool,
    crash_mode: bool,
    wifi: Option<&PreparedWifi>,
) -> NetworkStatus {
    let _ = Command::new("/bin/busybox")
        .args(["ip", "link", "set", "lo", "up"])
        .status();

    let pinned_valid = match pinned_mac {
        Some(raw) => match normalize_mac_address(raw) {
            Ok(canon) => {
                println!("[LIFERAFT] NET_MAC_PIN target={canon}");
                true
            }
            Err(err) => {
                eprintln!(
                    "[LIFERAFT] ERROR invalid LIFERAFT_NET_MAC='{raw}' ({err}); failing closed without binding any NIC"
                );
                false
            }
        },
        None => true,
    };

    if pinned_mac.is_some() && !pinned_valid {
        return NetworkStatus {
            mode: "mac-pin-invalid".to_string(),
            ..Default::default()
        };
    }

    let probe_steps = if crash_mode {
        25
    } else if wifi.is_some() && pinned_mac.is_none() {
        10
    } else {
        25
    };
    let carrier_steps = wired_carrier_wait_steps(
        is_usb_bootstrap,
        crash_mode,
        wifi.is_some() && pinned_mac.is_none(),
    );

    let mut wired = discover_wired_ifaces_with_carrier(
        probe_steps,
        carrier_steps,
        || select_wired_ifaces_for_mac(list_wired_ifaces(), pinned_mac, read_iface_mac),
        |iface| {
            let _ = Command::new("/bin/busybox")
                .args(["ip", "link", "set", iface, "up"])
                .status();
        },
        iface_has_carrier,
        |ms| thread::sleep(Duration::from_millis(ms)),
    );

    wired.sort_by_key(|i| (!iface_has_carrier(i), i.clone()));
    let wired_has_carrier = wired.iter().any(|i| iface_has_carrier(i));

    if let Some(pin) = pinned_mac {
        if wired.is_empty() {
            let discovered: Vec<String> = list_wired_ifaces()
                .into_iter()
                .map(|i| {
                    let m = read_iface_mac(&i).unwrap_or_else(|| "unknown".to_string());
                    format!("{i}={m}")
                })
                .collect();
            eprintln!(
                "[LIFERAFT] WARN pinned MAC {pin} matched no wired interface (discovered: [{}]); failing closed to background retry",
                discovered.join(", ")
            );
            return NetworkStatus {
                mode: "mac-pin-pending".to_string(),
                ..Default::default()
            };
        }
    }

    if let Some(ip_cidr) = static_ip {
        if wired_has_carrier || ((wifi.is_none() || pinned_mac.is_some()) && !wired.is_empty()) {
            return apply_static_ipv4(&wired[0], ip_cidr, gateway, dns, "static", None);
        }
    }

    if !wired.is_empty() && (wired_has_carrier || wifi.is_none() || pinned_mac.is_some()) {
        let dhcp_tries = if is_usb_bootstrap { "6" } else { "5" };
        let dhcp_interval = if is_usb_bootstrap { "2" } else { "1" };
        for iface in &wired {
            if wifi.is_some() && pinned_mac.is_none() && !iface_has_carrier(iface) {
                continue;
            }
            if run_udhcpc(iface, dhcp_tries, dhcp_interval) {
                let mac = read_iface_mac(iface);
                let ipv4 = read_iface_ipv4(iface);
                println!(
                    "[LIFERAFT] NET_UP iface={iface} mac={} mode=dhcp ip={}",
                    mac.as_deref().unwrap_or("unknown"),
                    ipv4.as_deref().unwrap_or("unknown")
                );
                return NetworkStatus {
                    iface: Some(iface.clone()),
                    mac,
                    ipv4,
                    mode: "dhcp".to_string(),
                    wifi_ssid: None,
                    wifi_detail: None,
                };
            }
        }
    }

    let mut wifi_err_iface: Option<String> = None;
    let mut wifi_err_detail: Option<String> = None;
    if pinned_mac.is_none() {
        if let Some(wifi_cfg) = wifi {
            match connect_wifi(wifi_cfg, static_ip, gateway, dns) {
                Ok(net) => return net,
                Err((iface, detail)) => {
                    wifi_err_iface = iface;
                    wifi_err_detail = Some(detail);
                }
            }
        }
    }

    let primary = if pinned_mac.is_some() {
        wired.first().cloned()
    } else if wifi.is_some() && !wired_has_carrier {
        wifi_err_iface
            .or_else(|| list_wireless_ifaces().into_iter().next())
            .or_else(|| wired.first().cloned())
    } else {
        wired
            .first()
            .cloned()
            .or_else(|| list_wireless_ifaces().into_iter().next())
    };
    let Some(primary) = primary else {
        eprintln!("[LIFERAFT] WARN no physical wired or wireless network interface found");
        return NetworkStatus {
            mode: "no-nic".to_string(),
            wifi_ssid: wifi.and_then(|w| w.ssid_label.clone()),
            wifi_detail: wifi_err_detail,
            ..Default::default()
        };
    };

    let mac = read_iface_mac(&primary);
    if is_usb_bootstrap || (crash_mode && !wired_has_carrier) || pinned_mac.is_some() {
        let pending_mode = if wifi.is_some() && pinned_mac.is_none() {
            "wifi-pending"
        } else {
            "dhcp-pending"
        };
        eprintln!(
            "[LIFERAFT] WARN network not yet ready (mode={pending_mode}); retrying in background"
        );
        NetworkStatus {
            iface: Some(primary),
            mac,
            ipv4: None,
            mode: pending_mode.to_string(),
            wifi_ssid: wifi.and_then(|w| w.ssid_label.clone()),
            wifi_detail: wifi_err_detail,
        }
    } else {
        let _ = Command::new("/bin/busybox")
            .args(["ip", "addr", "add", "10.0.2.15/24", "dev", &primary])
            .status();
        let _ = Command::new("/bin/busybox")
            .args(["ip", "route", "add", "default", "via", "10.0.2.2"])
            .status();
        println!("[LIFERAFT] NET_UP iface={primary} mode=fallback-slirp ip=10.0.2.15/24");
        NetworkStatus {
            iface: Some(primary),
            mac,
            ipv4: Some("10.0.2.15".to_string()),
            mode: "fallback-slirp".to_string(),
            wifi_ssid: None,
            wifi_detail: None,
        }
    }
}

pub(crate) fn spawn_background_network_retry(
    status: Arc<Mutex<AgentStatus>>,
    static_ip: Option<String>,
    gateway: Option<String>,
    dns: Option<String>,
    pinned_mac: Option<String>,
    wifi: Option<PreparedWifi>,
    retry_interval_secs: u64,
) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(retry_interval_secs.max(1)));
        let mut wired =
            select_wired_ifaces_for_mac(list_wired_ifaces(), pinned_mac.as_deref(), read_iface_mac);
        for iface in &wired {
            let _ = Command::new("/bin/busybox")
                .args(["ip", "link", "set", iface, "up"])
                .status();
        }
        wired.sort_by_key(|i| (!iface_has_carrier(i), i.clone()));
        for iface in &wired {
            if !iface_has_carrier(iface) {
                continue;
            }
            if let Some(ref ip_cidr) = static_ip {
                let net = apply_static_ipv4(
                    iface,
                    ip_cidr,
                    gateway.as_deref(),
                    dns.as_deref(),
                    "static",
                    None,
                );
                crate::state::lock_or_recover(&status).network = net;
                print_console_banner(&status);
                return;
            }
            if run_udhcpc(iface, "3", "2") {
                let mac = read_iface_mac(iface);
                let ipv4 = read_iface_ipv4(iface);
                println!(
                    "[LIFERAFT] NET_UP iface={iface} mac={} mode=dhcp ip={}",
                    mac.as_deref().unwrap_or("unknown"),
                    ipv4.as_deref().unwrap_or("unknown")
                );
                crate::state::lock_or_recover(&status).network = NetworkStatus {
                    iface: Some(iface.clone()),
                    mac,
                    ipv4,
                    mode: "dhcp".to_string(),
                    wifi_ssid: None,
                    wifi_detail: None,
                };
                print_console_banner(&status);
                return;
            }
        }
        if pinned_mac.is_none() {
            if let Some(ref wifi_cfg) = wifi {
                match connect_wifi(
                    wifi_cfg,
                    static_ip.as_deref(),
                    gateway.as_deref(),
                    dns.as_deref(),
                ) {
                    Ok(net) => {
                        crate::state::lock_or_recover(&status).network = net;
                        print_console_banner(&status);
                        return;
                    }
                    Err((wlan_iface, detail)) => {
                        let changed = {
                            let mut guard = crate::state::lock_or_recover(&status);
                            let prev = guard.network.clone();
                            if let Some(iface) = wlan_iface {
                                guard.network.mac = read_iface_mac(&iface);
                                guard.network.iface = Some(iface);
                            }
                            guard.network.wifi_detail = Some(detail);
                            guard.network != prev
                        };
                        if changed {
                            print_console_banner(&status);
                        }
                    }
                }
            }
        }
    });
}

pub(crate) fn start_dropbear_if_present(authorized_keys: Option<&str>) -> String {
    if !Path::new("/usr/sbin/dropbear").exists() {
        return "absent".to_string();
    }
    let _ = std::fs::create_dir_all("/etc/dropbear");

    let key_only = if let Some(keys) = authorized_keys {
        install_authorized_keys(keys).is_ok()
    } else {
        false
    };

    let args: &[&str] = if key_only {
        &["-R", "-E", "-s", "-g", "-p", "22"]
    } else {
        &["-R", "-E", "-B", "-p", "22"]
    };
    let mode = if key_only { "key-only" } else { "dev-open" };

    match Command::new("/usr/sbin/dropbear").args(args).spawn() {
        Ok(_) => {
            println!("[LIFERAFT] DEV_SSH_STARTED port=22 mode={mode}");
            mode.to_string()
        }
        Err(e) => {
            eprintln!("[LIFERAFT] WARN dropbear launch failed: {e}");
            "failed".to_string()
        }
    }
}

fn install_authorized_keys(keys: &str) -> Result<(), String> {
    let ssh_dir = Path::new("/root/.ssh");
    let keys_file = ssh_dir.join("authorized_keys");
    std::fs::create_dir_all(ssh_dir).map_err(|e| e.to_string())?;
    std::fs::write(&keys_file, keys).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(ssh_dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::set_permissions(&keys_file, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}
