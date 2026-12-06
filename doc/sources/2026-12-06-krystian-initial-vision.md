# Source: Krystian's Initial Vision for `soft-bmc`

- **Date:** 2026-12-06
- **Author / Origin:** Krystian (session transcript in `home-lab`)
- **Status:** Immutable raw source

## Raw Brief

> An interesting technology was created in `/Users/krystian/Development/claras-laptop`
> An UKI with ssh access and capability to flash a drive with a new OS.
>
> In context of our home-cluster operating on consumer grade hardware I wonder if
> we could build another specialized version of such UKI that will allow us to
> replace ( in some degree ) BMC on hosts we use to run our k8s cluster. Cross
> check the internet for similar projects.
> My idea would be to create a subsystem that we could access remotely, via ssh,
> that would enable iPXE boot. We could do iPXE boot on some of devices in our
> cluster. However due to the fact that we have different hardware managing each
> host into iPXE either manually or via iKVM ( via bios ) will be problematic.
> With this UKI subsystem we would be able to uniformly manage nodes, better
> orchestrate iPXE boot.

Follow-up direction establishing this dedicated repository:

> This project calls for a new dedicated git repo. Use fj to set it ip in
> internal org in git.gocy.org. Initialize the project with
> `~/Development/ai-assisted-development`.
> The UKI will be used as initial boot target, would front iPXE, kexec into new
> OS, where it would serve as crash kernel image. So that if main OS(kernel)
> crashes it would switch back to our UKI.
> In ideal conditions we are able to use tis UKI on all our hosts, including the
> RPI
>
> I plan to use this tool to enable CAPI managed k8s cluster with tinkerbell
> infra provider, talos as the default OS. The goal is to enable a self managing
> k8s cluster - the CAPI resources will reside on the same cluster.

## Context References (External Repos)

- `claras-laptop` (`ssh://git@git.gocy.org/internal/claras-laptop.git`): origin of the signed Yocto UKI + `systemd-boot` + SSH + self-flash architecture (`ADR-0008`, `ADR-0009`, `ADR-0010`).
- `home-lab` (`/Users/krystian/Development/home-lab`): target homelab fleet (`rpi5-nvme-01..03`, `optiplex-zwr03`, `ms-a2-01..02`, `mind-pro`, `spark-15e3`, `spark-f65e`), prior Tinkerbell/CAPI research (`doc/development/capi/tinkerbell-capi-findings.md`), and GL.iNet Comet X Redfish shim design (`doc/development/capi/redfish-kvm-bmc-shim.md`).

## Related

- [Overview](../overview.md)
- [Goals](../goals.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
