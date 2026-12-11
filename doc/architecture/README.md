# System Architecture

Architecture documents for this project — components, data flow, trust model, deployment topology.

## Naming Convention

`<component>.md` — one file per major component or subsystem.

## Index

| Document | Description |
|----------|-------------|
| [system-overview.md](system-overview.md) | End-to-end `liferaft` architecture: fleet topology, node lifecycle state machine, provisioning/crash sequences, and ESP/LVM layout |
| [control-plane.md](control-plane.md) | Rust UKI control plane (`liferaft-arch-control`): workspace crates, dev SSH vs prod REST API + `liferaft-ctl`, mTLS PKI, UKI build pipeline, and crash-kernel RAM budget |
| [arm64-kexec-and-fdt.md](arm64-kexec-and-fdt.md) | Current working `arm64` / Raspberry Pi 5 end-to-end boot architecture: U-Boot UEFI, live FDT merge, RP1 `arm,sbsa-uart` console, native `SYS_kexec_load`, `liferaft-preinit`, and UEFI/SMBIOS caveat |

## Document Template

```markdown
# <Component Name>

## Purpose
What this component does and who uses it.

## Context
Where it sits in the overall system.

## Interfaces
- Inputs, outputs, APIs, events

## Internals
- Key modules, data structures, algorithms

## Dependencies
- Other components, external services

## Operational Notes
- Scaling, failure modes, SLOs

## References
- Related ADRs, plans, runbooks
```

## Related

- Wiki hub: [Overview](../overview.md) · [Index](../index.md)
- [Architecture Decisions](../decisions/README.md)
- [Implementation Plans](../plans/README.md)
- [Development Guides](../development/README.md)
