# AI Tuner

English | [Türkçe](README.tr.md)

LLM-guided, self-learning CPU and GPU undervolt and clock tuner for Linux.

AI Tuner aims to find stable undervolt and clock settings for your CPU and GPU without manual trial and error. It is designed so that you pick a goal and a language model you choose decides which setting to try next, how far to move it and when to stop. A separate privileged service will apply each change in small, bounded steps, check every value against fixed safety limits, and fall back to the last known good settings when stability is in doubt.

## Project status

Early development. Nothing here is ready for end users yet.

What exists today:

- Four Rust library crates: shared types and messages (`aituner-schema`), the hardware module contract (`aituner-hw-api`), a simulated CPU and GPU (`aituner-hw-sim`), and the first part of the hardware service (`aituner-hwd`), which currently contains only the limit-checking logic.
- No runnable programs yet.
- Nothing touches real hardware. Everything runs against the simulator.

## Safety notice

Undervolting and changing clock or power limits can make a system unstable: applications may crash, the system may freeze or reboot, and unsaved work may be lost. This software comes with no warranty (see [License](#license)). Use it at your own risk.

On Linux these settings are not stored in firmware; they reset when the computer restarts.

Planned safety layers:

- Hard limits enforced by the hardware service that the language model cannot override.
- A cap on how much any setting may change in a single step.
- Every write verified by reading the value back.
- A temperature guard that reverts a setting under test when a threshold is exceeded.
- Crash detection at boot: a setting that was under test during a crash is marked as failed and the last known good settings are restored.
- A one-click return to factory settings.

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

Requirements: a Rust toolchain that supports the 2024 edition (Rust 1.85 or newer).

```sh
git clone https://github.com/hazarute/ai-tuner
cd ai-tuner
cargo build
cargo test
```

The build currently produces libraries only.

## Usage

There is no end-user usage yet. Instructions for running against the simulated hardware will be added once a runnable program exists.

## Roadmap

| Stage | Status |
|---|---|
| Foundation and hardware service | In progress |
| Linux platform support and stress tests | Planned |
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
