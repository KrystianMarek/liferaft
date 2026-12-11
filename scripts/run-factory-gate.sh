#!/usr/bin/env bash
# scripts/run-factory-gate.sh — Run factory-gate on a clean staged snapshot of liferaft.
# Excludes multi-GB/sensitive untracked directories (external/, build/, .cache/, .secret/,
# .codegraph/, .beads/) that factory-gate's filesystem scanner does not skip by default.
# Usage:
#   ./scripts/run-factory-gate.sh verify --tier R1 --intent <ticket-id>
#   ./scripts/run-factory-gate.sh probe
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SUBCMD="${1:-verify}"
shift || true

if ! command -v factory-gate >/dev/null 2>&1; then
  echo "run-factory-gate.sh: factory-gate CLI not found in PATH" >&2
  exit 2
fi

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/liferaft-fg-stage.XXXXXX")"
trap 'rm -rf "$STAGE_DIR"' EXIT

COPYFILE_DISABLE=1 tar -C "$PROJECT_DIR" \
  --exclude='./.git' \
  --exclude='./.beads' \
  --exclude='./.codegraph' \
  --exclude='./.cache' \
  --exclude='./.secret' \
  --exclude='./.factory-gate' \
  --exclude='./external' \
  --exclude='./build' \
  --exclude='./target' \
  --exclude='./dist' \
  --exclude='./.venv' \
  --exclude='./node_modules' \
  -cf - . | tar -C "$STAGE_DIR" -xf -

set +e
if [[ "$SUBCMD" == "verify" ]]; then
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PROJECT_DIR/target}" \
    factory-gate verify --project-root "$STAGE_DIR" "$@"
  RC=$?
else
  factory-gate "$SUBCMD" --project-root "$STAGE_DIR" "$@"
  RC=$?
fi
set -e

if [[ -d "$STAGE_DIR/.factory-gate/evidence" ]]; then
  mkdir -p "$PROJECT_DIR/.factory-gate/evidence"
  cp -rf "$STAGE_DIR/.factory-gate/evidence/"* "$PROJECT_DIR/.factory-gate/evidence/" 2>/dev/null || true
fi

exit "$RC"
