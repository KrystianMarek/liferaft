ARCH ?= aarch64
PROFILE ?= dev

.PHONY: help lint test-unit build-uki build-disk build-usb build-usb-img build-rpi5-artifacts build-rpi5-sd flash-usb qemu-boot test-qemu-generic test-qemu-talos test-qemu-crash-generic test-qemu-crash-talos test-qemu-lvm test-qemu-usb test-qemu-usb-install test-qemu-prod-mtls test-qemu-boot-target test-qemu-bootloader clean

help:
	@echo "liferaft development & QEMU virtual target pipeline"
	@echo "  make test-unit                     Run Rust workspace unit tests"
	@echo "  make build-uki ARCH=aarch64|x86_64 Build liferaft UKI via Docker builder"
	@echo "  make build-disk ARCH=aarch64|x86_64 Build EFI-only GRUB-less GPT ESP disk"
	@echo "  make build-usb ARCH=x86_64|aarch64 Build hermetic bare-metal UKI + USB image (CI/QEMU)"
	@echo "  make build-usb-img ARCH=x86_64     Build operator USB .img with defaults (.secret/wifi, SSH key)"
	@echo "  make build-rpi5-artifacts          Build & cache RPi 5 U-Boot UEFI + 4K/VA_BITS=48 kernel"
	@echo "  make build-rpi5-sd PROFILE=dev     Build flashable RPi 5 microSD .img (GPIO 6/8/10 serial)"
	@echo "  make flash-usb ARCH=x86_64|aarch64 Auto-detect USB drive, flash, verify SHA-256 & eject"
	@echo "  make qemu-boot ARCH=aarch64|x86_64 Boot QEMU UEFI virtual target interactively"
	@echo "  make test-qemu-generic ARCH=...    E2E QEMU test: UKI -> iPXE -> kexec generic Linux"
	@echo "  make test-qemu-talos ARCH=...      E2E QEMU test: UKI -> iPXE -> kexec Talos Linux"
	@echo "  make test-qemu-crash-generic ...   E2E QEMU test: Generic Linux panic -> liferaft crash UKI"
	@echo "  make test-qemu-crash-talos ...     E2E QEMU test: Talos Linux panic -> liferaft crash UKI"
	@echo "  make test-qemu-lvm ARCH=...        E2E QEMU test: LVM partitioning, OS positioning, resize & Talos hybrid"
	@echo "  make test-qemu-usb ARCH=x86_64     E2E QEMU test: USB bootstrap image + NVMe + e1000e + key-only SSH"
	@echo "  make test-qemu-prod-mtls ARCH=...  E2E QEMU test: prod fail-closed (no PKI) + HTTPS mTLS + OU RBAC"
	@echo "  make test-qemu-bootloader ARCH=... E2E QEMU test: Smee allowPXE pull, persistent boot-config, countdown & hold"

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings

test-unit:
	cargo test --workspace

build-uki:
	./scripts/build-uki.sh $(ARCH)

build-disk: build-uki
	./scripts/build-esp-disk.sh $(ARCH)

build-usb:
	LIFERAFT_TARGET=baremetal ./scripts/build-uki.sh $(ARCH)
	./scripts/build-usb-image.sh $(ARCH)

build-usb-img:
	./scripts/build-usb.sh --arch $(ARCH) --profile $(PROFILE)

build-rpi5-artifacts:
	./scripts/build-rpi5-artifacts.sh

build-rpi5-sd:
	./scripts/build-rpi5-sd-image.sh --profile $(PROFILE)

flash-usb:
	./scripts/flash-usb.sh --arch $(ARCH) --profile $(PROFILE)

qemu-boot:
	./scripts/qemu-run.sh --arch $(ARCH)

test-qemu-generic: build-disk
	./scripts/test-qemu-kexec.sh generic $(ARCH)

CRASHKERNEL ?= 256M

test-qemu-talos: build-disk
	./scripts/test-qemu-kexec.sh talos $(ARCH)

test-qemu-crash-generic: build-disk
	./scripts/test-qemu-crashkernel.sh generic $(ARCH) $(CRASHKERNEL)

test-qemu-crash-talos: build-disk
	./scripts/build-talos-crash-initrd.sh $(ARCH)
	./scripts/test-qemu-crashkernel.sh talos $(ARCH) $(CRASHKERNEL)

LVM_MODE ?= all
test-qemu-lvm: build-disk
	./scripts/test-qemu-lvm.sh $(LVM_MODE) $(ARCH)

test-qemu-usb: build-usb
	./scripts/test-qemu-usb.sh $(ARCH)

test-qemu-usb-install:
	./scripts/test-qemu-usb-install.sh $(ARCH)

test-qemu-prod-mtls:
	./scripts/test-qemu-prod-mtls.sh $(ARCH)

test-qemu-boot-target:
	./scripts/test-qemu-boot-target.sh $(ARCH)

test-qemu-bootloader:
	./scripts/test-qemu-bootloader.sh $(ARCH)

clean:
	rm -rf build/
