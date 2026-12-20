# AI Tuner

English | [Türkçe](README.tr.md)

LLM-guided, self-learning CPU and GPU undervolt and clock tuner for Linux.

AI Tuner aims to find stable undervolt and clock settings for your CPU and GPU without manual trial and error. It is designed so that you pick a goal and a language model you choose decides which setting to try next, how far to move it and when to stop. A separate privileged service will apply each change in small, bounded steps away from stability (a move toward stability is not capped), check every value against fixed safety limits, and fall back to the last known good settings when stability is in doubt.

## Project status

Early development. Nothing here is ready for end users yet.

What exists today:

- Nine Rust crates for the hardware side: shared types and messages, including the plan, decision and brain messages (`aituner-schema`), the hardware module contract (`aituner-hw-api`), a simulated CPU and GPU (`aituner-hw-sim`), the AMD Ryzen Zen 4 / Zen 5 SMU module (`aituner-hw-ryzen-zen45`), the Linux `hwmon` motherboard fan curve module (`aituner-hw-hwmon-fan`), the hardware service (`aituner-hwd`) with its limit checks, candidate and last known good settings, crash and boot-loop protection, temperature and heartbeat watchdogs, and a local control socket, the operating-system contract (`aituner-platform`) with its Linux implementation (`aituner-platform-linux`), and the verified CPU loads (`aituner-stress`), which the brain also uses.
- Hardware service rules (`aituner-hwd`):
  - `hardware = "auto"` targets real hardware on supported systems (requires root and `aituner-hwctl accept-risk`; not packaged yet). It is also the default when no config file exists, with the hardware root `/`. See [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md) for which knobs are open or monitor-only.
  - Risk consent gate: `aituner-hwd` writes nothing to real hardware unless user risk consent has been recorded with `aituner-hwctl accept-risk`. The risk text names fans as well as undervolting and overclocking; consent given to an older text is asked for again. Only two exceptions may write stored factory values without consent: (1) `aituner-hwctl factory-reset`, and (2) restoring cooling knobs that run slower than factory to stored factory values on a **measured** overheat trip (an unreadable temperature does not get this exception; a fan point the model made faster than factory is left alone; fan values below factory that were active at a measured overheat are recorded as failure points and sent to the model, and are not written again at a later wake-up or revert). A boot without valid consent writes nothing, so it is not counted as a crash of the kept values.
  - Clean-boot factory capture and state binding: before the first write to real hardware on a boot, `aituner-hwd` records the boot's hardware values and boot ID in `boot.json` (`state_dir` and `runtime_dir`). If `factory.json` is missing when `boot.json` shows a write already happened this boot, `aituner-hwd` enters monitor-only mode and asks for a restart instead of reading factory values. Saved factory values, candidate markers, and failure points are bound to `hardware_id`; if hardware changes, `aituner-hwd` enters monitor-only mode.
  - Boot/resume retries and log rotation: when reapplying settings at boot or after waking from sleep fails solely with `NotReady`, `aituner-hwd` retries on the `resume_retry_delays_s` schedule (default `[1, 3, 10]` seconds) rather than falling back at once. `events.jsonl` rotates to `events.jsonl.1` when it exceeds `event_log_max_bytes` (default 8 MiB). Reading the values of the knobs at start also waits for a device that answers "not ready": it asks again `start_read_retries` times (default 10), `start_read_pause_ms` milliseconds apart (default 500). That wait is spent once per start, not once per knob: after one knob used it up, the others get a single try. A knob that still answers "not ready" does not stop the start: it is not offered in this run (fan knobs and their overheat watch keep working; with no knob left at all, `aituner-hwd` runs monitor-only and the control socket keeps working), and its value is never written to `factory.json` or `boot.json`. If hwd does not offer a knob in one run (for example the driver is missing for one boot, or the device stayed busy), the kept value of that knob is saved aside and written back with every save of `lkg.json`, so it is not lost; a factory reset or acknowledging the boot-loop guard drops it on purpose, and a factory reset that leaves such a knob says so and asks for a restart of the computer. With no knob left at all, a factory reset is refused because `aituner-hwd` is monitor-only; the kept value then stays saved and is applied again on the next normal start.
  - Limit rules: knobs marked `never_above_factory` (such as CPU power, current, and temperature limits) can never exceed the factory value read at clean boot in any goal. Knobs that may exceed factory under `push-limits` (such as boost; boost above factory is closed in default builds until its write path is measured) can advance at most one step at a time from a kept value once it counts as stable (`LKG_STABLE`, after surviving `boot_loop_window_s`).
- Linux platform support for the hardware service. It mostly reads the system; the only exceptions are a temporary sleep lock and the optional watchdog switch described below:
  - At start-up it scans the previous boot's kernel log for CPU machine-check and NVIDIA GPU errors and reports each previous boot at most once. These events are marked as requiring a consultation; the brain acts on these events; only the brain's handling of such events is tested against the simulator, because the simulator run turns the journal scan off (`platform = "none"`), so these events never occur there. The hardware service itself does not act on them.
  - While the service runs it holds a temporary sleep lock that briefly delays sleep. Before the computer sleeps, a setting under test is taken back to the last known good one. A new setting under test is refused while the computer sleeps (a goal change and a factory reset are not), and after waking the settings are written and verified again (or only observed, in monitor-only mode).
  - A hardware watchdog switch, off by default. It only changes when requested with `aituner-hwctl watchdog on` or `off`, and it never edits files under `/etc`, never removes the driver and never changes the watchdog's no-way-out setting. While the switch is on, the service arms the watchdog again at every start.
- The brain, a user service (`aituner-brain`, which refuses to run as root) built from five more crates: the model contract with the shared HTTP client (`aituner-ai`), one thin crate each for OpenRouter and Groq (`aituner-ai-openrouter`, `aituner-ai-groq`), the keyring (`aituner-platform-linux-secret`) and the service itself (`aituner-brain`). It reaches hardware only through the hardware service's socket, and the hardware service links none of the network or keyring code. What it does today:
  - Tuning loop: you pick a goal (`cool-quiet`, `cool-performance` or `push-limits`) and a test mode (`idle-only` or `normal-use`). The brain measures a baseline, asks the model for a monitoring plan, runs each phase of the plan as a test with the verified CPU loads, and consults the model again when the plan says so, or at once after a crash on the previous boot, a machine-check or GPU error, a failed load check, a thermal trip, or when you change the goal. The goal and the test mode are always the ones you chose; a plan that contradicts them is rejected. `idle-only` runs tests only while the desktop session is idle, and during a test the brain asks the system not to sleep. That request is a different one from the hardware service's sleep lock and does not stop a lid close or a forced suspend, and whether it stops the desktop's own idle sleep has not been measured.
  - Boost clock and Curve Optimizer safety rules in the brain:
    - Boost increases (`cpu.boost_limit_mhz`; closed in default builds, see [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md)) are allowed only under `push-limits` with `idle-only`, in steps of at most `25 MHz`, only after the kept value counts as stable (`LKG_STABLE`; otherwise the brain waits with `lkg_settling`), and tested with a single-core light verified load. Raising stops once the reached 95th-percentile clock stops rising (or cannot be measured), and leaving `push-limits` returns boost to factory.
    - Against real hardware in `normal-use`, Curve Optimizer (`cpu.co.coreN`) cannot move away from stability; only `idle-only` with verified loads may move it further.
    - Curve Optimizer re-testing: whenever a CPU power, boost, or temperature ceiling is kept (also by hand, or with the reply lost), snapped back to factory, or found out of range at start, the brain re-tests kept Curve Optimizer values while idle using verified loads (single-core light per tuned core, then all-core heavy), steps failing cores back toward factory, and if the computer crashes during that re-test, steps every non-factory CO core back once without repeating the sweep. It does so only once every plan phase is finished and only where idleness can be detected; until then the kept values are untested under the new ceiling. The re-test needs no model, so it also runs while the provider refuses the key. A machine check that names a kept core is recorded and the kept value is stepped back in every phase, not only once monitoring has begun.
  - Providers: OpenRouter and Groq, with your own API key and a model you name in the config. Only a short, summarised view goes to the model, and the `provider` setting picks the provider (`openrouter` by default; with `set-key groq` but without `provider = "groq"` the brain stays at `no_api_key`). The `language` setting (`tr` by default, or `en`) sets the language the model is asked to write its explanation fields in. The view is: minimum, mean, maximum and 95th percentile of the measurements, short event summaries, the history of settings tried, the setting definitions and the core count. Raw samples, the computer's or your user name, home directory, hardware identifier, kernel log text and the API key are never sent.
  - How often the model is asked when nothing happens: the model says when it wants to be consulted again, but a consultation that leads to nothing (nothing to try, nothing to finish, nothing changed in the plan; a scheduled consultation whose only result is that the brain's own checks refused the model's answer counts as well (a value that passes them and is then refused by the hardware service in a trial is a trial and does not count), while the quick repeats right after such a refusal neither add to the count nor end it) is paid for and tells it little, so the brain may wait longer than asked. You choose how much longer with one of three paces, never in minutes. `frequent` asks as often as the model wanted; while consultations lead to nothing it does not ask more often than every 15 minutes, however short the asked time was (after a trial, a refusal or an error the model can still be consulted sooner). `gradual` (the default) asks as the model wanted at first and waits twice as long after each consultation in a row that led to nothing, up to 4 hours. `rare` waits at least 2 hours, and longer after each such consultation, up to 6 hours. The wait is never shorter than the model asked for and never longer than 6 hours, and it starts again at the asked time as soon as anything else happens: a trial, a finished setting, a move to another phase, a changed plan, another reason to consult, or your `start`. Something the hardware service logged brings the asked time back only for the wait in progress; the count goes on. Finishing a setting that is already finished, or proposing the plan already in force (even in other words), changes nothing. Only the paid question waits: the brain still looks at the kernel log and at the hardware service's events every time the model asked for, and consults at once when it finds an error, as before, and in `normal-use` it goes on observing the computer during the longer wait. This does not hold while the model cannot be asked at all (for example a refused key or no connection): once the plan is finished, the looks then come at least every `monitor_interval_min` minutes (default 60); while a phase is still open, the brain looks again only when it can go on. When the model gave no time at all after the plan is finished, nothing changes: it is consulted only for a reason. The pace is your setting, not the session's: it is kept in the brain's data directory and survives `start`, `stop`, a new goal and a restart. `aituner-brainctl pace <frequent|gradual|rare>` changes it while the brain runs; it applies to the wait in progress at the brain's next look (within the time the model asked for), does not interrupt a running trial or test and does not reset the count. `status` shows the current pace on its `consult pace` line. `max_calls_per_day` still applies to every pace.
  - Checking what the model says: plans and decisions are read tolerantly (the JSON is picked out of the answer, unknown fields are ignored), but every number is checked against the same fixed limits the hardware service applies. A value out of range is rejected, never clipped, and the reason is given to the model on the next consultation. A bad answer is asked about once more; if it is still unusable, nothing changes that round and the settings stay at the last known good ones. After `max_invalid_answers` unusable answers in a row (3 by default) the brain waits until you say `start` again. The same applies when the provider refuses the key or the request (`provider_refused`), when the model fails the qualification exam (`model_not_qualified`, see below) and when `idle-only` cannot be used on this system (`idle_unsupported`).
  - Qualification exam: three fixed situations that show whether the configured model can be trusted to manage the hardware. It uses up to six model calls (each situation is asked at most twice), counted like any other call toward the daily limit and the budget. The brain runs it by itself, once per provider and model, before the first call it makes to that model (the plan or a consultation), unless the history already holds a passed exam for that provider and model. A passed exam is kept, so the model is not examined again, not even after a restart; a different provider or model is examined when it is first used. A model that fails does not manage the hardware: the brain asks it nothing more, applies no setting, and `status` shows `waiting for: model_not_qualified` until you say `start` again, which runs the exam once more. A restart of the brain does not run it again, with one exception: the saved session keeps the permission a `start` gave, so a restart after a `start` whose exam was not given yet, or whose exam a provider failure stopped, gives that exam. While the brain runs, a verdict that `check-model` writes after the brain found the model failed does not free it; only `start` does, and `start` allows an exam only over the failure it found. After a restart the history is read afresh, so a pass written by hand meanwhile is honoured. The exam is reached only when a plan or a consultation is needed: while monitoring with no consultation due, the stage stays `monitoring` and the watch over the hardware goes on. A trial that was already waiting is dropped, not applied, once the model has failed its exam; a model that has not been examined yet does not hold a waiting trial back. While it waits like that during monitoring, the checks for hardware errors and the step back of a core that raised a machine-check error go on without the model. When the provider itself fails during the exam (unreachable, key refused, rate limit, unusable response, timeout) the exam stops at that call; that is not a verdict on the model: the brain waits as it does for any failed call (`no_connection`, `provider_refused`, `invalid_answer`) and keeps no record of a failure. If fewer than six calls are left of today's allowance (`max_calls_per_day`), or this month's known cost has already reached `monthly_budget_usd`, the brain waits (`call_limit`, `budget_exhausted`) and does not start the exam. `check-model` runs the same exam by hand and keeps its verdict the same way, so a model that passed by hand is not examined again when tuning starts, and one that fails by hand loses an earlier pass: the brain then waits with `model_not_qualified` as soon as it needs the model, until you say `start`. It refuses to start unless six calls are still free today and the budget is not used up, and it exits with code 1 when the model fails or when the provider failed before the exam could be finished. It reads the same configuration as the brain, so give it the same `--config`.
  - Spending limits: `max_calls_per_day` (default 48) always applies, whatever the provider charges. `monthly_budget_usd` is optional and only counts calls whose price is known (OpenRouter reports it; Groq does not). It is a soft limit: it is checked before each question or exam, so the last question or exam (an exam is up to six calls) can take the month past it. Only calls whose connection could not be opened at all do not count toward the daily limit; a call that timed out or whose answer was cut off does count, because the provider may have received and charged it. Both are counted per UTC day or month from the history. When a limit is reached the brain waits instead of calling the model. `aituner-brainctl status` shows the cost this month, the number of calls of unknown price and the calls made today.
  - API key: it lives only in the system keyring (Secret Service, which GNOME Keyring and KDE's KWallet provide). It is never written to the history database, to a file, to the log, to a prompt or to an error message, and it is hidden when printed. `aituner-brainctl set-key` asks for it with the typing hidden. `set-key` and `check-model` read the brain's configuration (`--config`; otherwise `$XDG_CONFIG_HOME/aituner/brain.toml` when that variable is set to an absolute path, else `~/.config/aituner/brain.toml`; with no such file the built-in defaults apply, including `platform = "auto"`) and may show a keyring unlock or create prompt; with the simulator example `set-key` fails with "secret storage is not available", because that example has no keyring. It asks for the key before it finds that out, so the failure comes after the key was typed. The running brain never opens a keyring prompt; if the keyring is locked or cannot be reached, it says so and waits.
  - History: model calls, qualification exam verdicts, plans, decisions and trial results are kept in a SQLite file in the brain's data directory. The goal, mode and progress are saved, so a started session carries on after a restart. A history file made by an earlier version is upgraded in place the first time it is opened; an earlier version cannot open it afterwards.
  - One brain at a time: it locks its data directory, so a second brain using the same data directory refuses to start. It also takes a per-user lock in `$XDG_RUNTIME_DIR`, named after the `hwd_socket` path, so a second brain with another data directory and socket that would drive the same hardware service refuses to start too. Without `$XDG_RUNTIME_DIR` only the data directory is locked and the brain says so at start. The lock is per user and per `hwd_socket` path: brains of different users, or ones that reach the same service by different paths, are not told apart, so run only one.
  - Shutdown: on Ctrl+C or SIGTERM the candidate setting under test is taken off and the trial is checked for errors seen so far (it carries on after a restart), the socket file is removed and the process exits with 0. A second signal, or 45 seconds without finishing, ends it at once with exit code 1; the hardware service then takes the candidate off by itself when the brain's heartbeat stops.
  - Idle detection from the desktop session's idle state, and a request to the system not to sleep during a test (it does not stop a lid close or a forced suspend, and its effect on the desktop's own idle sleep has not been measured), used by the brain.
- `aituner-brainctl`, the brain's command-line client: `status` shows the stage (`stopped`, `baseline`, `planning`, `testing`, `consulting`, `monitoring` or `waiting`) and, while waiting, why: `no_api_key`, `keyring_unavailable` (the keyring is locked or cannot be reached), `no_model`, `no_connection`, `provider_refused`, `budget_exhausted`, `call_limit`, `not_idle`, `idle_unsupported`, `hwd_unavailable`, `hwd_monitor_only`, `hwd_guard_tripped`, `candidate_active` (a setting somebody else is trying out is on the hardware and is left alone), `lkg_settling` (a boost step waits until the kept value counts as stable), `invalid_answer`, `model_not_qualified` (the model failed the qualification exam; `start` tries again) or `bench_failed`. `status` also prints the `consult pace` line (see above). The other commands are `start --goal <goal> --mode <mode>`, `stop`, `pace <frequent|gradual|rare>` (how often the model is asked again while asking leads to nothing), `set-key <openrouter|groq>` and `check-model` (the qualification exam by hand).
- Verified CPU loads (`aituner-stress`): light, heavy, all-core and alternating load/rest patterns, each pinned to chosen CPUs. Every iteration's result is compared with a precomputed reference, so a wrong result is counted as a mismatch.
- Five default programs: the hardware service `aituner-hwd`, its command-line client `aituner-hwctl`, the brain `aituner-brain` with its client `aituner-brainctl`, and the load tool `aituner-stress`. Two optional read-only probe tools (`aituner-ryzen-probe` in `aituner-hw-ryzen-zen45`, `aituner-fan-probe` in `aituner-hw-hwmon-fan`) can also be built with `--features probe`. Stop `aituner-hwd` before running `aituner-ryzen-probe`: the SMU driver has one shared argument buffer. With `hardware = "auto"`, `aituner-hwd` targets real hardware on supported systems; the simulator example uses `[hardware.sim]`.
- No end-to-end tuning run has been performed on real hardware with a normal build yet (do not treat real-hardware tuning as tested, stable, or safe). Not done yet: the NVIDIA hardware module, unmeasured Ryzen write paths (see [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md)), a systemd unit for the brain or the hardware service, an installer, and the panel. The brain has been tried with OpenRouter against the hardware simulator; automated tests still use a local mock server and never call real providers or the real keyring.

## Safety notice

Undervolting, changing clock or power limits and changing fan curves can make a system unstable or hotter: applications may crash, the system may freeze or reboot, and unsaved work may be lost. Fan curves are offered only when the computer's CPU is on the supported list; with any other CPU, or one that cannot be identified, the fans are monitored only and nothing is written to them. The fan write path has not been tried on a real chip yet, and a slower fan can let parts run hotter; only the temperature sensor each writable curve follows and the CPU temperature are watched, against 97 °C, and a curve that follows a board sensor may never see that limit even while the CPU is hot. This software comes with no warranty (see [License](#license)). Use it at your own risk.

AMD treats Precision Boost Overdrive adjustments, including Curve Optimizer, as overclocking, which may affect your processor's warranty. Check your hardware manufacturer's warranty terms before use.

On Linux the Ryzen settings are not stored in firmware; they reset when the computer restarts. Whether motherboard fan curves written through `hwmon` survive a restart has not been verified.

Safety layers. They are implemented in the hardware service and tested against the simulator and fake hardware trees; no end-to-end tuning run on real hardware with a normal build has been performed yet:

- Hard limits enforced by the hardware service that the language model cannot override.
- A cap on how much any setting may change in a single step away from stability (a move toward stability is not capped).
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

- **Three goals:** *Cool and quiet*, *Cool but performant*, *Push the limits*. — The brain accepts them and runs against the simulator; real-hardware modules exist for Ryzen and Nuvoton fans, with no end-to-end real-hardware run yet
- **Every official adjustment:** the AI is meant to work with every adjustment the manufacturer officially allows: power limits, clock limits, voltage/frequency curve offsets and fan control. Power, current and temperature limits never go above factory in any goal. Boost may go above factory only under *Push the limits*, and that is closed until it is measured. Fans may run faster than factory in every goal, and Curve Optimizer may be raised slightly for stability. — Implemented in `aituner-hwd` and supported Ryzen/fan modules (see [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md)); NVIDIA and unmeasured Ryzen limits remain closed or planned
- **Two test schedules:** during normal use, or only while the computer is idle. — The brain supports both against the simulator; real-hardware modules exist, with no end-to-end real-hardware run yet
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

## Supported hardware

See [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md) for the exact list of supported CPUs, sensor chips, enabled write paths, monitor-only hardware, and safety rules.

## Install

There are no packages or releases yet. You can build the current code from source.

Requirements: Rust 1.88 or newer. The project uses the 2024 edition of the language.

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

The simulator example (`examples/hwd-sim.toml`) only writes tuning settings to the simulator. On supported systems, `hardware = "auto"` targets real hardware and requires root privileges plus explicit user risk consent via `aituner-hwctl accept-risk` (not packaged yet; no end-to-end tuning run has been done on real hardware with a normal build — see [SUPPORTED_HARDWARE.md](SUPPORTED_HARDWARE.md)). With `platform = "auto"`, the other changes `aituner-hwd` makes to the real system are the temporary sleep lock it holds while running and, if you turned the optional watchdog switch on, arming the watchdog (when you flip the switch and again at every service start). Turning the switch off sets systemd's runtime watchdog to 0, which also stops a runtime watchdog you configured in systemd yourself; if the watchdog is running with "no way out" set, nothing is changed and a reboot is needed instead. With `platform = "auto"` the brain also asks the system not to sleep during `idle-only` tests, `aituner-brainctl set-key` writes to the real keyring (and may show an unlock or create prompt), and the brain's tests run real CPU load; none of these write tuning settings.

## Roadmap

| Stage | Status |
|---|---|
| Foundation and hardware service | In progress |
| Linux platform support and stress tests | Done |
| AI layer and brain | Built and tested against the simulator; tried with OpenRouter against the simulator |
| Ryzen module | Implemented for Granite Ridge CO & boost-down and Raphael monitoring; no end-to-end real-hardware run yet |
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
