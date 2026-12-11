# shellcheck shell=bash
# Shared helpers for QEMU UEFI launch and E2E verification scripts.
# Sourced by scripts/qemu-run.sh and scripts/test-qemu-*.sh.

qemu_resolve_docker_platform() {
  local arch="$1"
  case "${arch}" in
    aarch64) echo "linux/arm64" ;;
    x86_64) echo "linux/amd64" ;;
    *)
      echo "Unsupported ARCH: ${arch} (expected x86_64 or aarch64)" >&2
      return 1
      ;;
  esac
}

qemu_find_fw() {
  local name="$1"
  local dir
  for dir in /opt/homebrew/share/qemu /usr/local/share/qemu /usr/share/qemu /usr/share/OVMF /usr/share/AAVMF; do
    if [ -f "${dir}/${name}" ]; then
      echo "${dir}/${name}"
      return 0
    fi
  done
  return 1
}

qemu_stop_pid() {
  local pid="${1:-}"
  if [ -n "${pid}" ]; then
    kill "${pid}" 2>/dev/null || true
    wait "${pid}" 2>/dev/null || true
  fi
}

qemu_wait_for_marker() {
  local log_file="$1"
  local pattern="$2"
  local label="$3"
  local timeout_secs="${4:-150}"
  local qemu_pid="${5:-}"
  local allow_exit="${6:-0}"
  local tail_lines="${7:-60}"
  local start_ts
  start_ts="$(date +%s)"
  while true; do
    if [ -f "${log_file}" ] && grep -Eiq "${pattern}" "${log_file}"; then
      echo "  [OK] Observed ${label} in $(( $(date +%s) - start_ts ))s"
      return 0
    fi
    if [ $(( $(date +%s) - start_ts )) -ge "${timeout_secs}" ]; then
      echo "ERROR: timed out waiting for ${label} (${pattern})" >&2
      tail -n "${tail_lines}" "${log_file}" >&2 || true
      return 1
    fi
    if [ "${allow_exit}" != "1" ] && [ -n "${qemu_pid}" ] && ! kill -0 "${qemu_pid}" 2>/dev/null; then
      echo "ERROR: QEMU exited before ${label}" >&2
      tail -n "${tail_lines}" "${log_file}" >&2 || true
      return 1
    fi
    sleep 1
  done
}
