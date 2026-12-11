use std::net::{Ipv4Addr, ToSocketAddrs, UdpSocket};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds between NTP epoch (1900-01-01) and Unix epoch (1970-01-01).
const NTP_UNIX_EPOCH_OFFSET: u64 = 2_208_988_800;
/// Reject timestamps older than 2024-01-01T00:00:00Z as unsynchronized/bogus.
const MIN_VALID_UNIX_SECS: u64 = 1_704_067_200;

/// Fallback anycast & DNS NTP endpoints when neither `LIFERAFT_NTP_SERVERS` nor
/// the LAN default gateway answers.
const FALLBACK_NTP_SERVERS: [&str; 4] = [
    "162.159.200.1:123",
    "162.159.200.123:123",
    "time.cloudflare.com:123",
    "pool.ntp.org:123",
];

/// Parse the active IPv4 default gateway from Linux `/proc/net/route`.
pub(crate) fn parse_default_gateway_from_proc_route(raw: &str) -> Option<Ipv4Addr> {
    for line in raw.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let dest = cols[1];
        let gw_hex = cols[2];
        let flags = u32::from_str_radix(cols[3], 16).ok()?;
        // Destination 0.0.0.0 and RTF_UP (0x1) | RTF_GATEWAY (0x2)
        if dest == "00000000" && (flags & 0x3) == 0x3 {
            let gw_u32 = u32::from_str_radix(gw_hex, 16).ok()?;
            // /proc/net/route prints 32-bit IPv4 addresses in host byte order of
            // network-order bytes; on little-endian CPUs (x86_64/aarch64),
            // `to_le_bytes()` recovers octets `[a, b, c, d]`.
            let octets = gw_u32.to_le_bytes();
            let ip = Ipv4Addr::from(octets);
            if !ip.is_unspecified() {
                return Some(ip);
            }
        }
    }
    None
}

fn read_live_default_gateway() -> Option<Ipv4Addr> {
    let raw = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_default_gateway_from_proc_route(&raw)
}

fn normalize_ntp_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains(':') {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed}:123"))
    }
}

/// Build an ordered, deduplicated list of SNTP server `host:port` candidates.
pub(crate) fn build_sntp_candidates(
    configured: &[String],
    gateway: Option<Ipv4Addr>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |ep: String| {
        if !out.iter().any(|existing| existing == &ep) {
            out.push(ep);
        }
    };

    for item in configured {
        if let Some(ep) = normalize_ntp_endpoint(item) {
            push_unique(ep);
        }
    }
    if let Some(gw) = gateway {
        push_unique(format!("{gw}:123"));
    }
    for fb in FALLBACK_NTP_SERVERS {
        push_unique(fb.to_string());
    }
    out
}

/// Parse and validate a 48-byte RFC 4330 SNTPv4 response packet, returning
/// `(unix_secs, nanos)` from the server Transmit Timestamp.
pub(crate) fn parse_sntp_response(pkt: &[u8]) -> Result<(u64, u32), String> {
    if pkt.len() < 48 {
        return Err(format!("short SNTP packet ({} bytes)", pkt.len()));
    }
    let li = (pkt[0] >> 6) & 0x03;
    let mode = pkt[0] & 0x07;
    let stratum = pkt[1];

    if li == 3 {
        return Err("SNTP server reports unsynchronized clock (LI=3)".to_string());
    }
    if mode != 4 && mode != 5 {
        return Err(format!("unexpected SNTP mode {mode}"));
    }
    if stratum == 0 || stratum >= 16 {
        return Err(format!("invalid SNTP stratum {stratum}"));
    }

    let ntp_secs = u32::from_be_bytes([pkt[40], pkt[41], pkt[42], pkt[43]]) as u64;
    let ntp_frac = u32::from_be_bytes([pkt[44], pkt[45], pkt[46], pkt[47]]) as u64;

    let unix_secs = ntp_secs
        .checked_sub(NTP_UNIX_EPOCH_OFFSET)
        .ok_or_else(|| "SNTP timestamp predates Unix epoch".to_string())?;
    if unix_secs < MIN_VALID_UNIX_SECS {
        return Err(format!("SNTP timestamp {unix_secs} predates 2024-01-01"));
    }
    let nanos = ((ntp_frac.saturating_mul(1_000_000_000)) >> 32) as u32;
    Ok((unix_secs, nanos))
}

/// Query a single SNTPv4 server over UDP with a bounded timeout.
pub(crate) fn query_sntp_server(endpoint: &str, timeout: Duration) -> Result<(u64, u32), String> {
    let addrs: Vec<_> = endpoint
        .to_socket_addrs()
        .map_err(|e| format!("resolve {endpoint}: {e}"))?
        .filter(|a| a.is_ipv4())
        .collect();
    let target = addrs
        .first()
        .copied()
        .ok_or_else(|| format!("no IPv4 address for {endpoint}"))?;

    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("udp bind: {e}"))?;
    sock.set_read_timeout(Some(timeout))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    sock.set_write_timeout(Some(timeout))
        .map_err(|e| format!("set_write_timeout: {e}"))?;

    let mut req = [0u8; 48];
    // LI=0 (no warning), VN=4 (NTPv4), Mode=3 (client)
    req[0] = 0x23;
    sock.send_to(&req, target)
        .map_err(|e| format!("send to {endpoint}: {e}"))?;

    let mut resp = [0u8; 64];
    let (n, _) = sock
        .recv_from(&mut resp)
        .map_err(|e| format!("recv from {endpoint}: {e}"))?;
    parse_sntp_response(&resp[..n])
}

/// Query SNTP candidates until one succeeds, then set Linux `CLOCK_REALTIME`.
pub(crate) fn sync_system_clock_once(
    configured: &[String],
    per_server_timeout: Duration,
) -> Option<(String, u64)> {
    let candidates = build_sntp_candidates(configured, read_live_default_gateway());
    for ep in candidates {
        match query_sntp_server(&ep, per_server_timeout) {
            Ok((unix_secs, nanos)) => {
                match liferaft_core::sys::set_realtime_clock(unix_secs, nanos) {
                    Ok(()) => {
                        println!("[LIFERAFT] CLOCK_SYNCED source={ep} unix={unix_secs}");
                        return Some((ep, unix_secs));
                    }
                    Err(err) => {
                        eprintln!(
                            "[LIFERAFT] WARN clock_settime failed for source={ep} unix={unix_secs}: {err}"
                        );
                        return None;
                    }
                }
            }
            Err(_) => continue,
        }
    }
    None
}

fn current_wall_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Synchronize the system clock on network bring-up (critical for RTC-less
/// boards such as Raspberry Pi 5 where cold and crashkernel boots start at
/// 1970-01-01). Performs one fast bounded attempt inline, then retries in the
/// background every 15 s until synced if initially offline.
pub(crate) fn sync_clock_with_background_retry(configured: Vec<String>) {
    if current_wall_unix_secs() >= MIN_VALID_UNIX_SECS {
        return;
    }
    if sync_system_clock_once(&configured, Duration::from_millis(800)).is_some() {
        return;
    }
    println!(
        "[LIFERAFT] WARN initial SNTP sync deferred (clock unix={}); retrying in background",
        current_wall_unix_secs()
    );
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(15));
        if current_wall_unix_secs() >= MIN_VALID_UNIX_SECS {
            break;
        }
        if sync_system_clock_once(&configured, Duration::from_millis(1500)).is_some() {
            break;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_gateway_from_proc_net_route() {
        let sample = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t010AA8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t000AA8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";
        assert_eq!(
            parse_default_gateway_from_proc_route(sample),
            Some(Ipv4Addr::new(192, 168, 10, 1))
        );
        assert_eq!(
            parse_default_gateway_from_proc_route("Iface\tDestination\n"),
            None
        );
    }

    #[test]
    fn builds_deduplicated_sntp_candidate_list() {
        let configured = vec![
            "192.168.10.1".to_string(),
            "ntp.internal.local:1230".to_string(),
            "".to_string(),
        ];
        let list = build_sntp_candidates(&configured, Some(Ipv4Addr::new(192, 168, 10, 1)));
        assert_eq!(list[0], "192.168.10.1:123");
        assert_eq!(list[1], "ntp.internal.local:1230");
        assert_eq!(
            list.iter()
                .filter(|s| s.as_str() == "192.168.10.1:123")
                .count(),
            1
        );
        assert!(list.iter().any(|s| s == "162.159.200.1:123"));
    }

    #[test]
    fn parses_valid_sntp_v4_response_and_rejects_kod_unsynced_or_stale() {
        let target_unix: u64 = 1_796_980_000; // 2026-12-11
        let ntp_secs = (target_unix + NTP_UNIX_EPOCH_OFFSET) as u32;
        let mut pkt = [0u8; 48];
        pkt[0] = 0x24; // LI=0, VN=4, Mode=4 (server)
        pkt[1] = 2; // Stratum 2
        pkt[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
        pkt[44..48].copy_from_slice(&0x8000_0000u32.to_be_bytes()); // 0.5s

        let (secs, nanos) = parse_sntp_response(&pkt).unwrap();
        assert_eq!(secs, target_unix);
        assert_eq!(nanos, 500_000_000);

        // Short packet rejected
        assert!(parse_sntp_response(&pkt[..47]).is_err());

        // Kiss-o'-Death stratum 0 rejected
        let mut kod = pkt;
        kod[1] = 0;
        assert!(parse_sntp_response(&kod).is_err());

        // Unsynchronized LI=3 rejected
        let mut unsync = pkt;
        unsync[0] = 0xE4;
        assert!(parse_sntp_response(&unsync).is_err());

        // Pre-2024 timestamp rejected
        let mut stale = pkt;
        let stale_ntp = (1_600_000_000u64 + NTP_UNIX_EPOCH_OFFSET) as u32;
        stale[40..44].copy_from_slice(&stale_ntp.to_be_bytes());
        assert!(parse_sntp_response(&stale).is_err());
    }

    #[test]
    fn live_loopback_sntp_udp_roundtrip() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let expected_unix: u64 = 1_796_980_123;
        let ntp_secs = (expected_unix + NTP_UNIX_EPOCH_OFFSET) as u32;

        let handle = thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (n, peer) = server.recv_from(&mut buf).unwrap();
            assert_eq!(n, 48);
            assert_eq!(buf[0], 0x23);
            let mut reply = [0u8; 48];
            reply[0] = 0x24;
            reply[1] = 1;
            reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
            server.send_to(&reply, peer).unwrap();
        });

        let (secs, nanos) = query_sntp_server(&addr.to_string(), Duration::from_secs(2)).unwrap();
        handle.join().unwrap();
        assert_eq!(secs, expected_unix);
        assert_eq!(nanos, 0);
    }
}
