use liferaft_core::esp::EspTlsMaterials;
use rustls::server::WebPkiClientVerifier;
use rustls::time_provider::TimeProvider;
use rustls::{RootCertStore, ServerConfig};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Offset added to `node.crt`'s `notBefore` when forming the offline mTLS
/// time floor on RTC-less boards (matches cert-manager's 1 h backdate so
/// sibling client certs issued in the same rollout validate immediately even
/// when the system clock starts at 1970-01-01).
const MTLS_FLOOR_GRACE_SECS: u64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ApiRole {
    ReadOnly,
    BmcAutomation,
    Admin,
}

impl ApiRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApiRole::ReadOnly => "readonly",
            ApiRole::BmcAutomation => "bmc-automation",
            ApiRole::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    pub cn: Option<String>,
    pub ous: Vec<String>,
    pub role: ApiRole,
}

/// Complete PEM bundle loaded from ESP or initramfs. Private key is redacted in Debug.
#[derive(Clone)]
pub struct LoadedTlsBundle {
    pub source: String,
    pub ca_pem: String,
    pub node_cert_pem: String,
    pub node_key_pem: String,
}

impl std::fmt::Debug for LoadedTlsBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedTlsBundle")
            .field("source", &self.source)
            .field("ca_pem_len", &self.ca_pem.len())
            .field("node_cert_pem_len", &self.node_cert_pem.len())
            .field("node_key_pem", &"<redacted>")
            .finish()
    }
}

/// Load TLS mTLS materials in precedence order:
/// 1) ESP `/liferaft/pki/{ca.crt,node.crt,node.key}`
/// 2) Initramfs `/etc/liferaft/pki/{ca.crt,node.crt,node.key}`
///
/// Fails closed (returns `Err`) if a source has partial/incomplete materials.
/// Returns `Ok(None)` only when neither source has any TLS files at all.
pub fn discover_tls_bundle(
    esp_tls: &EspTlsMaterials,
    initramfs_pki_dir: &Path,
) -> Result<Option<LoadedTlsBundle>, String> {
    let esp_any = esp_tls.ca_pem.is_some()
        || esp_tls.node_cert_pem.is_some()
        || esp_tls.node_key_pem.is_some();
    if esp_any {
        let ca_pem = esp_tls
            .ca_pem
            .clone()
            .ok_or_else(|| "ESP /liferaft/pki is missing ca.crt".to_string())?;
        let node_cert_pem = esp_tls
            .node_cert_pem
            .clone()
            .ok_or_else(|| "ESP /liferaft/pki is missing node.crt".to_string())?;
        let node_key_pem = esp_tls
            .node_key_pem
            .clone()
            .ok_or_else(|| "ESP /liferaft/pki is missing node.key".to_string())?;
        return Ok(Some(LoadedTlsBundle {
            source: "esp:/liferaft/pki".to_string(),
            ca_pem,
            node_cert_pem,
            node_key_pem,
        }));
    }

    let ca_path = initramfs_pki_dir.join("ca.crt");
    let cert_path = initramfs_pki_dir.join("node.crt");
    let key_path = initramfs_pki_dir.join("node.key");
    let any_exists = ca_path.exists() || cert_path.exists() || key_path.exists();
    if !any_exists {
        return Ok(None);
    }

    let ca_pem = std::fs::read_to_string(&ca_path)
        .map_err(|e| format!("failed to read {}: {e}", ca_path.display()))?;
    let node_cert_pem = std::fs::read_to_string(&cert_path)
        .map_err(|e| format!("failed to read {}: {e}", cert_path.display()))?;
    let node_key_pem = std::fs::read_to_string(&key_path)
        .map_err(|e| format!("failed to read {}: {e}", key_path.display()))?;

    Ok(Some(LoadedTlsBundle {
        source: format!("initramfs:{}", initramfs_pki_dir.display()),
        ca_pem,
        node_cert_pem,
        node_key_pem,
    }))
}

/// Build a strict mTLS `rustls::ServerConfig` backed by the `ring` crypto provider.
/// Clients MUST present a valid certificate chaining to `ca_pem`.
// `rustls 0.23.48+` deprecates `ring::default_provider()` due to lack of post-quantum
// key exchange, but `ring` is retained intentionally so static musl UKI cross-builds
// for x86_64/aarch64 avoid CMake/bindgen toolchains (`aws-lc-rs`).
#[allow(deprecated)]
pub(crate) fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// `rustls::time_provider::TimeProvider` that uses the real wall clock whenever
/// `SystemTime::now()` is at or past `floor_unix_secs`, and falls back to
/// `floor_unix_secs + monotonic_elapsed` when an RTC-less board (e.g., Raspberry
/// Pi 5 cold boot or crashkernel boot before SNTP) starts at 1970-01-01.
#[derive(Debug)]
pub struct MonotonicFloorTimeProvider {
    floor_unix_secs: u64,
    started_at: Instant,
    wall_clock_fn: fn() -> u64,
}

fn system_wall_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl MonotonicFloorTimeProvider {
    fn with_wall_clock(floor_unix_secs: u64, wall_clock_fn: fn() -> u64) -> Self {
        Self {
            floor_unix_secs,
            started_at: Instant::now(),
            wall_clock_fn,
        }
    }

    fn effective_unix_secs(&self) -> u64 {
        let wall = (self.wall_clock_fn)();
        if wall >= self.floor_unix_secs {
            wall
        } else {
            self.floor_unix_secs
                .saturating_add(self.started_at.elapsed().as_secs())
        }
    }
}

impl TimeProvider for MonotonicFloorTimeProvider {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(
            self.effective_unix_secs(),
        )))
    }
}

pub fn build_mtls_server_config(
    ca_pem: &str,
    node_cert_pem: &str,
    node_key_pem: &str,
) -> Result<Arc<ServerConfig>, String> {
    build_mtls_server_config_with_clock(ca_pem, node_cert_pem, node_key_pem, system_wall_unix_secs)
}

fn build_mtls_server_config_with_clock(
    ca_pem: &str,
    node_cert_pem: &str,
    node_key_pem: &str,
    wall_clock_fn: fn() -> u64,
) -> Result<Arc<ServerConfig>, String> {
    let provider = ring_crypto_provider();

    let ca_certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse CA PEM: {e}"))?;
    if ca_certs.is_empty() {
        return Err("CA bundle contains zero certificates".to_string());
    }

    let mut roots = RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(ca_certs);
    if added == 0 {
        return Err("no valid CA certificates could be added to trust store".to_string());
    }

    let client_verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| format!("failed to build mTLS client verifier: {e}"))?;

    let server_certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(node_cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("failed to parse node server cert PEM: {e}"))?;
    if server_certs.is_empty() {
        return Err("node server cert PEM contains zero certificates".to_string());
    }

    let floor_unix = parse_x509_not_before_unix(server_certs[0].as_ref())
        .map(|nb| nb.saturating_add(MTLS_FLOOR_GRACE_SECS))
        .unwrap_or(0);
    if floor_unix > 0 && wall_clock_fn() < floor_unix {
        println!(
            "[LIFERAFT] WARN system clock behind node.crt notBefore; using mTLS floor unix={floor_unix} until SNTP syncs"
        );
    }
    let time_provider: Arc<dyn TimeProvider> = Arc::new(
        MonotonicFloorTimeProvider::with_wall_clock(floor_unix, wall_clock_fn),
    );

    let server_key = PrivateKeyDer::from_pem_slice(node_key_pem.as_bytes())
        .map_err(|_| "failed to parse node server private key PEM".to_string())?;

    let config = ServerConfig::builder_with_details(provider, time_provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol version config error: {e}"))?
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(server_certs, server_key)
        .map_err(|e| format!("invalid server certificate/key pair: {e}"))?;

    Ok(Arc::new(config))
}

/// Parse `tbsCertificate.validity.notBefore` (ASN.1 `UTCTime` or
/// `GeneralizedTime`, RFC 5280) from an X.509 DER certificate into Unix seconds.
pub fn parse_x509_not_before_unix(cert_der: &[u8]) -> Result<u64, String> {
    let (tag, cert_body, _) = read_der_tlv(cert_der)?;
    if tag != 0x30 {
        return Err("X.509 certificate root is not an ASN.1 SEQUENCE".to_string());
    }
    let (tbs_tag, mut tbs, _) = read_der_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        return Err("X.509 tbsCertificate is not an ASN.1 SEQUENCE".to_string());
    }
    if let Some(&first) = tbs.first() {
        if first == 0xA0 {
            let (_, _, rest) = read_der_tlv(tbs)?;
            tbs = rest;
        }
    }
    // Skip serialNumber (INTEGER), signature (SEQUENCE), issuer (SEQUENCE)
    for expected in [0x02u8, 0x30, 0x30] {
        let (t, _, rest) = read_der_tlv(tbs)?;
        if t != expected {
            return Err(format!(
                "unexpected ASN.1 tag 0x{t:02x} before validity (expected 0x{expected:02x})"
            ));
        }
        tbs = rest;
    }
    // Validity ::= SEQUENCE { notBefore Time, notAfter Time }
    let (val_tag, validity_seq, _) = read_der_tlv(tbs)?;
    if val_tag != 0x30 {
        return Err("X.509 validity is not an ASN.1 SEQUENCE".to_string());
    }
    let (nb_tag, nb_bytes, _) = read_der_tlv(validity_seq)?;
    parse_asn1_time_to_unix(nb_tag, nb_bytes)
}

fn parse_asn1_time_to_unix(tag: u8, bytes: &[u8]) -> Result<u64, String> {
    let s = std::str::from_utf8(bytes).map_err(|_| "non-UTF8 ASN.1 time".to_string())?;
    let (year, rest) = match tag {
        // UTCTime: YYMMDDHHMMSSZ (RFC 5280: YY >= 50 => 1900+YY, else 2000+YY)
        0x17 if s.len() == 13 && s.ends_with('Z') => {
            let yy: i64 = s[0..2].parse().map_err(|_| "bad UTCTime year")?;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            (year, &s[2..12])
        }
        // GeneralizedTime: YYYYMMDDHHMMSSZ
        0x18 if s.len() == 15 && s.ends_with('Z') => {
            let year: i64 = s[0..4].parse().map_err(|_| "bad GeneralizedTime year")?;
            (year, &s[4..14])
        }
        _ => {
            return Err(format!(
                "unsupported ASN.1 time tag 0x{tag:02x} value '{s}'"
            ))
        }
    };

    let month: u32 = rest[0..2].parse().map_err(|_| "bad month")?;
    let day: u32 = rest[2..4].parse().map_err(|_| "bad day")?;
    let hour: u32 = rest[4..6].parse().map_err(|_| "bad hour")?;
    let min: u32 = rest[6..8].parse().map_err(|_| "bad minute")?;
    let sec: u32 = rest[8..10].parse().map_err(|_| "bad second")?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return Err(format!("out-of-range ASN.1 time components in '{s}'"));
    }

    let days = days_from_civil(year, month, day);
    if days < 0 {
        return Err("ASN.1 time predates Unix epoch".to_string());
    }
    Ok((days as u64) * 86_400 + u64::from(hour) * 3600 + u64::from(min) * 60 + u64::from(sec))
}

/// Howard Hinnant's civil-from-days algorithm: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Extract the verified client certificate's subject CN and OU values from its
/// X.509 DER encoding (RFC 5280) and map the OU to an explicit `ApiRole`.
///
/// Fails closed if no recognized liferaft role OU (`readonly`, `bmc-automation`,
/// `admin`) is present or if conflicting role OUs are present.
pub fn extract_client_identity(cert_der: &[u8]) -> Result<ClientIdentity, String> {
    let (cn, ous) = parse_x509_subject_cn_and_ous(cert_der)?;
    let mut matched_roles: Vec<ApiRole> = Vec::new();
    for ou in &ous {
        match ou.as_str() {
            "readonly" => matched_roles.push(ApiRole::ReadOnly),
            "bmc-automation" => matched_roles.push(ApiRole::BmcAutomation),
            "admin" => matched_roles.push(ApiRole::Admin),
            _ => {}
        }
    }
    matched_roles.sort();
    matched_roles.dedup();

    let role = match matched_roles.as_slice() {
        [single] => *single,
        [] => {
            return Err(format!(
                "client certificate has no recognized liferaft role OU (found OUs={ous:?}; expected readonly, bmc-automation, or admin)"
            ));
        }
        many => {
            return Err(format!(
                "client certificate has ambiguous conflicting role OUs ({many:?})"
            ));
        }
    };

    Ok(ClientIdentity { cn, ous, role })
}

/// Parse an X.509 DER `Certificate -> tbsCertificate -> subject` Name and
/// extract all Common Name (OID `2.5.4.3`) and Organizational Unit (OID `2.5.4.11`)
/// attribute string values without external ASN.1 dependencies.
fn parse_x509_subject_cn_and_ous(cert_der: &[u8]) -> Result<(Option<String>, Vec<String>), String> {
    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    let (tag, cert_body, _) = read_der_tlv(cert_der)?;
    if tag != 0x30 {
        return Err("X.509 certificate root is not an ASN.1 SEQUENCE".to_string());
    }

    // TBSCertificate ::= SEQUENCE { [0] EXPLICIT version OPTIONAL, serialNumber,
    //   signature, issuer, validity, subject, ... }
    let (tbs_tag, mut tbs, _) = read_der_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        return Err("X.509 tbsCertificate is not an ASN.1 SEQUENCE".to_string());
    }

    // Optional explicit [0] version tag (0xA0)
    if let Some(&first) = tbs.first() {
        if first == 0xA0 {
            let (_, _, rest) = read_der_tlv(tbs)?;
            tbs = rest;
        }
    }

    // Skip: serialNumber (INTEGER), signature (SEQUENCE), issuer (SEQUENCE), validity (SEQUENCE)
    for expected in [0x02u8, 0x30, 0x30, 0x30] {
        let (t, _, rest) = read_der_tlv(tbs)?;
        if t != expected {
            return Err(format!(
                "unexpected ASN.1 tag 0x{t:02x} in tbsCertificate (expected 0x{expected:02x})"
            ));
        }
        tbs = rest;
    }

    // Subject Name ::= SEQUENCE OF RelativeDistinguishedName (SET OF AttributeTypeAndValue)
    let (subj_tag, mut subj_seq, _) = read_der_tlv(tbs)?;
    if subj_tag != 0x30 {
        return Err("X.509 subject is not an ASN.1 SEQUENCE".to_string());
    }

    const OID_CN: &[u8] = &[0x55, 0x04, 0x03]; // 2.5.4.3
    const OID_OU: &[u8] = &[0x55, 0x04, 0x0B]; // 2.5.4.11

    let mut cn = None;
    let mut ous = Vec::new();

    while !subj_seq.is_empty() {
        let (rdn_tag, mut rdn_set, next_subj) = read_der_tlv(subj_seq)?;
        subj_seq = next_subj;
        if rdn_tag != 0x31 {
            continue;
        }
        while !rdn_set.is_empty() {
            let (atv_tag, atv_body, next_rdn) = read_der_tlv(rdn_set)?;
            rdn_set = next_rdn;
            if atv_tag != 0x30 {
                continue;
            }
            let (oid_tag, oid_bytes, val_slice) = read_der_tlv(atv_body)?;
            if oid_tag != 0x06 {
                continue;
            }
            let (val_tag, val_bytes, _) = read_der_tlv(val_slice)?;
            if let Some(text) = decode_x509_directory_string(val_tag, val_bytes) {
                if oid_bytes == OID_CN {
                    cn = Some(text);
                } else if oid_bytes == OID_OU {
                    ous.push(text);
                }
            }
        }
    }

    Ok((cn, ous))
}

fn decode_x509_directory_string(tag: u8, bytes: &[u8]) -> Option<String> {
    match tag {
        // UTF8String (0x0C), PrintableString (0x13), TeletexString (0x14), IA5String (0x16)
        0x0C | 0x13 | 0x14 | 0x16 => std::str::from_utf8(bytes).ok().map(ToString::to_string),
        // BMPString (0x1E): UTF-16BE
        0x1E if bytes.len().is_multiple_of(2) => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            String::from_utf16(&units).ok()
        }
        _ => None,
    }
}

/// Parse one ASN.1 DER Tag-Length-Value tuple, returning `(tag, value_slice, remainder)`.
fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), String> {
    if input.len() < 2 {
        return Err("truncated ASN.1 DER element".to_string());
    }
    let tag = input[0];
    let len_byte = input[1];
    let (len, header_len) = if len_byte & 0x80 == 0 {
        (len_byte as usize, 2usize)
    } else {
        let count = (len_byte & 0x7F) as usize;
        if count == 0 || count > 4 || input.len() < 2 + count {
            return Err("invalid or unsupported ASN.1 DER length encoding".to_string());
        }
        let mut len = 0usize;
        for &b in &input[2..2 + count] {
            len = (len << 8) | (b as usize);
        }
        (len, 2 + count)
    };
    let end = header_len
        .checked_add(len)
        .ok_or_else(|| "ASN.1 DER length overflow".to_string())?;
    if end > input.len() {
        return Err("ASN.1 DER element exceeds buffer".to_string());
    }
    Ok((tag, &input[header_len..end], &input[end..]))
}

#[cfg(test)]
pub(crate) mod test_pki {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub struct EphemeralPki {
        pub dir: PathBuf,
        pub ca_pem: String,
        pub server_cert_pem: String,
        pub server_key_pem: String,
        pub admin_cert_pem: String,
        pub admin_key_pem: String,
        pub automation_cert_pem: String,
        pub automation_key_pem: String,
        pub readonly_cert_pem: String,
        pub readonly_key_pem: String,
        pub unknown_ou_cert_pem: String,
        pub unknown_ou_key_pem: String,
        pub untrusted_cert_pem: String,
        pub untrusted_key_pem: String,
    }

    impl Drop for EphemeralPki {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn run_openssl(dir: &Path, args: &[&str]) {
        let out = Command::new("openssl")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("openssl binary must be available for TLS tests");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn issue_cert(
        dir: &Path,
        name: &str,
        subj: &str,
        ext_section: &str,
        ca_cert: &str,
        ca_key: &str,
    ) -> (String, String) {
        let key = format!("{name}.key");
        let csr = format!("{name}.csr");
        let crt = format!("{name}.crt");
        run_openssl(
            dir,
            &[
                "genpkey",
                "-algorithm",
                "EC",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-pkeyopt",
                "ec_param_enc:named_curve",
                "-out",
                &key,
            ],
        );
        run_openssl(
            dir,
            &["req", "-new", "-key", &key, "-subj", subj, "-out", &csr],
        );
        run_openssl(
            dir,
            &[
                "x509",
                "-req",
                "-sha256",
                "-in",
                &csr,
                "-CA",
                ca_cert,
                "-CAkey",
                ca_key,
                "-CAcreateserial",
                "-out",
                &crt,
                "-days",
                "2",
                "-extfile",
                "openssl.cnf",
                "-extensions",
                ext_section,
            ],
        );
        (
            std::fs::read_to_string(dir.join(&crt)).unwrap(),
            std::fs::read_to_string(dir.join(&key)).unwrap(),
        )
    }

    pub fn generate_ephemeral_pki(tag: &str) -> EphemeralPki {
        let dir =
            std::env::temp_dir().join(format!("liferaft-mtls-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("openssl.cnf"),
            r#"[req]
distinguished_name = req_dn
prompt = no

[req_dn]
CN = liferaft-test

[v3_ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash

[v3_server]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1,DNS:localhost

[v3_client]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = clientAuth
"#,
        )
        .unwrap();

        // Trusted CA
        run_openssl(
            &dir,
            &[
                "genpkey",
                "-algorithm",
                "EC",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-pkeyopt",
                "ec_param_enc:named_curve",
                "-out",
                "ca.key",
            ],
        );
        run_openssl(
            &dir,
            &[
                "req",
                "-x509",
                "-sha256",
                "-new",
                "-key",
                "ca.key",
                "-subj",
                "/CN=liferaft-test-ca",
                "-days",
                "2",
                "-out",
                "ca.crt",
                "-config",
                "openssl.cnf",
                "-extensions",
                "v3_ca",
            ],
        );

        // Untrusted CA
        run_openssl(
            &dir,
            &[
                "ecparam",
                "-name",
                "prime256v1",
                "-genkey",
                "-noout",
                "-out",
                "rogue-ca.key",
            ],
        );
        run_openssl(
            &dir,
            &[
                "req",
                "-x509",
                "-sha256",
                "-new",
                "-key",
                "rogue-ca.key",
                "-subj",
                "/CN=rogue-ca",
                "-days",
                "2",
                "-out",
                "rogue-ca.crt",
                "-config",
                "openssl.cnf",
                "-extensions",
                "v3_ca",
            ],
        );

        let (server_cert_pem, server_key_pem) = issue_cert(
            &dir,
            "node",
            "/CN=localhost",
            "v3_server",
            "ca.crt",
            "ca.key",
        );
        let (admin_cert_pem, admin_key_pem) = issue_cert(
            &dir,
            "client-admin",
            "/CN=op-admin/OU=admin",
            "v3_client",
            "ca.crt",
            "ca.key",
        );
        let (automation_cert_pem, automation_key_pem) = issue_cert(
            &dir,
            "client-auto",
            "/CN=tinkerbell-ctrl/OU=bmc-automation",
            "v3_client",
            "ca.crt",
            "ca.key",
        );
        let (readonly_cert_pem, readonly_key_pem) = issue_cert(
            &dir,
            "client-ro",
            "/CN=auditor/OU=readonly",
            "v3_client",
            "ca.crt",
            "ca.key",
        );
        let (unknown_ou_cert_pem, unknown_ou_key_pem) = issue_cert(
            &dir,
            "client-guest",
            "/CN=guest/OU=unknown-role",
            "v3_client",
            "ca.crt",
            "ca.key",
        );
        let (untrusted_cert_pem, untrusted_key_pem) = issue_cert(
            &dir,
            "client-rogue",
            "/CN=rogue/OU=admin",
            "v3_client",
            "rogue-ca.crt",
            "rogue-ca.key",
        );

        let ca_pem = std::fs::read_to_string(dir.join("ca.crt")).unwrap();
        EphemeralPki {
            dir,
            ca_pem,
            server_cert_pem,
            server_key_pem,
            admin_cert_pem,
            admin_key_pem,
            automation_cert_pem,
            automation_key_pem,
            readonly_cert_pem,
            readonly_key_pem,
            unknown_ou_cert_pem,
            unknown_ou_key_pem,
            untrusted_cert_pem,
            untrusted_key_pem,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_client_ou_roles_and_rejects_unknown_ou() {
        let pki = test_pki::generate_ephemeral_pki("ou-parse");

        let admin_der = CertificateDer::from_pem_slice(pki.admin_cert_pem.as_bytes()).unwrap();
        let id_admin = extract_client_identity(admin_der.as_ref()).unwrap();
        assert_eq!(id_admin.cn.as_deref(), Some("op-admin"));
        assert_eq!(id_admin.role, ApiRole::Admin);

        let auto_der = CertificateDer::from_pem_slice(pki.automation_cert_pem.as_bytes()).unwrap();
        let id_auto = extract_client_identity(auto_der.as_ref()).unwrap();
        assert_eq!(id_auto.role, ApiRole::BmcAutomation);

        let ro_der = CertificateDer::from_pem_slice(pki.readonly_cert_pem.as_bytes()).unwrap();
        let id_ro = extract_client_identity(ro_der.as_ref()).unwrap();
        assert_eq!(id_ro.role, ApiRole::ReadOnly);

        let guest_der = CertificateDer::from_pem_slice(pki.unknown_ou_cert_pem.as_bytes()).unwrap();
        assert!(extract_client_identity(guest_der.as_ref()).is_err());
    }

    #[test]
    fn loaded_tls_bundle_redacts_private_key_in_debug() {
        let bundle = LoadedTlsBundle {
            source: "esp:/liferaft/pki".to_string(),
            ca_pem: "CA".to_string(),
            node_cert_pem: "CERT".to_string(),
            node_key_pem: "SUPER-SECRET-PRIVATE-KEY".to_string(),
        };
        let dbg = format!("{bundle:?}");
        assert!(!dbg.contains("SUPER-SECRET-PRIVATE-KEY"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn discover_tls_bundle_precedence_and_fail_closed_on_partial() {
        let tmp =
            std::env::temp_dir().join(format!("liferaft-tls-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Neither ESP nor initramfs has materials -> Ok(None)
        let empty = EspTlsMaterials::default();
        assert!(discover_tls_bundle(&empty, &tmp).unwrap().is_none());

        // Populate complete initramfs PKI
        std::fs::write(tmp.join("ca.crt"), "INITRAMFS-CA").unwrap();
        std::fs::write(tmp.join("node.crt"), "INITRAMFS-CERT").unwrap();
        std::fs::write(tmp.join("node.key"), "INITRAMFS-KEY").unwrap();

        // ESP empty -> falls back to initramfs
        let from_initramfs = discover_tls_bundle(&empty, &tmp)
            .unwrap()
            .expect("should load initramfs bundle");
        assert!(from_initramfs.source.starts_with("initramfs:"));
        assert_eq!(from_initramfs.ca_pem, "INITRAMFS-CA");

        // ESP complete -> wins over initramfs
        let esp_complete = EspTlsMaterials {
            ca_pem: Some("ESP-CA".to_string()),
            node_cert_pem: Some("ESP-CERT".to_string()),
            node_key_pem: Some("ESP-KEY".to_string()),
        };
        let from_esp = discover_tls_bundle(&esp_complete, &tmp)
            .unwrap()
            .expect("should load ESP bundle");
        assert_eq!(from_esp.source, "esp:/liferaft/pki");
        assert_eq!(from_esp.ca_pem, "ESP-CA");

        // ESP partial fails closed even though initramfs is complete
        for (missing, partial) in [
            (
                "ca.crt",
                EspTlsMaterials {
                    ca_pem: None,
                    node_cert_pem: Some("CERT".to_string()),
                    node_key_pem: Some("KEY".to_string()),
                },
            ),
            (
                "node.crt",
                EspTlsMaterials {
                    ca_pem: Some("CA".to_string()),
                    node_cert_pem: None,
                    node_key_pem: Some("KEY".to_string()),
                },
            ),
            (
                "node.key",
                EspTlsMaterials {
                    ca_pem: Some("CA".to_string()),
                    node_cert_pem: Some("CERT".to_string()),
                    node_key_pem: None,
                },
            ),
        ] {
            let err = discover_tls_bundle(&partial, &tmp).unwrap_err();
            assert!(
                err.contains(missing),
                "expected missing {missing} error, got: {err}"
            );
        }

        // Initramfs partial fails closed
        std::fs::remove_file(tmp.join("node.key")).unwrap();
        let err = discover_tls_bundle(&empty, &tmp).unwrap_err();
        assert!(err.contains("node.key"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_mtls_server_config_and_der_parsers_reject_malformed_inputs() {
        let pki = test_pki::generate_ephemeral_pki("malformed-checks");
        assert!(build_mtls_server_config("", &pki.server_cert_pem, &pki.server_key_pem).is_err());
        assert!(build_mtls_server_config(&pki.ca_pem, "", &pki.server_key_pem).is_err());
        assert!(build_mtls_server_config(&pki.ca_pem, &pki.server_cert_pem, "not-a-key").is_err());
        assert!(
            build_mtls_server_config(&pki.ca_pem, &pki.server_cert_pem, &pki.admin_key_pem)
                .is_err(),
            "mismatched cert/key pair must fail"
        );

        // DER TLV error paths
        assert!(read_der_tlv(&[0x30]).is_err());
        assert!(read_der_tlv(&[0x30, 0x80]).is_err()); // indefinite length
        assert!(read_der_tlv(&[0x30, 0x85, 1, 2, 3, 4, 5]).is_err()); // >4 length bytes
        assert!(read_der_tlv(&[0x30, 0x10, 0x01, 0x02]).is_err()); // exceeds buffer

        // Directory string decoding (UTF-8, PrintableString, BMPString UTF-16BE, unknown tag)
        assert_eq!(
            decode_x509_directory_string(0x0C, b"admin").as_deref(),
            Some("admin")
        );
        assert_eq!(
            decode_x509_directory_string(0x13, b"readonly").as_deref(),
            Some("readonly")
        );
        let bmp_ok: Vec<u8> = "ok".encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        assert_eq!(
            decode_x509_directory_string(0x1E, &bmp_ok).as_deref(),
            Some("ok")
        );
        assert_eq!(decode_x509_directory_string(0x1E, &[0x00]), None); // odd length
        assert_eq!(decode_x509_directory_string(0xFF, b"ignored"), None);

        // Non-SEQUENCE root DER rejected
        assert!(extract_client_identity(&[0x02, 0x01, 0x00]).is_err());
    }

    #[test]
    fn parses_x509_utctime_and_generalizedtime_not_before() {
        // 2026-12-11T00:00:00Z
        let expected = 1_796_947_200u64;
        assert_eq!(
            parse_asn1_time_to_unix(0x17, b"261211000000Z").unwrap(),
            expected
        );
        assert_eq!(
            parse_asn1_time_to_unix(0x18, b"20261211000000Z").unwrap(),
            expected
        );
        assert!(parse_asn1_time_to_unix(0x17, b"261399000000Z").is_err());

        let pki = test_pki::generate_ephemeral_pki("notbefore-parse");
        let server_der = CertificateDer::from_pem_slice(pki.server_cert_pem.as_bytes()).unwrap();
        let nb = parse_x509_not_before_unix(server_der.as_ref()).unwrap();
        assert!(
            nb >= 1_704_067_200,
            "parsed notBefore {nb} should be >= 2024"
        );
    }

    #[test]
    fn monotonic_floor_time_provider_rescues_1970_clock_and_yields_to_real_clock() {
        fn epoch_1970() -> u64 {
            2065
        }
        fn synced_2030() -> u64 {
            1_893_456_000
        }

        let floor = 1_796_950_800u64;
        let rescued = MonotonicFloorTimeProvider::with_wall_clock(floor, epoch_1970);
        let rescued_secs = rescued.current_time().unwrap().as_secs();
        assert!(rescued_secs >= floor && rescued_secs < floor + 60);

        let real = MonotonicFloorTimeProvider::with_wall_clock(floor, synced_2030);
        assert_eq!(real.current_time().unwrap().as_secs(), 1_893_456_000);
    }

    #[test]
    fn mtls_handshake_succeeds_under_1970_clock_via_node_cert_floor() {
        use rustls::pki_types::ServerName;
        use rustls::{ClientConfig, ClientConnection, ServerConnection};

        fn simulated_1970_clock() -> u64 {
            2065
        }

        let pki = test_pki::generate_ephemeral_pki("rtc-less-1970");
        let server_cfg = build_mtls_server_config_with_clock(
            &pki.ca_pem,
            &pki.server_cert_pem,
            &pki.server_key_pem,
            simulated_1970_clock,
        )
        .expect("server config must build under simulated 1970 clock");

        let provider = ring_crypto_provider();
        let mut roots = RootCertStore::empty();
        let ca_certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(pki.ca_pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
        roots.add_parsable_certificates(ca_certs);
        let client_certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(pki.admin_cert_pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
        let client_key = PrivateKeyDer::from_pem_slice(pki.admin_key_pem.as_bytes()).unwrap();
        let client_cfg = Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_client_auth_cert(client_certs, client_key)
                .unwrap(),
        );

        let mut server = ServerConnection::new(server_cfg).unwrap();
        let mut client =
            ClientConnection::new(client_cfg, ServerName::try_from("localhost").unwrap()).unwrap();

        // Pump TLS 1.3 handshake in-memory between client and server
        let mut c2s = Vec::new();
        let mut s2c = Vec::new();
        for _ in 0..16 {
            c2s.clear();
            client.write_tls(&mut c2s).unwrap();
            if !c2s.is_empty() {
                let mut rd = c2s.as_slice();
                server.read_tls(&mut rd).unwrap();
                server.process_new_packets().unwrap();
            }
            s2c.clear();
            server.write_tls(&mut s2c).unwrap();
            if !s2c.is_empty() {
                let mut rd = s2c.as_slice();
                client.read_tls(&mut rd).unwrap();
                client.process_new_packets().unwrap();
            }
            if !server.is_handshaking() && !client.is_handshaking() {
                break;
            }
        }
        assert!(
            !server.is_handshaking() && !client.is_handshaking(),
            "mTLS handshake must complete cleanly even with a 1970 system clock"
        );
        let peer = server.peer_certificates().expect("client cert present");
        let id = extract_client_identity(peer[0].as_ref()).unwrap();
        assert_eq!(id.role, ApiRole::Admin);
    }
}
