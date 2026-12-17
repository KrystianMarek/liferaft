#!/usr/bin/env bash
# scripts/coverage.sh — Measure LLVM source-based coverage across the liferaft Cargo workspace.
# Compatible with both macOS dev hosts and Linux CI containers (ci/Containerfile).
set -euo pipefail

find_llvm_tool() {
  local tool="$1"
  local sysroot rustc_llvm_major candidate
  sysroot="$(rustc --print sysroot)"
  rustc_llvm_major="$(rustc -vV | awk '/^LLVM version:/ { split($3, v, "."); print v[1]; exit }')"
  for candidate in \
    "$sysroot"/lib/rustlib/*/bin/"$tool" \
    ${rustc_llvm_major:+"/opt/homebrew/opt/llvm@${rustc_llvm_major}/bin/${tool}"} \
    ${rustc_llvm_major:+"/usr/local/opt/llvm@${rustc_llvm_major}/bin/${tool}"} \
    ${rustc_llvm_major:+"$(command -v "${tool}-${rustc_llvm_major}" 2>/dev/null || true)"} \
    /opt/homebrew/opt/llvm/bin/"$tool" \
    /opt/homebrew/opt/llvm@22/bin/"$tool" \
    /opt/homebrew/opt/llvm@21/bin/"$tool" \
    /opt/homebrew/opt/llvm@20/bin/"$tool" \
    /opt/homebrew/opt/llvm@19/bin/"$tool" \
    /usr/local/opt/llvm/bin/"$tool" \
    "$(command -v "$tool" 2>/dev/null || true)" \
    "$(xcrun --find "$tool" 2>/dev/null || true)"
  do
    if [[ -n "$candidate" && -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

PROFDATA="$(find_llvm_tool llvm-profdata || true)"
LLVMCOV="$(find_llvm_tool llvm-cov || true)"

if [[ -z "$PROFDATA" || -z "$LLVMCOV" ]]; then
  echo "scripts/coverage.sh: llvm-profdata/llvm-cov not found (install llvm-tools-preview or llvm)" >&2
  exit 2
fi

RAW_COV_DIR="${LIFERAFT_COV_DIR:-target/cov}"
case "$RAW_COV_DIR" in
  /*) COV_DIR="$RAW_COV_DIR" ;;
  *) COV_DIR="$(pwd)/$RAW_COV_DIR" ;;
esac
rm -rf "$COV_DIR"
mkdir -p "$COV_DIR"

LLVM_PROFILE_FILE="$COV_DIR/liferaft-%p-%m.profraw" \
  RUSTFLAGS="-C instrument-coverage" \
  cargo test --workspace --locked --target-dir "$COV_DIR/target" >/dev/null

"$PROFDATA" merge -sparse "$COV_DIR"/*.profraw -o "$COV_DIR/merged.profdata"

OBJECTS=()
while IFS= read -r bin; do
  case "$bin" in
    *.d|*.rlib|*.rmeta|*.dSYM*|*.so|*.dylib) continue ;;
    *) OBJECTS+=(--object "$bin") ;;
  esac
done < <(
  find "$COV_DIR/target/debug" -maxdepth 6 -type f \
    \( -name 'liferaft_core-*' -o -name 'liferaft_agent-*' -o -name 'liferaft_crashloader-*' -o -name 'liferaft_uki_upgrade-*' -o -name 'factory_gate_suite-*' \) \
    -perm -111 | sort -u
)

if [[ "${#OBJECTS[@]}" -eq 0 ]]; then
  echo "scripts/coverage.sh: no instrumented test binaries found under $COV_DIR/target/debug/deps" >&2
  exit 2
fi

IGNORE_RE='/.cargo/|/cargo/registry/|/cargo/git/|/rustc/|/tests/'
if [[ -n "${LIFERAFT_COV_EXTRA_IGNORE:-}" ]]; then
  IGNORE_RE="${IGNORE_RE}|${LIFERAFT_COV_EXTRA_IGNORE}"
fi

"$LLVMCOV" report \
  --instr-profile="$COV_DIR/merged.profdata" \
  --ignore-filename-regex="$IGNORE_RE" \
  "${OBJECTS[@]}"
