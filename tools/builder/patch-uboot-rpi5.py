#!/usr/bin/env python3
"""Patch upstream U-Boot v2026.10 for Raspberry Pi 5 EFI-only NVMe & RP1 UART0 boot:
1. Mirror U-Boot & UEFI console output to RPi 5 RP1 UART0 (0x1c00030000) with unmapped-MMIO guard.
2. Skip internal BCM2712 RP1 PCIe bridge (pcie@1000120000 / rp1 subnode) in pcie_brcmstb so
   PCI/NVMe scanning probes the external M.2 NVMe HAT (pcie@1000110000) without resetting/hanging RP1.
3. Populate DM_DMA dma-ranges on PCI NVMe endpoints from their PCI host controller so
   dev_phys_to_bus() applies BCM2712's 0x10_0000_0000 inbound DMA offset (fixes err=-110).
4. Add nvme to boot_targets (mmc nvme usb pxe dhcp) for SD bootstrap -> direct NVMe cold boot.
"""

from pathlib import Path


def main() -> None:
    p1 = Path("drivers/serial/serial_pl01x.c")
    s1 = p1.read_text()
    old_dbg = (
        "static inline void _debug_uart_putc(int ch)\n"
        "{\n"
        "\tstruct pl01x_regs *regs = (struct pl01x_regs *)CONFIG_VAL(DEBUG_UART_BASE);\n"
        "\n"
        "\twhile (pl01x_putc(regs, ch) == -EAGAIN)\n"
        "\t\t;\n"
        "}"
    )
    new_dbg = (
        "static inline void _debug_uart_putc(int ch)\n"
        "{\n"
        "\tstruct pl01x_regs *regs = (struct pl01x_regs *)CONFIG_VAL(DEBUG_UART_BASE);\n"
        "\n"
        "\tif (readl(&regs->fr) == 0xffffffffU)\n"
        "\t\treturn;\n"
        "\twhile (pl01x_putc(regs, ch) == -EAGAIN) {\n"
        "\t\tif (readl(&regs->fr) == 0xffffffffU)\n"
        "\t\t\treturn;\n"
        "\t}\n"
        "}"
    )
    if new_dbg not in s1:
        assert old_dbg in s1, "Expected _debug_uart_putc block not found in serial_pl01x.c"
        p1.write_text(s1.replace(old_dbg, new_dbg, 1))

    p2 = Path("drivers/serial/serial-uclass.c")
    s2 = p2.read_text()
    if "#include <debug_uart.h>" not in s2:
        s2 = s2.replace("#include <serial.h>", "#include <serial.h>\n#include <debug_uart.h>", 1)
    old_putc = (
        "static void _serial_putc(struct udevice *dev, char ch)\n"
        "{\n"
        "\tstruct dm_serial_ops *ops = serial_get_ops(dev);\n"
        "\tint err;\n"
        "\n"
        "\tif (ch == '\\n')\n"
        "\t\t_serial_putc(dev, '\\r');"
    )
    new_putc = (
        "static void _serial_putc(struct udevice *dev, char ch)\n"
        "{\n"
        "\tstruct dm_serial_ops *ops = serial_get_ops(dev);\n"
        "\tint err;\n"
        "\n"
        "\tif (ch == '\\n')\n"
        "\t\t_serial_putc(dev, '\\r');\n"
        "\n"
        "#ifdef CONFIG_DEBUG_UART\n"
        "\tif (ch != '\\r')\n"
        "\t\tprintch(ch);\n"
        "#endif"
    )
    if new_putc not in s2:
        assert old_putc in s2, "Expected _serial_putc block not found in serial-uclass.c"
        p2.write_text(s2.replace(old_putc, new_putc, 1))

    p3 = Path("drivers/pci/pcie_brcmstb.c")
    s3 = p3.read_text()
    old_pcie = (
        "\tpcie->pcie_cfg = (const struct brcm_pcie_cfg_data *)dev_get_driver_data(dev);\n"
        "\n"
        "\tif (pcie->pcie_cfg->type == BCM2712)\n"
        "\t\treturn brcm_pcie_get_resets_dt(dev);"
    )
    new_pcie = (
        "\tpcie->pcie_cfg = (const struct brcm_pcie_cfg_data *)dev_get_driver_data(dev);\n"
        "\n"
        "\t/* Skip internal BCM2712 RP1 PCIe bridge (pcie@1000120000 / rp1 child) so\n"
        "\t * U-Boot never resets or hangs RP1 or kills RP1 UART0 during PCI/NVMe scan.\n"
        "\t * External NVMe HAT sits on pcie@1000110000 and probes normally.\n"
        "\t */\n"
        "\tif (pcie->pcie_cfg->type == BCM2712 &&\n"
        "\t    (ofnode_valid(ofnode_find_subnode(dn, \"rp1\")) ||\n"
        "\t     dev_read_addr(dev) == 0x1000120000ULL))\n"
        "\t\treturn -ENODEV;\n"
        "\n"
        "\tif (pcie->pcie_cfg->type == BCM2712)\n"
        "\t\treturn brcm_pcie_get_resets_dt(dev);"
    )
    if new_pcie not in s3:
        assert old_pcie in s3, "Expected brcm_pcie_of_to_plat block not found in pcie_brcmstb.c"
        p3.write_text(s3.replace(old_pcie, new_pcie, 1))

    p4 = Path("drivers/nvme/nvme_pci.c")
    s4 = p4.read_text()
    old_nvme = (
        "\t/* Turn on bus-mastering */\n"
        "\tdm_pci_clrset_config16(udev, PCI_COMMAND, 0, PCI_COMMAND_MASTER);\n"
        "\n"
        "\treturn nvme_init(udev);"
    )
    new_nvme = (
        "\t/* Turn on bus-mastering */\n"
        "\tdm_pci_clrset_config16(udev, PCI_COMMAND, 0, PCI_COMMAND_MASTER);\n"
        "\n"
        "#if CONFIG_IS_ENABLED(DM_DMA)\n"
        "\t/* PCIe endpoints sit behind a dynamically enumerated Root Port bridge\n"
        "\t * without a DT node, so device_get_dma_constraints() leaves dma_size=0.\n"
        "\t * Inherit the host controller's first inbound DMA window (e.g. BCM2712\n"
        "\t * PCIe -> CPU RAM offset 0x10_0000_0000) so dev_phys_to_bus() works.\n"
        "\t */\n"
        "\tif (!udev->dma_size) {\n"
        "\t\tstruct udevice *ctlr = pci_get_controller(udev);\n"
        "\t\tstruct pci_region region;\n"
        "\n"
        "\t\tif (ctlr && !pci_get_dma_regions(ctlr, &region, 0)) {\n"
        "\t\t\tudev->dma_cpu = region.phys_start;\n"
        "\t\t\tudev->dma_bus = region.bus_start;\n"
        "\t\t\tudev->dma_size = region.size;\n"
        "\t\t}\n"
        "\t}\n"
        "#endif\n"
        "\n"
        "\treturn nvme_init(udev);"
    )
    if new_nvme not in s4:
        assert old_nvme in s4, "Expected nvme_probe block not found in drivers/nvme/nvme_pci.c"
        p4.write_text(s4.replace(old_nvme, new_nvme, 1))

    # nvme_blk_rw() passes the child UCLASS_BLK udev (nvme#0.blk#1) instead of
    # the parent NVMe controller dev->udev (nvme#0) to dev_phys_to_bus(), so I/O
    # queue reads/writes miss the PCI host controller's dma-ranges offset.
    p4b = Path("drivers/nvme/nvme.c")
    s4b = p4b.read_text()
    old_blk_dma = "\tuintptr_t dma_addr = dev_phys_to_bus(udev, (uintptr_t)buffer);"
    new_blk_dma = "\tuintptr_t dma_addr = dev_phys_to_bus(dev->udev, (uintptr_t)buffer);"
    if new_blk_dma not in s4b:
        assert old_blk_dma in s4b, "Expected nvme_blk_rw dev_phys_to_bus line not found in drivers/nvme/nvme.c"
        p4b.write_text(s4b.replace(old_blk_dma, new_blk_dma, 1))

    p5 = Path("board/raspberrypi/rpi/rpi.env")
    s5 = p5.read_text()
    old_targets = "boot_targets=mmc usb pxe dhcp"
    new_targets = "boot_targets=mmc nvme usb pxe dhcp"
    if new_targets not in s5:
        assert old_targets in s5, "Expected boot_targets line not found in rpi.env"
        p5.write_text(s5.replace(old_targets, new_targets, 1))


if __name__ == "__main__":
    main()
