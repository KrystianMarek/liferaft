#!/usr/bin/env python3
"""Patch raspberrypi/linux for Raspberry Pi 5 crashkernel (kdump) safety.

Fixes an upstream NULL-pointer dereference in drivers/mfd/rp1.c during
machine_crash_shutdown() -> machine_kexec_mask_interrupts():

  - rp1->domain maps all 64 RP1 IRQ descriptors at probe time, but
    rp1->pcie_irqds[hwirq] is only populated in rp1_irq_xlate() for IRQs
    referenced by enabled DT child nodes.
  - On panic with a crash kernel loaded, machine_kexec_mask_interrupts()
    iterates all allocated irq_desc entries and calls rp1_mask_irq(),
    which passed a NULL pcie_irqd straight into pci_msi_mask_irq(NULL)
    and triggered a recursive Oops at offset 0x10 inside the panic path.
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


def main() -> None:
    rp1 = Path("drivers/mfd/rp1.c")
    if not rp1.exists():
        print(f"ERROR: {rp1} not found (run from Linux source root)", file=sys.stderr)
        sys.exit(1)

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
        "rp1_mask_irq/rp1_unmask_irq NULL pcie_irqd guard",
    )

    replace_once(
        rp1,
        """static int rp1_irq_set_affinity(struct irq_data *irqd, const struct cpumask *dest, bool force)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\treturn msi_domain_set_affinity(pcie_irqd, dest, force);
}""",
        """static int rp1_irq_set_affinity(struct irq_data *irqd, const struct cpumask *dest, bool force)
{
\tstruct rp1_dev *rp1 = irqd->domain->host_data;
\tstruct irq_data *pcie_irqd = rp1->pcie_irqds[irqd->hwirq];

\tif (!pcie_irqd)
\t\treturn -EINVAL;

\treturn msi_domain_set_affinity(pcie_irqd, dest, force);
}""",
        "rp1_irq_set_affinity NULL pcie_irqd guard",
    )


if __name__ == "__main__":
    main()
