# PawnIO modules (vendored)

Official signed builds from [namazso/PawnIO.Modules](https://github.com/namazso/PawnIO.Modules/releases). Each file is pinned on its own; the tree is not a single upstream tag.

| File | Upstream | SHA-256 | Purpose |
|------|----------|---------|---------|
| `LpcIO.bin` | 0.2.12 | `b3896a1cab0d808fca31fe2ebcae045d59dac690da87b17c858bb8da357eb45e` | Super I/O / LPC port access (motherboard fans & sensors) |
| `Echo.bin` | 0.2.9 | `96cb194cbbf1bd3ced0c0d5e2ac8ec55a5f8964b305dac005a30ac9b72787696` | Smoke-test module. Byte-identical to the 0.2.12 build. |
| `AMDFamily17.bin` | 0.2.9 | `099dc01d6db97ea997fec4a461e191cc64b9d7ce47c9d2153c451c56c2adcf50` | AMD Zen (family 17h-1Ah) MSR - CPU package power (`ioctl_read_msr`), read-only |
| `IntelMSR.bin` | 0.2.9 | `5bfda87500160076158befc77300f81a388d72b11df2c794a3939ebe66777098` | Intel RAPL MSR - package energy / power info / DRAM energy, read-only |
| `SmbusPIIX4.bin` | 0.2.12 | `91f9b4b1c39e3d399ce48477a89d8f6bd3e58a2241064a4daec3a1513dff56e5` | AMD chipset SMBus controller (`ioctl_smbus_xfer`) - DDR5 DIMM temperature, read-only |
| `SmbusI801.bin` | 0.2.9 | `c561fd4a2669ec4e52676fdc6905f54edf70c7308efc93b4126ad644ac00a319` | Intel chipset SMBus controller (`ioctl_smbus_xfer`) - DDR5 DIMM temperature, read-only |
| `IsaBridgeEC.bin` | 0.2.12 | `2c5ec9d09ba42c980c917f83f528e9643ceee386c84ffa8765c521cd1bbba304` | ISA-bridge Super I/O MMIO - Gigabyte secondary ITE EC (`IT8790E`/`IT8792E`/`IT87952E`) fan-control handoff |
| `COPYING` | 0.2.9 | | LGPL-2.1 license from upstream. Identical in 0.2.12. |

`IntelMSR.bin`, `AMDFamily17.bin`, and `SmbusI801.bin` stay at **0.2.9** so this tree does not pick up the 0.2.12 MSR write allowlist (`IA32_TEMPERATURE_TARGET`, turbo/uncore ratio limits, prefetcher and AMD cache-config MSRs) or the `SmbusI801` MMIO map until those are needed. `LpcIO.bin`, `SmbusPIIX4.bin`, and `IsaBridgeEC.bin` are **0.2.12**.

See [docs/DIMM_TEMP.md](../../../docs/DIMM_TEMP.md) for the SMBus DIMM-temperature feature built on `SmbusPIIX4`/`SmbusI801`.

Do not rebuild these from source unless you know how to sign them for PawnIO.
