//! Static CLI for Ed25519/SHA-256-verified Partition 1 ESP `liferaft` UKI
//! upgrades, inspection, signing, and rollback from a running target OS
//! (Talos Kubernetes Job, Ubuntu/Flatcar/Debian SSH, or local directory).

use base64::Engine as _;
use liferaft_core::boot_target::ManifestSignatureVerifier;
use liferaft_core::esp::{
    discover_esp_device_with_retry, mount_vfat_ro, mount_vfat_rw, unmount_path,
};
use liferaft_core::uki::validate_uki_pe_for_arch;
use liferaft_core::uki_upgrade::{
    apply_uki_upgrade, detect_host_arch, detect_host_board, inspect_esp_ukis, rollback_uki_upgrade,
    sha256_hex_bytes, UkiReleaseManifest, UkiUpgradeOptions, UKI_RELEASE_API_VERSION,
    UKI_RELEASE_KIND,
};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_SIG_BYTES: usize = 4096;
const MAX_UKI_BYTES: usize = 128 * 1024 * 1024;
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> &'static str {
    "Usage:
  liferaft-uki-upgrade inspect [--esp-dir <path> | --esp-dev <dev>] [--arch <arch>] [--board <board>]
  liferaft-uki-upgrade apply (--manifest-url <url> | --manifest-file <path>)
                             [--uki-url <url> | --uki-file <path>]
                             [--sig-url <url> | --sig-file <path>]
                             [--pubkey <path>] [--expected-sha256 <hex>]
                             [--esp-dir <path> | --esp-dev <dev>]
                             [--arch <arch>] [--board <board>]
                             [--dry-run] [--require-backup] [--allow-unsigned-dev]
  liferaft-uki-upgrade rollback [--esp-dir <path> | --esp-dev <dev>] [--dry-run]
  liferaft-uki-upgrade sign --uki <path> --key <ed25519-pkcs8-pem> --version <ver>
                            --arch <aarch64|x86_64> --board <rpi5|generic-aarch64|generic-x86_64>
                            --profile <prod|dev> --out-dir <dir>
                            [--git-commit <sha>] [--min-esp-free-mib <n>]
                            [--install-path <rel>]... [--remove-obsolete <rel>]...
                            [--write-pubkey]"
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        println!("{}", usage());
        return Ok(());
    };
    match cmd {
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        "inspect" => cmd_inspect(&args[1..]),
        "apply" => cmd_apply(&args[1..]),
        "rollback" => cmd_rollback(&args[1..]),
        "sign" => cmd_sign(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'\n\n{}", usage())),
    }
}

struct EspMountGuard {
    root: PathBuf,
    mounted_here: bool,
}

impl EspMountGuard {
    fn open(
        esp_dir: Option<&Path>,
        esp_dev: Option<&Path>,
        writable: bool,
    ) -> Result<Self, String> {
        if let Some(dir) = esp_dir {
            return Ok(Self {
                root: dir.to_path_buf(),
                mounted_here: false,
            });
        }
        let dev = match esp_dev {
            Some(d) => d.to_path_buf(),
            None => discover_esp_device_with_retry(10, 200).ok_or_else(|| {
                "failed to auto-discover Partition 1 GPT ESP (pass --esp-dev or --esp-dir)"
                    .to_string()
            })?,
        };
        let mount_dir = std::env::temp_dir().join(format!(
            "liferaft-uki-upgrade-esp-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        if writable {
            mount_vfat_rw(&dev, &mount_dir)?;
        } else {
            mount_vfat_ro(&dev, &mount_dir)?;
        }
        Ok(Self {
            root: mount_dir,
            mounted_here: true,
        })
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for EspMountGuard {
    fn drop(&mut self) {
        if self.mounted_here {
            let _ = unmount_path(&self.root);
            let _ = fs::remove_dir(&self.root);
        }
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn cmd_inspect(args: &[String]) -> Result<(), String> {
    let mut esp_dir: Option<PathBuf> = None;
    let mut esp_dev: Option<PathBuf> = None;
    let mut arch: Option<String> = None;
    let mut board: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--esp-dir" => esp_dir = Some(PathBuf::from(next_val(args, &mut i, "--esp-dir")?)),
            "--esp-dev" => esp_dev = Some(PathBuf::from(next_val(args, &mut i, "--esp-dev")?)),
            "--arch" => arch = Some(next_val(args, &mut i, "--arch")?.to_string()),
            "--board" => board = Some(next_val(args, &mut i, "--board")?.to_string()),
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown flag '{other}' for inspect")),
        }
        i += 1;
    }

    let guard = EspMountGuard::open(esp_dir.as_deref(), esp_dev.as_deref(), false)?;
    let host_arch = arch.unwrap_or_else(|| detect_host_arch().to_string());
    let host_board = board.unwrap_or_else(detect_host_board);
    let inv = inspect_esp_ukis(guard.path(), &host_arch, &host_board)?;
    let out = serde_json::to_string_pretty(&inv)
        .map_err(|e| format!("failed to serialize inventory: {e}"))?;
    println!("{out}");
    Ok(())
}

fn cmd_apply(args: &[String]) -> Result<(), String> {
    let mut esp_dir: Option<PathBuf> = None;
    let mut esp_dev: Option<PathBuf> = None;
    let mut manifest_url: Option<String> = None;
    let mut manifest_file: Option<PathBuf> = None;
    let mut uki_url: Option<String> = None;
    let mut uki_file: Option<PathBuf> = None;
    let mut sig_url: Option<String> = None;
    let mut sig_file: Option<PathBuf> = None;
    let mut pubkey_path: Option<PathBuf> = None;
    let mut expected_sha256: Option<String> = None;
    let mut arch: Option<String> = None;
    let mut board: Option<String> = None;
    let mut dry_run = false;
    let mut require_backup = false;
    let mut allow_unsigned_dev = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--esp-dir" => esp_dir = Some(PathBuf::from(next_val(args, &mut i, "--esp-dir")?)),
            "--esp-dev" => esp_dev = Some(PathBuf::from(next_val(args, &mut i, "--esp-dev")?)),
            "--manifest-url" => {
                manifest_url = Some(next_val(args, &mut i, "--manifest-url")?.to_string())
            }
            "--manifest-file" => {
                manifest_file = Some(PathBuf::from(next_val(args, &mut i, "--manifest-file")?))
            }
            "--uki-url" => uki_url = Some(next_val(args, &mut i, "--uki-url")?.to_string()),
            "--uki-file" => uki_file = Some(PathBuf::from(next_val(args, &mut i, "--uki-file")?)),
            "--sig-url" => sig_url = Some(next_val(args, &mut i, "--sig-url")?.to_string()),
            "--sig-file" => sig_file = Some(PathBuf::from(next_val(args, &mut i, "--sig-file")?)),
            "--pubkey" => pubkey_path = Some(PathBuf::from(next_val(args, &mut i, "--pubkey")?)),
            "--expected-sha256" => {
                expected_sha256 = Some(next_val(args, &mut i, "--expected-sha256")?.to_string())
            }
            "--arch" => arch = Some(next_val(args, &mut i, "--arch")?.to_string()),
            "--board" => board = Some(next_val(args, &mut i, "--board")?.to_string()),
            "--dry-run" => dry_run = true,
            "--require-backup" => require_backup = true,
            "--allow-unsigned-dev" => allow_unsigned_dev = true,
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown flag '{other}' for apply")),
        }
        i += 1;
    }

    if manifest_url.is_none() && manifest_file.is_none() {
        return Err("apply requires either --manifest-url or --manifest-file".to_string());
    }

    let manifest_raw = match (&manifest_url, &manifest_file) {
        (Some(url), _) => fetch_url_bytes(url, MAX_MANIFEST_BYTES)?,
        (None, Some(path)) => fs::read(path)
            .map_err(|e| format!("failed to read manifest {}: {e}", path.display()))?,
        _ => unreachable!(),
    };
    let parsed_manifest: UkiReleaseManifest = serde_json::from_slice(&manifest_raw)
        .map_err(|e| format!("invalid UkiRelease manifest JSON: {e}"))?;

    let guard = EspMountGuard::open(esp_dir.as_deref(), esp_dev.as_deref(), !dry_run)?;

    let pubkey_bytes = load_verifying_pubkey(guard.path(), pubkey_path.as_deref())?;

    let sig_bytes: Option<Vec<u8>> = if let Some(ref url) = sig_url {
        Some(fetch_url_bytes(url, MAX_SIG_BYTES)?)
    } else if let Some(ref path) = sig_file {
        Some(
            fs::read(path)
                .map_err(|e| format!("failed to read signature {}: {e}", path.display()))?,
        )
    } else if pubkey_bytes.is_some() {
        if let Some(ref m_url) = manifest_url {
            let derived = sibling_url(m_url, "uki-manifest.sig");
            fetch_url_bytes(&derived, MAX_SIG_BYTES).ok()
        } else if let Some(ref m_file) = manifest_file {
            let sibling = m_file.with_file_name("uki-manifest.sig");
            fs::read(&sibling).ok()
        } else {
            None
        }
    } else {
        None
    };

    let uki_bytes = if let Some(ref url) = uki_url {
        fetch_url_bytes(url, MAX_UKI_BYTES)?
    } else if let Some(ref path) = uki_file {
        fs::read(path).map_err(|e| format!("failed to read UKI {}: {e}", path.display()))?
    } else if let Some(ref m_url) = manifest_url {
        let derived = sibling_url(m_url, &parsed_manifest.filename);
        fetch_url_bytes(&derived, MAX_UKI_BYTES)?
    } else if let Some(ref m_file) = manifest_file {
        let sibling = m_file.with_file_name(&parsed_manifest.filename);
        fs::read(&sibling).map_err(|e| format!("failed to read UKI {}: {e}", sibling.display()))?
    } else {
        return Err("could not determine UKI artifact source".to_string());
    };

    let verify_closure = |msg: &[u8], sig: &[u8]| -> Result<(), String> {
        let pk = pubkey_bytes
            .as_deref()
            .ok_or_else(|| "Ed25519 public key not configured".to_string())?;
        verify_ed25519_signature(pk, msg, sig)
    };
    let verifier: Option<ManifestSignatureVerifier<'_>> =
        pubkey_bytes.as_ref().map(|_| &verify_closure as _);

    let opts = UkiUpgradeOptions {
        host_arch: arch,
        host_board: board,
        expected_sha256,
        allow_unsigned_dev,
        dry_run,
        require_backup,
        free_bytes_override: None,
    };

    let res = apply_uki_upgrade(
        guard.path(),
        &manifest_raw,
        sig_bytes.as_deref(),
        &uki_bytes,
        verifier,
        &opts,
    )?;
    let out = serde_json::to_string_pretty(&res)
        .map_err(|e| format!("failed to serialize upgrade result: {e}"))?;
    println!("{out}");
    Ok(())
}

fn cmd_rollback(args: &[String]) -> Result<(), String> {
    let mut esp_dir: Option<PathBuf> = None;
    let mut esp_dev: Option<PathBuf> = None;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--esp-dir" => esp_dir = Some(PathBuf::from(next_val(args, &mut i, "--esp-dir")?)),
            "--esp-dev" => esp_dev = Some(PathBuf::from(next_val(args, &mut i, "--esp-dev")?)),
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown flag '{other}' for rollback")),
        }
        i += 1;
    }

    let guard = EspMountGuard::open(esp_dir.as_deref(), esp_dev.as_deref(), !dry_run)?;
    let res = rollback_uki_upgrade(guard.path(), dry_run)?;
    let out = serde_json::to_string_pretty(&res)
        .map_err(|e| format!("failed to serialize rollback result: {e}"))?;
    println!("{out}");
    Ok(())
}

fn cmd_sign(args: &[String]) -> Result<(), String> {
    let mut uki_path: Option<PathBuf> = None;
    let mut key_path: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    let mut git_commit: Option<String> = None;
    let mut arch: Option<String> = None;
    let mut board: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut min_esp_free_mib: Option<u64> = None;
    let mut install_paths: Vec<String> = Vec::new();
    let mut remove_obsolete_paths: Vec<String> = Vec::new();
    let mut write_pubkey = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--uki" => uki_path = Some(PathBuf::from(next_val(args, &mut i, "--uki")?)),
            "--key" => key_path = Some(PathBuf::from(next_val(args, &mut i, "--key")?)),
            "--version" => version = Some(next_val(args, &mut i, "--version")?.to_string()),
            "--git-commit" => {
                git_commit = Some(next_val(args, &mut i, "--git-commit")?.to_string())
            }
            "--arch" => arch = Some(next_val(args, &mut i, "--arch")?.to_string()),
            "--board" => board = Some(next_val(args, &mut i, "--board")?.to_string()),
            "--profile" => profile = Some(next_val(args, &mut i, "--profile")?.to_string()),
            "--out-dir" => out_dir = Some(PathBuf::from(next_val(args, &mut i, "--out-dir")?)),
            "--min-esp-free-mib" => {
                min_esp_free_mib = Some(
                    next_val(args, &mut i, "--min-esp-free-mib")?
                        .parse::<u64>()
                        .map_err(|_| "invalid --min-esp-free-mib")?,
                );
            }
            "--install-path" => {
                install_paths.push(next_val(args, &mut i, "--install-path")?.to_string())
            }
            "--remove-obsolete" => {
                remove_obsolete_paths.push(next_val(args, &mut i, "--remove-obsolete")?.to_string())
            }
            "--write-pubkey" => write_pubkey = true,
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown flag '{other}' for sign")),
        }
        i += 1;
    }

    let uki_path = uki_path.ok_or("--uki is required")?;
    let key_path = key_path.ok_or("--key is required")?;
    let version = version.ok_or("--version is required")?;
    let arch = arch.ok_or("--arch is required")?;
    let board = board.ok_or("--board is required")?;
    let profile = profile.ok_or("--profile is required")?;
    let out_dir = out_dir.ok_or("--out-dir is required")?;

    let uki_bytes = fs::read(&uki_path)
        .map_err(|e| format!("failed to read UKI {}: {e}", uki_path.display()))?;
    let pe_meta = validate_uki_pe_for_arch(&uki_bytes, &arch, Some(&profile))
        .map_err(|e| format!("UKI validation failed before signing: {e}"))?;

    let filename = uki_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid --uki filename")?
        .to_string();

    let manifest = UkiReleaseManifest {
        api_version: UKI_RELEASE_API_VERSION.to_string(),
        kind: UKI_RELEASE_KIND.to_string(),
        version,
        git_commit,
        arch,
        board,
        profile,
        kernel_version: pe_meta.uname,
        filename: filename.clone(),
        size_bytes: uki_bytes.len() as u64,
        sha256: sha256_hex_bytes(&uki_bytes),
        min_esp_free_mib,
        install_paths,
        remove_obsolete_paths,
    };
    manifest.validate()?;

    let key_raw = fs::read(&key_path)
        .map_err(|e| format!("failed to read signing key {}: {e}", key_path.display()))?;
    let keypair = load_ed25519_keypair(&key_raw)?;

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("failed to serialize manifest: {e}"))?;
    let sig = keypair.sign(&manifest_bytes);
    let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());

    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
    let dst_uki = out_dir.join(&filename);
    if fs::canonicalize(&uki_path).ok() != fs::canonicalize(&dst_uki).ok() {
        fs::write(&dst_uki, &uki_bytes)
            .map_err(|e| format!("failed to write {}: {e}", dst_uki.display()))?;
    }
    fs::write(out_dir.join("uki-manifest.json"), &manifest_bytes)
        .map_err(|e| format!("failed to write uki-manifest.json: {e}"))?;
    fs::write(out_dir.join("uki-manifest.sig"), format!("{sig_b64}\n"))
        .map_err(|e| format!("failed to write uki-manifest.sig: {e}"))?;

    if write_pubkey {
        let pub_pem = encode_ed25519_spki_pem(keypair.public_key().as_ref());
        fs::write(out_dir.join("uki-signing.pub"), pub_pem)
            .map_err(|e| format!("failed to write uki-signing.pub: {e}"))?;
    }

    println!("{}", String::from_utf8_lossy(&manifest_bytes));
    Ok(())
}

fn sibling_url(manifest_url: &str, sibling: &str) -> String {
    match manifest_url.rsplit_once('/') {
        Some((prefix, _)) => format!("{prefix}/{sibling}"),
        None => sibling.to_string(),
    }
}

fn fetch_url_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .build();
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("HTTP GET {url} failed: {e}"))?;
    let mut out = Vec::new();
    resp.into_reader()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| format!("failed reading HTTP body from {url}: {e}"))?;
    if out.len() > max_bytes {
        return Err(format!(
            "HTTP response from {url} exceeds limit of {max_bytes} bytes"
        ));
    }
    Ok(out)
}

fn load_verifying_pubkey(
    esp_root: &Path,
    explicit: Option<&Path>,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(p) = explicit {
        let raw = fs::read_to_string(p)
            .map_err(|e| format!("failed to read pubkey {}: {e}", p.display()))?;
        return parse_ed25519_public_key(&raw).map(Some);
    }
    for rel in [
        "liferaft/pki/uki-signing.pub",
        "liferaft/pki/boot-signing.pub",
    ] {
        let candidate = esp_root.join(rel);
        if candidate.is_file() {
            let raw = fs::read_to_string(&candidate)
                .map_err(|e| format!("failed to read {}: {e}", candidate.display()))?;
            if !raw.trim().is_empty() {
                return parse_ed25519_public_key(&raw).map(Some);
            }
        }
    }
    Ok(None)
}

fn load_ed25519_keypair(raw: &[u8]) -> Result<Ed25519KeyPair, String> {
    let text = std::str::from_utf8(raw).ok();
    let der = if let Some(t) = text {
        if t.contains("-----BEGIN") {
            let b64: String = t
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("-----"))
                .collect();
            base64::engine::general_purpose::STANDARD
                .decode(&b64)
                .map_err(|e| format!("invalid base64 in Ed25519 PEM key: {e}"))?
        } else {
            raw.to_vec()
        }
    } else {
        raw.to_vec()
    };

    Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
        .map_err(|e| format!("failed to parse Ed25519 PKCS#8 private key: {e}"))
}

fn encode_ed25519_spki_pem(pub32: &[u8]) -> String {
    let mut der = Vec::with_capacity(44);
    der.extend_from_slice(&ED25519_SPKI_PREFIX);
    der.extend_from_slice(pub32);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
    format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")
}

fn parse_ed25519_public_key(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty public key".to_string());
    }
    if trimmed.contains("-----BEGIN PUBLIC KEY-----") {
        let b64: String = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("-----"))
            .collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .map_err(|e| format!("invalid base64 in PEM public key: {e}"))?;
        if der.len() == 44 && der[..12] == ED25519_SPKI_PREFIX {
            return Ok(der[12..].to_vec());
        }
        return Err(format!(
            "unsupported PEM SPKI public key (expected 44-byte Ed25519 SPKI, got {} bytes)",
            der.len()
        ));
    }
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(32);
        for i in (0..64).step_by(2) {
            let b = u8::from_str_radix(&trimmed[i..i + 2], 16)
                .map_err(|_| "invalid hex in public key")?;
            out.push(b);
        }
        return Ok(out);
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|e| format!("invalid public key encoding: {e}"))?;
    if decoded.len() == 32 {
        Ok(decoded)
    } else if decoded.len() == 44 && decoded[..12] == ED25519_SPKI_PREFIX {
        Ok(decoded[12..].to_vec())
    } else {
        Err(format!(
            "unexpected Ed25519 public key length {} (expected 32 raw or 44 SPKI bytes)",
            decoded.len()
        ))
    }
}

fn verify_ed25519_signature(pubkey: &[u8], msg: &[u8], sig_input: &[u8]) -> Result<(), String> {
    let sig_bytes = if sig_input.len() == 64 {
        sig_input.to_vec()
    } else {
        let text = std::str::from_utf8(sig_input)
            .map_err(|_| "signature is neither 64 raw bytes nor UTF-8 hex/base64")?
            .trim();
        if text.len() == 128 && text.chars().all(|c| c.is_ascii_hexdigit()) {
            let mut out = Vec::with_capacity(64);
            for i in (0..128).step_by(2) {
                let b =
                    u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| "invalid hex signature")?;
                out.push(b);
            }
            out
        } else {
            let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            let b = base64::engine::general_purpose::STANDARD
                .decode(&compact)
                .map_err(|e| format!("invalid base64 signature: {e}"))?;
            if b.len() != 64 {
                return Err(format!("invalid Ed25519 signature length {}", b.len()));
            }
            b
        }
    };
    UnparsedPublicKey::new(&ED25519, pubkey)
        .verify(msg, &sig_bytes)
        .map_err(|_| "Ed25519 signature verification failed".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use liferaft_core::uki::PE_MACHINE_ARM64;
    use ring::rand::SystemRandom;

    fn make_uki(machine: u16, profile: &str, tag: &[u8]) -> Vec<u8> {
        let cmdline =
            format!("console=ttyAMA0,115200 liferaft.profile={profile} liferaft.wait=0\0");
        let sections: Vec<(&str, &[u8], usize)> = vec![
            (".uname", b"6.18.67-v8-4k+\0", 512),
            (".cmdline", cmdline.as_bytes(), 512),
            (".linux", tag, 512),
            (".initrd", b"INITRD_DATA", 512),
        ];
        let pe_offset: usize = 0x80;
        let sec_table_offset = pe_offset + 24;
        let mut raw_cursor = (sec_table_offset + sections.len() * 40 + 0x1ff) & !0x1ff;
        let mut img = vec![0u8; raw_cursor];
        img[0..2].copy_from_slice(b"MZ");
        img[0x3c..0x40].copy_from_slice(&(pe_offset as u32).to_le_bytes());
        img[pe_offset..pe_offset + 4].copy_from_slice(b"PE\0\0");
        img[pe_offset + 4..pe_offset + 6].copy_from_slice(&machine.to_le_bytes());
        img[pe_offset + 6..pe_offset + 8].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        for (idx, (name, data, padded_raw_size)) in sections.iter().enumerate() {
            let hdr = sec_table_offset + idx * 40;
            let nb = name.as_bytes();
            img[hdr..hdr + nb.len().min(8)].copy_from_slice(&nb[..nb.len().min(8)]);
            img[hdr + 8..hdr + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
            img[hdr + 16..hdr + 20].copy_from_slice(&(*padded_raw_size as u32).to_le_bytes());
            img[hdr + 20..hdr + 24].copy_from_slice(&(raw_cursor as u32).to_le_bytes());
            img.resize(raw_cursor + *padded_raw_size, 0);
            img[raw_cursor..raw_cursor + data.len()].copy_from_slice(data);
            raw_cursor += *padded_raw_size;
        }
        img
    }

    #[test]
    fn cli_sign_apply_inspect_and_rollback_end_to_end() {
        let base =
            std::env::temp_dir().join(format!("liferaft-upgrader-cli-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let esp = base.join("esp");
        let dist = base.join("dist");
        fs::create_dir_all(esp.join("EFI/BOOT")).unwrap();
        fs::create_dir_all(esp.join("EFI/Linux")).unwrap();
        fs::create_dir_all(esp.join("liferaft/pki")).unwrap();

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pem_begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
        let pem_end = ["-----END ", "PRIVATE KEY-----"].concat();
        let key_pem = format!(
            "{pem_begin}\n{}\n{pem_end}\n",
            base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref())
        );
        let key_file = base.join("uki-signing.key");
        fs::write(&key_file, &key_pem).unwrap();

        let old_uki = make_uki(PE_MACHINE_ARM64, "dev", b"OLD_V1");
        let new_uki = make_uki(PE_MACHINE_ARM64, "prod", b"NEW_V2");
        fs::write(esp.join("EFI/BOOT/BOOTAA64.EFI"), &old_uki).unwrap();
        fs::write(esp.join("EFI/Linux/liferaft-rpi5-dev.efi"), &old_uki).unwrap();
        fs::write(esp.join("EFI/Linux/liferaft-rpi5.efi"), &old_uki).unwrap();

        let src_uki = base.join("liferaft-rpi5-prod.efi");
        fs::write(&src_uki, &new_uki).unwrap();

        // 1. Sign release
        run(&[
            "sign".into(),
            "--uki".into(),
            src_uki.to_string_lossy().into(),
            "--key".into(),
            key_file.to_string_lossy().into(),
            "--version".into(),
            "0.2.0".into(),
            "--arch".into(),
            "aarch64".into(),
            "--board".into(),
            "rpi5".into(),
            "--profile".into(),
            "prod".into(),
            "--min-esp-free-mib".into(),
            "1".into(),
            "--remove-obsolete".into(),
            "EFI/Linux/liferaft-rpi5-dev.efi".into(),
            "--out-dir".into(),
            dist.to_string_lossy().into(),
            "--write-pubkey".into(),
        ])
        .unwrap();

        // Copy pubkey onto ESP trust anchor
        fs::copy(
            dist.join("uki-signing.pub"),
            esp.join("liferaft/pki/uki-signing.pub"),
        )
        .unwrap();

        // 2. Dry-run apply
        run(&[
            "apply".into(),
            "--manifest-file".into(),
            dist.join("uki-manifest.json").to_string_lossy().into(),
            "--esp-dir".into(),
            esp.to_string_lossy().into(),
            "--arch".into(),
            "aarch64".into(),
            "--board".into(),
            "rpi5".into(),
            "--dry-run".into(),
        ])
        .unwrap();
        assert!(esp.join("EFI/Linux/liferaft-rpi5-dev.efi").exists());

        // 3. Real apply
        run(&[
            "apply".into(),
            "--manifest-file".into(),
            dist.join("uki-manifest.json").to_string_lossy().into(),
            "--esp-dir".into(),
            esp.to_string_lossy().into(),
            "--arch".into(),
            "aarch64".into(),
            "--board".into(),
            "rpi5".into(),
        ])
        .unwrap();
        assert!(!esp.join("EFI/Linux/liferaft-rpi5-dev.efi").exists());
        assert_eq!(
            fs::read(esp.join("EFI/Linux/liferaft-rpi5-prod.efi")).unwrap(),
            new_uki
        );

        // 4. Inspect
        run(&[
            "inspect".into(),
            "--esp-dir".into(),
            esp.to_string_lossy().into(),
            "--arch".into(),
            "aarch64".into(),
            "--board".into(),
            "rpi5".into(),
        ])
        .unwrap();

        // 5. Rollback
        run(&[
            "rollback".into(),
            "--esp-dir".into(),
            esp.to_string_lossy().into(),
        ])
        .unwrap();
        assert_eq!(
            fs::read(esp.join("EFI/BOOT/BOOTAA64.EFI")).unwrap(),
            old_uki
        );

        let _ = fs::remove_dir_all(&base);
    }
}
