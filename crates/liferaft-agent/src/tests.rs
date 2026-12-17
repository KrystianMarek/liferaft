use crate::boot::{resolve_kexec_request, BootRuntimeConfig, BootStatus};
use crate::console::{
    render_console_banner, render_hardware_discovery_summary, render_usb_installer_screen,
    UsbInstallerScreenInfo,
};
use crate::crash::CrashUploadController;
use crate::http::auth::{required_role_for_route, resolve_api_auth_mode, ApiAuthMode, RequestAuth};
use crate::http::parser::{
    read_http_request, HttpRequest, MAX_CONCURRENT_API_CONNS, MAX_HTTP_BODY_BYTES,
    MAX_HTTP_HEADER_BYTES,
};
use crate::http::routes::{
    build_capabilities_response, check_boot_media_allows_target, handle_http_request,
    handle_put_boot_config_with_writer, handle_storage_apply, API_ERROR_CODES,
};
use crate::http::{serve_api_listener, serve_api_listener_with_limit};
use crate::network::{
    discover_wired_ifaces_with_carrier, resolve_readonly_config_esp, sanitize_wifi_log_summary,
    wired_carrier_wait_steps,
};
use crate::state::{
    parse_power_reset_action, synthesize_initial_boot_config, AgentContext, AgentStatus,
    BootController, CrashReport, NetworkStatus,
};
use crate::tls::{self, ApiRole, ClientIdentity};
use liferaft_core::boot_config::{BootConfig, BootTargetEntry, BootTargetMode};
use liferaft_core::crash::{CrashAutoRebootPolicy, CrashCollectorConfig};
use liferaft_core::esp::{BootMediaStatus, BootedEsp, DiskTransport, EspBootstrapConfig};
use liferaft_core::preflight::{PreflightConfig, UsbBootMode};
use liferaft_core::storage::{
    apply_plan_detailed, ApplyOutcome, ApplyReport, StoragePolicy, StorageState, StorageTemplate,
};
use rustls::StreamOwned;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn sample_esp(disk: &str, transport: DiskTransport) -> BootedEsp {
    BootedEsp {
        disk_name: disk.trim_start_matches("/dev/").to_string(),
        disk_path: PathBuf::from(disk),
        disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
        part_path: PathBuf::from(format!("{disk}1")),
        part_name: "EFI System Partition".to_string(),
        part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
        sector_size: 512,
        removable: transport == DiskTransport::Usb,
        transport,
        is_usb_bootstrap: transport == DiskTransport::Usb,
        matched_by: "LoaderDevicePartUUID".to_string(),
    }
}

#[test]
fn boot_media_fails_closed_on_unknown_ambiguous_crash_and_usb_target() {
    let unknown = BootMediaStatus::Unknown {
        reason: "no efivar".to_string(),
    };
    assert!(check_boot_media_allows_target(&unknown, Some("/dev/nvme0n1")).is_err());

    let ambig = BootMediaStatus::Ambiguous {
        reason: "2 esps".to_string(),
        candidates: vec![],
    };
    assert!(check_boot_media_allows_target(&ambig, Some("/dev/nvme0n1")).is_err());

    let crash = BootMediaStatus::CrashRecovery {
        reason: "crash kernel".to_string(),
    };
    assert!(check_boot_media_allows_target(&crash, Some("/dev/nvme0n1")).is_err());

    let usb = BootMediaStatus::Proven {
        esp: sample_esp("/dev/sda", DiskTransport::Usb),
    };
    assert!(check_boot_media_allows_target(&usb, Some("/dev/sda")).is_err());
    assert!(check_boot_media_allows_target(&usb, Some("/dev/nvme0n1")).is_ok());

    let nvme = BootMediaStatus::Proven {
        esp: sample_esp("/dev/nvme0n1", DiskTransport::Nvme),
    };
    assert!(check_boot_media_allows_target(&nvme, Some("/dev/nvme0n1")).is_ok());
}

#[test]
fn storage_apply_defaults_to_preview_enforces_digests_400_409_and_partial_failure() {
    use liferaft_core::storage::{
        DiskInfo, EspAttestation, EspObservationStatus, FsProbeStatus, GptPartInfo, StorageProbes,
        GPT_ESP_TYPE_GUID_STR, MIB,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sample_state = |disk_gib: u64| StorageState {
        probe_complete: true,
        probes: StorageProbes::default(),
        disks: vec![DiskInfo {
            path: "/dev/vda".to_string(),
            name: "vda".to_string(),
            size_bytes: disk_gib * 1024 * MIB,
            sector_size: 512,
            removable: false,
            transport: DiskTransport::Virtio,
            has_gpt: true,
            disk_guid: Some("11111111-1111-1111-1111-111111111111".to_string()),
            gpt_header_valid: true,
            backup_gpt_valid: true,
            backup_at_disk_end: true,
            gpt_errors: vec![],
            esp_attestation: Some(EspAttestation {
                part_number: 1,
                part_path: "/dev/vda1".to_string(),
                part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                start_lba: 2048,
                end_lba: 526335,
                start_byte: 2048 * 512,
                end_byte: 526336 * 512 - 1,
                size_bytes: 256 * MIB,
                raw_sha256: Some("a".repeat(64)),
                observation_status: EspObservationStatus::Observed,
                observation_error: None,
            }),
            last_usable_lba: (disk_gib * 1024 * MIB / 512) - 34,
            partitions: vec![GptPartInfo {
                number: 1,
                path: "/dev/vda1".to_string(),
                name: "EFI System Partition".to_string(),
                type_guid: GPT_ESP_TYPE_GUID_STR.to_string(),
                part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                start_lba: 2048,
                end_lba: 526335,
                start_byte: 2048 * 512,
                end_byte: 526336 * 512 - 1,
                size_bytes: 256 * MIB,
                is_esp: true,
                detected_fs: Some("vfat".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            }],
        }],
        pvs: vec![],
        vgs: vec![],
        lvs: vec![],
    };

    let tpl_yaml = r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: test-apply
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
"#;
    let boot_media = BootMediaStatus::Proven {
        esp: sample_esp("/dev/vda", DiskTransport::Virtio),
    };
    let policy = StoragePolicy::default();
    let lock = Arc::new(Mutex::new(()));
    let writes = AtomicUsize::new(0);

    // 1) Default POST /v1/storage/apply (no confirm) returns preview and executes 0 writes.
    let req_default = HttpRequest {
        method: "POST".to_string(),
        path: "/v1/storage/apply".to_string(),
        body: tpl_yaml.to_string(),
        ..Default::default()
    };
    let (code, body) = handle_storage_apply(
        &req_default,
        &boot_media,
        &policy,
        &lock,
        || Ok(sample_state(2)),
        |plan, dry| {
            assert!(dry);
            apply_plan_detailed(plan, true)
        },
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["outcome"], "preview");
    let plan_digest = parsed["planDigest"].as_str().unwrap().to_string();
    assert_eq!(plan_digest.len(), 64);

    // 2) Malformed query or confirm=true without digest returns 400 Bad Request.
    for bad_q in [
        "confirm=maybe",
        "confirm=true",
        "confirm=true&dry_run=true",
        "unknown=1",
        "confirm=true&plan_digest=not-a-sha",
    ] {
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/storage/apply".to_string(),
            query: bad_q.to_string(),
            body: tpl_yaml.to_string(),
            ..Default::default()
        };
        let (code, _) = handle_storage_apply(
            &req,
            &boot_media,
            &policy,
            &lock,
            || Ok(sample_state(2)),
            |_, _| panic!("apply must not run on 400"),
        );
        assert_eq!(code, "HTTP/1.1 400 Bad Request", "query={bad_q}");
    }

    // 3) Stale digest (disk grew from 2 GiB to 4 GiB) returns 409 Conflict and 0 writes.
    let req_stale = HttpRequest {
        method: "POST".to_string(),
        path: "/v1/storage/apply".to_string(),
        query: format!("confirm=true&plan_digest={plan_digest}"),
        body: tpl_yaml.to_string(),
        ..Default::default()
    };
    let (code, body) = handle_storage_apply(
        &req_stale,
        &boot_media,
        &policy,
        &lock,
        || Ok(sample_state(4)),
        |_, _| panic!("apply must not run on drift"),
    );
    assert_eq!(code, "HTTP/1.1 409 Conflict");
    let conflict: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(conflict["expectedPlanDigest"], plan_digest);
    assert_ne!(conflict["actualPlanDigest"], plan_digest);

    // 4) Matching digest via header commits and returns 200 with outcome=committed.
    let mut hdrs = HashMap::new();
    hdrs.insert("x-liferaft-plan-digest".to_string(), plan_digest.clone());
    let req_commit = HttpRequest {
        method: "POST".to_string(),
        path: "/v1/storage/apply".to_string(),
        query: "confirm=true".to_string(),
        headers: hdrs,
        body: tpl_yaml.to_string(),
    };
    let (code, body) = handle_storage_apply(
        &req_commit,
        &boot_media,
        &policy,
        &lock,
        || Ok(sample_state(2)),
        |plan, dry| {
            assert!(!dry);
            writes.fetch_add(1, Ordering::SeqCst);
            ApplyReport {
                outcome: ApplyOutcome::Committed,
                template_name: plan.template_name.clone(),
                target_disk: plan.target_disk.clone(),
                esp_partition: plan.esp_partition.clone(),
                esp_before: plan.esp_before.clone(),
                esp_after: Some(plan.esp_before.clone()),
                esp_verified_unchanged: true,
                dry_run: false,
                actions_planned: plan.actions.len(),
                actions_executed: plan.actions.len(),
                failed_action_index: None,
                failed_action: None,
                error: None,
                log: vec!["OK".to_string()],
            }
        },
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    let ok_json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ok_json["outcome"], "committed");

    // 5) Concurrent mutation lock held -> 409 Conflict.
    let _held = lock.lock().unwrap();
    let (code, _) = handle_storage_apply(
        &req_commit,
        &boot_media,
        &policy,
        &lock,
        || Ok(sample_state(2)),
        |_, _| panic!("apply must not run while locked"),
    );
    assert_eq!(code, "HTTP/1.1 409 Conflict");
    drop(_held);

    // 6) Partial failure returns 500 with structured outcome=partial-failure.
    let (code, body) = handle_storage_apply(
        &req_commit,
        &boot_media,
        &policy,
        &lock,
        || Ok(sample_state(2)),
        |plan, _| ApplyReport {
            outcome: ApplyOutcome::PartialFailure,
            template_name: plan.template_name.clone(),
            target_disk: plan.target_disk.clone(),
            esp_partition: plan.esp_partition.clone(),
            esp_before: plan.esp_before.clone(),
            esp_after: Some(plan.esp_before.clone()),
            esp_verified_unchanged: true,
            dry_run: false,
            actions_planned: plan.actions.len(),
            actions_executed: 1,
            failed_action_index: Some(1),
            failed_action: plan.actions.get(1).cloned(),
            error: Some("simulated pvcreate failure".to_string()),
            log: vec!["CREATED_GPT_PART".to_string()],
        },
    );
    assert_eq!(code, "HTTP/1.1 500 Internal Server Error");
    let pf: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(pf["outcome"], "partial-failure");
    assert_eq!(pf["report"]["actionsExecuted"], 1);
    assert_eq!(pf["report"]["failedActionIndex"], 1);
}

#[test]
fn prod_fails_closed_without_pki_and_mtls_enforces_rbac_and_strict_routes() {
    use liferaft_core::esp::EspTlsMaterials;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use std::net::SocketAddr;

    // 1) prod profile with missing PKI must fail closed (never plaintext HTTP).
    let empty_cfg = EspBootstrapConfig::default();
    let params = HashMap::new();
    let nonexistent_dir = PathBuf::from("/nonexistent-liferaft-pki-dir");
    let prod_missing = resolve_api_auth_mode("prod", &empty_cfg, &params, &nonexistent_dir);
    assert!(matches!(
        prod_missing,
        ApiAuthMode::DisabledMissingPki { .. }
    ));

    // Even with allow_insecure_dev_api=1, prod NEVER allows plaintext HTTP.
    let mut prod_insecure_params = HashMap::new();
    prod_insecure_params.insert(
        "liferaft.allow_insecure_dev_api".to_string(),
        "1".to_string(),
    );
    let prod_still_closed =
        resolve_api_auth_mode("prod", &empty_cfg, &prod_insecure_params, &nonexistent_dir);
    assert!(matches!(
        prod_still_closed,
        ApiAuthMode::DisabledMissingPki { .. }
    ));

    // 2) dev profile without PKI defaults to read-only plaintext HTTP.
    let dev_default = resolve_api_auth_mode("dev", &empty_cfg, &params, &nonexistent_dir);
    assert!(matches!(
        dev_default,
        ApiAuthMode::DevHttp {
            allow_insecure_writes: false
        }
    ));

    // Verify dev plaintext blocks mutating routes with 403 and rejects unknown routes with 404.
    let dummy_status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "test",
        profile: "dev".to_string(),
        boot_mode: "normal".to_string(),
        booted_disk: None,
        booted_esp: None,
        boot_media: BootMediaStatus::Unknown {
            reason: "test".to_string(),
        },
        api_mode: "dev-http-readonly".to_string(),
        ssh_mode: "disabled".to_string(),
        network: NetworkStatus::default(),
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    }));
    let boot_media = BootMediaStatus::Unknown {
        reason: "test".to_string(),
    };
    let policy = StoragePolicy::default();
    let lock = Arc::new(Mutex::new(()));
    let boot_cfg = BootRuntimeConfig::from_env("dev", &empty_cfg, &params, &nonexistent_dir);
    let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
    let boot_in_flight = Arc::new(AtomicBool::new(false));
    let ctx = AgentContext {
        status: Arc::clone(&dummy_status),
        boot_media: boot_media.clone(),
        storage_policy: policy.clone(),
        storage_lock: Arc::clone(&lock),
        boot_cfg: boot_cfg.clone(),
        boot_ctrl: Arc::clone(&boot_ctrl),
        boot_in_flight: Arc::clone(&boot_in_flight),
        preflight_cfg: PreflightConfig::default(),
        preflight_report: Arc::new(Mutex::new(None)),
        crash_ctrl: Arc::new(CrashUploadController::new(CrashCollectorConfig::default())),
    };
    let dev_ro_auth = RequestAuth::DevHttp {
        allow_insecure_writes: false,
    };
    assert_eq!(
        handle_http_request(
            &HttpRequest {
                method: "GET".to_string(),
                path: "/v1/status".to_string(),
                ..Default::default()
            },
            &ctx,
            &dev_ro_auth,
        )
        .0,
        "HTTP/1.1 200 OK"
    );
    assert_eq!(
        handle_http_request(
            &HttpRequest {
                method: "POST".to_string(),
                path: "/v1/boot/kexec".to_string(),
                ..Default::default()
            },
            &ctx,
            &dev_ro_auth,
        )
        .0,
        "HTTP/1.1 403 Forbidden"
    );
    assert_eq!(
        handle_http_request(
            &HttpRequest {
                method: "GET".to_string(),
                path: "/nonexistent".to_string(),
                ..Default::default()
            },
            &ctx,
            &dev_ro_auth,
        )
        .0,
        "HTTP/1.1 404 Not Found"
    );
    assert_eq!(
        handle_http_request(
            &HttpRequest {
                method: "GET".to_string(),
                path: "/v1/boot/kexec".to_string(),
                ..Default::default()
            },
            &ctx,
            &dev_ro_auth,
        )
        .0,
        "HTTP/1.1 405 Method Not Allowed"
    );

    // 3) Full loopback HTTPS + mTLS server with ephemeral OpenSSL PKI.
    let pki = tls::test_pki::generate_ephemeral_pki("loopback-mtls");
    let esp_with_pki = EspBootstrapConfig {
        tls: EspTlsMaterials {
            ca_pem: Some(pki.ca_pem.clone()),
            node_cert_pem: Some(pki.server_cert_pem.clone()),
            node_key_pem: Some(pki.server_key_pem.clone()),
        },
        ..Default::default()
    };
    let mtls_auth = resolve_api_auth_mode("prod", &esp_with_pki, &params, &nonexistent_dir);
    assert!(
        matches!(mtls_auth, ApiAuthMode::Mtls { .. }),
        "expected Mtls, got: {}",
        match &mtls_auth {
            ApiAuthMode::Mtls { source, .. } => format!("Mtls({source})"),
            ApiAuthMode::DevHttp {
                allow_insecure_writes,
            } => format!("DevHttp({allow_insecure_writes})"),
            ApiAuthMode::DisabledMissingPki { reason } => format!("DisabledMissingPki({reason})"),
        }
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let srv_ctx = ctx.clone();
    thread::spawn(move || {
        serve_api_listener(listener, srv_ctx, mtls_auth);
    });

    let provider = tls::ring_crypto_provider();
    let make_roots = |ca_pem: &str| {
        let mut roots = RootCertStore::empty();
        let ca = CertificateDer::pem_slice_iter(ca_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        roots.add_parsable_certificates(ca);
        Arc::new(roots)
    };

    let send_mtls = |cert_pem: Option<(&str, &str)>, raw_req: &str| -> Result<String, String> {
        let roots = make_roots(&pki.ca_pem);
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
        let cfg = match cert_pem {
            Some((c, k)) => {
                let certs = CertificateDer::pem_slice_iter(c.as_bytes())
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                let key = PrivateKeyDer::from_pem_slice(k.as_bytes()).unwrap();
                builder.with_client_auth_cert(certs, key).unwrap()
            }
            None => builder.with_no_client_auth(),
        };
        let tcp = TcpStream::connect(addr).map_err(|e| e.to_string())?;
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let server_name = ServerName::try_from("localhost").unwrap();
        let conn = ClientConnection::new(Arc::new(cfg), server_name).unwrap();
        let mut tls_stream = StreamOwned::new(conn, tcp);
        tls_stream
            .write_all(raw_req.as_bytes())
            .map_err(|e| e.to_string())?;
        tls_stream.flush().map_err(|e| e.to_string())?;
        let mut resp = String::new();
        tls_stream
            .read_to_string(&mut resp)
            .map_err(|e| e.to_string())?;
        if resp.is_empty() {
            return Err("empty response (peer closed)".to_string());
        }
        Ok(resp)
    };

    // 3a) Plaintext HTTP client to mTLS listener must fail / receive no HTTP 200.
    {
        let mut tcp = TcpStream::connect(addr).unwrap();
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = tcp.write_all(b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let mut buf = Vec::new();
        let _ = tcp.read_to_end(&mut buf);
        assert!(
            !String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"),
            "plaintext HTTP must never succeed on mTLS listener"
        );
    }

    let get_status = "GET /v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let get_404 = "GET /does-not-exist HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let post_kexec = "POST /v1/boot/kexec HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n";
    let post_apply_commit = "POST /v1/storage/apply?confirm=true HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n";

    // 3b) TLS without client cert must fail handshake.
    assert!(send_mtls(None, get_status).is_err());

    // 3c) TLS with untrusted CA client cert must fail handshake.
    assert!(send_mtls(
        Some((&pki.untrusted_cert_pem, &pki.untrusted_key_pem)),
        get_status,
    )
    .is_err());

    // 3d) Valid CA cert with unknown OU gets 403 Forbidden.
    let guest_resp = send_mtls(
        Some((&pki.unknown_ou_cert_pem, &pki.unknown_ou_key_pem)),
        get_status,
    )
    .unwrap();
    assert!(
        guest_resp.starts_with("HTTP/1.1 403 Forbidden"),
        "{guest_resp}"
    );

    // 3e) OU=readonly: allowed GET /v1/status, 404 unknown, 403 on kexec & storage apply commit.
    let ro_status = send_mtls(
        Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
        get_status,
    )
    .unwrap();
    assert!(ro_status.starts_with("HTTP/1.1 200 OK"), "{ro_status}");

    let ro_404 = send_mtls(
        Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
        get_404,
    )
    .unwrap();
    assert!(ro_404.starts_with("HTTP/1.1 404 Not Found"), "{ro_404}");

    let ro_kexec = send_mtls(
        Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
        post_kexec,
    )
    .unwrap();
    assert!(ro_kexec.starts_with("HTTP/1.1 403 Forbidden"), "{ro_kexec}");

    let ro_apply = send_mtls(
        Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
        post_apply_commit,
    )
    .unwrap();
    assert!(ro_apply.starts_with("HTTP/1.1 403 Forbidden"), "{ro_apply}");

    // 3f) OU=bmc-automation: denied 403 on storage apply commit, passes auth on kexec (gets 400 missing ipxeUrl).
    let auto_apply = send_mtls(
        Some((&pki.automation_cert_pem, &pki.automation_key_pem)),
        post_apply_commit,
    )
    .unwrap();
    assert!(
        auto_apply.starts_with("HTTP/1.1 403 Forbidden"),
        "{auto_apply}"
    );

    let auto_kexec = send_mtls(
        Some((&pki.automation_cert_pem, &pki.automation_key_pem)),
        post_kexec,
    )
    .unwrap();
    assert!(
        auto_kexec.starts_with("HTTP/1.1 400 Bad Request"),
        "{auto_kexec}"
    );

    // 3g) OU=admin: passes auth on storage apply commit (gets 400 missing digest, not 403).
    let admin_apply = send_mtls(
        Some((&pki.admin_cert_pem, &pki.admin_key_pem)),
        post_apply_commit,
    )
    .unwrap();
    assert!(
        admin_apply.starts_with("HTTP/1.1 400 Bad Request"),
        "{admin_apply}"
    );
}

#[test]
fn usb_installer_and_internal_esp_console_screens_are_distinct() {
    let guarded = render_usb_installer_screen(&UsbInstallerScreenInfo {
        version: "0.1.0",
        arch: "x86_64",
        profile: "dev",
        source_esp: "/dev/sda1",
        source_label: "LIFERAFT-USB",
        target_disk: "/dev/nvme0n1",
        target_transport: "nvme",
        target_size_bytes: 256 * 1024 * 1024 * 1024,
        esp_size_mib: 512,
        existing_summary: "ESP(vfat), VG:old",
        assets_summary: "6 files (pki=no, wifi=yes, ssh-keys=yes)",
        network_summary: "192.0.2.50 on eth0 (dhcp)",
        preflight_summary: "PASS (6/6 required, 0 warning(s))",
        guard_enabled: true,
        countdown_secs: 5,
    });
    assert!(guarded.contains("LIFERAFT USB INSTALLER  [DESTRUCTIVE]"));
    assert!(guarded.contains("Press ENTER to ERASE /dev/nvme0n1"));
    assert!(guarded.contains("VG:old"));

    let auto = render_usb_installer_screen(&UsbInstallerScreenInfo {
        version: "0.1.0",
        arch: "x86_64",
        profile: "prod",
        source_esp: "/dev/sda1",
        source_label: "LIFERAFT-USB",
        target_disk: "/dev/nvme0n1",
        target_transport: "nvme",
        target_size_bytes: 256 * 1024 * 1024 * 1024,
        esp_size_mib: 512,
        existing_summary: "blank disk",
        assets_summary: "9 files (pki=yes, wifi=no, ssh-keys=no)",
        network_summary: "192.0.2.51 on eth0 (dhcp)",
        preflight_summary: "PASS (6/6 required, 1 warning(s))",
        guard_enabled: false,
        countdown_secs: 5,
    });
    assert!(auto.contains("LIFERAFT USB INSTALLER  [DESTRUCTIVE]"));
    assert!(auto.contains("AUTO-FLASH — Erasing /dev/nvme0n1 in 5s"));

    let internal_status = AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "x86_64",
        profile: "prod".to_string(),
        boot_mode: "normal".to_string(),
        booted_disk: Some("/dev/nvme0n1".to_string()),
        booted_esp: Some("/dev/nvme0n1p1".to_string()),
        boot_media: BootMediaStatus::Unknown {
            reason: "test".to_string(),
        },
        api_mode: "https-mtls".to_string(),
        ssh_mode: "disabled".to_string(),
        network: NetworkStatus {
            iface: Some("eth0".to_string()),
            mac: Some("52:54:00:12:34:56".to_string()),
            ipv4: Some("192.0.2.50".to_string()),
            mode: "dhcp".to_string(),
            wifi_ssid: None,
            wifi_detail: None,
        },
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    };
    let internal_banner = render_console_banner(&internal_status, "/dev/nvme0n1(nvme,238.5 GiB)");
    assert!(internal_banner.contains("LIFERAFT READY  [INTERNAL ESP — PROTECTED]"));
    assert!(internal_banner.contains("PROTECTED — ESP immutable"));
    assert!(!internal_banner.contains("USB INSTALLER"));

    let mut crash_status = internal_status;
    crash_status.boot_mode = "crash".to_string();
    let crash_banner = render_console_banner(&crash_status, "/dev/nvme0n1(nvme,238.5 GiB)");
    assert!(crash_banner.contains("LIFERAFT CRASH RECOVERY"));

    // Confirm /v1/bootstrap/install is no longer exposed on the HTTP router.
    let removed_req = HttpRequest {
        method: "POST".to_string(),
        path: "/v1/bootstrap/install".to_string(),
        ..Default::default()
    };
    let (status_line, err_body) = required_role_for_route(&removed_req).unwrap_err();
    assert_eq!(status_line, "HTTP/1.1 404 Not Found");
    assert!(err_body.contains("\"not_found\""));
}

#[test]
fn healthz_capabilities_and_typed_error_envelopes() {
    let dummy_status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "test",
        profile: "prod".to_string(),
        boot_mode: "normal".to_string(),
        booted_disk: None,
        booted_esp: None,
        boot_media: BootMediaStatus::Unknown {
            reason: "test".to_string(),
        },
        api_mode: "https-mtls".to_string(),
        ssh_mode: "disabled".to_string(),
        network: NetworkStatus::default(),
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    }));
    let boot_media = BootMediaStatus::Proven {
        esp: liferaft_core::esp::BootedEsp {
            disk_name: "sda".to_string(),
            disk_path: PathBuf::from("/dev/sda"),
            disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
            part_path: PathBuf::from("/dev/sda1"),
            part_name: "LIFERAFT-USB".to_string(),
            part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
            sector_size: 512,
            removable: true,
            transport: liferaft_core::esp::DiskTransport::Usb,
            is_usb_bootstrap: true,
            matched_by: "LoaderDevicePartUUID".to_string(),
        },
    };
    let policy = StoragePolicy::default();
    let lock = Arc::new(Mutex::new(()));
    let empty_cfg = EspBootstrapConfig::default();
    let params = HashMap::new();
    let boot_cfg = BootRuntimeConfig::from_env("prod", &empty_cfg, &params, Path::new("/none"));
    let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
    let boot_in_flight = Arc::new(AtomicBool::new(false));
    let admin_auth = RequestAuth::DevHttp {
        allow_insecure_writes: true,
    };
    let ro_auth = RequestAuth::DevHttp {
        allow_insecure_writes: false,
    };

    let ctx = AgentContext {
        status: Arc::clone(&dummy_status),
        boot_media,
        storage_policy: policy,
        storage_lock: lock,
        boot_cfg,
        boot_ctrl,
        boot_in_flight,
        preflight_cfg: PreflightConfig::default(),
        preflight_report: Arc::new(Mutex::new(None)),
        crash_ctrl: Arc::new(CrashUploadController::new(CrashCollectorConfig::default())),
    };

    // GET /v1/healthz
    let (code, body) = handle_http_request(
        &HttpRequest {
            method: "GET".to_string(),
            path: "/v1/healthz".to_string(),
            ..Default::default()
        },
        &ctx,
        &ro_auth,
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    let hz: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(hz["status"], "ok");
    assert_eq!(hz["apiVersion"], "v1");

    // GET /v1/capabilities
    let (code, body) = handle_http_request(
        &HttpRequest {
            method: "GET".to_string(),
            path: "/v1/capabilities".to_string(),
            ..Default::default()
        },
        &ctx,
        &ro_auth,
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    let cap: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(cap["apiVersion"], "v1");
    assert_eq!(cap["limits"]["maxHeaderBytes"], MAX_HTTP_HEADER_BYTES);
    assert_eq!(cap["limits"]["maxBodyBytes"], MAX_HTTP_BODY_BYTES);
    assert_eq!(
        cap["limits"]["maxConcurrentConnections"],
        MAX_CONCURRENT_API_CONNS
    );
    assert_eq!(cap["features"]["typedErrors"], true);

    // Typed error envelopes across routes
    let cases = [
        (
            HttpRequest {
                method: "GET".to_string(),
                path: "/v1/does-not-exist".to_string(),
                ..Default::default()
            },
            &ro_auth,
            "HTTP/1.1 404 Not Found",
            "not_found",
        ),
        (
            HttpRequest {
                method: "DELETE".to_string(),
                path: "/v1/healthz".to_string(),
                ..Default::default()
            },
            &ro_auth,
            "HTTP/1.1 405 Method Not Allowed",
            "method_not_allowed",
        ),
        (
            HttpRequest {
                method: "POST".to_string(),
                path: "/v1/boot/kexec".to_string(),
                ..Default::default()
            },
            &ro_auth,
            "HTTP/1.1 403 Forbidden",
            "forbidden",
        ),
        (
            HttpRequest {
                method: "POST".to_string(),
                path: "/v1/storage/plan".to_string(),
                body: "{not valid json or yaml".to_string(),
                ..Default::default()
            },
            &admin_auth,
            "HTTP/1.1 400 Bad Request",
            "schema_error",
        ),
        (
            HttpRequest {
                method: "POST".to_string(),
                path: "/v1/storage/plan".to_string(),
                body: r#"{"apiVersion":"liferaft.io/v1alpha1","kind":"StorageTemplate","metadata":{"name":"t"},"spec":{"disk":{"byPath":"/dev/sda"},"esp":{"preserve":true}}}"#.to_string(),
                ..Default::default()
            },
            &admin_auth,
            "HTTP/1.1 422 Unprocessable Entity",
            "booted_usb_protected",
        ),
    ];

    for (req, auth, expected_status, expected_code) in cases {
        let (status_line, body) = handle_http_request(&req, &ctx, auth);
        assert_eq!(status_line, expected_status, "path={}", req.path);
        let err: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(err["code"], expected_code, "body={body}");
        assert!(err["error"].is_string(), "body={body}");
        assert!(err["details"].is_object(), "body={body}");
    }
}

#[test]
fn strict_http_request_limits_and_malformed_framing() {
    use std::io::Cursor;

    // 1) Content-Length > MAX_HTTP_BODY_BYTES -> 413 payload_too_large
    let raw_413 = format!(
        "POST /v1/storage/plan HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        MAX_HTTP_BODY_BYTES + 1
    );
    let err = read_http_request(&mut Cursor::new(raw_413.as_bytes())).unwrap_err();
    let (status, body) = err.to_http_response().unwrap();
    assert_eq!(status, "HTTP/1.1 413 Payload Too Large");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["code"], "payload_too_large");

    // 2) Oversized headers (> MAX_HTTP_HEADER_BYTES) -> 431 headers_too_large
    let big_val = "x".repeat(MAX_HTTP_HEADER_BYTES + 64);
    let raw_431 = format!("GET /v1/healthz HTTP/1.1\r\nX-Big: {big_val}\r\n\r\n");
    let err = read_http_request(&mut Cursor::new(raw_431.as_bytes())).unwrap_err();
    let (status, body) = err.to_http_response().unwrap();
    assert_eq!(status, "HTTP/1.1 431 Request Header Fields Too Large");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["code"], "headers_too_large");

    // 3) Transfer-Encoding: chunked -> 400 invalid_request
    let raw_chunked =
        "POST /v1/boot/kexec HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
    let err = read_http_request(&mut Cursor::new(raw_chunked.as_bytes())).unwrap_err();
    let (status, body) = err.to_http_response().unwrap();
    assert_eq!(status, "HTTP/1.1 400 Bad Request");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["code"], "invalid_request");

    // 4) Duplicate conflicting Content-Length -> 400 invalid_request
    let raw_dup =
        "POST /v1/boot/kexec HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{}";
    let err = read_http_request(&mut Cursor::new(raw_dup.as_bytes())).unwrap_err();
    let (status, body) = err.to_http_response().unwrap();
    assert_eq!(status, "HTTP/1.1 400 Bad Request");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["code"], "invalid_request");

    // 5) Non-numeric Content-Length -> 400 invalid_request
    let raw_bad_cl = "POST /v1/boot/kexec HTTP/1.1\r\nContent-Length: abc\r\n\r\n";
    let err = read_http_request(&mut Cursor::new(raw_bad_cl.as_bytes())).unwrap_err();
    let (status, body) = err.to_http_response().unwrap();
    assert_eq!(status, "HTTP/1.1 400 Bad Request");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["code"], "invalid_request");

    // 6) Truncated body -> 400 invalid_request
    let raw_trunc = "POST /v1/boot/kexec HTTP/1.1\r\nContent-Length: 20\r\n\r\n{}";
    let err = read_http_request(&mut Cursor::new(raw_trunc.as_bytes())).unwrap_err();
    let (status, body) = err.to_http_response().unwrap();
    assert_eq!(status, "HTTP/1.1 400 Bad Request");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["code"], "invalid_request");
}

#[test]
fn concurrent_listener_non_blocking_healthz_and_503_overloaded() {
    let dummy_status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "test",
        profile: "dev".to_string(),
        boot_mode: "normal".to_string(),
        booted_disk: None,
        booted_esp: None,
        boot_media: BootMediaStatus::Unknown {
            reason: "test".to_string(),
        },
        api_mode: "dev-http-readonly".to_string(),
        ssh_mode: "disabled".to_string(),
        network: NetworkStatus::default(),
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    }));
    let boot_media = BootMediaStatus::Unknown {
        reason: "test".to_string(),
    };
    let policy = StoragePolicy::default();
    let lock = Arc::new(Mutex::new(()));
    let empty_cfg = EspBootstrapConfig::default();
    let params = HashMap::new();
    let boot_cfg = BootRuntimeConfig::from_env("dev", &empty_cfg, &params, Path::new("/none"));
    let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
    let boot_in_flight = Arc::new(AtomicBool::new(false));
    let api_auth = ApiAuthMode::DevHttp {
        allow_insecure_writes: false,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let ctx = AgentContext {
        status: dummy_status,
        boot_media,
        storage_policy: policy,
        storage_lock: lock,
        boot_cfg,
        boot_ctrl,
        boot_in_flight,
        preflight_cfg: PreflightConfig::default(),
        preflight_report: Arc::new(Mutex::new(None)),
        crash_ctrl: Arc::new(CrashUploadController::new(CrashCollectorConfig::default())),
    };
    thread::spawn(move || {
        serve_api_listener_with_limit(listener, ctx, api_auth, 2);
    });

    // Hold 1 slow/stalled connection open without sending anything.
    let stall1 = TcpStream::connect(addr).unwrap();
    thread::sleep(Duration::from_millis(40));

    // Connection 2: GET /v1/healthz MUST succeed immediately despite stall1.
    {
        let mut fast = TcpStream::connect(addr).unwrap();
        fast.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        fast.write_all(b"GET /v1/healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        fast.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains(r#""status":"ok""#), "{resp}");
    }

    // Hold a 2nd slow connection so both slots (max_conns = 2) are saturated.
    let stall2 = TcpStream::connect(addr).unwrap();
    thread::sleep(Duration::from_millis(60));

    // Connection 3: MUST receive HTTP 503 Service Unavailable with code="overloaded".
    {
        let mut over = TcpStream::connect(addr).unwrap();
        over.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = over.write_all(b"GET /v1/healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let mut resp = String::new();
        over.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{resp}"
        );
        let (_, body) = resp.split_once("\r\n\r\n").unwrap();
        let j: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(j["code"], "overloaded");
        assert_eq!(j["details"]["maxConcurrentConnections"], 2);
    }

    drop(stall1);
    drop(stall2);
}

#[test]
fn boot_config_hold_and_power_reset_endpoints_enforce_rbac_and_state() {
    let empty_cfg = EspBootstrapConfig::default();
    let params = HashMap::new();
    let boot_cfg = BootRuntimeConfig::from_env("dev", &empty_cfg, &params, Path::new("/none"));
    let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
    let boot_in_flight = Arc::new(AtomicBool::new(false));
    let lock = Arc::new(Mutex::new(()));
    let policy = StoragePolicy::default();
    let boot_media = BootMediaStatus::Unknown {
        reason: "test".to_string(),
    };
    let status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "test",
        profile: "dev".to_string(),
        boot_mode: "normal".to_string(),
        booted_disk: None,
        booted_esp: None,
        boot_media: boot_media.clone(),
        api_mode: "dev-http-insecure".to_string(),
        ssh_mode: "enabled".to_string(),
        network: NetworkStatus::default(),
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    }));

    let ro_auth = RequestAuth::DevHttp {
        allow_insecure_writes: false,
    };
    let admin_auth = RequestAuth::DevHttp {
        allow_insecure_writes: true,
    };
    let bmc_mtls_auth = RequestAuth::Mtls(Ok(ClientIdentity {
        cn: Some("automation".to_string()),
        ous: vec!["bmc-automation".to_string()],
        role: ApiRole::BmcAutomation,
    }));

    let ctx = AgentContext {
        status: Arc::clone(&status),
        boot_media: boot_media.clone(),
        storage_policy: policy,
        storage_lock: Arc::clone(&lock),
        boot_cfg,
        boot_ctrl: Arc::clone(&boot_ctrl),
        boot_in_flight: Arc::clone(&boot_in_flight),
        preflight_cfg: PreflightConfig::default(),
        preflight_report: Arc::new(Mutex::new(None)),
        crash_ctrl: Arc::new(CrashUploadController::new(CrashCollectorConfig::default())),
    };

    // GET /v1/boot/config succeeds for readonly
    let (st, body) = handle_http_request(
        &HttpRequest {
            method: "GET".to_string(),
            path: "/v1/boot/config".to_string(),
            ..Default::default()
        },
        &ctx,
        &ro_auth,
    );
    assert_eq!(st, "HTTP/1.1 200 OK");
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["persisted"], false);
    assert_eq!(parsed["bootConfig"]["autoBootTimeoutSecs"], 30);

    // PUT /v1/boot/config requires admin (bmc-automation gets 403)
    let (st, _) = handle_http_request(
        &HttpRequest {
            method: "PUT".to_string(),
            path: "/v1/boot/config".to_string(),
            body: r#"{"defaultTarget":{"mode":"local"}}"#.to_string(),
            ..Default::default()
        },
        &ctx,
        &bmc_mtls_auth,
    );
    assert_eq!(st, "HTTP/1.1 403 Forbidden");

    // Start a simulated countdown and verify PUT /v1/boot/config persists and cancels countdown
    let g1 = boot_ctrl.countdown.begin();
    status
        .lock()
        .unwrap()
        .boot
        .mark_countdown("local", "local:partLabel:LIFERAFT-BOOT", 30);
    let (st, body) = handle_put_boot_config_with_writer(
        r#"{
          "defaultTarget": {
            "mode": "ipxe",
            "ipxeUrl": "http://192.0.2.10:7080/ipxe/script/${mac}/auto.ipxe",
            "fallbackToLocal": true
          },
          "autoBootTimeoutSecs": 15
        }"#,
        &boot_media,
        &lock,
        &boot_ctrl,
        &status,
        |_, _| Ok(()),
    );
    assert_eq!(st, "HTTP/1.1 200 OK", "body={body}");
    assert!(boot_ctrl.countdown.is_cancelled(g1));
    assert!(boot_ctrl.persisted.load(Ordering::Acquire));
    assert_eq!(
        status.lock().unwrap().ipxe_url.as_deref(),
        Some("http://192.0.2.10:7080/ipxe/script/${mac}/auto.ipxe")
    );

    // POST /v1/boot/hold cancels active countdown for bmc-automation
    let g2 = boot_ctrl.countdown.begin();
    status
        .lock()
        .unwrap()
        .boot
        .mark_countdown("local", "local:partLabel:LIFERAFT-BOOT", 25);
    let (st, body) = handle_http_request(
        &HttpRequest {
            method: "POST".to_string(),
            path: "/v1/boot/hold".to_string(),
            ..Default::default()
        },
        &ctx,
        &bmc_mtls_auth,
    );
    assert_eq!(st, "HTTP/1.1 200 OK");
    assert!(boot_ctrl.countdown.is_cancelled(g2));
    let hold_json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(hold_json["status"], "held");
    assert_eq!(hold_json["cancelledCountdown"], true);
    assert_eq!(hold_json["boot"]["phase"], "held");

    // POST /v1/power/reset rejects invalid action and returns 409 when boot in flight
    assert_eq!(parse_power_reset_action("").unwrap(), "reboot");
    assert_eq!(parse_power_reset_action("{}").unwrap(), "reboot");
    assert_eq!(
        parse_power_reset_action(r#"{"action":"poweroff"}"#).unwrap(),
        "poweroff"
    );
    assert!(parse_power_reset_action(r#"{"action":"halt"}"#).is_err());

    boot_in_flight.store(true, Ordering::Release);
    let (st, body) = handle_http_request(
        &HttpRequest {
            method: "POST".to_string(),
            path: "/v1/power/reset".to_string(),
            ..Default::default()
        },
        &ctx,
        &admin_auth,
    );
    assert_eq!(st, "HTTP/1.1 409 Conflict");
    assert!(body.contains("boot_in_progress"));
    boot_in_flight.store(false, Ordering::Release);
}

#[test]
fn persisted_boot_config_overrides_legacy_wait_only() {
    let mut esp_cfg = EspBootstrapConfig {
        wait: Some(true),
        ..Default::default()
    };
    let params = HashMap::new();
    let boot_cfg = BootRuntimeConfig::from_env("dev", &esp_cfg, &params, Path::new("/none"));

    // Without boot-config.json, wait_only -> mode=none
    let (legacy, persisted) =
        synthesize_initial_boot_config(&esp_cfg, Some("http://x/a.ipxe"), true, &boot_cfg);
    assert!(!persisted);
    assert_eq!(legacy.default_target.mode, BootTargetMode::None);

    // With boot-config.json on ESP, persisted config wins even if config.env has LIFERAFT_WAIT=1
    esp_cfg.boot_config = Some(BootConfig {
        default_target: BootTargetEntry {
            mode: BootTargetMode::Ipxe,
            ipxe_url: Some("http://smee:7080/ipxe/script/${mac}/auto.ipxe".to_string()),
            fallback_to_local: Some(true),
            source: None,
            expected_manifest_sha256: None,
        },
        next_boot: None,
        auto_boot_timeout_secs: Some(30),
        max_artifact_bytes: None,
    });
    let (effective, persisted) =
        synthesize_initial_boot_config(&esp_cfg, Some("http://x/a.ipxe"), true, &boot_cfg);
    assert!(persisted);
    assert_eq!(effective.default_target.mode, BootTargetMode::Ipxe);
    assert_eq!(effective.auto_boot_timeout_secs, Some(30));
}

#[test]
fn discover_wired_ifaces_rescans_for_late_usb_nic_and_brings_it_up() {
    let scan_calls = AtomicUsize::new(0);
    let mut brought_up = Vec::new();
    let mut sleeps = Vec::new();

    let wired = discover_wired_ifaces_with_carrier(
        10,
        24,
        || {
            let n = scan_calls.fetch_add(1, Ordering::SeqCst) + 1;
            // First 3 scans only see unplugged onboard PCI NIC; USB-C r8152
            // arrives on scan 4 (during carrier-wait loop).
            if n < 4 {
                vec!["enp0s31f6".to_string()]
            } else {
                vec!["enp0s31f6".to_string(), "enxe4c32a8f8d2b".to_string()]
            }
        },
        |iface| brought_up.push(iface.to_string()),
        |iface| iface == "enxe4c32a8f8d2b" && scan_calls.load(Ordering::SeqCst) >= 5,
        |ms| sleeps.push(ms),
    );

    assert_eq!(wired, vec!["enp0s31f6", "enxe4c32a8f8d2b"]);
    assert_eq!(brought_up, vec!["enp0s31f6", "enxe4c32a8f8d2b"]);
    // Stopped early as soon as late USB NIC reported carrier (did not burn all 24 ticks).
    assert!(sleeps.len() < 10, "unexpected sleep count: {:?}", sleeps);
}

#[test]
fn unit_wired_carrier_wait_steps_accommodates_2500m_autoneg() {
    // 2.5GbE PHYs (e.g. Realtek RTL8125) take 3.5-4.5s for link negotiation;
    // normal bare-metal and USB boots must wait at least 24 * 250ms (6.0s).
    assert_eq!(wired_carrier_wait_steps(false, false, false), 24);
    assert_eq!(wired_carrier_wait_steps(true, false, false), 24);
    assert_eq!(wired_carrier_wait_steps(false, false, true), 16);
    assert_eq!(wired_carrier_wait_steps(false, true, false), 32);
    assert_eq!(wired_carrier_wait_steps(false, true, true), 24);

    // Multi-NIC host where eth0..eth2 are unplugged and eth3 (2.5GbE) asserts
    // carrier at tick 18 (~4.5s): normal carrier_steps must wait long enough
    // to observe eth3 carrier instead of stopping at 3.0s.
    let carrier_steps = wired_carrier_wait_steps(false, false, false);
    let ticks = AtomicUsize::new(0);
    let mut eth3_up = false;
    let wired = discover_wired_ifaces_with_carrier(
        5,
        carrier_steps,
        || {
            vec![
                "eth0".to_string(),
                "eth1".to_string(),
                "eth2".to_string(),
                "eth3".to_string(),
            ]
        },
        |_| {},
        |iface| {
            let t = ticks.load(Ordering::SeqCst);
            if iface == "eth3" && t >= 18 {
                eth3_up = true;
                true
            } else {
                false
            }
        },
        |_| {
            ticks.fetch_add(1, Ordering::SeqCst);
        },
    );
    assert!(eth3_up, "must wait long enough for 4.5s 2.5GbE link-up");
    assert_eq!(wired.len(), 4);
    assert_eq!(ticks.load(Ordering::SeqCst), 18);
}

#[test]
fn crash_mode_loads_readonly_esp_config_while_keeping_write_guards_blocked() {
    let crash_media = BootMediaStatus::CrashRecovery {
        reason: "node booted into crash-recovery kernel".to_string(),
    };
    let nvme_esp = sample_esp("/dev/nvme0n1", DiskTransport::Nvme);

    // Crash mode still discovers the ESP read-only for Wi-Fi/SSH/PKI/config.env...
    let resolved = resolve_readonly_config_esp(true, &crash_media, || Some(nvme_esp.clone()));
    assert_eq!(
        resolved.as_ref().map(|e| e.part_path.as_path()),
        Some(Path::new("/dev/nvme0n11"))
    );

    // ...while boot_media stays CrashRecovery so every storage mutation remains blocked.
    assert!(check_boot_media_allows_target(&crash_media, Some("/dev/nvme0n1")).is_err());

    // Normal mode uses boot_media directly without calling the crash probe.
    let proven_media = BootMediaStatus::Proven {
        esp: nvme_esp.clone(),
    };
    let mut crash_probe_called = false;
    let normal_resolved = resolve_readonly_config_esp(false, &proven_media, || {
        crash_probe_called = true;
        None
    });
    assert!(!crash_probe_called);
    assert!(normal_resolved.is_some());
}

#[test]
fn api_v1_contract_openapi_schemas_and_fixtures_match_rust_parsers() {
    use liferaft_core::boot_target::BootTargetManifest;
    use std::collections::BTreeSet;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let api_dir = repo_root.join("api/v1");

    // 1) Parse openapi.yaml and verify every endpoint & every API_ERROR_CODES entry is documented.
    let openapi_raw = std::fs::read_to_string(api_dir.join("openapi.yaml"))
        .expect("api/v1/openapi.yaml must exist");
    let openapi: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&openapi_raw).expect("openapi.yaml must be valid YAML");
    assert_eq!(openapi["openapi"].as_str(), Some("3.1.0"));

    let dummy_status = AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "test",
        profile: "prod".to_string(),
        boot_mode: "normal".to_string(),
        booted_disk: None,
        booted_esp: None,
        boot_media: BootMediaStatus::Unknown {
            reason: "test".to_string(),
        },
        api_mode: "https-mtls".to_string(),
        ssh_mode: "disabled".to_string(),
        network: NetworkStatus::default(),
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    };
    let caps = build_capabilities_response(&dummy_status);
    let openapi_paths = openapi["paths"].as_mapping().expect("paths mapping");
    for ep in caps["endpoints"].as_array().unwrap() {
        let path = ep["path"].as_str().unwrap();
        let method = ep["method"].as_str().unwrap().to_ascii_lowercase();
        let path_obj = openapi_paths
            .get(serde_yaml_ng::Value::String(path.to_string()))
            .unwrap_or_else(|| panic!("openapi.yaml missing path {path}"));
        assert!(
            path_obj
                .as_mapping()
                .and_then(|m| m.get(serde_yaml_ng::Value::String(method.clone())))
                .is_some(),
            "openapi.yaml missing method {method} on {path}"
        );
    }

    let openapi_codes: BTreeSet<String> = openapi["components"]["schemas"]["ApiErrorCode"]["enum"]
        .as_sequence()
        .expect("ApiErrorCode enum")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let rust_codes: BTreeSet<String> = API_ERROR_CODES.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(
        openapi_codes, rust_codes,
        "openapi.yaml ApiErrorCode enum must match Rust API_ERROR_CODES"
    );

    // 2) All JSON Schema files parse cleanly as JSON.
    for schema_name in [
        "storage-template.v1alpha1.schema.json",
        "boot-target.v1alpha1.schema.json",
        "uki-release.v1alpha1.schema.json",
    ] {
        let raw = std::fs::read_to_string(api_dir.join("schemas").join(schema_name))
            .unwrap_or_else(|e| panic!("missing schema {schema_name}: {e}"));
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid JSON in {schema_name}: {e}"));
        assert_eq!(
            parsed["properties"]["apiVersion"]["const"].as_str(),
            Some("liferaft.io/v1alpha1")
        );
    }

    // 3) Validate every positive & negative fixture against the actual Rust parsers.
    let fixtures = api_dir.join("fixtures");
    for valid_st in ["storage-template.valid.json", "storage-template.valid.yaml"] {
        let raw = std::fs::read_to_string(fixtures.join(valid_st)).unwrap();
        StorageTemplate::parse_str(&raw)
            .unwrap_or_else(|e| panic!("valid fixture {valid_st} failed: {e}"));
    }
    let invalid_st =
        std::fs::read_to_string(fixtures.join("storage-template.invalid-unknown-field.json"))
            .unwrap();
    assert!(
        StorageTemplate::parse_str(&invalid_st).is_err(),
        "unknown-field storage-template fixture must fail parsing"
    );

    let valid_bt = std::fs::read_to_string(fixtures.join("boot-target.valid.json")).unwrap();
    let parsed_bt: BootTargetManifest =
        serde_json::from_str(&valid_bt).expect("valid boot-target fixture must parse");
    parsed_bt
        .validate("x86_64")
        .expect("valid boot-target fixture must pass schema validation");

    let valid_dtb_bt =
        std::fs::read_to_string(fixtures.join("boot-target.valid-dtb.json")).unwrap();
    let parsed_dtb_bt: BootTargetManifest =
        serde_json::from_str(&valid_dtb_bt).expect("valid DTB boot-target fixture must parse");
    parsed_dtb_bt
        .validate("aarch64")
        .expect("valid DTB boot-target fixture must pass schema validation");
    assert!(parsed_dtb_bt.dtb.is_some(), "DTB fixture must populate dtb");

    // Lockstep check: DTB fields exist in JSON Schema and OpenAPI schemas.
    let bt_schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(api_dir.join("schemas/boot-target.v1alpha1.schema.json")).unwrap(),
    )
    .unwrap();
    assert!(
        bt_schema["properties"]["dtb"].is_object(),
        "boot-target.v1alpha1.schema.json must document dtb"
    );
    let kexec_props = openapi["components"]["schemas"]["KexecRequest"]["properties"]
        .as_mapping()
        .expect("KexecRequest properties");
    assert!(
        kexec_props.contains_key(serde_yaml_ng::Value::String("dtbUrl".to_string())),
        "openapi.yaml KexecRequest must document dtbUrl"
    );
    let stage_props = openapi["components"]["schemas"]["StageBootTargetRequest"]["properties"]
        .as_mapping()
        .expect("StageBootTargetRequest properties");
    for field in ["dtbUrl", "expectedDtbSha256"] {
        assert!(
            stage_props.contains_key(serde_yaml_ng::Value::String(field.to_string())),
            "openapi.yaml StageBootTargetRequest must document {field}"
        );
    }
    let invalid_bt =
        std::fs::read_to_string(fixtures.join("boot-target.invalid-unknown-field.json")).unwrap();
    assert!(
        serde_json::from_str::<BootTargetManifest>(&invalid_bt).is_err(),
        "unknown-field boot-target fixture must fail parsing"
    );

    let valid_uki_rel = std::fs::read_to_string(fixtures.join("uki-release.valid.json")).unwrap();
    let parsed_uki_rel: liferaft_core::uki_upgrade::UkiReleaseManifest =
        serde_json::from_str(&valid_uki_rel).expect("valid uki-release fixture must parse");
    parsed_uki_rel
        .validate()
        .expect("valid uki-release fixture must pass validation");
    assert_eq!(parsed_uki_rel.min_esp_free_mib, Some(64));

    let invalid_uki_rel =
        std::fs::read_to_string(fixtures.join("uki-release.invalid-unknown-field.json")).unwrap();
    assert!(
        serde_json::from_str::<liferaft_core::uki_upgrade::UkiReleaseManifest>(&invalid_uki_rel)
            .is_err(),
        "unknown-field uki-release fixture must fail parsing"
    );

    let empty_cfg = EspBootstrapConfig::default();
    let params = HashMap::new();
    let boot_cfg = BootRuntimeConfig::from_env("prod", &empty_cfg, &params, Path::new("/none"));
    for valid_kexec in [
        "kexec-request.valid-ipxe.json",
        "kexec-request.valid-local.json",
        "kexec-request.valid-default.json",
    ] {
        let raw = std::fs::read_to_string(fixtures.join(valid_kexec)).unwrap();
        resolve_kexec_request(&raw, Some("http://192.0.2.10:8080/default.ipxe"), &boot_cfg)
            .unwrap_or_else(|e| panic!("valid fixture {valid_kexec} failed: {e}"));
    }
    for invalid_kexec in [
        "kexec-request.invalid-empty.json",
        "kexec-request.invalid-unknown-field.json",
    ] {
        let raw = std::fs::read_to_string(fixtures.join(invalid_kexec)).unwrap();
        assert!(
            resolve_kexec_request(&raw, Some("http://192.0.2.10:8080/default.ipxe"), &boot_cfg)
                .is_err(),
            "invalid fixture {invalid_kexec} must fail"
        );
    }

    let sample_err_raw = std::fs::read_to_string(fixtures.join("api-error.sample.json")).unwrap();
    let sample_err: serde_json::Value = serde_json::from_str(&sample_err_raw).unwrap();
    assert!(openapi_codes.contains(sample_err["code"].as_str().unwrap()));
    assert!(sample_err["error"].is_string());
    assert!(sample_err["details"].is_object());
}

#[test]
fn wifi_log_summary_extracts_events_and_redacts_secrets() {
    let log = "\
Successfully initialized wpa_supplicant\n\
wlan0: Trying to associate with aa:bb:cc:dd:ee:ff (SSID='LabNet' freq=5180 MHz)\n\
psk=\"super-secret-value\"\n\
wlan0: CTRL-EVENT-ASSOC-REJECT bssid=aa:bb:cc:dd:ee:ff status_code=16\n\
passphrase=should-never-appear\n";
    let summary = sanitize_wifi_log_summary(log).expect("should extract event");
    assert!(summary.contains("CTRL-EVENT-ASSOC-REJECT"));
    assert!(!summary.contains("super-secret-value"));
    assert!(!summary.contains("should-never-appear"));

    let secret_only = "psk=\"top-secret\"\npassword=hidden\nsae_password=nope\n";
    assert_eq!(sanitize_wifi_log_summary(secret_only), None);
}

#[test]
fn lock_or_recover_survives_poisoned_mutex_without_panicking_pid1() {
    let shared = Arc::new(Mutex::new(41u32));
    let shared_c = Arc::clone(&shared);
    let _ = thread::spawn(move || {
        let mut g = shared_c.lock().unwrap();
        *g = 42;
        panic!("simulated worker panic while holding status mutex");
    })
    .join();
    assert!(shared.is_poisoned());
    let recovered = crate::state::lock_or_recover(&shared);
    assert_eq!(*recovered, 42);
}

#[test]
fn rbac_route_matrix_confirm_headers_and_auth_modes() {
    use crate::http::auth::authorize_request;

    let mk_req = |method: &str, path: &str, query: &str, hdrs: &[(&str, &str)]| HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        headers: hdrs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: String::new(),
    };

    // Confirm header & query escalate preview endpoints to Admin
    for path in ["/v1/storage/apply", "/v1/boot/target/stage"] {
        assert_eq!(
            required_role_for_route(&mk_req("POST", path, "", &[])).unwrap(),
            ApiRole::ReadOnly
        );
        assert_eq!(
            required_role_for_route(&mk_req("POST", path, "confirm=1", &[])).unwrap(),
            ApiRole::Admin
        );
        assert_eq!(
            required_role_for_route(&mk_req("POST", path, "confirm=TRUE", &[])).unwrap(),
            ApiRole::Admin
        );
        assert_eq!(
            required_role_for_route(&mk_req("POST", path, "", &[("x-liferaft-confirm", "true")]))
                .unwrap(),
            ApiRole::Admin
        );
        assert_eq!(
            required_role_for_route(&mk_req("POST", path, "", &[("x-liferaft-confirm", "1")]))
                .unwrap(),
            ApiRole::Admin
        );
    }

    // 405 on wrong method for known routes, 404 on unknown routes
    let (status_405, body_405) =
        required_role_for_route(&mk_req("DELETE", "/v1/boot/config", "", &[])).unwrap_err();
    assert_eq!(status_405, "HTTP/1.1 405 Method Not Allowed");
    assert!(body_405.contains("method_not_allowed"));

    let (status_404, body_404) =
        required_role_for_route(&mk_req("GET", "/v1/does-not-exist", "", &[])).unwrap_err();
    assert_eq!(status_404, "HTTP/1.1 404 Not Found");
    assert!(body_404.contains("not_found"));

    // Role hierarchy checks
    let ro_auth = RequestAuth::Mtls(Ok(ClientIdentity {
        cn: Some("ro".to_string()),
        ous: vec!["readonly".to_string()],
        role: ApiRole::ReadOnly,
    }));
    let bmc_auth = RequestAuth::Mtls(Ok(ClientIdentity {
        cn: Some("bmc".to_string()),
        ous: vec!["bmc-automation".to_string()],
        role: ApiRole::BmcAutomation,
    }));
    let admin_auth = RequestAuth::Mtls(Ok(ClientIdentity {
        cn: Some("admin".to_string()),
        ous: vec!["admin".to_string()],
        role: ApiRole::Admin,
    }));
    let err_mtls = RequestAuth::Mtls(Err("unrecognized OU".to_string()));
    let dev_ro = RequestAuth::DevHttp {
        allow_insecure_writes: false,
    };
    let dev_rw = RequestAuth::DevHttp {
        allow_insecure_writes: true,
    };

    let get_status = mk_req("GET", "/v1/status", "", &[]);
    let post_kexec = mk_req("POST", "/v1/boot/kexec", "", &[]);
    let put_cfg = mk_req("PUT", "/v1/boot/config", "", &[]);

    assert_eq!(
        authorize_request(&get_status, &ro_auth).unwrap(),
        ApiRole::ReadOnly
    );
    assert!(authorize_request(&post_kexec, &ro_auth).is_err());
    assert_eq!(
        authorize_request(&post_kexec, &bmc_auth).unwrap(),
        ApiRole::BmcAutomation
    );
    assert!(authorize_request(&put_cfg, &bmc_auth).is_err());
    assert_eq!(
        authorize_request(&put_cfg, &admin_auth).unwrap(),
        ApiRole::Admin
    );
    assert_eq!(
        authorize_request(&get_status, &err_mtls).unwrap_err().0,
        "HTTP/1.1 403 Forbidden"
    );
    assert_eq!(
        authorize_request(&get_status, &dev_ro).unwrap(),
        ApiRole::ReadOnly
    );
    assert_eq!(
        authorize_request(&post_kexec, &dev_ro).unwrap_err().0,
        "HTTP/1.1 403 Forbidden"
    );
    assert_eq!(
        authorize_request(&put_cfg, &dev_rw).unwrap(),
        ApiRole::Admin
    );

    // resolve_api_auth_mode: corrupt PKI fails closed even in dev profile
    let empty_dir =
        std::env::temp_dir().join(format!("liferaft-auth-mode-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty_dir);
    std::fs::create_dir_all(&empty_dir).unwrap();

    let mut bad_esp = EspBootstrapConfig::default();
    bad_esp.tls.ca_pem = Some("INVALID".to_string());
    bad_esp.tls.node_cert_pem = Some("INVALID".to_string());
    bad_esp.tls.node_key_pem = Some("INVALID".to_string());
    let mode = resolve_api_auth_mode("dev", &bad_esp, &HashMap::new(), &empty_dir);
    assert_eq!(mode.mode_label(), "disabled-missing-pki");

    // Partial ESP PKI fails closed even in dev profile
    let mut partial_esp = EspBootstrapConfig::default();
    partial_esp.tls.ca_pem = Some("ONLY-CA".to_string());
    let mode = resolve_api_auth_mode("dev", &partial_esp, &HashMap::new(), &empty_dir);
    assert_eq!(mode.mode_label(), "disabled-missing-pki");

    // Dev mode cmdline param enables insecure writes when no PKI exists
    let mut params = HashMap::new();
    params.insert(
        "liferaft.allow_insecure_dev_api".to_string(),
        "true".to_string(),
    );
    let mode = resolve_api_auth_mode("dev", &EspBootstrapConfig::default(), &params, &empty_dir);
    assert_eq!(mode.mode_label(), "dev-http-insecure");

    let _ = std::fs::remove_dir_all(&empty_dir);
}

#[test]
fn parse_storage_apply_intent_validates_digests_duplicates_and_conflicts() {
    use crate::http::parser::parse_storage_apply_intent;

    let digest_a = "A".repeat(64);
    let digest_b = "b".repeat(64);
    let empty_hdrs = HashMap::new();

    // Malformed & unknown query params
    assert!(parse_storage_apply_intent("confirm", &empty_hdrs).is_err());
    assert!(parse_storage_apply_intent("foo=bar", &empty_hdrs).is_err());
    assert!(parse_storage_apply_intent("confirm=maybe", &empty_hdrs).is_err());
    assert!(parse_storage_apply_intent("confirm=1&confirm=0", &empty_hdrs).is_err());
    assert!(parse_storage_apply_intent("dry_run=1&dry_run=0", &empty_hdrs).is_err());
    assert!(parse_storage_apply_intent("plan_digest=nothex", &empty_hdrs).is_err());
    assert!(parse_storage_apply_intent(
        &format!("plan_digest={digest_a}&plan_digest={digest_a}"),
        &empty_hdrs
    )
    .is_err());
    assert!(parse_storage_apply_intent(
        &format!("state_digest={digest_b}&state_digest={digest_b}"),
        &empty_hdrs
    )
    .is_err());
    assert!(parse_storage_apply_intent(
        &format!("confirm=true&dry_run=true&plan_digest={digest_a}"),
        &empty_hdrs
    )
    .is_err());
    assert!(parse_storage_apply_intent("confirm=true", &empty_hdrs).is_err());

    // Conflicting query vs header digests
    let mut hdrs = HashMap::new();
    hdrs.insert("x-liferaft-plan-digest".to_string(), digest_b.clone());
    assert!(parse_storage_apply_intent(&format!("plan_digest={digest_a}"), &hdrs).is_err());

    let mut hdrs_state = HashMap::new();
    hdrs_state.insert("x-liferaft-state-digest".to_string(), digest_a.clone());
    assert!(parse_storage_apply_intent(&format!("state_digest={digest_b}"), &hdrs_state).is_err());

    // Matching uppercase header normalizes to lowercase and satisfies commit
    let mut hdrs_ok = HashMap::new();
    hdrs_ok.insert("x-liferaft-plan-digest".to_string(), digest_a.clone());
    hdrs_ok.insert("x-liferaft-state-digest".to_string(), digest_b.clone());
    let intent = parse_storage_apply_intent("confirm=true&dry_run=false", &hdrs_ok).unwrap();
    assert!(intent.commit);
    assert_eq!(intent.plan_digest.as_deref(), Some("a".repeat(64).as_str()));
    assert_eq!(intent.state_digest.as_deref(), Some(digest_b.as_str()));
}

fn build_synthetic_test_uki(machine: u16, cmdline: &str, kernel_tag: &[u8]) -> Vec<u8> {
    let mut pe = vec![0u8; 0x300];
    pe[0..2].copy_from_slice(b"MZ");
    let pe_off: usize = 0x80;
    pe[0x3c..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
    pe[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
    pe[pe_off + 4..pe_off + 6].copy_from_slice(&machine.to_le_bytes());
    pe[pe_off + 6..pe_off + 8].copy_from_slice(&3u16.to_le_bytes());
    pe[pe_off + 20..pe_off + 22].copy_from_slice(&0u16.to_le_bytes());

    let linux = kernel_tag;
    let initrd = b"test-initramfs-cpio-payload";
    let cmd = cmdline.as_bytes();
    let sections: [([u8; 8], &[u8]); 3] = [
        (*b".linux\0\0", linux),
        (*b".initrd\0", initrd),
        (*b".cmdline", cmd),
    ];

    let mut data_off: usize = 0x200;
    let sec_table = pe_off + 24;
    for (idx, (name, bytes)) in sections.iter().enumerate() {
        let sh = sec_table + idx * 40;
        pe[sh..sh + 8].copy_from_slice(name);
        pe[sh + 8..sh + 12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        pe[sh + 16..sh + 20].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        pe[sh + 20..sh + 24].copy_from_slice(&(data_off as u32).to_le_bytes());
        if data_off + bytes.len() > pe.len() {
            pe.resize(data_off + bytes.len(), 0);
        }
        pe[data_off..data_off + bytes.len()].copy_from_slice(bytes);
        data_off += (bytes.len() + 15) & !15;
    }
    pe
}

#[test]
fn uki_upgrade_and_rollback_rbac_and_safety_guards() {
    use crate::http::auth::{authorize_request, RequestAuth};
    use crate::tls::{ApiRole, ClientIdentity};
    use crate::uki_upgrade::check_esp_writable_for_uki_upgrade;
    use liferaft_core::esp::{BootedEsp, DiskTransport};

    let make_req = |method: &str, path: &str, query: &str| HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        headers: HashMap::new(),
        body: "{}".to_string(),
    };
    let mtls = |role: ApiRole| {
        RequestAuth::Mtls(Ok(ClientIdentity {
            cn: Some("test".to_string()),
            ous: vec![role.as_str().to_string()],
            role,
        }))
    };

    for path in ["/v1/uki/upgrade", "/v1/uki/rollback"] {
        // readonly and bmc-automation are both refused (even on dry-run)
        let r_ro = authorize_request(&make_req("POST", path, ""), &mtls(ApiRole::ReadOnly));
        assert!(r_ro.is_err() && r_ro.unwrap_err().0.contains("403"));
        let r_bmc = authorize_request(
            &make_req("POST", path, "confirm=true"),
            &mtls(ApiRole::BmcAutomation),
        );
        assert!(r_bmc.is_err() && r_bmc.unwrap_err().0.contains("403"));
        // admin succeeds
        assert_eq!(
            authorize_request(&make_req("POST", path, ""), &mtls(ApiRole::Admin)).unwrap(),
            ApiRole::Admin
        );
        // GET returns 405
        let r_get = authorize_request(&make_req("GET", path, ""), &mtls(ApiRole::Admin));
        assert!(r_get.is_err() && r_get.unwrap_err().0.contains("405"));
    }

    // Crash recovery mode refuses ESP mutations
    let crash_err = check_esp_writable_for_uki_upgrade(&BootMediaStatus::CrashRecovery {
        reason: "in crash kernel".to_string(),
    })
    .unwrap_err();
    assert_eq!(crash_err.1, "boot_media_unproven");

    // USB bootstrap ESP refuses UKI mutation
    let usb_err = check_esp_writable_for_uki_upgrade(&BootMediaStatus::Proven {
        esp: BootedEsp {
            disk_name: "sda".to_string(),
            disk_path: PathBuf::from("/dev/sda"),
            disk_guid: "00000000-0000-0000-0000-000000000000".to_string(),
            part_path: PathBuf::from("/dev/sda1"),
            part_name: "sda1".to_string(),
            part_uuid: "00000000-0000-0000-0000-000000000001".to_string(),
            sector_size: 512,
            removable: true,
            transport: DiskTransport::Usb,
            is_usb_bootstrap: true,
            matched_by: "test".to_string(),
        },
    })
    .unwrap_err();
    assert_eq!(usb_err.1, "booted_usb_protected");
}

#[test]
fn uki_upgrade_and_rollback_signed_end_to_end_on_esp_dir() {
    use crate::uki_upgrade::{
        execute_uki_rollback_on_dir, execute_uki_upgrade_on_dir, UkiUpgradeRequest,
    };
    use base64::Engine as _;
    use liferaft_core::uki::{PE_MACHINE_AMD64, PE_MACHINE_ARM64};
    use liferaft_core::uki_upgrade::{
        sha256_hex_bytes, UkiReleaseManifest, UKI_RELEASE_API_VERSION, UKI_RELEASE_KIND,
    };
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let pubkey_b64 = base64::engine::general_purpose::STANDARD.encode(kp.public_key().as_ref());

    let dir = std::env::temp_dir().join(format!(
        "liferaft-agent-uki-upgrade-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("EFI/BOOT")).unwrap();
    std::fs::create_dir_all(dir.join("EFI/Linux")).unwrap();
    std::fs::create_dir_all(dir.join("liferaft/pki")).unwrap();
    std::fs::write(dir.join("liferaft/pki/uki-signing.pub"), &pubkey_b64).unwrap();

    let old_uki = build_synthetic_test_uki(
        PE_MACHINE_ARM64,
        "liferaft.profile=prod console=ttyAMA0",
        b"old-rpi5-kernel-bytes",
    );
    let old_sha = sha256_hex_bytes(&old_uki);
    for rel in [
        "EFI/BOOT/BOOTAA64.EFI",
        "EFI/Linux/liferaft-rpi5-prod.efi",
        "EFI/Linux/liferaft-rpi5.efi",
    ] {
        std::fs::write(dir.join(rel), &old_uki).unwrap();
    }

    let new_uki = build_synthetic_test_uki(
        PE_MACHINE_ARM64,
        "liferaft.profile=prod console=ttyAMA0",
        b"new-rpi5-kernel-bytes-v2",
    );
    let new_sha = sha256_hex_bytes(&new_uki);
    let manifest = UkiReleaseManifest {
        api_version: UKI_RELEASE_API_VERSION.to_string(),
        kind: UKI_RELEASE_KIND.to_string(),
        version: "0.2.0-test".to_string(),
        git_commit: Some("deadbeef".to_string()),
        arch: "aarch64".to_string(),
        board: "rpi5".to_string(),
        profile: "prod".to_string(),
        kernel_version: Some("6.18.67-v8-4k+".to_string()),
        filename: "liferaft-rpi5-prod.efi".to_string(),
        size_bytes: new_uki.len() as u64,
        sha256: new_sha.clone(),
        min_esp_free_mib: Some(1),
        install_paths: vec![],
        remove_obsolete_paths: vec![],
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let sig_b64 = base64::engine::general_purpose::STANDARD
        .encode(kp.sign(&manifest_bytes).as_ref())
        .into_bytes();

    let empty_cfg = EspBootstrapConfig::default();
    let boot_cfg =
        BootRuntimeConfig::from_env("prod", &empty_cfg, &HashMap::new(), Path::new("/none"));
    let req = UkiUpgradeRequest {
        manifest_url: "http://artifacts.test/liferaft/uki-manifest.json".to_string(),
        uki_url: None,
        signature_url: None,
        expected_sha256: None,
        board: Some("rpi5".to_string()),
        require_backup: true,
        allow_unsigned_dev: false,
    };

    // 1. Dry-run verifies signature + PE and leaves ESP untouched
    let dry = execute_uki_upgrade_on_dir(
        &dir,
        &req,
        &boot_cfg,
        false,
        Some("aarch64".to_string()),
        |url, _| match url {
            "http://artifacts.test/liferaft/uki-manifest.json" => Ok(manifest_bytes.clone()),
            "http://artifacts.test/liferaft/uki-manifest.json.sig" => Ok(sig_b64.clone()),
            "http://artifacts.test/liferaft/liferaft-rpi5-prod.efi" => Ok(new_uki.clone()),
            other => Err(format!("unexpected URL {other}")),
        },
    )
    .expect("dry-run should succeed");
    assert_eq!(dry.status, "dry-run");
    assert_eq!(dry.trust_mode, "ed25519");
    assert_eq!(
        std::fs::read(dir.join("EFI/BOOT/BOOTAA64.EFI")).unwrap(),
        old_uki
    );

    // 2. Tampered signature fails closed with 422 verification_failed
    let mut bad_sig = sig_b64.clone();
    bad_sig[0] = if bad_sig[0] == b'A' { b'B' } else { b'A' };
    let bad_res = execute_uki_upgrade_on_dir(
        &dir,
        &req,
        &boot_cfg,
        true,
        Some("aarch64".to_string()),
        |url, _| match url {
            "http://artifacts.test/liferaft/uki-manifest.json" => Ok(manifest_bytes.clone()),
            "http://artifacts.test/liferaft/uki-manifest.json.sig" => Ok(bad_sig.clone()),
            "http://artifacts.test/liferaft/liferaft-rpi5-prod.efi" => Ok(new_uki.clone()),
            other => Err(format!("unexpected URL {other}")),
        },
    )
    .unwrap_err();
    assert_eq!(bad_res.1, "verification_failed");

    // 3. Wrong PE arch (x86_64 UKI on aarch64 host) fails closed
    let x86_uki = build_synthetic_test_uki(
        PE_MACHINE_AMD64,
        "liferaft.profile=prod",
        b"wrong-arch-kernel",
    );
    let mut wrong_manifest = manifest.clone();
    wrong_manifest.size_bytes = x86_uki.len() as u64;
    wrong_manifest.sha256 = sha256_hex_bytes(&x86_uki);
    let wrong_manifest_bytes = serde_json::to_vec(&wrong_manifest).unwrap();
    let wrong_sig = base64::engine::general_purpose::STANDARD
        .encode(kp.sign(&wrong_manifest_bytes).as_ref())
        .into_bytes();
    let wrong_arch_err = execute_uki_upgrade_on_dir(
        &dir,
        &req,
        &boot_cfg,
        true,
        Some("aarch64".to_string()),
        |url, _| match url {
            "http://artifacts.test/liferaft/uki-manifest.json" => Ok(wrong_manifest_bytes.clone()),
            "http://artifacts.test/liferaft/uki-manifest.json.sig" => Ok(wrong_sig.clone()),
            "http://artifacts.test/liferaft/liferaft-rpi5-prod.efi" => Ok(x86_uki.clone()),
            other => Err(format!("unexpected URL {other}")),
        },
    )
    .unwrap_err();
    assert_eq!(wrong_arch_err.1, "verification_failed");

    // 4. Confirmed apply updates all 3 RPi 5 paths and creates backup outside EFI/Linux/
    let applied = execute_uki_upgrade_on_dir(
        &dir,
        &req,
        &boot_cfg,
        true,
        Some("aarch64".to_string()),
        |url, _| match url {
            "http://artifacts.test/liferaft/uki-manifest.json" => Ok(manifest_bytes.clone()),
            "http://artifacts.test/liferaft/uki-manifest.json.sig" => Ok(sig_b64.clone()),
            "http://artifacts.test/liferaft/liferaft-rpi5-prod.efi" => Ok(new_uki.clone()),
            other => Err(format!("unexpected URL {other}")),
        },
    )
    .expect("commit apply should succeed");
    assert_eq!(applied.status, "upgraded");
    assert_eq!(applied.installed_paths.len(), 3);
    assert_eq!(
        std::fs::read(dir.join("EFI/BOOT/BOOTAA64.EFI")).unwrap(),
        new_uki
    );

    // 5. Idempotent second call returns already-current
    let second = execute_uki_upgrade_on_dir(
        &dir,
        &req,
        &boot_cfg,
        true,
        Some("aarch64".to_string()),
        |url, _| match url {
            "http://artifacts.test/liferaft/uki-manifest.json" => Ok(manifest_bytes.clone()),
            "http://artifacts.test/liferaft/uki-manifest.json.sig" => Ok(sig_b64.clone()),
            "http://artifacts.test/liferaft/liferaft-rpi5-prod.efi" => Ok(new_uki.clone()),
            other => Err(format!("unexpected URL {other}")),
        },
    )
    .expect("idempotent call should succeed");
    assert_eq!(second.status, "already-current");

    // 6. Rollback restores original UKI across all 3 paths
    let rb = execute_uki_rollback_on_dir(&dir, true).expect("rollback should succeed");
    assert_eq!(rb.status, "rolled-back");
    assert_eq!(rb.restored_sha256, old_sha);
    assert_eq!(
        std::fs::read(dir.join("EFI/BOOT/BOOTAA64.EFI")).unwrap(),
        old_uki
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hardware_diagnostics_endpoint_and_usb_discovery_console_banner() {
    let usb_media = BootMediaStatus::Proven {
        esp: sample_esp("/dev/sda", DiskTransport::Usb),
    };
    let status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "aarch64",
        profile: "dev".to_string(),
        boot_mode: "usb-discovery".to_string(),
        booted_disk: Some("/dev/sda".to_string()),
        booted_esp: Some("/dev/sda1".to_string()),
        boot_media: usb_media.clone(),
        api_mode: "dev-http-readonly".to_string(),
        ssh_mode: "enabled".to_string(),
        network: NetworkStatus {
            iface: Some("eth0".to_string()),
            mac: Some("52:54:00:aa:bb:cc".to_string()),
            ipv4: Some("192.0.2.99".to_string()),
            mode: "dhcp".to_string(),
            wifi_ssid: None,
            wifi_detail: None,
        },
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    }));

    // Verify distinct usb-discovery console banner
    let banner = render_console_banner(&status.lock().unwrap(), "/dev/nvme0n1(nvme,1000.0 GiB)");
    assert!(banner.contains("LIFERAFT HARDWARE DISCOVERY  [NON-DESTRUCTIVE — READ-ONLY]"));
    assert!(!banner.contains("USB INSTALLER  [DESTRUCTIVE]"));

    // Verify GET /v1/diagnostics/hardware requires readonly role and returns inventory + preflight
    let req = HttpRequest {
        method: "GET".to_string(),
        path: "/v1/diagnostics/hardware".to_string(),
        ..Default::default()
    };
    assert_eq!(required_role_for_route(&req), Ok(ApiRole::ReadOnly));

    let empty_cfg = EspBootstrapConfig::default();
    let params = HashMap::new();
    let boot_cfg = BootRuntimeConfig::from_env("dev", &empty_cfg, &params, Path::new("/none"));
    let ctx = AgentContext {
        status: Arc::clone(&status),
        boot_media: usb_media,
        storage_policy: StoragePolicy::default(),
        storage_lock: Arc::new(Mutex::new(())),
        boot_cfg,
        boot_ctrl: Arc::new(BootController::new(BootConfig::default(), false)),
        boot_in_flight: Arc::new(AtomicBool::new(false)),
        preflight_cfg: PreflightConfig {
            mode: UsbBootMode::Discover,
            require_network: true,
            ..Default::default()
        },
        preflight_report: Arc::new(Mutex::new(None)),
        crash_ctrl: Arc::new(CrashUploadController::new(CrashCollectorConfig::default())),
    };
    let ro_auth = RequestAuth::DevHttp {
        allow_insecure_writes: false,
    };
    let (code, body) = handle_http_request(&req, &ctx, &ro_auth);
    assert_eq!(code, "HTTP/1.1 200 OK");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    assert_eq!(parsed["bootMode"], "usb-discovery");
    assert!(parsed["inventory"]["arch"].is_string());
    assert!(parsed["inventory"]["cpu"]["logicalCores"].is_number());
    assert_eq!(parsed["preflight"]["mode"], "discover");
    assert!(parsed["preflight"]["checks"].is_array());

    // Render console hardware summary from collected inventory
    let inv: liferaft_core::preflight::HardwareInventory =
        serde_json::from_value(parsed["inventory"].clone()).unwrap();
    let pf: liferaft_core::preflight::PreflightReport =
        serde_json::from_value(parsed["preflight"].clone()).unwrap();
    let summary_text = render_hardware_discovery_summary(&inv, Some(&pf));
    assert!(summary_text.contains("HARDWARE & PLATFORM INVENTORY"));
    assert!(summary_text.contains("mode=discover"));
}

#[test]
fn crash_routes_diagnostics_and_boot_hold_cancel_auto_reboot() {
    let crash_cfg = CrashCollectorConfig {
        url: None,
        auto_reboot: CrashAutoRebootPolicy::OnSuccess,
        auto_reboot_delay_secs: 30,
        ..CrashCollectorConfig::default()
    };
    let crash_ctrl = Arc::new(CrashUploadController::new(crash_cfg));
    {
        let mut s = crash_ctrl.status.lock().unwrap();
        s.auto_reboot_scheduled_secs = Some(25);
    }

    let report = CrashReport {
        vmcore_present: true,
        vmcore_bytes: 1_048_576,
        vmcore_elf_valid: true,
        pstore_files: vec!["dmesg-efi-1".to_string()],
        crash_context: Some(serde_json::json!({
            "armed_by": "liferaft-crashloader",
            "host": "thinkpad-t490s",
            "kernel_release": "6.18.65-talos"
        })),
        cmdline: "liferaft.mode=crash".to_string(),
        dmesg_tail: vec!["crash kernel booted".to_string()],
        vmcoreinfo: Some("OSRELEASE=6.18.65-talos\nPAGESIZE=4096\n".to_string()),
        vmcore_dmesg: Some(
            "[ 42.0] Kernel panic - not syncing: sysrq triggered crash\n".to_string(),
        ),
    };

    let status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: "0.1.0",
        arch: "x86_64",
        profile: "prod".to_string(),
        boot_mode: "crash".to_string(),
        booted_disk: None,
        booted_esp: None,
        boot_media: BootMediaStatus::CrashRecovery {
            reason: "crash test".to_string(),
        },
        api_mode: "https-mtls".to_string(),
        ssh_mode: "disabled".to_string(),
        network: NetworkStatus::default(),
        ipxe_url: None,
        state: "crash-recovery".to_string(),
        boot: BootStatus::default(),
        crash_report: Some(report),
        crash_upload: Some(crash_ctrl.snapshot()),
        preflight: None,
    }));

    let empty_cfg = EspBootstrapConfig::default();
    let params = HashMap::new();
    let ctx = AgentContext {
        status: Arc::clone(&status),
        boot_media: BootMediaStatus::CrashRecovery {
            reason: "crash test".to_string(),
        },
        storage_policy: StoragePolicy::default(),
        storage_lock: Arc::new(Mutex::new(())),
        boot_cfg: BootRuntimeConfig::from_env("prod", &empty_cfg, &params, Path::new("/none")),
        boot_ctrl: Arc::new(BootController::new(BootConfig::default(), false)),
        boot_in_flight: Arc::new(AtomicBool::new(false)),
        preflight_cfg: PreflightConfig::default(),
        preflight_report: Arc::new(Mutex::new(None)),
        crash_ctrl: Arc::clone(&crash_ctrl),
    };

    let ro_auth = RequestAuth::Mtls(Ok(ClientIdentity {
        cn: Some("reader".to_string()),
        ous: vec!["readonly".to_string()],
        role: ApiRole::ReadOnly,
    }));
    let bmc_auth = RequestAuth::Mtls(Ok(ClientIdentity {
        cn: Some("bmc".to_string()),
        ous: vec!["bmc-automation".to_string()],
        role: ApiRole::BmcAutomation,
    }));

    // GET /v1/status keeps crash_report metadata lightweight by omitting vmcore_dmesg and vmcoreinfo
    let (code, body) = handle_http_request(
        &HttpRequest {
            method: "GET".to_string(),
            path: "/v1/status".to_string(),
            ..Default::default()
        },
        &ctx,
        &ro_auth,
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    let st_json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(st_json["crash_report"]["vmcore_present"], true);
    assert!(
        st_json["crash_report"].get("vmcore_dmesg").is_none(),
        "GET /v1/status must omit vmcore_dmesg to stay lightweight"
    );
    assert!(
        st_json["crash_report"].get("vmcoreinfo").is_none(),
        "GET /v1/status must omit vmcoreinfo to stay lightweight"
    );

    // GET /v1/diagnostics/crash preserves CrashReport fields and adds vmcoreinfo, vmcore_dmesg, upload
    let (code, body) = handle_http_request(
        &HttpRequest {
            method: "GET".to_string(),
            path: "/v1/diagnostics/crash".to_string(),
            ..Default::default()
        },
        &ctx,
        &ro_auth,
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    let diag: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(diag["vmcore_present"], true);
    assert_eq!(diag["vmcore_elf_valid"], true);
    assert!(diag["vmcoreinfo"]
        .as_str()
        .unwrap()
        .contains("OSRELEASE=6.18.65-talos"));
    assert!(diag["vmcore_dmesg"]
        .as_str()
        .unwrap()
        .contains("sysrq triggered crash"));
    assert_eq!(diag["upload"]["state"], "disabled");

    // GET /v1/crash returns combined report + upload status
    let (code, body) = handle_http_request(
        &HttpRequest {
            method: "GET".to_string(),
            path: "/v1/crash".to_string(),
            ..Default::default()
        },
        &ctx,
        &ro_auth,
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    let combined: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(combined["bootMode"], "crash");
    assert!(combined["report"]["vmcore_dmesg"].is_string());
    assert_eq!(combined["upload"]["autoRebootPolicy"], "on-success");

    // POST /v1/crash/upload requires bmc-automation; returns 422 when collector URL unconfigured
    let (code, _) = handle_http_request(
        &HttpRequest {
            method: "POST".to_string(),
            path: "/v1/crash/upload".to_string(),
            ..Default::default()
        },
        &ctx,
        &ro_auth,
    );
    assert_eq!(code, "HTTP/1.1 403 Forbidden");

    let (code, body) = handle_http_request(
        &HttpRequest {
            method: "POST".to_string(),
            path: "/v1/crash/upload".to_string(),
            ..Default::default()
        },
        &ctx,
        &bmc_auth,
    );
    assert_eq!(code, "HTTP/1.1 422 Unprocessable Entity");
    assert!(body.contains("policy_violation"));

    // POST /v1/boot/hold cancels scheduled crash auto-reboot
    let (code, body) = handle_http_request(
        &HttpRequest {
            method: "POST".to_string(),
            path: "/v1/boot/hold".to_string(),
            ..Default::default()
        },
        &ctx,
        &bmc_auth,
    );
    assert_eq!(code, "HTTP/1.1 200 OK");
    let hold_resp: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(hold_resp["cancelledCrashAutoReboot"], true);
    let snap = crash_ctrl.snapshot();
    assert_eq!(snap.auto_reboot_scheduled_secs, None);
    assert!(snap
        .auto_reboot_blocked_reason
        .as_deref()
        .unwrap_or("")
        .contains("/v1/boot/hold"));
}

#[test]
fn unit_select_wired_ifaces_for_mac_pins_matching_nic_and_fails_closed() {
    use crate::network::{discover_wired_ifaces_with_carrier, select_wired_ifaces_for_mac};

    let mac_map = |iface: &str| match iface {
        "eth0" => Some("aa:bb:cc:00:00:01".to_string()),
        "eth1" => Some("AA:BB:CC:00:00:02".to_string()),
        "enp1s0f0" => Some("de:ad:be:ef:00:03".to_string()),
        _ => None,
    };

    // Unpinned returns all interfaces unchanged
    let all = vec![
        "eth0".to_string(),
        "eth1".to_string(),
        "enp1s0f0".to_string(),
    ];
    assert_eq!(select_wired_ifaces_for_mac(all.clone(), None, mac_map), all);

    // Colon or dash separators, mixed case match ONLY the pinned NIC
    assert_eq!(
        select_wired_ifaces_for_mac(all.clone(), Some("aa:bb:cc:00:00:02"), mac_map),
        vec!["eth1".to_string()]
    );
    assert_eq!(
        select_wired_ifaces_for_mac(all.clone(), Some("DE-AD-BE-EF-00-03"), mac_map),
        vec!["enp1s0f0".to_string()]
    );

    // Unmatched or malformed MAC fails closed to empty list
    assert!(
        select_wired_ifaces_for_mac(all.clone(), Some("11:22:33:44:55:66"), mac_map).is_empty()
    );
    assert!(select_wired_ifaces_for_mac(all, Some("not-a-valid-mac"), mac_map).is_empty());

    // Discovery with pinned MAC ignores an already-up unpinned NIC with carrier and waits for late pinned NIC
    let scan_calls = AtomicUsize::new(0);
    let mut brought_up = Vec::new();
    let discovered = discover_wired_ifaces_with_carrier(
        5,
        4,
        || {
            let n = scan_calls.fetch_add(1, Ordering::SeqCst);
            let raw = if n < 2 {
                vec!["eth0".to_string()]
            } else {
                vec!["eth0".to_string(), "enp1s0f0".to_string()]
            };
            select_wired_ifaces_for_mac(raw, Some("DE-AD-BE-EF-00-03"), mac_map)
        },
        |iface| brought_up.push(iface.to_string()),
        |iface| iface == "eth0" || iface == "enp1s0f0",
        |_ms| {},
    );
    assert_eq!(discovered, vec!["enp1s0f0".to_string()]);
    assert_eq!(brought_up, vec!["enp1s0f0".to_string()]);
}

#[test]
fn unit_boot_runtime_config_max_artifact_bytes_precedence_and_live_override() {
    use liferaft_core::boot_config::{BootConfig, BootTargetEntry};
    use liferaft_core::boot_target::DEFAULT_MAX_BOOT_ARTIFACT_BYTES;

    let mut esp_cfg = EspBootstrapConfig::default();
    let mut params = HashMap::new();

    // Default remains 512 MiB
    let cfg0 = BootRuntimeConfig::from_env("prod", &esp_cfg, &params, Path::new("/none"));
    assert_eq!(cfg0.max_artifact_bytes, DEFAULT_MAX_BOOT_ARTIFACT_BYTES);

    // Kernel cmdline overrides default
    params.insert(
        "liferaft.max_boot_artifact_bytes".to_string(),
        "768M".to_string(),
    );
    let cfg1 = BootRuntimeConfig::from_env("prod", &esp_cfg, &params, Path::new("/none"));
    assert_eq!(cfg1.max_artifact_bytes, 768 * 1024 * 1024);

    // config.env overrides cmdline
    esp_cfg.max_boot_artifact_bytes = Some(1024 * 1024 * 1024);
    let cfg2 = BootRuntimeConfig::from_env("prod", &esp_cfg, &params, Path::new("/none"));
    assert_eq!(cfg2.max_artifact_bytes, 1024 * 1024 * 1024);

    // boot-config.json overrides config.env
    esp_cfg.boot_config = Some(BootConfig {
        default_target: BootTargetEntry::default(),
        next_boot: None,
        auto_boot_timeout_secs: Some(30),
        max_artifact_bytes: Some(1536 * 1024 * 1024),
    });
    let cfg3 = BootRuntimeConfig::from_env("prod", &esp_cfg, &params, Path::new("/none"));
    assert_eq!(cfg3.max_artifact_bytes, 1536 * 1024 * 1024);

    // Invalid/out-of-range cmdline falls back to 512 MiB default
    let empty_esp = EspBootstrapConfig::default();
    let mut bad_params = HashMap::new();
    bad_params.insert(
        "liferaft.max_boot_artifact_bytes".to_string(),
        "8GiB".to_string(),
    );
    let cfg_bad = BootRuntimeConfig::from_env("prod", &empty_esp, &bad_params, Path::new("/none"));
    assert_eq!(cfg_bad.max_artifact_bytes, DEFAULT_MAX_BOOT_ARTIFACT_BYTES);

    // Live AgentContext::effective_boot_cfg picks up PUT /v1/boot/config updates immediately
    let status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: env!("CARGO_PKG_VERSION"),
        arch: std::env::consts::ARCH,
        profile: "dev".to_string(),
        boot_mode: "normal".to_string(),
        booted_disk: None,
        booted_esp: None,
        boot_media: BootMediaStatus::CrashRecovery {
            reason: "test".to_string(),
        },
        api_mode: "http".to_string(),
        ssh_mode: "disabled".to_string(),
        network: NetworkStatus::default(),
        ipxe_url: None,
        state: "ready".to_string(),
        boot: BootStatus::default(),
        crash_report: None,
        crash_upload: None,
        preflight: None,
    }));
    let ctx = AgentContext {
        status,
        boot_media: BootMediaStatus::CrashRecovery {
            reason: "test".to_string(),
        },
        storage_policy: StoragePolicy::default(),
        storage_lock: Arc::new(Mutex::new(())),
        boot_cfg: cfg0,
        boot_ctrl: Arc::new(BootController::new(BootConfig::default(), false)),
        boot_in_flight: Arc::new(AtomicBool::new(false)),
        preflight_cfg: PreflightConfig::default(),
        preflight_report: Arc::new(Mutex::new(None)),
        crash_ctrl: Arc::new(crate::crash::CrashUploadController::new(
            liferaft_core::crash::CrashCollectorConfig::default(),
        )),
    };
    assert_eq!(
        ctx.effective_boot_cfg().max_artifact_bytes,
        DEFAULT_MAX_BOOT_ARTIFACT_BYTES
    );
    crate::state::lock_or_recover(&ctx.boot_ctrl.config).max_artifact_bytes =
        Some(1280 * 1024 * 1024);
    assert_eq!(
        ctx.effective_boot_cfg().max_artifact_bytes,
        1280 * 1024 * 1024
    );
}
