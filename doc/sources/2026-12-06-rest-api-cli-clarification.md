# Source: Clarification — REST API + Dedicated CLI Client (No Web App)

- **Date:** 2026-12-06
- **Origin:** Follow-up clarification (sanitized for public publication)
- **Status:** Founding requirements source

## Key Clarification

- Production `soft-bmc` builds do **not** need a web UI/web app.
- Production access defaults to an authenticated **REST API** on the UKI paired
  with a **dedicated CLI client** (following the Talos pattern), while dev mode
  defaults to SSH access for bring-up and debugging.

## Related

- [Architectural Direction Source](2026-12-06-architecture-direction.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](../decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [Overview](../overview.md)
