# soft-bmc

A Unified Kernel Image (UKI) based software BMC subsystem for consumer-grade
bare-metal Kubernetes clusters. `soft-bmc` acts as the uniform initial boot
target on heterogeneous hardware, fronts iPXE / network provisioning,
`kexec`s into the target operating system (**Talos Linux** by default), and
registers itself as the Linux **crash kernel** (`kexec -p`) so that a main-OS
kernel panic returns control directly to the SSH-accessible UKI.

The long-term goal is a **self-managing bare-metal Kubernetes cluster** driven
by **Cluster API (CAPI)** with the **Tinkerbell** infrastructure provider
(`CAPT`) and **Talos Linux**, where CAPI resources reside on the cluster itself
and span the entire homelab fleet (x86_64 UEFI nodes, arm64 UEFI nodes, and
Raspberry Pi hosts).

## Lifecycle Model

```text
Power-on / Reboot
       │
       ▼
 soft-bmc UKI  ◄───────────────────────┐
 (initial boot target, SSH / API)      │
   │                                   │
   ├─► front iPXE / Tinkerbell boot    │ crash kernel (kexec -p)
   │   or direct HTTPS fetch           │ on main-OS kernel panic
   │                                   │
   └─► kexec into target OS ───────────┘
       (Talos Linux → CAPI / Tinkerbell self-managed cluster)
```

## Documentation

This repository maintains its design and knowledge base as a development-focused
LLM Wiki under [`doc/`](doc/index.md):

- [Overview](doc/overview.md) — architecture synthesis and hardware targets
- [Goals](doc/goals.md) — north star and current-cycle milestones
- [Status](doc/status.md) — current snapshot (cross-linked with `bd`)
- [Considerations](doc/considerations/boot-crash-and-capi-risks.md) — open architectural risks and Phase 0 spikes
- [AGENTS.md](AGENTS.md) — workflow, issue tracking (`bd`), and wiki conventions
