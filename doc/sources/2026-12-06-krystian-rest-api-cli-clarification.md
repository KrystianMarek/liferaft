# Source: Clarification — REST API + Dedicated CLI Client (No Web App)

- **Date:** 2026-12-06
- **Author / Origin:** Krystian
- **Status:** Immutable raw source

## Raw Brief

> `no SSH + dedicated Web App & control API` - there is no need for a web app. REST api + dedicated cli client is all we need.

## Key Clarification

- Production `soft-bmc` builds do **not** need a web UI/web app.
- Production access is strictly an authenticated **REST API** on the UKI paired
  with a **dedicated CLI client** (parallel to Talos Linux + `talosctl`), while
  dev builds keep SSH access for bring-up and debugging.

## Related

- [Architectural Direction Source](2026-12-06-krystian-architecture-direction.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](../decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [Overview](../overview.md)
