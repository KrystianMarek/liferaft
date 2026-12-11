# Benchmarks & E2E Verification

End-to-end test scenarios, benchmark results, and performance verification documents.

Each document either defines a **test scenario** (expected pipeline steps, commands, pass/fail criteria) or records a **benchmark run** (measured numbers from a specific date and configuration).

## Naming Convention

- `<component>-<test-type>.md` for test scenarios (e.g., `api-latency-e2e.md`)
- `YYYY-MM-DD-<description>.md` for dated benchmark runs (e.g., `2026-04-17-throughput.md`)

## Index

| Document | Description | Status | Date |
|----------|-------------|--------|------|
| [2026-12-11-coverage-baseline.md](2026-12-11-coverage-baseline.md) | Workspace `llvm-cov` coverage baseline (before/after `liferaft-refine-test-gaps`: `58.72%` -> `62.50%` lines, `61.7%` Linux R2) and `aarch64` QEMU E2E verification | Complete | 2026-12-11 |

## Related

- Wiki hub: [Overview](../overview.md) · [Index](../index.md)
- [Implementation Plans](../plans/README.md)
- [Operational Runbooks](../runbooks/README.md)
- [System Architecture](../architecture/README.md)
