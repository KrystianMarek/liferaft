# Plan: Bare-Metal USB Wi-Fi Bootstrap Stack (`liferaft-usb-wifi`)

## Objective

Add an optional, generic **Wi-Fi bootstrap stack** (`wpasupplicant`, `rfkill`,
`wireless-regdb`, Wi-Fi kernel modules, and Wi-Fi firmware) to the
`TARGET=baremetal` UKI and `dd`-able USB bootstrap image so Wi-Fi-only UEFI
hosts (such as laptops without an Ethernet cable attached) can boot `liferaft`,
associate with a WPA2/WPA3 network, obtain an IP address, and serve the
`liferaft` API, dev SSH, and iPXE -> `kexec` workflow — without ever committing
Wi-Fi credentials or private SSIDs to Git.

## Scope

### Included

1. **Gitignored secret handling & USB credential injection (`.gitignore`, `scripts/build-usb-image.sh`, `Makefile`):**
   - Add `.secret/` to `.gitignore` so local credential files can never be
     committed to the public repository.
   - Support `LIFERAFT_WIFI_FILE` in `scripts/build-usb-image.sh`, accepting the
     standard key-value credential file format (`NETWORK=<ssid>` /
     `NETWORK_KEY=<psk>`, or `LIFERAFT_WIFI_SSID` / `LIFERAFT_WIFI_PSK`, plus
     optional `LIFERAFT_WIFI_COUNTRY`), and copy it into `/liferaft/wifi.env` on
     the FAT32 `LIFERAFTUSB` partition at image build time.
   - Allow editing `/liferaft/wifi.env` (or providing a raw
     `/liferaft/wpa_supplicant.conf`) directly on the flashed USB FAT32
     partition from macOS/Linux without rebuilding the UKI.
2. **Bare-metal Wi-Fi kernel modules, firmware & `wpa_supplicant` (`tools/builder/Dockerfile`, `scripts/build-uki.sh`):**
   - Enable Debian Trixie `non-free-firmware` in `tools/builder/Dockerfile` and
     install `wpasupplicant`, `rfkill`, `wireless-regdb`, `firmware-iwlwifi`,
     and `firmware-brcm80211` (for `x86_64` Intel Wi-Fi + `aarch64`/Raspberry
     Pi Broadcom Wi-Fi).
   - Keep `TARGET=qemu` lean and untouched (no Wi-Fi firmware or
     `wpa_supplicant` bundled).
   - In `TARGET=baremetal`, bundle:
     - Userspace: `/sbin/wpa_supplicant` + shared libs, `/usr/sbin/rfkill` +
       shared libs.
     - Kernel modules: `rfkill`, `cfg80211`, `mac80211`, `iwlwifi`, `iwlmvm`,
       `iwldvm`, `ath9k`, `ath10k_pci`, `ath11k_pci`, `rtw88_pci`,
       `rtw88_8822ce`, `brcmfmac`, `mt7921e` (plus `mac80211_hwsim` optional
       for test verification).
     - Firmware: `/lib/firmware/regulatory.db*`, Intel Wi-Fi firmware
       (`iwlwifi-*` / `intel/iwlwifi/*`, keeping active modern families such as
       AX200 `cc-a0`, AX201 `Qu`/`QuZ`, AX210 `ty-a0`, AX211 `so-a0`,
       `ma-b0`, `bz-b0`, `9260`, `8265`, `7265D` so the UKI stays well within
       ESP and crashkernel budgets), and Broadcom Raspberry Pi firmware on
       `aarch64`.
   - Load `rfkill`, `cfg80211`, `mac80211`, and Wi-Fi drivers alongside PCI/USB
     modalias probing in `/sbin/init-modules.sh` (`TARGET=baremetal`).
3. **Wi-Fi credential parsing, fallback bring-up & status in `liferaft-core` / `liferaft-agent`:**
   - Extend `EspBootstrapConfig` in `crates/liferaft-core/src/esp.rs` to parse
     optional `/liferaft/wifi.env` (and optional `/liferaft/wpa_supplicant.conf`)
     and generate a valid `wpa_supplicant.conf` (supporting WPA2-PSK and
     WPA3-SAE transition networks via `key_mgmt=WPA-PSK SAE` and
     `ieee80211w=1`), with thorough unit tests and strict redaction so PSKs are
     never printed to serial, `tty0`, or HTTP JSON.
   - Update `crates/liferaft-agent/src/main.rs` network bring-up:
     - Prefer wired Ethernet when a wired interface has link carrier and
       obtains a lease (preserving all existing wired and QEMU behavior).
     - When no wired link is available (Wi-Fi-only host) and Wi-Fi credentials
       are configured, wait briefly for async `iwlwifi` firmware probe to create
       `wlan*`/`wl*`, run `rfkill unblock wifi`, start `wpa_supplicant` in
       background (`-B -D nl80211`), wait for carrier/association, and obtain
       an IPv4 address via `udhcpc` (or static IP/GW/DNS override).
     - Retry both wired and Wi-Fi DHCP in the background every 15s if initial
       bring-up does not obtain a lease, refreshing the `tty0` status banner
       upon connection.
     - Surface `wifiSsid` and `mode` (`wifi-dhcp` / `wifi-static`) in `GET /`
       and on the `tty0` + serial status banner, and ensure `detect_primary_mac`
       uses the active interface's MAC when Wi-Fi is the active uplink.
4. **Verification & documentation (`scripts/test-qemu-usb.sh`, `doc/runbooks/usb-bootstrap.md`):**
   - Add unit tests in `liferaft-core::esp` for `wifi.env` parsing
     (`NETWORK`/`NETWORK_KEY`, `LIFERAFT_WIFI_SSID`/`LIFERAFT_WIFI_PSK`,
     escaping, comment handling, and `wpa_supplicant.conf` generation).
   - Verify inside the built `TARGET=baremetal` UKI that `wpa_supplicant`,
     `rfkill`, `regulatory.db`, `iwlwifi.ko`/`iwlmvm.ko`, and Intel AX200
     firmware (`iwlwifi-cc-a0-*`) are present.
   - Extend `scripts/test-qemu-usb.sh` to inject a test `/liferaft/wifi.env`,
     confirm `/liferaft/wifi.env` loads without leaking the PSK in serial logs
     or `GET /`, and verify wired-first priority still succeeds cleanly in QEMU.
   - Update `doc/runbooks/usb-bootstrap.md` with generic `LIFERAFT_WIFI_FILE`
     and `/liferaft/wifi.env` instructions (no private SSIDs or secrets).

### Excluded (Follow-Up)

- WPA2/WPA3-Enterprise (`802.1X` / EAP-TLS) interactive provisioning UI.
- Persisting Wi-Fi credentials into the kexec'd main OS (e.g. Talos Linux Wi-Fi
  machine config is handled separately by the OS/CAPI layer).

## Tasks

- [x] **W1 — Gitignore & bare-metal Wi-Fi builder stack:** Add `.secret/` to
  `.gitignore`; update `tools/builder/Dockerfile` (`non-free-firmware`,
  `wpasupplicant`, `rfkill`, `wireless-regdb`, `firmware-iwlwifi`,
  `firmware-brcm80211`) and `scripts/build-uki.sh` (`TARGET=baremetal` Wi-Fi
  modules, firmware, `wpa_supplicant`, `rfkill`, `init-modules.sh`).
- [x] **W2 — Wi-Fi config loader & agent bring-up:** Extend
  `liferaft-core::esp` (`wifi.env` + `wpa_supplicant.conf` generation + unit
  tests) and `liferaft-agent` (wired-first with Wi-Fi fallback, `rfkill
  unblock`, `wpa_supplicant` + `udhcpc`, background retry, `tty0` banner +
  `GET /` status without secret leakage).
- [x] **W3 — USB image secret injection:** Add `LIFERAFT_WIFI_FILE` support to
  `scripts/build-usb-image.sh` (staging via temporary dir, writing
  `/liferaft/wifi.env` onto the FAT32 ESP) and document in
  `doc/runbooks/usb-bootstrap.md`.
- [x] **W4 — Verification & local USB rebuild:** Run `make lint`,
  `make test-unit`, verify UKI Wi-Fi payload (`wpa_supplicant` + `iwlwifi` +
  `iwlwifi-cc-a0-*` + `regulatory.db`), pass `make test-qemu-usb ARCH=x86_64`
  and `pre-commit`, and build the local USB image with the user's gitignored
  Wi-Fi secret file ready for `dd`.

## Milestones

1. **W1–W2:** Bare-metal `x86_64` UKI builds cleanly with Wi-Fi stack and
   workspace unit tests / clippy pass.
2. **W3–W4:** `make test-qemu-usb ARCH=x86_64` passes with zero PSK leakage and
   `build/x86_64/liferaft-usb-dev.img` is rebuilt locally with Wi-Fi config
   ready to flash to USB for the Wi-Fi-only bare-metal target.

## Dependencies

- Completed `liferaft-usb-bootstrap` (`171eea4`).

## Success Criteria

- `TARGET=baremetal` UKI includes `wpa_supplicant`, `rfkill`, `regulatory.db`,
  `iwlwifi`/`iwlmvm` (and common consumer Wi-Fi drivers), and Intel AX200
  (`iwlwifi-cc-a0-*`) firmware while `TARGET=qemu` remains lean.
- `LIFERAFT_WIFI_FILE=/path/to/wifi make build-usb ARCH=x86_64` injects
  `/liferaft/wifi.env` into the FAT32 ESP without touching tracked Git files.
- `liferaft-agent` automatically falls back to Wi-Fi when no wired link is
  present, associates via `wpa_supplicant`, obtains DHCP, displays the SSID and
  IP on `tty0` and `GET /`, and never logs or exposes the Wi-Fi passphrase.
- `make lint`, `make test-unit`, `make test-qemu-usb ARCH=x86_64`, and
  `pre-commit run --all-files` all pass.

## Related

- [Bare-Metal USB Bootstrap Plan](2026-12-08-bare-metal-usb-bootstrap-image.md)
- [Bare-Metal USB Bootstrap Runbook](../runbooks/usb-bootstrap.md)
- [Overview](../overview.md) · [Index](../index.md) · [Status](../status.md)
- `bd` ticket: `liferaft-usb-wifi`
