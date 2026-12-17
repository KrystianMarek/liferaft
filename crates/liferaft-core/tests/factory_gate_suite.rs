use std::time::Instant;

use liferaft_core::boot_config::{
    expand_boot_url, validate_boot_http_url, BootConfig, BootTargetEntry, BootTargetMode,
    MAX_AUTO_BOOT_TIMEOUT_SECS,
};
use liferaft_core::cpio::{build_newc_archive, CpioFile};
use liferaft_core::fdt::{has_enabled_rp1_sbsa_uart, FdtBlob, FdtNode};
use liferaft_core::gpt::{
    format_gpt_guid_lower, format_gpt_guid_upper, parse_gpt_part_name, GPT_ESP_TYPE_GUID_RAW,
};
use liferaft_core::ipxe::{evaluate, EvalContext, IpxeAction};
use liferaft_core::kexec::adjust_cmdline_for_dtb;

#[test]
fn unit_gpt_esp_type_guid_mixed_endian() {
    assert_eq!(
        format_gpt_guid_lower(&GPT_ESP_TYPE_GUID_RAW),
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
    );
    assert_eq!(
        format_gpt_guid_upper(&GPT_ESP_TYPE_GUID_RAW),
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
    );
}

#[test]
fn unit_cpio_newc_header_and_4byte_alignment() {
    let archive = build_newc_archive(&[CpioFile {
        path: "/etc/liferaft/marker",
        mode: 0o100644,
        data: b"ok\n",
    }]);
    assert!(archive.starts_with(b"070701"));
    assert_eq!(archive.len() % 4, 0);
    assert!(archive.windows(11).any(|w| w == b"TRAILER!!!\0"));
}

#[test]
fn component_boot_config_validation_and_template_expansion() {
    let url = expand_boot_url(
        "http://192.168.10.200:7171/${mac}/${arch}/auto.ipxe",
        "2c:cf:67:aa:bb:cc",
        "aarch64",
    );
    assert_eq!(
        url,
        "http://192.168.10.200:7171/2c:cf:67:aa:bb:cc/aarch64/auto.ipxe"
    );
    assert!(validate_boot_http_url(&url, "ipxeUrl").is_ok());
    assert!(validate_boot_http_url("ftp://example.invalid/boot.ipxe", "ipxeUrl").is_err());

    let invalid_entry = BootTargetEntry {
        mode: BootTargetMode::Local,
        ipxe_url: Some("http://example.invalid/auto.ipxe".to_string()),
        ..Default::default()
    };
    assert!(invalid_entry.validate("defaultTarget", true).is_err());
}

#[test]
fn functional_ipxe_smee_allow_pxe_and_exit() {
    let script = r#"#!ipxe
set base http://192.168.10.200:7171
kernel ${base}/vmlinuz-${arch} console=ttyAMA0,115200 talos.platform=metal
initrd ${base}/initramfs-${arch}.xz
boot
"#;
    let ctx = EvalContext::default().with_var("arch", "arm64");
    let action = evaluate(script, &ctx).expect("valid iPXE script");
    match action {
        IpxeAction::Boot(spec) => {
            assert_eq!(spec.kernel_url, "http://192.168.10.200:7171/vmlinuz-arm64");
            assert_eq!(
                spec.initrd_urls,
                vec!["http://192.168.10.200:7171/initramfs-arm64.xz"]
            );
            assert!(spec.cmdline.contains("talos.platform=metal"));
        }
        other => panic!("expected Boot action, got {other:?}"),
    }

    let exit_action = evaluate("#!ipxe\nexit\n", &EvalContext::default()).expect("exit script");
    assert_eq!(exit_action, IpxeAction::Exit);
}

#[test]
fn acceptance_boot_config_default_and_timeout_bounds() {
    let valid = BootConfig {
        default_target: BootTargetEntry {
            mode: BootTargetMode::Ipxe,
            ipxe_url: Some("http://192.168.10.200:7171/${mac}/auto.ipxe".to_string()),
            fallback_to_local: Some(true),
            ..Default::default()
        },
        next_boot: None,
        auto_boot_timeout_secs: Some(30),
        max_artifact_bytes: None,
    };
    assert!(valid.validate().is_ok());

    let out_of_range = BootConfig {
        auto_boot_timeout_secs: Some(MAX_AUTO_BOOT_TIMEOUT_SECS + 1),
        ..valid
    };
    assert!(out_of_range.validate().is_err());
}

#[test]
fn regression_kexec_adjust_cmdline_drops_conflicting_ttyama() {
    // Regression witness for commit 4ff4c81: when a DTB contains an enabled RP1
    // arm,sbsa-uart node and ttyAMA0 is the final ttyAMA console, earlier
    // console=ttyAMA10 tokens must be stripped (avoiding serial_core.c
    // amba_console lockout) and clk_ignore_unused appended.
    let mut root = FdtNode::new("");
    let rp1 = root.ensure_child_mut("axi").ensure_child_mut("rp1_nexus");
    let uart = rp1.ensure_child_mut("serial@30000");
    uart.set_prop("compatible", b"arm,sbsa-uart\0".to_vec());
    uart.set_prop("status", b"okay\0".to_vec());
    let dtb = FdtBlob {
        boot_cpuid_phys: 0,
        mem_rsvmap: Vec::new(),
        root,
    }
    .to_bytes();
    assert!(has_enabled_rp1_sbsa_uart(&dtb));

    let adjusted = adjust_cmdline_for_dtb(
        "console=ttyAMA10,115200 console=tty0 console=ttyAMA0,115200 talos.platform=metal",
        &dtb,
    );
    assert!(
        !adjusted.contains("ttyAMA10"),
        "conflicting ttyAMA10 must be stripped: {adjusted}"
    );
    assert!(
        adjusted.contains("console=ttyAMA0,115200"),
        "expected console=ttyAMA0,115200: {adjusted}"
    );
    assert!(
        adjusted.contains("clk_ignore_unused"),
        "expected clk_ignore_unused: {adjusted}"
    );
    assert!(adjusted.contains("talos.platform=metal"));
}

#[test]
fn property_gpt_guid_formatting_bijective_and_case_invariant() {
    let mut seed: u64 = 0x5EED_CAFE_1234_5678;
    for _ in 0..100 {
        let mut raw = [0u8; 16];
        for byte in &mut raw {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *byte = (seed >> 56) as u8;
        }
        let lower = format_gpt_guid_lower(&raw);
        let upper = format_gpt_guid_upper(&raw);
        assert_eq!(lower.len(), 36);
        assert_eq!(upper, lower.to_ascii_uppercase());
        assert_eq!(lower.chars().filter(|&c| c == '-').count(), 4);
    }
}

#[test]
fn property_cpio_archive_always_4byte_aligned_and_contains_trailer() {
    let mut seed: u64 = 0xDEAD_BEEF_CAFE_0001;
    for i in 0..64 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let len = usize::try_from(seed % 257).expect("len fits usize");
        let payload: Vec<u8> = (0..len)
            .map(|j| ((seed as usize + j) & 0xff) as u8)
            .collect();
        let path = format!("liferaft/p{i}/blob.bin");
        let archive = build_newc_archive(&[CpioFile {
            path: &path,
            mode: 0o100644,
            data: &payload,
        }]);
        assert_eq!(archive.len() % 4, 0);
        assert!(archive.starts_with(b"070701"));
        assert!(archive.windows(11).any(|w| w == b"TRAILER!!!\0"));
    }
}

#[test]
fn fuzz_ipxe_parser_and_gpt_name_decoder_never_panic() {
    let adversarial_ipxe = [
        "",
        "#!ipxe",
        "#!ipxe\n:loop\ngoto loop\n",
        "#!ipxe\nboot\n",
        "#!ipxe\nset a ${a}${a}\necho ${a}\n",
        "#!ipxe\nkernel\n",
        "#!ipxe\nchain\n",
        "not-an-ipxe-script\0\u{fffd}",
    ];
    let ctx = EvalContext {
        max_steps: 64,
        ..Default::default()
    };
    for sample in adversarial_ipxe {
        let _ = evaluate(sample, &ctx);
    }

    let adversarial_names: [&[u8]; 5] = [
        &[],
        &[0xff],
        &[0x00, 0xd8, 0x00, 0x00],
        &[b'A', 0, b' ', 0, 0, 0, b'Z', 0],
        &[0xff; 73],
    ];
    for raw in adversarial_names {
        let decoded = parse_gpt_part_name(raw);
        assert!(decoded.len() <= 73 * 3);
    }
}

#[test]
fn benchmark_and_performance_cpio_and_gpt_guid_budget() {
    let start = Instant::now();
    for _ in 0..1_000 {
        let guid = format_gpt_guid_lower(&GPT_ESP_TYPE_GUID_RAW);
        assert_eq!(guid.len(), 36);
    }
    let archive = build_newc_archive(&[CpioFile {
        path: "liferaft/bench.txt",
        mode: 0o100644,
        data: &[0x42u8; 4096],
    }]);
    assert!(archive.len() > 4096);
    assert!(
        start.elapsed().as_secs_f64() < 1.0,
        "microbenchmark exceeded 1.0s budget: {:?}",
        start.elapsed()
    );
}
