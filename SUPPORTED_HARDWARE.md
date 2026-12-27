# Supported Hardware

English | [Türkçe](SUPPORTED_HARDWARE.tr.md)

[Back to README](README.md)

> **Status & safety notice:** No end-to-end tuning run has been performed on real hardware with a normal build yet. Do not treat real-hardware tuning as tested, stable, or safe.
>
> `aituner-hwd` writes no tuning value to real hardware without explicit risk consent recorded via `aituner-hwctl accept-risk`. (The optional hardware watchdog switch, `aituner-hwctl watchdog on`, is not a tuning value and does not need that consent.) Only **two exceptions** may write stored factory values without risk consent:
>
> 1. `aituner-hwctl factory-reset`
> 2. Restoring cooling knobs that run slower than factory to stored factory values on a **measured** overheat trip (an unreadable temperature does not qualify for this exception).

Hardware support is enabled per CPU family, knob family, and sensor chip. **An unlisted CPU or GPU is neither tuned nor read** (no temperature, clock or power is taken from it, and it has no temperature limit of its own). **Motherboard fan curves follow the CPU**: on a computer whose CPU is unlisted, or whose CPU cannot be identified, the fans are monitored only and no fan curve is written (see the fan section).

## Operating system

- **Linux** (`aituner-platform-linux`): supported.
- Other operating systems are not supported.

## AMD Ryzen desktop CPUs (`aituner-hw-ryzen-zen45`)

Ryzen support requires the separately installed [`ryzen_smu`](https://github.com/amkillam/ryzen_smu) kernel module. If the driver is missing or reports an unexpected codename, the module runs read-only (monitoring only).

### AMD Ryzen 9000 series desktop (Zen 5, Granite Ridge — CPUID family `0x1A`, model `0x44`)

Requires `ryzen_smu` `codename` `23`.

- **Non-X3D models (the model name contains `Ryzen` and does not contain `X3D`) — enabled write paths in default builds:**
  - **Per-core Curve Optimizer (`cpu.co.coreN`):** exposed when the OS CPU topology matches the SMU CCD and core-disable fuse map (including a slot probe whenever any active CCD has disabled core slots) and every core reads within hardware range (`-50`..=`+50`). If the fuse map cannot be read, Curve Optimizer is still offered on a CPU with one complete 8-core CCD, using the core numbers of the operating system; if the fuse map can be read and disagrees with the topology, Curve Optimizer stays closed. The range that may be tuned is narrower than the range that may be read: `-40`..=`+10`. A core whose factory value lies outside that range is not offered.
  - **Boost clock limit (`cpu.boost_limit_mhz`):** may be lowered below the factory value read at clean boot and raised back. It goes above factory only in the goal "Highest performance", one step of `25` MHz at a time (exposed when the boost limit reads within hardware range `2000`..=`6500` MHz; the lowest value that may be tuned is `3000` MHz, and a factory value outside `3000`..=`6500` MHz closes the knob).
  - **Power, current and temperature limits (`cpu.ppt_w` / PPT, `cpu.tdc_a` / TDC, `cpu.edc_a` / EDC, `cpu.temp_limit_c` / Tctl):** lowering only, back at most to the factory value read at clean boot. Offered only with PM table version `0x00620105`; the other PM table versions the module knows keep them closed (Curve Optimizer and boost are still offered there). A limit that reads outside its hardware range is not offered.
  - If the SMU does not process a read (it answers with the request unchanged, or a boost limit of `0`, or the PM table comes back empty), the module asks again (the wait is spent once while the module is set up, not once per read) and then reports "not ready" instead of an error. A Curve Optimizer value of `0` for the first core of the first CCD counts only while the SMU is shown to be answering.
- **Granite Ridge X3D models (model name contains `X3D`) and any model name without `Ryzen`: monitor-only, in every build** (also the experimental manual-test build). **Reason:** the write path of these parts has not been measured on real hardware. Nothing is offered or written there (no Curve Optimizer, no boost, no power or temperature limit); temperatures, clocks and power are read.
- **What was measured for the boost, power, current and temperature limits** (one Ryzen 7 9700X, PM table version `0x00620105`): a temperature limit of 90 °C, boost limits 25 and 50 MHz above factory, and PPT/TDC/EDC limits of 120 W / 80 A / 120 A were written, read back correctly and put back. On the same processor, further measurements (2026-12-22):
    - **A power limit under load** (a computing load on all cores, 20 seconds each, no computation errors): at the factory value read there, 1000 W, the processor drew 159.2 W on average and reached 95 °C; at a 65 W limit it drew 65.0 W and did 64 % of the factory work; at a 90 W limit (measured after a sleep) it drew 90.0 W, reached 64 °C and did 79 % of the factory work. The share of work holds for that one load, not for your programs.
    - **After one sleep** (48 seconds): a Curve Optimizer value of `-5` on one core and a 90 W power limit were on the processor again after waking. The service writes them again after waking; whether they would have stayed without that was not measured.
    - **Not measured:** that the current limits (TDC, EDC) and the temperature limit hold under load; that a higher boost limit gives more speed (the highest clock seen at a limit of 5600 MHz was 5473 MHz); boost, current and temperature limits after sleep; long or repeated sleeps; and any other PM table version.
- **How a lower limit is tried** (when it goes on the hardware, how its speed is judged and who sets the accepted slowdown): see [TECHNICAL_DETAILS.md](TECHNICAL_DETAILS.md).
- **Never done (in any goal):**
  - Raising power or current limits (`PPT`, `TDC`, `EDC`) above the factory value read at clean boot
  - Raising the temperature limit (`Tctl`) above the factory value read at clean boot
  - Touching the PBO scalar (never offered, read, or written)

### AMD Ryzen 7000 series desktop (Zen 4, Raphael — CPUID family `0x19`, model `0x61`, including Raphael X3D)

- **Monitor-only** (telemetry only; no write paths enabled).
- **Reason:** its SMU write command paths and PM table layouts have not yet been measured on real hardware.

The diagnostic tool `aituner-ryzen-probe` sends commands to the SMU and reads fuse registers only on a CPU this module knows and whose driver codename matches; on any other part it reports why it read nothing. Stop `aituner-hwd` before running it: the driver has one shared argument buffer.

## Motherboard fans (`aituner-hw-hwmon-fan`, Linux `hwmon`)

- **Writable fan curves, only on a listed CPU:** a fan curve is offered only when the computer's CPU is on the list above (including listed families whose own tuning is closed, such as Raphael and the X3D models). On a computer whose CPU is not on the list, or whose identity cannot be read, the fans are monitored only: no fan knob is offered, nothing is written to a fan, and fan speeds and the sensors the curves follow are still read. Fan values saved earlier on such a computer are neither applied nor dropped: they are kept and reported as not offered. Where a curve is offered, it is for Nuvoton Smart Fan IV sensor chips only:
  - `nct6775`, `nct6776`, `nct6779`, `nct6791`, `nct6792`, `nct6793`, `nct6795`, `nct6796`, `nct6797`, `nct6798`, `nct6799`.
  - A channel is writable only when:
    - its sensor chip name is unique on the system (chips sharing a `name` are read-only because `hwmon` directory numbers can change across boots),
    - the channel is in automatic multi-point curve mode (`pwmN_enable = 5`),
    - it has a readable temperature source (`pwmN_temp_sel` pointing to a readable `tempM_input`),
    - its curve has at least 3 points with non-decreasing temperatures,
    - a point is offered only when the next point holds a speed at or above the floor of that point (a curve whose speeds fall is not read-only as a whole: only the points whose next point holds less than their floor are left out, and the channel's sensor is still watched; a change is refused, before anything is written, if between two points the fan would run below the floor and below the factory speed there, unless it already ran that slow there before the change; the chip is taken to draw a straight line between points (Nuvoton data sheets say so for several of these chips; not measured on a real board)), and
    - all curve point PWM files except the last one's (`pwmN_auto_point1_pwm` through `pwmN_auto_point(L-1)_pwm` for a curve of `L` points) are owner-writable.
  - **Write boundaries and safety:**
    - Only the PWM values of every curve point except the last are written. The last curve point, fan control mode, temperature source, point temperatures, and manual PWM value are never changed.
    - A temperature-based minimum speed floor (`floor_pwm`) is enforced from the next point's temperature. A write that is not slower than what the point holds now is always accepted, so the factory value can be written back even when the next point has become hotter. Zero-RPM stop is only permitted at a curve point that holds `0` when the module starts (a stop another program wrote before a restart counts as the factory stop) and whose next point's temperature is at most 45 °C. Before they are written at start, after sleep and on a revert, saved values are checked between the points in the same way, but against the factory curve alone; if they fail, the slowed points of every fan go back to factory and the other saved settings stay. If the write of a saved value is refused because that point's own floor has risen since the service started, all settings go back to factory. Limits: where the factory curve is itself below the floor, the fan is only kept from running slower than factory; and a point may still be set below the one before it, which some programs that hand fan control back to the chip may not accept.
    - A point whose factory value is below its floor is left as it is and not offered.
    - On a measured overheat trip, cooling knobs that run slower than factory are restored to stored factory values (even without risk consent). A point the model made faster than factory is left alone; the temperature check itself still covers it.
  - **Not yet tried on a real chip:** the fan write path has no end-to-end run on real hardware (and whether a written curve survives a restart has not been checked either). A slower fan can let parts run hotter.
  - **What is watched:** the temperature sensor each writable curve follows and the CPU temperature (a curve is only offered on a listed Ryzen, and its temperature is read from `k10temp` also when the `ryzen_smu` driver is missing; if it cannot be read, that counts as an unreadable temperature), both against 97 °C. A curve that follows a board sensor may never see that limit even while the CPU is hot.
- **A fan slowed earlier on a computer whose CPU is not on the list:** if an earlier version of this program had slowed a fan there, it may stay slow until the firmware writes its curve again. `aituner-hwd` neither restores nor watches it, because nothing is written and no sensor limit is held on such a computer, and a factory reset is refused as monitor-only. Whether a written curve survives a restart has not been checked.
- **All other sensor chips and channels:** read-only (fan RPM monitoring only).

## NVIDIA GPUs

- **Not implemented yet.** When added, safe operating ranges will come from the driver.

## Unlisted hardware

An unlisted CPU or GPU is neither tuned nor read. On a computer whose CPU is unlisted (or cannot be identified) the motherboard fans are monitored only as well: no fan curve is written. Everything else not on this list is monitored only.
