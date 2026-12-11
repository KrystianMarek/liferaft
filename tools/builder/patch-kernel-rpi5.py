#!/usr/bin/env python3
"""Patch raspberrypi/linux for Raspberry Pi 5 crashkernel (kdump) and dual-RP1 DTB safety.

1. Kdump NULL-pointer guards in both RP1 PCI drivers (`drivers/mfd/rp1.c` and
   `drivers/misc/rp1/rp1_pci.c`):
   - `rp1->domain` maps all RP1 IRQ descriptors at probe time, while
     `rp1->pcie_irqds[hwirq]` is only populated in `rp1_irq_xlate()` for IRQs
     referenced by enabled DT child nodes.
   - During `machine_crash_shutdown()` -> `machine_kexec_mask_interrupts()`,
     Linux iterates all allocated `irq_desc` entries and calls `rp1_mask_irq()`,
     which would otherwise pass NULL into `pci_msi_mask_irq(NULL)` and trigger
     a recursive Oops inside the panic path.

2. Runtime DT-topology handoff between `CONFIG_MFD_RP1=y` and `CONFIG_MISC_RP1=y`:
   - Both drivers match PCI ID `0x1de4:0x0001` (RP1 C0).
   - Cold U-Boot boots on RPi 5 pass the downstream RPi EEPROM DTB where `rp1`
     sits directly under `pcie@1000120000` (no `rp1_nexus` node).
   - Upstream Linux >= 6.18 / Talos passes an `rp1_nexus` (`pci1de4,1`) wrapper
     node via `SYS_kexec_file_load(KEXEC_FILE_ON_CRASH)`, which causes
     `drivers/mfd/rp1.c` to dereference NULL (`of_find_device_by_node(rp1_nexus)`).
   - Making `mfd/rp1.c` yield (`-ENODEV`) when `rp1_nexus` exists and
     `misc/rp1/rp1_pci.c` yield (`-ENODEV`) when `rp1_nexus` is absent lets a
     single RPi 5 UKI kernel boot cleanly on both DT topologies.
"""

from pathlib import Path
import sys


def replace_once(path: Path, old: str, new: str, label: str) -> None:
    text = path.read_text()
    if new in text:
        print(f"[patch-kernel-rpi5] already applied: {label}")
        return
    count = text.count(old)
    if count != 1:
        print(
            f"ERROR: expected 1 match for {label} in {path}, found {count}",
            file=sys.stderr,
        )
        sys.exit(1)
    path.write_text(text.replace(old, new, 1))
    print(f"[patch-kernel-rpi5] patched: {label}")


def patch_mfd_rp1(rp1: Path) -> None:
    replace_once(
        rp1,
        """static void rp1_mask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tpci_msi_mask_irq(pcie_irqd);
}

static void rp1_unmask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tpci_msi_unmask_irq(pcie_irqd);
}""",
        """static void rp1_mask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tif (pcie_irqd)
\t\tpci_msi_mask_irq(pcie_irqd);
}

static void rp1_unmask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tif (pcie_irqd)
\t\tpci_msi_unmask_irq(pcie_irqd);
}""",
        "mfd/rp1.c rp1_mask_irq/rp1_unmask_irq NULL pcie_irqd guard",
    )

    rp1_text = rp1.read_text()
    affinity_618_old = """static int rp1_irq_set_affinity(struct irq_data *irqd, const struct cpumask *dest, bool force)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];
\tint ret;

\tret = msi_domain_set_affinity(pcie_irqd, dest, force);"""
    affinity_618_new = """static int rp1_irq_set_affinity(struct irq_data *irqd, const struct cpumask *dest, bool force)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];
\tint ret;

\tif (!pcie_irqd)
\t\treturn -EINVAL;

\tret = msi_domain_set_affinity(pcie_irqd, dest, force);"""

    affinity_612_old = """static int rp1_irq_set_affinity(struct irq_data *irqd, const struct cpumask *dest, bool force)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\treturn msi_domain_set_affinity(pcie_irqd, dest, force);
}"""
    affinity_612_new = """static int rp1_irq_set_affinity(struct irq_data *irqd, const struct cpumask *dest, bool force)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tif (!pcie_irqd)
\t\treturn -EINVAL;

\treturn msi_domain_set_affinity(pcie_irqd, dest, force);
}"""

    if affinity_618_new in rp1_text or affinity_612_new in rp1_text:
        print("[patch-kernel-rpi5] already applied: mfd/rp1.c rp1_irq_set_affinity NULL guard")
    elif affinity_618_old in rp1_text:
        replace_once(
            rp1,
            affinity_618_old,
            affinity_618_new,
            "mfd/rp1.c rp1_irq_set_affinity NULL pcie_irqd guard (6.18)",
        )
    else:
        replace_once(
            rp1,
            affinity_612_old,
            affinity_612_new,
            "mfd/rp1.c rp1_irq_set_affinity NULL pcie_irqd guard (6.12)",
        )

    replace_once(
        rp1,
        """static int rp1_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
\tstruct reset_control *reset;
\tstruct platform_device *pcie_pdev;
\tstruct device_node *rp1_node;
\tstruct rp1_dev *rp1;
\tint err  = 0;
\tint i;

\treset = devm_reset_control_get_optional_exclusive(&pdev->dev, NULL);""",
        """static int rp1_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
\tstruct reset_control *reset;
\tstruct platform_device *pcie_pdev;
\tstruct device_node *rp1_node;
\tstruct rp1_dev *rp1;
\tint err  = 0;
\tint i;

\trp1_node = of_find_node_by_name(NULL, "rp1_nexus");
\tif (rp1_node) {
\t\tof_node_put(rp1_node);
\t\treturn -ENODEV;
\t}

\treset = devm_reset_control_get_optional_exclusive(&pdev->dev, NULL);""",
        "mfd/rp1.c yield to misc/rp1 when rp1_nexus DT node is present",
    )


def patch_misc_rp1(rp1_pci: Path) -> None:
    replace_once(
        rp1_pci,
        """static void rp1_mask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tpci_msi_mask_irq(pcie_irqd);
}

static void rp1_unmask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tpci_msi_unmask_irq(pcie_irqd);
}""",
        """static void rp1_mask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tif (pcie_irqd)
\t\tpci_msi_mask_irq(pcie_irqd);
}

static void rp1_unmask_irq(struct irq_data *irqd)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tif (pcie_irqd)
\t\tpci_msi_unmask_irq(pcie_irqd);
}""",
        "misc/rp1/rp1_pci.c rp1_mask_irq/rp1_unmask_irq NULL pcie_irqd guard",
    )

    replace_once(
        rp1_pci,
        """\trp1_node = of_find_node_by_name(NULL, "rp1_nexus");
\tif (!rp1_node) {
\t\trp1_node = dev_of_node(dev);
\t\tskip_ovl = false;
\t}""",
        """\trp1_node = of_find_node_by_name(NULL, "rp1_nexus");
\tif (!rp1_node)
\t\treturn -ENODEV;""",
        "misc/rp1/rp1_pci.c yield to mfd/rp1 when rp1_nexus DT node is absent",
    )


def main() -> None:
    rp1 = Path("drivers/mfd/rp1.c")
    if not rp1.exists():
        print(f"ERROR: {rp1} not found (run from Linux source root)", file=sys.stderr)
        sys.exit(1)
    patch_mfd_rp1(rp1)

    rp1_pci = Path("drivers/misc/rp1/rp1_pci.c")
    if rp1_pci.exists():
        patch_misc_rp1(rp1_pci)
    else:
        print(f"[patch-kernel-rpi5] skipping {rp1_pci} (not present in this tree)")


if __name__ == "__main__":
    main()
