# AI Tuner

English | [Türkçe](README.tr.md)

LLM-guided, self-learning CPU and GPU undervolt and clock tuner for Linux.

AI Tuner aims to find stable undervolt and clock settings for your CPU and GPU without manual trial and error. It is designed so that you pick a goal and a language model you choose decides which setting to try next, how far to move it and when to stop. A separate privileged service will apply each change in small, bounded steps away from stability (a move toward stability is not capped, and neither is giving a lowered power, current, temperature or boost limit back up to its factory value), check every value against fixed safety limits, and fall back to the last known good settings when stability is in doubt.

## Project status

**Early development: not ready for end users.** The tuning loop works on a simulated computer. No complete tuning run has been done on real hardware yet, so do not treat it as tested or safe there.

| Part | Status |
|---|---|
| Hardware service with its safety limits | Works, tested on the simulator |
| Brain (the language model's decisions, tests, history) | Works on the simulator, tried with OpenRouter |
| AMD Ryzen and motherboard fan modules | Written, not yet tried end to end on real hardware |
| NVIDIA module, desktop panel, installer | Not started |

- **No tuning setting is written to real hardware without your consent.** The only exceptions return settings to their factory values: the factory reset you ask for, and slowed fans after an overheat.
- **The model costs money.** You use your own API key; a daily call limit always applies, and you can set a monthly budget.
- **Little is sent out.** The model gets summarised measurements and settings, never your user name, computer name, logs or API key.

See [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md) for the hardware that can be tuned and [TECHNICAL_DETAILS.md](TECHNICAL_DETAILS.md) for how each part behaves.

## Safety notice

Undervolting, changing clock or power limits and changing fan curves can make a system unstable or hotter: applications may crash, the system may freeze or reboot, and unsaved work may be lost. Fan curves are offered only when the computer's CPU is on the supported list; with any other CPU, or one that cannot be identified, the fans are monitored only and nothing is written to them. The fan write path has not been tried on a real chip yet, and a slower fan can let parts run hotter; only the temperature sensor each writable curve follows and the CPU temperature are watched, against 97 °C, and a curve that follows a board sensor may never see that limit even while the CPU is hot. This software comes with no warranty (see [License](#license)). Use it at your own risk.

AMD treats Precision Boost Overdrive adjustments, including Curve Optimizer, as overclocking, which may affect your processor's warranty. Check your hardware manufacturer's warranty terms before use.

On Linux the Ryzen settings are not stored in firmware; they reset when the computer restarts. Whether motherboard fan curves written through `hwmon` survive a restart has not been verified.

Safety layers. They are implemented in the hardware service and tested against the simulator and fake hardware trees; no end-to-end tuning run on real hardware with a normal build has been performed yet:

- Hard limits enforced by the hardware service that the language model cannot override.
- A cap on how much any setting may change in a single step away from stability (a move toward stability is not capped, and neither is giving a lowered power, current, temperature or boost limit back up to its factory value).
- Every write verified by reading the value back.
- A temperature guard that reverts a setting under test when a threshold is exceeded.
- Crash detection at boot: a setting that was under test during a crash is marked as failed and the last known good settings are restored.
- A return to factory settings (a one-click button is planned for the panel).

## Table of Contents

- [Background](#background)
- [Features](#features)
- [How it works](#how-it-works)
- [How limits are tried](#how-limits-are-tried)
- [Supported hardware](#supported-hardware)
- [Install](#install)
- [Usage](#usage)
- [Roadmap](#roadmap)
- [Contributing](#contributing)
- [Acknowledgements](#acknowledgements)
- [License](#license)

## Background

Undervolting and clock tuning are usually done by hand: change a value, run a stress test, wait, and repeat. Every chip behaves differently, so values that work on one computer do not carry over to another. The process takes patience, and instability often appears under light or idle load rather than under heavy stress tests.

AI Tuner is designed to hand this trial-and-error loop to a language model while keeping hardware access behind a separate service with fixed limits. The tuning is not meant to be fast; it may run for hours or days.

## Features

- **Three goals:** *Cool and quiet*, *Cool but performant*, *Highest performance*. — The brain accepts them and runs against the simulator; real-hardware modules exist for Ryzen and Nuvoton fans, with no end-to-end real-hardware run yet
- **Every official adjustment:** the AI is meant to work with every adjustment the manufacturer officially allows: power limits, clock limits, voltage/frequency curve offsets and fan control. Power, current and temperature limits never go above factory in any goal. Boost may go above factory only under *Highest performance*, one step at a time. That goal, too, stays inside the factory power, current and temperature limits, and boost above factory is tried only when the tests run while the computer is idle. Fans may run faster than factory in every goal, and Curve Optimizer may be raised slightly for stability. — Implemented in `aituner-hwd` and supported Ryzen/fan modules (see [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md)); NVIDIA and unmeasured Ryzen write paths remain closed or planned
- **Two test schedules:** during normal use, or only while the computer is idle. On real hardware, trials of lower limits wait until you are away in both ([how limits are tried](#how-limits-are-tried)). — The brain supports both against the simulator; real-hardware modules exist, with no end-to-end real-hardware run yet
- **LLM-driven decisions:** the model writes and updates its own monitoring plan in a fixed JSON format; every number it produces is checked before reaching hardware. — Works in the brain against the simulator; tried with OpenRouter against the simulator
- **Bring your own model:** connect through OpenRouter or Groq with your own API key. — The brain side works against the simulator and has been tried with OpenRouter; automated HTTP tests use only a local mock server and never call a real provider
- **Stability in every goal:** the target is always a setting that does not crash; each limit found is backed off by a margin. — Implemented in `aituner-hwd` (failure margin) and the brain; not tried end to end on real hardware
- **Per-core CPU testing** with alternating heavy, light and idle load. — Implemented in the brain with the verified loads of `aituner-stress`; run against the simulator only
- **Persistence:** the best setting found is reapplied at every boot. — Implemented in `aituner-hwd`; there is no packaged service yet
- **Decision history:** every change is logged with its reason. — Implemented in the brain's history database; there is no panel to read it yet
- **Modular design:** new hardware families, operating systems and AI providers are added as separate modules. — Implemented as separate crates; what is missing is a packaged service and a panel

## How it works

AI Tuner is planned as three processes:

- **Hardware service** (`aituner-hwd`): a root system service with no network access that reads and writes hardware settings on supported hardware (`hardware = "auto"`), runs against the built-in simulator in `[hardware.sim]`, and enforces all safety limits; not yet packaged as a service.
- **Brain** (`aituner-brain`): a user service that collects measurements, runs stress tests and talks to the language model. It exists and runs against the simulator; it is not installed as a service.
- **Panel** (`aituner-panel`): a desktop app with a tray icon for choosing goals, following progress and returning to factory settings.

## How limits are tried

Lower power, current and temperature limits (and a lower boost limit) trade speed for a cooler, quieter computer. On real hardware they are tried like this; the simulator tries them like any other setting.

- **The trial waits until you are away.** A new value goes on the processor only while you are not using the computer, or when you ask for the test with `aituner-brainctl test-now`. This holds in both test schedules. If you come back, the value is taken off; the test runs that were already finished still count as long as nothing else has changed (after a restart of the computer the speed may have to be measured again), and the rest waits for your next absence. If tests run only while the computer is idle, trials of undervolt values keep their finished runs in the same way; an undervolt is kept only after light, heavy and alternating load on each changed core and heavy load on all cores, whatever the model's plan asks for.
- **The speed is measured.** The program runs its own test loads at factory settings and again with the new value, and compares the two.
- **The language model says how much slowdown is acceptable.** Only with *Cool and quiet* may it accept more than 3 percent; with the other goals the limit is always 3 percent (a fixed estimate, not yet measured on real hardware). A lower value that costs more is taken back, and the model is told the figures.
- **A low limit stays when you change the goal.** It goes up again only after a trial of a higher value has passed, and that trial also waits until you are away (or `test-now`). This is because a value is kept only after it has run under the program's load, and more power also means more heat and current for a kept undervolt. `aituner-hwctl factory-reset` puts everything back at once.
- **After a crash the program gives way by itself.** If the computer crashes in ordinary use, while nothing is being tried, every undervolt and any raised boost limit goes back one step before the model is asked again. A power cut looks the same and has the same effect. This also holds while you have stopped tuning: the values go back as soon as the brain runs again, `aituner-brainctl status` says so, and tuning stays stopped. A hardware error that does not crash the computer is not looked for while tuning is stopped.

Measured on one Ryzen 7 9700X (2026-12-22): a lowered power limit was held under load, and it was on the processor again after one sleep (the service writes it again after waking). Not measured: current and temperature limits under load, what a raised boost limit gains, and other processors or PM table versions. The figures are in [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md). No end-to-end tuning run has been done on real hardware yet.

## Supported hardware

See [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md) for the exact list of supported CPUs, sensor chips, enabled write paths, monitor-only hardware, and safety rules.

## Install

There are no packages or releases yet. You can build the current code from source.

Requirements: Rust 1.89 or newer. The project uses the 2024 edition of the language.

```sh
git clone https://github.com/hazarute/ai-tuner
cd ai-tuner
cargo build
cargo test
```

The build produces five default programs, `aituner-hwd`, `aituner-hwctl`, `aituner-brain`, `aituner-brainctl` and `aituner-stress`, in `target/debug/`. Building with `--features probe` on `aituner-hw-ryzen-zen45` or `aituner-hw-hwmon-fan` also produces the optional read-only probe tools `aituner-ryzen-probe` and `aituner-fan-probe`. See [Usage](#usage) to run the services against the simulator.

## Usage

There is no end-user usage yet. Developers can run the hardware service, and the brain next to it, against the built-in simulator.

### Running with the simulator

Start the hardware service with the example configuration. Its socket and state go to `/tmp/aituner-sim`, so no root rights are needed. The example turns the Linux platform support off (`platform = "none"`), so the simulator run never touches the real system's journal, sleep handling or watchdog:

```sh
cargo run -p aituner-hwd -- --config examples/hwd-sim.toml
```

In another terminal, send requests with `aituner-hwctl`. Set a goal before applying a setting:

```sh
cargo run -p aituner-hwd --bin aituner-hwctl -- --socket /tmp/aituner-sim/hwd.sock status
cargo run -p aituner-hwd --bin aituner-hwctl -- --socket /tmp/aituner-sim/hwd.sock goal cool_performance
cargo run -p aituner-hwd --bin aituner-hwctl -- --socket /tmp/aituner-sim/hwd.sock apply cpu.co.core3=-5
```

Each command prints the answer as one line of JSON and exits with code 1 if the service refuses the request (`accept-risk` first prints the warning text and asks for confirmation). `--help` lists every command. Stop the service with Ctrl+C. Delete `/tmp/aituner-sim` to start again from factory values.

### Running the brain with the simulator

Use three terminals. In the first, start the hardware service as above. In the second, start the brain with its example configuration, which points at that service's socket and keeps its own socket and history under `/tmp/aituner-sim`:

```sh
cargo run -p aituner-brain -- --config examples/brain-sim.toml
```

In the third, talk to it with `aituner-brainctl`:

```sh
cargo run -p aituner-brain --bin aituner-brainctl -- --socket /tmp/aituner-sim/brain.sock status
cargo run -p aituner-brain --bin aituner-brainctl -- --socket /tmp/aituner-sim/brain.sock start --goal cool-quiet --mode normal-use
cargo run -p aituner-brain --bin aituner-brainctl -- --socket /tmp/aituner-sim/brain.sock status
```

On a fresh or stopped data directory the first `status` shows `stage: stopped`; a session you started earlier continues after a restart. After `start`, the example run shows `stage: waiting` and `waiting for: no_api_key`: the example sets `platform = "none"`, which turns the keyring off, so the brain has no key to use and no model is called. The `model = "openrouter/auto"` in the example is only a placeholder. Going further is a real step: with `platform = "auto"` (which needs a desktop session with a keyring) and a key stored with `set-key`, the brain makes real, paid calls to the provider with that auto-routing model. Set `monthly_budget_usd` first (and check `max_calls_per_day`), and pick a model yourself. Once the brain does run tests, they put real load on this computer's processor even though the hardware settings are simulated. The example never reaches a real provider.

Stop the brain with Ctrl+C: it removes its socket file and exits with code 0. Then stop the hardware service the same way. A brain started with another configuration but the same data directory refuses to start while the first one is running.

### Running a CPU load

`aituner-stress` runs one verified load for a number of seconds and prints a one-line JSON report with the iteration count and any mismatches. Its loads are `single-core-light`, `single-core-heavy`, `all-core-heavy` (one CPU with `--cpu`, otherwise all), `transitions` (needs `--period-ms`) and `idle`:

```sh
cargo run -p aituner-stress -- single-core-light --seconds 5 --cpu 0
cargo run -p aituner-stress -- all-core-heavy --seconds 5
```

The exit code is 1 if a result was wrong or the load could not be pinned to the chosen CPUs, and 2 for a usage error such as a missing option or a CPU that does not exist. `--seconds` accepts 1 to 86400.

The simulator example (`examples/hwd-sim.toml`) only writes tuning settings to the simulator. On supported systems, `hardware = "auto"` targets real hardware and requires root privileges plus explicit user risk consent via `aituner-hwctl accept-risk` (not packaged yet; no end-to-end tuning run has been done on real hardware with a normal build — see [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md)). With `platform = "auto"`, the other changes `aituner-hwd` makes to the real system are the temporary sleep lock it holds while running and, if you turned the optional watchdog switch on, arming the watchdog (when you flip the switch and again at every service start). Turning the switch off sets systemd's runtime watchdog to 0, which also stops a runtime watchdog you configured in systemd yourself; if the watchdog is running with "no way out" set, nothing is changed and a reboot is needed instead. With `platform = "auto"` the brain also asks the system not to sleep during `idle-only` tests, during the tests that `normal-use` runs only while you are away (limit trials, re-tests of kept Curve Optimizer values and automatic idle tests of deferred trials), and during a test you ask for with `aituner-brainctl test-now`, `aituner-brainctl set-key` writes to the real keyring (and may show an unlock or create prompt), and the brain's tests run real CPU load; none of these write tuning settings.

## Roadmap

| Stage | Status |
|---|---|
| Foundation and hardware service | In progress |
| Linux platform support and stress tests | Done |
| AI layer and brain | Built and tested against the simulator; tried with OpenRouter against the simulator |
| Ryzen module | Implemented for Granite Ridge CO, boost, power, current and temperature limits and Raphael monitoring; no end-to-end real-hardware run yet |
| Motherboard fan module | Implemented for Nuvoton Smart Fan IV (`hwmon`); no end-to-end real-hardware run yet |
| NVIDIA module | Planned |
| Panel | Planned |
| Installation and release | Planned |

## Contributing

The project is at an early stage. To report a bug or start a discussion, please [open an issue](https://github.com/hazarute/ai-tuner/issues).

## Acknowledgements

- [LACT](https://github.com/ilya-zlobintsev/LACT) (MIT): informs the split between a privileged service and the user interface, and NVIDIA voltage/frequency curve handling.
- [zensmu](https://github.com/brauliobo/zensmu) (MIT): informs the Ryzen safety measures, crash guard and write verification.
- [ryzen_smu](https://github.com/amkillam/ryzen_smu) (GPL-2.0): the Ryzen module relies on it as a separately installed kernel module.
- [ZenStates-Core](https://github.com/irusanov/ZenStates-Core) (GPL-3.0): the Ryzen module uses only its SMU command numbers, the SMN fuse addresses and the bit fields of the fuse registers, as interoperability facts; no code is taken.
- [CoreCycler](https://github.com/sp00n/CoreCycler) (CC BY-NC-SA 4.0): its per-core stability testing approach informs the CPU tests; no code is taken.

## License

[MIT](LICENSE)
