# AI Tuner

English | [Türkçe](README.tr.md)

LLM-guided, self-learning CPU and GPU undervolt and clock tuner for Linux.

AI Tuner aims to find stable undervolt and clock settings for your CPU and GPU without manual trial and error. It is designed so that you pick a goal and a language model you choose decides which setting to try next, how far to move it and when to stop. A separate privileged service will apply each change in small, bounded steps, check every value against fixed safety limits, and fall back to the last known good settings when stability is in doubt.

## Project status

Early development. Nothing here is ready for end users yet.

What exists today:

- Seven Rust crates: shared types and messages (`aituner-schema`), the hardware module contract (`aituner-hw-api`), a simulated CPU and GPU (`aituner-hw-sim`), the hardware service (`aituner-hwd`) with its limit checks, candidate and last known good settings, crash and boot-loop protection, temperature and heartbeat watchdogs, and a local control socket, all tested against the simulator, the operating-system contract (`aituner-platform`) with its Linux implementation (`aituner-platform-linux`), and the verified CPU loads (`aituner-stress`).
- Linux platform support for the hardware service. It mostly reads the system; the only exceptions are a temporary sleep lock and the optional watchdog switch described below:
  - At start-up it scans the previous boot's kernel log for CPU machine-check and NVIDIA GPU errors and reports each previous boot at most once. These events are marked as requiring a consultation; there is no tuning loop yet that acts on this.
  - While the service runs it holds a temporary sleep lock that briefly delays sleep. Before the computer sleeps, a setting under test is taken back to the last known good one. No change is accepted while the computer sleeps, and after waking the settings are written and verified again (or only observed, in monitor-only mode).
  - A hardware watchdog switch, off by default. It only changes when requested with `aituner-hwctl watchdog on` or `off`, and it never edits files under `/etc`, never removes the driver and never changes the watchdog's no-way-out setting. While the switch is on, the service arms the watchdog again at every start.
- Building blocks for the upcoming AI layer, not used by the hardware service yet: idle detection from the desktop session's idle state, and a lock that keeps the computer awake during a test.
- Verified CPU loads (`aituner-stress`): light, heavy, all-core and alternating load/rest patterns, each pinned to chosen CPUs. Every iteration's result is compared with a precomputed reference, so a wrong result is counted as a mismatch.
- Three programs: the hardware service `aituner-hwd`, a small command-line client `aituner-hwctl`, and the load tool `aituner-stress`. The service and client run against the built-in simulator.
- No tuning setting is written to real hardware yet.

## Safety notice

Undervolting and changing clock or power limits can make a system unstable: applications may crash, the system may freeze or reboot, and unsaved work may be lost. This software comes with no warranty (see [License](#license)). Use it at your own risk.

AMD treats Precision Boost Overdrive adjustments, including Curve Optimizer, as overclocking, which may affect your processor's warranty. Check your hardware manufacturer's warranty terms before use.

On Linux these settings are not stored in firmware; they reset when the computer restarts.

Safety layers. They are implemented in the hardware service and tested against the simulator; using them on real hardware is planned:

- Hard limits enforced by the hardware service that the language model cannot override.
- A cap on how much any setting may change in a single step.
- Every write verified by reading the value back.
- A temperature guard that reverts a setting under test when a threshold is exceeded.
- Crash detection at boot: a setting that was under test during a crash is marked as failed and the last known good settings are restored.
- A return to factory settings (a one-click button is planned for the panel).

## Table of Contents

- [Background](#background)
- [Features](#features)
- [How it works](#how-it-works)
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

- **Three goals:** *Cool and quiet*, *Cool but performant*, *Push the limits*. — Planned
- **Every official adjustment:** the AI is meant to work with every adjustment the manufacturer officially allows: power limits, clock limits, voltage/frequency curve offsets and fan control. Every goal may lower settings below factory values; only *Push the limits* may raise them above factory, and only within the officially allowed ranges. — Planned
- **Two test schedules:** during normal use, or only while the computer is idle. — Planned
- **LLM-driven decisions:** the model writes and updates its own monitoring plan in a fixed JSON format; every number it produces is checked before reaching hardware. — Planned
- **Bring your own model:** connect through OpenRouter or Groq with your own API key. — Planned
- **Stability in every goal:** the target is always a setting that does not crash; each limit found is backed off by a margin. — Planned
- **Per-core CPU testing** with alternating heavy, light and idle load. — Planned
- **Persistence:** the best setting found is reapplied at every boot. — Planned
- **Decision history:** every change is logged with its reason. — Planned
- **Modular design:** new hardware families, operating systems and AI providers are added as separate modules. — Planned

## How it works

AI Tuner is planned as three processes:

- **Hardware service** (`aituner-hwd`): a root system service with no network access that will read and write hardware settings and enforce all safety limits.
- **Brain** (`aituner-brain`): a user service that will collect measurements, run stress tests and talk to the language model.
- **Panel** (`aituner-panel`): a desktop app with a tray icon for choosing goals, following progress and returning to factory settings.

## Supported hardware

Planned for the first release:

- **CPU:** AMD Ryzen 7000 and 9000 series desktop processors.
- **GPU:** NVIDIA graphics cards.
- **Operating system:** Linux. Windows support is planned for later.

## Install

There are no packages or releases yet. You can build the current code from source.

Requirements: Rust 1.88 or newer. The project uses the 2024 edition of the language.

```sh
git clone https://github.com/hazarute/ai-tuner
cd ai-tuner
cargo build
cargo test
```

The build produces three programs, `aituner-hwd`, `aituner-hwctl` and `aituner-stress`, in `target/debug/`. See [Usage](#usage) to run them against the simulator.

## Usage

There is no end-user usage yet. Developers can run the hardware service against the built-in simulator.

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

Each command prints the answer as one line of JSON and exits with code 1 if the service refuses the request. `--help` lists every command. Stop the service with Ctrl+C. Delete `/tmp/aituner-sim` to start again from factory values.

### Running a CPU load

`aituner-stress` runs one verified load for a number of seconds and prints a one-line JSON report with the iteration count and any mismatches. Its loads are `single-core-light`, `single-core-heavy`, `all-core-heavy` (one CPU with `--cpu`, otherwise all), `transitions` (needs `--period-ms`) and `idle`:

```sh
cargo run -p aituner-stress -- single-core-light --seconds 5 --cpu 0
cargo run -p aituner-stress -- all-core-heavy --seconds 5
```

The exit code is 1 if a result was wrong or the load could not be pinned to the chosen CPUs, and 2 for a usage error such as a missing option or a CPU that does not exist. `--seconds` accepts 1 to 86400.

This version never writes tuning settings to real hardware: tuning settings only go to the simulator. The only changes it makes to the real system are the temporary sleep lock it holds while running and, if you turned the optional watchdog switch on, arming the watchdog (when you flip the switch and again at every service start). Turning the switch off sets systemd's runtime watchdog to 0, which also stops a runtime watchdog you configured in systemd yourself; if the watchdog is running with "no way out" set, nothing is changed and a reboot is needed instead.

## Roadmap

| Stage | Status |
|---|---|
| Foundation and hardware service | In progress |
| Linux platform support and stress tests | Done |
| AI layer and brain | Planned |
| Ryzen module | Planned |
| NVIDIA module | Planned |
| Panel | Planned |
| Installation and release | Planned |

## Contributing

The project is at an early stage. To report a bug or start a discussion, please [open an issue](https://github.com/hazarute/ai-tuner/issues).

## Acknowledgements

- [LACT](https://github.com/ilya-zlobintsev/LACT) (MIT): informs the split between a privileged service and the user interface, and NVIDIA voltage/frequency curve handling.
- [zensmu](https://github.com/brauliobo/zensmu) (MIT): informs the Ryzen safety measures, crash guard and write verification.
- [ryzen_smu](https://github.com/amkillam/ryzen_smu) (GPL-2.0): the planned Ryzen module will rely on it as a separately installed kernel module.
- [ZenStates-Core](https://github.com/irusanov/ZenStates-Core) (GPL-3.0): the planned Ryzen module will use only its SMU command numbers, as interoperability facts; no code is taken.
- [CoreCycler](https://github.com/sp00n/CoreCycler) (CC BY-NC-SA 4.0): its per-core stability testing approach informs the planned CPU tests; no code is taken.

## License

[MIT](LICENSE)
