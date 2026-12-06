# Wiki Log

Append-only chronological record of wiki activity. **Newest entries at the top.**

Each entry starts with a consistent prefix so the log is greppable:

```
## [YYYY-MM-DD] <type> | <title>
```

Types: `ingest`, `decision`, `progress`, `lint`.
Timeline: `grep "^## \[" doc/log.md | head`.

---

## [2026-12-06] ingest | Initial vision and Phase 0 architectural considerations

- Recorded Krystian's initial brief in
  [doc/sources/2026-12-06-krystian-initial-vision.md](sources/2026-12-06-krystian-initial-vision.md).
- Synthesized the UKI initial-boot / iPXE / `kexec` / crash-kernel / self-managed
  CAPI + Tinkerbell + Talos vision into [doc/overview.md](overview.md),
  [doc/goals.md](goals.md), and [doc/status.md](status.md).
- Captured core technical risks and unknowns in
  [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md).
- Created Phase 0 `bd` epic `soft-bmc-arch` with four initial spike/design tasks.

## [2026-12-06] progress | Project bootstrapped from ai-assisted-development template

- Created public repository `internal/soft-bmc` on `git.gocy.org` via `fj`.
- Adopted `ai-assisted-development` template (`pre-commit`, `bd` + Dolt remote,
  LLM Wiki skeleton) and completed `AGENTS.md` initialization.
