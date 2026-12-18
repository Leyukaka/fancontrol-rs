# PawnIO modules (vendored)

Official signed builds from [namazso/PawnIO.Modules](https://github.com/namazso/PawnIO.Modules/releases) **v0.2.9**.

| File | Purpose |
|------|---------|
| `LpcIO.bin` | Super I/O / LPC port access (motherboard fans & sensors) |
| `Echo.bin` | Smoke-test module |
| `AMDFamily17.bin` | AMD Zen (family 17h-1Ah) MSR - CPU package power (`ioctl_read_msr`), read-only |
| `IntelMSR.bin` | Intel RAPL MSR - package energy / power info / DRAM energy, read-only |
| `SmbusPIIX4.bin` | AMD chipset SMBus controller (`ioctl_smbus_xfer`) - DDR5 DIMM temperature, read-only |
| `SmbusI801.bin` | Intel chipset SMBus controller (`ioctl_smbus_xfer`) - DDR5 DIMM temperature, read-only |
| `IsaBridgeEC.bin` | ISA-bridge Super I/O MMIO (`namazso/PawnIO.Modules` v0.2.12) - Gigabyte secondary ITE EC (`IT8790E`/`IT8792E`/`IT87952E`) fan-control handoff |
| `COPYING` | LGPL-2.1 license from upstream |

See [docs/DIMM_TEMP.md](../../../docs/DIMM_TEMP.md) for the SMBus DIMM-temperature feature built on `SmbusPIIX4`/`SmbusI801`.

Do not rebuild these from source unless you know how to sign them for PawnIO.
