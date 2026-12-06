# Status

Current progress snapshot — the narrative complement to `bd status`. Refresh on
any status change and during each [wiki-lint](runbooks/wiki-lint.md) pass. For
the live work queue, run `bd ready` and `bd status`.

_Last updated: 2026-12-06_

## In Progress

- None claimed yet — Phase 0 architecture spikes are queued and ready (`soft-bmc-arch`).

## Done Recently

- Bootstrapped `internal/soft-bmc` on `git.gocy.org` and initialized local repo
  from `ai-assisted-development` (pre-commit hooks, `bd` + Dolt sync, LLM Wiki).
- Ingested Krystian's initial vision into
  [doc/sources/2026-12-06-krystian-initial-vision.md](sources/2026-12-06-krystian-initial-vision.md)
  and documented initial architectural risks in
  [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md).
- Created Phase 0 epic `soft-bmc-arch` with four unblocked spike/research tasks.

## Blocked / Waiting

- _none_

## Next Up

1. `soft-bmc-arch-kexec` (P1) — QEMU/OVMF spike proving UKI initial boot, iPXE fronting, and `kexec` into Talos.
2. `soft-bmc-arch-crashkernel` (P1) — Spike proving `soft-bmc` UKI as Talos crash kernel (`crashkernel=` + `kexec -p`).
3. `soft-bmc-arch-arm64` (P2) — Research RPi 5 and DGX Spark arm64 UKI + `kexec` feasibility.
4. `soft-bmc-arch-capi` (P2) — Design CAPI + Tinkerbell (`CAPT`) + Talos self-management and Rufio BMC integration.

## Related

- [Goals](goals.md) · [Log](log.md) · [Index](index.md) · [Overview](overview.md)
