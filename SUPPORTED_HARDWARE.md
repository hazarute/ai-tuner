# Supported Hardware

English | [Türkçe](SUPPORTED_HARDWARE.tr.md)

[Back to README](README.md)

> **Status & safety notice:** No end-to-end tuning run has been performed on real hardware with a normal build yet. Do not treat real-hardware tuning as tested, stable, or safe.
>
> `aituner-hwd` writes nothing to real hardware without explicit risk consent recorded via `aituner-hwctl accept-risk`. Only **two exceptions** may write stored factory values without risk consent:
>
> 1. `aituner-hwctl factory-reset`
> 2. Restoring cooling knobs to stored factory values on a **measured** overheat trip (an unreadable temperature does not qualify for this exception).

Hardware support is enabled per CPU family, knob family, and sensor chip. **Hardware not on this list is monitored only.**

## Operating system

- **Linux** (`aituner-platform-linux`): supported.
- Other operating systems are not supported.

## AMD Ryzen desktop CPUs (`aituner-hw-ryzen-zen45`)

Ryzen support requires the separately installed [`ryzen_smu`](https://github.com/amkillam/ryzen_smu) kernel module. If the driver is missing or reports an unexpected codename, the module runs read-only (monitoring only).

### AMD Ryzen 9000 series desktop (Zen 5, Granite Ridge — CPUID family `0x1A`, model `0x44`)

Requires `ryzen_smu` `codename` `23`.

- **Non-X3D models — enabled write paths in default builds:**
  - **Per-core Curve Optimizer (`cpu.co.coreN`):** exposed only when the OS CPU topology matches the SMU CCD and core-disable fuse map (including a slot probe whenever any active CCD has disabled core slots) and every core reads within hardware range (`-50`..=`+50`).
  - **Boost clock limit downward only (`cpu.boost_limit_mhz`):** may be lowered below the factory value read at clean boot (and raised back at most to factory), never raised above factory (exposed when the boost limit reads within hardware range `2000`..=`6500` MHz).
- **Granite Ridge X3D models (model name contains `X3D`):**
  - **Curve Optimizer (`cpu.co.coreN`) is closed** (not exposed).
  - **Boost clock limit downward only (`cpu.boost_limit_mhz`, never above factory):** exposed by the current code when the `ryzen_smu` driver is present (`codename` `23`) and the boost limit reads within hardware range (`2000`..=`6500` MHz).
- **Closed in default builds (write paths have not yet been measured on real hardware):**
  - Raising `cpu.boost_limit_mhz` above factory
  - Lowering power and current limits (`cpu.ppt_w` / PPT, `cpu.tdc_a` / TDC, `cpu.edc_a` / EDC)
  - Lowering temperature limit (`cpu.temp_limit_c` / Tctl)
  - Note: PM-table-backed limits (`PPT`, `TDC`, `EDC`, `Tctl`) also require a verified PM table version.
- **Never done (in any goal):**
  - Raising power or current limits (`PPT`, `TDC`, `EDC`) above the factory value read at clean boot
  - Raising the temperature limit (`Tctl`) above the factory value read at clean boot
  - Touching the PBO scalar (never offered, read, or written)

### AMD Ryzen 7000 series desktop (Zen 4, Raphael — CPUID family `0x19`, model `0x61`, including Raphael X3D)

- **Monitor-only** (telemetry only; no write paths enabled).
- **Reason:** its SMU write command paths and PM table layouts have not yet been measured on real hardware.

## Motherboard fans (`aituner-hw-hwmon-fan`, Linux `hwmon`)

- **Writable fan curves:** Nuvoton Smart Fan IV sensor chips only:
  - `nct6775`, `nct6776`, `nct6779`, `nct6791`, `nct6792`, `nct6793`, `nct6795`, `nct6796`, `nct6797`, `nct6798`, `nct6799`.
  - A channel is writable only when:
    - its sensor chip name is unique on the system (chips sharing a `name` are read-only because `hwmon` directory numbers can change across boots),
    - the channel is in automatic multi-point curve mode (`pwmN_enable = 5`),
    - it has a readable temperature source (`pwmN_temp_sel` pointing to a readable `tempM_input`),
    - its curve has at least 3 points with non-decreasing temperatures, and
    - all intermediate curve point PWM files (`pwmN_auto_point1_pwm` through `pwmN_auto_point(L-1)_pwm`) are owner-writable.
  - **Write boundaries and safety:**
    - Only intermediate curve point PWM values (`1..N-1`) are written. The last curve point, fan control mode, temperature source, point temperatures, and manual PWM value are never changed.
    - A temperature-based minimum speed floor (`floor_pwm`) is enforced from the next point's temperature (zero-RPM stop is only permitted at a curve point where the factory curve already stops and the next point's temperature is at most 45 °C).
    - On a measured overheat trip, cooling knobs are restored to stored factory values (even without risk consent).
- **All other sensor chips and channels:** read-only (fan RPM monitoring only).

## NVIDIA GPUs

- **Not implemented yet.** When added, safe operating ranges will come from the driver.

## Unlisted hardware

Hardware not on this list is monitored only.
