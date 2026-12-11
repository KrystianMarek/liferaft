# Development Documentation

Documentation for developers working on this project — setup, workflow, debugging, and internal guides.

## Quick Start

For new developers:

1. Read [CLAUDE.md](../../CLAUDE.md) for project conventions and tech stack.
2. Review the current [Roadmap](../plans/README.md) and active plans.
3. Check [Runbooks](../runbooks/README.md) for operational procedures.

## Naming Convention

Descriptive kebab-case filenames (e.g., `test-strategy.md`, `dependency-upgrade-guide.md`). Use date prefixes (`YYYY-MM-DD-`) for point-in-time documents like post-mortems or investigation logs.

## Index

| Document | Description |
|----------|-------------|
| [2026-12-06-ecosystem-analysis.md](2026-12-06-ecosystem-analysis.md) | Code-level analysis of 10 similar open-source projects cloned in `external/` and indexed with `codegraph` |
| [2026-12-06-qemu-kexec-spike.md](2026-12-06-qemu-kexec-spike.md) | QEMU UEFI virtual target setup, E2E `kexec` benchmark/results, and kernel findings (`liferaft-arch-kexec`) |
| [2026-12-07-crashkernel-spike.md](2026-12-07-crashkernel-spike.md) | UKI crash-kernel recovery E2E results, `rdinit` pre-init arming design, and `crashkernel=` RAM sweep (`liferaft-arch-crashkernel`) |
| [2026-12-07-lvm-storage-spike.md](2026-12-07-lvm-storage-spike.md) | Generic LVM template engine, OS positioning, safe resizing, Talos hybrid GPT+LVM E2E, and UKI size delta (`liferaft-arch-lvm`) |
| [2026-12-10-rpi5-uefi-spike.md](2026-12-10-rpi5-uefi-spike.md) | Physical Raspberry Pi 5 EFI-only U-Boot UEFI, SD-less NVMe cold boot, 4-core `kexec`, and `crashkernel=512M` recovery (`liferaft-arch-arm64`) |
| [2026-12-10-rpi5-talos-kexec-investigation.md](2026-12-10-rpi5-talos-kexec-investigation.md) | Investigation log & resolution (Runs #1–#8C-2 + Gate 5 hands-free reboot, `arm,sbsa-uart` console fix, Talos `pti=on` KSPP root cause, F13 UEFI/SMBIOS `/dev/mem` caveat) for RPi 5 `kexec` -> Talos `6.18.65-talos` (`liferaft-rpi5-talos-kexec`) |
| [2026-12-11-rpi5-talos-crash-drill.md](2026-12-11-rpi5-talos-crash-drill.md) | Physical RPi 5 live `6.18.65-talos` `sysrq c` crash-kernel drill: `mfd/rp1.c` `rp1_nexus` NULL deref root cause, `rpi-6.18.y` dual-RP1 fix, and end-to-end 16.71 GB ELF `/proc/vmcore` + hands-free recovery verification (`liferaft-rpi5-talos-crash-drill`) |

## Bugs & Post-Mortems

**Detected bugs are tracked in `bd`, not here.** File each bug as a `bd` issue
(`bd create "..." --type bug`) so it gets dependencies, claims, and status. This
directory is the home for the *narrative* — a post-mortem written after a
significant bug is resolved.

- Naming: `YYYY-MM-DD-postmortem-<slug>.md`.
- Cross-link both ways: reference the `bd` ticket ID(s) in the post-mortem, and
  point the ticket back with `--external-ref` or the doc path.
- Suggested sections: Summary · Impact · Timeline · Root cause · Fix ·
  Prevention / follow-up tickets.

## Adding Documentation

Place developer-centric documents here:

- Setup and configuration guides
- Development workflow documentation
- Debugging guides and troubleshooting
- Investigation logs and post-mortems (see above)

## Related

- Wiki hub: [Overview](../overview.md) · [Index](../index.md) · [Status](../status.md)
- [System Architecture](../architecture/README.md)
- [Architecture Decisions](../decisions/README.md)
- [Implementation Plans](../plans/README.md)
- [Operational Runbooks](../runbooks/README.md)
