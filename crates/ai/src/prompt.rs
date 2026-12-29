//! The texts sent to the model.

use aituner_schema::{DECISION_SCHEMA, PLAN_SCHEMA};
use serde::Serialize;

use crate::check::{
    CONSULT_MINUTES, MAX_TRIAL_MINUTES, PATTERN_MINUTES, PATTERNS_PER_PHASE, PERIOD_MS, PHASES,
    SAMPLING_INTERVAL_S,
};
use crate::context::{ConsultContext, DeferredIdleTest, PlanContext};
use crate::floor::{CO_ALL_CORE_MINUTES, CO_CORE_LOADS};
use crate::provider::{ChatMessage, Role};

/// Language of the texts the model writes for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Tr,
    En,
}

/// The fixed instructions that precede every request.
pub fn system_prompt(lang: Lang) -> String {
    instructions(lang, false, None)
}

/// [`system_prompt`], with the rule that only real hardware has.
fn instructions(
    lang: Lang,
    real_hardware: bool,
    deferred_idle_test: Option<DeferredIdleTest>,
) -> String {
    // On real hardware a limit trial runs under a load in both test modes.
    let (own_load, use_rule) = if real_hardware {
        (
            "In `normal_use` mode the service runs no artificial load of its own, except for a limit trial (see the decision rules).",
            "In `normal_use` mode a trial other than a limit trial passes only when the computer was used enough while it ran.",
        )
    } else {
        (
            "In `normal_use` mode the service runs no artificial load of its own.",
            "In `normal_use` mode a trial passes only when the computer was used enough while it ran.",
        )
    };
    let co_rule = if real_hardware {
        "\n- In `normal_use` mode, curve optimizer values may only move toward `stable_direction`.\n- If a CPU limit was lowered after a value was decided, that value is rejected with `lowered_since_decided` so the user's lowering is not overwritten; decide again from the present value.\n- When a CPU limit trial (one that changes a CPU limit other than by a boost raise, whatever else it changes) fails with a crash of the computer or of its load (`load_crashed`), a machine check or a wrong computation without naming a core whose trial or kept value is off `factory`, kept curve optimizer and raised boost values are stepped back by `min_margin_steps` steps (all the way to `factory` on a second such failure without a passed limit trial in between). Limit trials stop at once on such a failure with every CPU voltage value at factory and no boost above factory, unless a fan or GPU value of that trial failed off `factory` (a fan or GPU value that is merely kept changes nothing). The third such failure since the user started also stops them, whatever it held and whatever passed in between. So does the second failure of the computer at `factory` values, while the program measured its speed there or by an overheat in a limit trial at `factory` (see `thermal`); the one while measuring says nothing against the values of the waiting trial and is not in the history, except for a slow fan value that the service set back because of the heat. If the computer crashed there while boost was kept below `factory`, the service keeps its distance from that `factory` value: from then on a boost value above it is rejected. So does the second limit trial since the user started whose speed could not be measured. Stopped limit trials are rejected with `limit_trials_stopped` until the user starts again. While they are stopped, a boost limit kept above `factory` goes back to `factory` by itself, and raising it is rejected with the same reason.\n- A crash in ordinary use, with no trial under test, steps every kept curve optimizer value off `factory` and a boost limit kept above `factory` back one step by itself: `history` shows the values it left as `crashed`, and `lkg` is what is kept since. A power cut looks the same.\n- An error can be logged some minutes after it was raised. It is recorded for the values that were on then, so a value can get the outcome `mce` after its trial was `interrupted`.\n- The context says for as long as it is so what is rejected whatever its value: `limit_trials_stopped`, `boost_raises_stopped` and `gpu_power_raises_stopped`. `held_trials` lists the sets of values that are refused with `load_ends_program` now.\n- The kept values are also re-tested after a limit whose saved value is not offered, and a crash while that re-test is due counts like one during it.\n- A trial of a knob that is not offered is kept and waits until the knob is back.\n- While a knob of the current phase is not offered, no scheduled consultation is made for that phase, unless only a trial that is kept waits for it and another knob of the phase can be worked on; errors are still reported at once.\n- A trial that changes a CPU limit other than by a boost raise (a limit trial) is run only under the program's own load, in both test modes: while the user is away, or when the user asks for it. Until then `waiting_trial` lists its values; it has not failed, needs no use and, unless `waiting_trial_not_run` is there, needs no new proposal. Proposing the same values keeps it. Another value for one of its limit knobs replaces it, and its `lkg` value takes it back; what is no longer tried is reported as `waiting_trial_dropped`. A waiting trial of the `lkg` value itself (see `never_tried`) is kept by naming that value, and only another value replaces it. Any other limit trial, or one that shares only another knob with it, and `mark_done` of one of its knobs at `lkg`, are rejected with `trial_waits`. A plan revision must keep a phase for each offered knob of it; the phases may be reordered so that work on other knobs goes on. Stopped limit trials drop it.\n- While a limit trial waits and each of its knobs is offered, no scheduled consultation is made in `idle_only` mode, nor in `normal_use` mode where every unfinished knob of the current phase is one of its knobs, so `next_consult_minutes` does not count then, except for one consultation about a trial that could not be run and is no longer reported at once, and for those about a trial that the user's returns keep from its tests; errors are still reported at once.\n- The test runs of a limit trial may be finished over several absences of the user: when the user comes back only the run that is under way is lost, and the trial waits for the next absence with the runs that are left. The history outcome `interrupted` then says nothing about the values. Finished runs count as long as no `factory` or `lkg` value changes, also after a clean restart of the computer; an error, a crash or an unclean restart has all of them made again. A pattern is finished only when the user stays away for all of its `minutes`, and with `core` `all` or `each` every core is a run of its own, so several short patterns get done where one long one does not.\n- `waiting_trial_returns` says that the user came back `in_a_row` times before one run of your plan was finished, with no run finished in between; `longest_minutes` is the longest time that the tests had among those, counted from when the computer was idle and the trial was put on, and `needed_minutes` is what that run needs. It is told once, and again only for a run that needs another time or after a longer absence that was too short as well: the first time at once with the reason `interrupted`, and later only when the next consultation is due; each of these consultations counts as one that led to nothing. The trial stays. A plan revision whose patterns for it take less than `longest_minutes` each can get it done in such absences. If it needs longer tests, leave it: a longer absence or a test the user asks for still gets it done.\n- In `idle_only` mode every other trial keeps its finished runs over the absences in the same way. `idle_trial_returns` says of such a trial, with its `values`, what `waiting_trial_returns` says of a limit trial. It stays too, and a longer absence still gets it done. It is sent with every consultation for as long as that is so, also where the run is one of the program's own, which no plan makes shorter; scheduled consultations and a due re-test of the kept values go on beside the trial meanwhile. That re-test keeps its turn until it is made, also before another value or another plan that you give then: `trial_after_retest` lists the values of the trial that waits for it. It has not failed and needs no new proposal. Proposing the same values again keeps what they have shown; another value for one of its knobs, `mark_done` of one, or a plan revision without a phase for one gives it up.\n- `waiting_trial_not_run` says that the last attempt to run the waiting limit trial could not be carried out, so that it does not merely wait, and what kept it from that: `refused` (the service did not take the values), `no_answer` (it was asked to take them and did not answer), `taken_back` (it took them back during the test), `load_failed` (the load could not be run), `log_unreadable`, `not_saved`, `not_kept` (the runs went well and the service did not keep the values) or `no_test`. With `no_test` the plan has no test for its values: no phase with its knobs, no pattern with minutes, or a single-core pattern but none for a core the trial tunes; a plan revision that gives the phase such a pattern solves it, and waiting does not. It can also be `failed_at_factory`: the computer crashed, overheated, raised a hardware error or computed wrongly, or its load crashed, while the program measured its speed with every CPU knob at `factory` and no fan slower than `factory`, before the trial was on. The other names are also used where that measurement could not be carried out. It is no verdict on the values, and it is in every consultation for as long as it is true: until an attempt is carried out, the trial ends or is replaced, or the user starts again. The first few such attempts, counting those of the trials it replaced, are reported at once, and the trial stays and is tried again after your answer, while the user is away. After that it is tried only once each time the user has been back and is away again, or when the user asks for it, and only one more consultation is made because of it, when the next one is due. Propose another value for one of its limit knobs, take it back with the `lkg` value, or leave it if the cause may pass. An attempt in whose load the program or its service ended is repeated without a report until the third. That one is told as `taken_back`.\n- `trial_not_run` in `rejections` says of a trial that is no limit trial that it ended without having been carried out: its `values` were not tried, and `why` is one of the names above, or `exam_failed` (the model that proposed them failed its exam), `error_logged` (a hardware error was logged while the trial waited) or `computer_crashed` (the computer crashed or lost power while the trial waited). Neither of the last two is the doing of these values, which were not on then. It is no verdict on the values; `history` shows them as `untested`, or as `interrupted` where they were on. You are asked at once the first time a cause shows, and after that only when the next consultation is due. With `no_test` give the phase a pattern that loads the knob; otherwise the same values may be proposed again, as the cause may pass.\n- A test can also end without a result again and again although nothing fails and nothing is to blame: the service was stopped in an orderly way under it, or keeps reporting something that is not about its values. Each time without progress the next try waits twice as long, at most six hours. You are asked over it once, with the reason `interrupted` after the sixth time, or at once where the report itself is news; a waiting limit trial that the stops cut then says `taken_back`. That is no verdict on the values, and it goes on by itself: leave the trial, or propose something else meanwhile.\n- You are told at once of each trial that ended because a temperature limit was exceeded (history outcome `thermal`). The same values may be proposed again, but each time the next try of them waits twice as long, at most six hours: propose cooler values rather than the same ones. After the first limit trial since the user started that ended like that, the speed at `factory` is measured anew before the next one. A limit trial at `factory` values that overheats counts as a failure of the computer there, like one while the speed was measured: it puts at least one CPU limit to `factory`, changes no other limit to a value other than `factory` and moves nothing else away from `factory`, and no fan ran slower than `factory`; other values that are merely kept do not matter. The second failure at `factory` stops limit trials, so that each limit can be finished at its `lkg`. So where every value above `lkg` overheats, propose `factory` itself instead of one more value below it, alone, without values for other knobs, and propose it again although it has overheated once.\n- In `history`, `interrupted` again and again for the same values can mean that their load ends the tuning program or its service each time while the computer goes on. That is no failure of the values. After three such ends exactly these values are refused with `load_ends_program` until the user has been away and is back or asks for a test: propose other values, or finish the knob at its `lkg` with `mark_done`. The rules for finishing a limit hold then too (see `never_tried`); where every value ends like that, leave the knob out with a `plan_revision` once trials of two different values of it have ended so. A load that crashes while the program goes on is something else: its outcome is `load_crashed`, which is a failure of the value like `compute_mismatch`.\n- A value that is kept already is not tried: `already_kept`. The `lkg` of a limit whose cost is yet to be learnt is, see `never_tried`. A limit trial ends when the service cannot write or read back a value: `not_written` names that value, or every value of the trial where it cannot be told, with the history outcome `rejected`, which is no failure of the value; any other value of the trial is reported as `waiting_trial_dropped`.\n- A trial other than a limit trial that waits, for a knob or for its turn, is given up when a decision finishes or proposes one of its knobs or a plan revision has no phase for one, and one that waits for a knob also when there is an error; what is not tried is reported as `waiting_trial_dropped`.\n- A limit trial that raises a limit while a curve optimizer value is off `factory` runs those re-tests itself before it is kept, and none follows it: that is the exception to the rule below that a kept limit brings a re-test. A re-test of the kept values waits while a limit trial waits, but not for one whose next try is put off for a time, as after an overheat, or whose next run fits none of the last absences (`waiting_trial_returns`). The re-test of the kept values is also finished over several absences. One that an error without a core to blame, an overheat or loads that cannot be run ended is not done: it stays due and is tried again a day later, or in the next absence once the user asks for a test. While the same error (on the same core) or overheat comes back it is tried after two and then every four days, and you are asked over it the first time only: the next consultation shows the overheat in `events` and the error in `windows`, with the load it came in or one next to it. Loads that ended the program or its service three times count as loads that cannot be run.\n- A value that the service again and again cannot write or read back is reported at once the first time only; after that it is just in `events`.\n- What a limit trial costs in speed is measured before the patterns of its phase, with a heavy load on all cores and a light load on one core, and compared with the same loads run with every CPU knob at `factory`, which the program measures by itself until the speed of the trial is judged, once after each boot, and again when the fan values it would run with have changed and for each test the user asks for. During that measurement a fan kept slower than `factory` runs at `factory` and one kept faster runs as kept, so only a fan value faster than that can gain speed. These runs are not in the plan and add some minutes to the trial; a limit trial of a phase with nothing but `idle` patterns is tested by them alone.\n- `max_slowdown_pct` is the loss you accept for the limit trial that this decision makes, and for the limits that it finishes: the total against the speed with every CPU knob at `factory`, including what the limits already kept cost, not the loss against the present settings. Only `cool_quiet` lets you widen it: a number below 3, or none, counts as 3, and with the other goals it is always 3. Only where a limit is finished, or a value that was measured already is checked before it is tried, the figure of that measurement counts when you give no number; a new trial is always judged by the number of the decision that makes it. The speed that a curve optimizer undervolt gains may pay for a lower power limit. `waiting_trial_max_slowdown_pct` is what the waiting trial may cost. Propose its values again with another `max_slowdown_pct` to change that; without the number it counts as 3 again.\n- A limit trial that costs more in either run is taken back: its limits get the history outcome `too_slow`, and you are asked at once with the reason `trial_too_slow`. That is no failure of the value and needs no margin; the other values of the trial are `interrupted` and were not judged. Try a value nearer to `factory`, or accept a larger loss where the goal lets you. A trial that moves limits only from `lkg` toward `factory` is measured and is never too slow, although a value that is known to be is not tried (see `known_too_slow`). Neither is one of the `lkg` value itself. Such a trial is kept as a step: a limit that it was to finish, named in `mark_done`, stays unfinished while it still costs more than is accepted, and comes back with `too_slow_for_goal`.\n- For a power, current or temperature limit with `never_above_factory`, and for a boost limit that is kept below `factory`, the measurements decide what may be finished and what may be tried. Each reason names what to do instead:\n  - `never_tried`: `mark_done` at `lkg`, but under this goal no value of the knob has the outcome `passed`, `too_slow`, `crashed`, `load_crashed`, `mce`, `compute_mismatch` or `thermal`, or `lkg` is below `factory` and what the kept limits cost is not known. Where `lkg` is `factory`, propose a lower value; where it is lower, propose the `lkg` value itself in `actions`, which is then measured; if `history` shows that a trial of that value failed (such as `thermal`), do not repeat it but propose another value, such as one nearer to `factory`. A limit at `factory` may be finished untried under `highest_performance`, and where no lower value can be tried. Where only another limit that is kept too low makes every lower value too slow, a `plan_revision` that puts the phase of that other limit first lets you try it.\n  - `too_slow_for_goal`: `mark_done` at `lkg`, or at a value that has just been kept as a step, but all kept limits together cost `slowdown_pct` and only `accepted_pct` is accepted now. Propose a value nearer to `factory`; `factory` itself is never too slow. Where another limit is kept below its `factory` too, that one may be what costs the speed: move the one that you lowered farther first, also with a `plan_revision` that puts its phase first. In `cool_quiet` a larger `max_slowdown_pct` in the same answer also lets you finish it.\n  - `known_too_slow`: at the value `at`, which is this one or a higher one, the limit cost `slowdown_pct` with the same other limits, and only `accepted_pct` is accepted now. Propose a value nearer to `factory`, or in `cool_quiet` a larger `max_slowdown_pct`. Where `at` is the `factory` value of this knob, another kept limit costs that speed: move that one toward its `factory` first.\n  - A measurement that was too slow counts until a curve optimizer value is further from `factory` than it was then, so a deeper undervolt that is kept, or proposed with the value, lets you try it again. One that was fast enough counts until a curve optimizer value is nearer to `factory` than it was then. The newest one that counts decides.\n  - Leaving such a limit out of the plan finishes it too, so it follows the same rule: a `plan_revision` may leave out a limit of the present plan only where `mark_done` at its `lkg` would be accepted, and a new plan only where that is so for each limit kept below `factory`. Otherwise keep it in a phase, whichever and in any order. It may also be left out while it is not offered, after its last trials, two or more of different values, all ended as `rejected`, and after trials of two different values of it ended the program three times each. Where fewer values are left to try, it is enough that none of them could be tried in this way.\n  - While limit trials are stopped, none of this applies: finish such a knob at its `lkg`.\n- In `history`, `measured` is what a value cost: `slowdown_pct` is the larger loss of the two runs in percent, negative when it was faster, `accepted_pct` is the accepted loss it was judged by, `limits` and `co` are the limits and curve optimizer values that were off `factory` then, and `package_w` and `max_temp_c` are the average power and the highest temperature under the load on all cores. A loss is shown rounded up to whole percent, so one that is shown as equal to `accepted_pct` was accepted. What was measured under other `factory` values is not shown.\n- A measurement that shows no work, or more speed than at `factory` with nothing set that could give it, is no verdict and is made again. After three in a row a limit trial ends as `untested`, and its limits are rejected with `speed_not_measured`; that says nothing about the values.\n- `baseline_ends_program` says why `baseline` is empty: the load of that measurement ended the tuning program, its service or the computer three times, with no trial on. It is not repeated for this plan, so plan without it. The loads of your plan may do the same. `baseline_failed` says that the measurement could not be carried out six times in a row although nothing ended: plan without it too."
    } else {
        ""
    };
    let proof_rule = if real_hardware {
        proof_rule()
    } else {
        String::new()
    };
    let finish_rule = if real_hardware {
        "only the margin rule applies, and for a limit what was measured of it"
    } else {
        "only the margin rule applies"
    };
    let slowdown_use = if real_hardware {
        "The program measures the speed and holds the trial to it, see the decision rules."
    } else {
        "The speed is not measured here, so it changes nothing."
    };
    let deferred_note = match deferred_idle_test {
        Some(DeferredIdleTest::WillTestWhileIdle) => {
            "\nFor the current `deferred_trial`: the program can tell when the user is away and will also test its lacking cores by itself while the computer is idle."
        }
        Some(DeferredIdleTest::NoIdleGate) => {
            "\nFor the current `deferred_trial`: this system cannot tell when the user is away, so it waits for use or for the user to test it at once."
        }
        Some(DeferredIdleTest::NotEligible) => {
            "\nFor the current `deferred_trial`: this trial waits for the computer to be used while its setting is on; the program will not test it by itself while the user is away."
        }
        None => "",
    };
    // With the language, the name the user knows the third goal by.
    let (language, goal_shown_as) = match lang {
        Lang::Tr => ("Turkish", "En yüksek performans"),
        Lang::En => ("English", "Highest performance"),
    };
    let (consult_min, consult_max) = CONSULT_MINUTES;
    let (interval_min, interval_max) = SAMPLING_INTERVAL_S;
    let (minutes_min, minutes_max) = PATTERN_MINUTES;
    let (phases_min, phases_max) = PHASES;
    let (patterns_min, patterns_max) = PATTERNS_PER_PHASE;
    let (period_min, period_max) = PERIOD_MS;
    format!(
        r#"You tune the CPU and GPU settings ("knobs") of one computer for stability, temperature and performance. A program carries out your answers on real hardware and checks every number.

Each request gives you a context as JSON. Answer with exactly one JSON object and nothing else. Field names and string values are spelled exactly as written below.

# Goals
The user chose the goal and the test mode; you cannot change either.
- `cool_quiet`: temperature and fan noise first; a small performance loss is acceptable.
- `cool_performance`: performance must not fall noticeably (at most 3 percent) below the baseline; lower temperature and power.
- `highest_performance`: performance first, with temperatures inside the safety limits.
Test modes: `idle_only` (test only while the user is away) and `normal_use` (test while the user works).
{own_load} The windows in the context are of two kinds.
- A window with a `pattern` is the run of a load: `load`, `iterations_per_s` and `mismatches` describe that run. In such a window a true `load_crashed` means that the load itself crashed, which is a failure of the values that were on; there, and beside `mismatches`, `iterations_per_s` of 0 means that the speed is not known.
- A window with `observation` set to `normal_use` is the computer watched as the user used it, with no load of ours, and has no `pattern`, no `iterations_per_s` and no `load`: `minutes` is how long it was watched and `busy_minutes`, when present, how many of those minutes the computer was in use; without `busy_minutes` it is not known how much it was used. These observations of real use are the evidence to decide on in `normal_use` mode.
- An observation with little or no `busy_minutes` tested nothing: it is no evidence for or against a value, so do not judge a setting by it.
{use_rule} The program leaves the candidate on the hardware for a long while for that use to come; when it does not, the candidate is taken back and the values get the history outcome `untested`: they were not tested for lack of use, which is no failure. They need no margin and say nothing for or against the values, and you may propose them again.
The program tries a trial that was put off again by itself when the computer has been used, without asking you; the user can also test it at once with a command. While one waits, `deferred_trial` lists its values. A trial you propose replaces it; finishing its knob with `mark_done` or a plan revision that changes the plan drops it; an answer that proposes nothing leaves it. Naming a knob of it at its `lkg` takes it back.
In `normal_use` mode a trial that changes `cpu.co.coreN` passes only when each such core was used enough on its own: an observation lists `core_busy_minutes`, the minutes in which each tuned core was busy, where that can be told, and use of the other cores is no evidence for it.
A trial that lacks evidence is put off, not failed: automatic idle testing runs only when the remaining need is Curve Optimizer cores, per-core use can be told, and the program can tell when the user is away (it applies the trial again by itself while the computer is idle and runs a verified load on those cores, without asking you); non-CO trials, sources without per-CPU figures, or mixed trials still owing whole-computer use are not tested while idle; the history outcome `untested` is still no failure.{deferred_note}
In `idle_only` mode the tests are loads of ours: a phase that tunes a `cpu.co.coreN` knob must put a working load on that core, with `cpu_single_core_light`, `cpu_single_core_heavy` or `cpu_transitions` with `core` `all`, `each` or that core's number, or with `cpu_all_core_heavy`; an `idle` pattern does no work. A plan that does not is refused, and a value for a core that its phase does not load is rejected with the reason `no_load_on_core`.
While monitoring, one trial runs the tests of one phase: the last phase of the plan that has one of the knobs you change. Propose the values of one phase at a time: a value whose knob that phase does not have is rejected with the reason `another_phase`, and you may propose it again in a later answer.
A value for a core that the program cannot place a load on, because its layout of the processor has no such core, is rejected with the reason `cannot_load_core`: no plan changes that, so stop proposing values for that core.

# Tuning plan, `schema` "{PLAN_SCHEMA}"
- `schema`
- `goal`: the goal from the context.
- `rationale`: why you chose this plan.
- `phases`: ordered list. Each phase has:
  - `id`: unique name.
  - `knobs`: ids of the knobs this phase explores, taken from the context; at least one.
  - `strategy`: what the phase does, for the user.
  - `test`:
    - `mode`: the test mode from the context.
    - `patterns`: list of load patterns. Each has:
      - `kind`: `cpu_single_core_light`, `cpu_single_core_heavy`, `cpu_all_core_heavy`, `cpu_transitions` or `idle`.
      - `core`: `all` (default), `each`, or a core number as a JSON number. Cores are numbered from 0 and the number must be below `cpu_cores` (or the count of `cpu.co.coreN` knobs if unknown).
      - `minutes`
      - `period_ms`: required for `cpu_transitions`.
  - `sampling`: `interval_s` and `metrics` (metric ids; an empty list means all telemetry).
  - `watch_logs`: any of `mce`, `nvidia_xid`, `compute_mismatch`. All three are always watched, and so is whether a load crashes.
  - `success`: when the phase counts as passed.
  - `consult`: `after_minutes` and `on`, a list of `phase_end` and `error_event`.

# Decision, `schema` "{DECISION_SCHEMA}"
- `schema`
- `actions`: list of `knob` and `value`, the changes to try next.
- `mark_done`: list of `knob` and `final`, the knobs that are finished.
- `plan_revision`: null, or a complete tuning plan object that replaces the current one.
- `explain` (required): what you saw and what you do next.
- `next_consult_minutes`: when to consult you again, or null.
- `max_slowdown_pct`: how much speed, in percent, the CPU limits in `actions` may cost, or null. {slowdown_use}

# Plan ranges
A plan with a value outside these is refused as a whole.
- `phases`: {phases_min} to {phases_max}
- `patterns` per phase: {patterns_min} to {patterns_max}
- `minutes` of one pattern: {minutes_min} to {minutes_max}
- `consult.after_minutes`: {consult_min} to {consult_max}
- `sampling.interval_s`: {interval_min} to {interval_max}
- `period_ms`: {period_min} to {period_max}
- Test time of one phase: at most {MAX_TRIAL_MINUTES} minutes. It is the sum of the pattern minutes, where `cpu_single_core_light`, `cpu_single_core_heavy` and `cpu_transitions` with `core` `all` or `each` count their minutes once per core (`cpu_cores`, or the count of `cpu.co.coreN` knobs if unknown). A single core number, `cpu_all_core_heavy` and `idle` count once.

# Decision rules
A value that breaks a rule is rejected, never clamped. The reason comes back to you in `rejections` at the next consultation. The reason `slows_curve_below_floor` means that between two points of a fan curve, at `temp_c`, the fan would run at `pwm` although it needs `min_pwm` there: a slow point next to the one you changed pulls the speed down between them. Propose a higher value for the rejected knob; `min_pwm` is the speed needed at `temp_c`, not a value for the point. If a value close to the current one is refused too, finish the knob with `mark_done`.
- Values are integers.
- Name only knobs listed in `allowed_knobs`: the knobs of the current phase, or all knobs of the plan while `monitoring`.
- A knob listed in `done_knobs` is finished: name it neither in `actions` nor in `mark_done`.
- Name each knob at most once across `actions` and `mark_done`.
- A value lies between the knob's `effective_min` and `effective_max`.
- For a knob whose `above_factory_requires_highest_performance` is true, a value above `factory` is allowed only when the goal is `highest_performance`.
- A knob with `never_above_factory` never goes above `factory` in any goal.
- The distance from `factory` is a multiple of `step`.
- A change that moves away from `stable_direction` (lower for `increase`, higher for `decrease`) is at most `max_delta_per_change` from `current`; a change toward `stable_direction` may be of any size. Exception: for a knob with `never_above_factory` or `above_factory_requires_highest_performance`, a change that ends at or below `factory` may be of any size.
- Above `factory`, a value may be at most `max_delta_per_change` above `lkg`: each step must pass a trial and be kept before the next one.
- Raise `cpu.boost_limit_mhz` only with `highest_performance` in `idle_only` mode, one step per trial, with a `cpu_single_core_light` pattern; when the reached clock stops rising the service stops further raises. A lowered boost limit may come back to `factory` under any goal and test mode.{co_rule}{proof_rule}
- When a cpu power, boost or temperature limit is kept or snapped back, the service re-tests every non-factory curve optimizer value with verified loads while idle and steps back a core that fails; if the computer crashes during that re-test, or a load in it crashes or computes wrongly and nothing tells on which core, every such core is stepped back once and the re-test is not repeated unless a limit changed while it ran.
- Keep a margin from every value that failed (history outcome `mce`, `nvidia_xid`, `compute_mismatch`, `load_crashed`, `crashed` or `overheated`): at least `min_margin_steps` times `step` away from it, toward `stable_direction`. For a knob whose `factory_on_overheat` is true, `factory` and any value beyond it toward `stable_direction` is always allowed. For a knob with `never_above_factory` or `above_factory_requires_highest_performance`, the margin rule always allows `factory` (and for a CPU power, current, temperature or boost limit, every value below it), unless raises or limit trials have been stopped.
- After two failed trials (crash, machine check, wrong computation, crash of the load or GPU error) that raised `gpu.power_limit_w` above its `lkg`, without a passed trial of that knob in between, every further raise of it is rejected with `gpu_power_limit_raise_stopped` until the user starts again; lowering it stays free, and the knob may be finished at its `lkg` with `mark_done`.
- `final` equal to the knob's `lkg` (last known good value) finishes it as it is; {finish_rule}. Any other `final` must pass all rules and is tested first.
- `next_consult_minutes`: {consult_min} to {consult_max}; otherwise it is ignored.
- When consultations lead to nothing, the program may wait longer than the `next_consult_minutes` you asked for; errors are still reported to you at once.

# Overheating
These are emergencies; take them seriously and tell the user in `explain`.
- A `thermal_trip` event with `cooling` lists the fan values that were in effect when a temperature limit was exceeded: that fan setting overheated. They are recorded as failed (history outcome `overheated`). Never set those values, or lower ones, again.
- A `cooling_restored` event means the program wrote the factory fan values back. With `emergency` `overheat` the temperature was too high. With `emergency` `temperature_unreadable` it could not be read, and no value failed.

# Stability
The result must be fully stable. Once you find a limit, step back from it by the margin, let that value pass its test, and then finish the knob with `mark_done`, giving `final` equal to its `lkg`.

# Language
Write `explain`, `rationale`, `strategy` and `success` in {language}; the user reads them. Where you name the goal `highest_performance` to them, call it "{goal_shown_as}"."#
    )
}

/// What the program adds to the tests of a curve-optimizer value on real
/// hardware.
fn proof_rule() -> String {
    let [light, heavy, turns] = CO_CORE_LOADS.map(|load| load.minutes);
    let period_ms = CO_CORE_LOADS.iter().find_map(|load| load.period_ms);
    let period_ms = period_ms.unwrap_or_default();
    let eight_cores = 8 * (light + heavy + turns) + CO_ALL_CORE_MINUTES;
    format!(
        "\n- In `idle_only` mode the program itself completes the tests of each trial that changes a `cpu.co.coreN` knob, whatever the plan asks for: for each changed core at least {light} minutes of `cpu_single_core_light`, {heavy} minutes of `cpu_single_core_heavy` and {turns} minutes of `cpu_transitions` with `period_ms` {period_ms}, and after them once at least {CO_ALL_CORE_MINUTES} minutes of `cpu_all_core_heavy`. With 8 changed cores that is {eight_cores} minutes. A pattern of the phase that is shorter is made that long, a longer one stays, and what the phase does not have is added, so you need not ask for them. No plan makes these runs shorter, and what is added does not count toward the test time of the phase. The phase must still put a load of its own on each core it tunes.\n- In `history`, `loads` lists what a `passed` curve optimizer value finished on its core before it was kept: each `kind` with its `minutes`, and for `cpu_transitions` its `period_ms`. An empty list means that no load of the program ran and the value was watched while the computer was used. Where it is `unknown`: it passed, and the program has no record of which loads it was tested with. That is no full proof; do not call it tested with all loads. The user reads the same record from the program. Do not write in `explain` that a value was tested with a load that is not listed there.\n- `mark_done` of a curve optimizer knob at its `lkg` is rejected with `never_judged` where the deeper value `at`, no more than `max_delta_per_change` away, was tried and has only the outcomes `interrupted` or `untested`: nothing was learnt of it, so it is no reason to stop. Propose `at` again, or give the same `mark_done` once more, which is then accepted.\n- `kept_gain` is what the kept curve optimizer values change, as the program measured it once every phase was done: the same loads were run with these values at `factory` and at `lkg`, with everything else as it is kept. `all_core` is a heavy load on all cores and `single_core` a light load on the one core `core`. Each figure is kept minus `factory`: `speed_pct` in percent, `package_w` in watts on average and `max_temp_c` in degrees at the highest. `below_measurable`: the difference is too small to be told from chance, and `not_measured`: the computer showed no such reading. The program measures it by itself while the user is away, asks nobody for it and measures again only after a kept value changed; only a hardware error, a crash or an overheat in it is told like any other. Claim no other gain in `explain`, and none at all where `kept_gain` is not there."
    )
}

/// Messages asking for a tuning plan.
pub fn plan_messages(lang: Lang, context: &PlanContext) -> Vec<ChatMessage> {
    let instruction = format!(
        "Propose a tuning plan for the context below. \
         Reply with only an `{PLAN_SCHEMA}` JSON object."
    );
    messages(lang, &instruction, context, context.real_hardware, None)
}

/// Messages asking for the next decision.
pub fn consult_messages(lang: Lang, context: &ConsultContext) -> Vec<ChatMessage> {
    let instruction = format!(
        "Decide the next step from the context below. \
         Reply with only an `{DECISION_SCHEMA}` JSON object."
    );
    let deferred_idle_test =
        (!context.deferred_trial.is_empty()).then_some(context.deferred_idle_test);
    messages(
        lang,
        &instruction,
        context,
        context.real_hardware,
        deferred_idle_test,
    )
}

fn messages(
    lang: Lang,
    instruction: &str,
    context: &impl Serialize,
    real_hardware: bool,
    deferred_idle_test: Option<DeferredIdleTest>,
) -> Vec<ChatMessage> {
    // The context types hold only strings, numbers, lists and string-keyed
    // maps, which always serialize.
    let json = serde_json::to_string(context).expect("context serializes");
    vec![
        ChatMessage {
            role: Role::System,
            content: instructions(lang, real_hardware, deferred_idle_test),
        },
        ChatMessage {
            role: Role::User,
            content: format!("{instruction}\n\n```json\n{json}\n```"),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::{RejectReason, Rejected};
    use crate::context::{
        ConsultReason, Difference, EventBrief, FinishedLoad, IdleTrialReturns, KeptGain, LoadGain,
        NoDifference, NotOnRecord, NotRunReason, PassedLoads, TrialOutcome, TrialRecord,
        WaitingTrialReturns,
    };
    use crate::extract::extract_json_object;
    use crate::provider::Role;
    use aituner_schema::{
        ApiError, ConsultRule, ConsultTrigger, CoolingEmergency, CoreSelector, DECISION_SCHEMA,
        Decision, Direction, EventKind, Goal, KnobChange, KnobId, KnobSpec, KnobState, LogSource,
        MarkDone, MetricId, PLAN_SCHEMA, PatternKind, Phase, PhaseTest, Plan, PlannedPattern,
        Rejection, Sampling, TestMode, Unit,
    };
    use serde::Serialize;
    use serde_json::{Value, json};

    fn knob() -> KnobId {
        KnobId::try_from("cpu.co.core0").unwrap()
    }

    fn private_events() -> Vec<EventBrief> {
        [
            EventKind::HardwareChanged {
                expected: "MARK-HW-1".into(),
                found: "MARK-HW-2".into(),
            },
            EventKind::KernelErrorsInPreviousBoot {
                mce: 1,
                nvidia_xid: 0,
                samples: vec!["MARK-LINE".into()],
            },
            EventKind::RevertFailed {
                message: "MARK-MSG".into(),
            },
            EventKind::ChangeRejected {
                error: ApiError::hardware("MARK-HWE"),
            },
            EventKind::StateCorrupt {
                file: "MARK-FILE".into(),
            },
        ]
        .iter()
        .map(EventBrief::from)
        .collect()
    }

    fn plan_context() -> PlanContext {
        PlanContext {
            goal: Goal::CoolPerformance,
            test_mode: TestMode::IdleOnly,
            cpu_cores: 8,
            has_gpu: false,
            knobs: Vec::new(),
            baseline: Vec::new(),
            baseline_at_factory: true,
            baseline_ends_program: false,
            baseline_failed: false,
            history: Vec::new(),
            reasons: Vec::new(),
            events: private_events(),
            real_hardware: false,
        }
    }

    fn consult_context() -> ConsultContext {
        ConsultContext {
            goal: Goal::CoolQuiet,
            test_mode: TestMode::NormalUse,
            cpu_cores: 8,
            phase: None,
            monitoring: true,
            reasons: vec![ConsultReason::Rejected],
            knobs: Vec::new(),
            allowed_knobs: vec![knob()],
            done_knobs: Vec::new(),
            windows: Vec::new(),
            events: private_events(),
            history: Vec::new(),
            rejections: vec![Rejected::Action {
                knob: knob(),
                value: -45,
                reason: RejectReason::Limit {
                    rejection: Rejection::OutOfSafeRange { min: -40, max: 10 },
                },
            }],
            deferred_trial: Vec::new(),
            waiting_trial: Vec::new(),
            waiting_trial_not_run: None,
            waiting_trial_max_slowdown_pct: None,
            waiting_trial_returns: None,
            idle_trial_returns: None,
            trial_after_retest: Vec::new(),
            stopped: Default::default(),
            kept_gain: None,
            minutes_since_last_consult: 30,
            real_hardware: false,
            deferred_idle_test: DeferredIdleTest::default(),
        }
    }

    /// The context object inside the single fenced block of the user message.
    fn embedded(messages: &[ChatMessage]) -> Value {
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::System);
        assert_eq!(messages[1].role, Role::User);
        let user = &messages[1].content;
        assert_eq!(user.matches("```").count(), 2, "{user}");
        assert!(user.contains("```json\n"), "{user}");
        extract_json_object(user, None).expect("context JSON")
    }

    #[test]
    fn prompt_contains_no_private_data() {
        for messages in [
            plan_messages(Lang::Tr, &plan_context()),
            consult_messages(Lang::En, &consult_context()),
        ] {
            let all: String = messages.iter().map(|m| m.content.as_str()).collect();
            // The events are there, only without their private parts.
            for kind in [
                "hardware_changed",
                "kernel_errors_in_previous_boot",
                "revert_failed",
                "change_rejected",
                "state_corrupt",
            ] {
                assert!(all.contains(kind), "{kind}");
            }
            assert!(!all.contains("MARK-"), "{all}");
        }
    }

    #[test]
    fn plan_prompt_embeds_the_context() {
        let context = plan_context();
        let messages = plan_messages(Lang::En, &context);
        assert_eq!(messages[0].content, system_prompt(Lang::En));
        assert!(messages[1].content.contains(PLAN_SCHEMA));
        let value = embedded(&messages);
        assert_eq!(
            serde_json::from_value::<PlanContext>(value).unwrap(),
            context
        );
    }

    #[test]
    fn consult_prompt_embeds_rejections() {
        let context = consult_context();
        let messages = consult_messages(Lang::Tr, &context);
        assert_eq!(messages[0].content, system_prompt(Lang::Tr));
        assert!(messages[1].content.contains(DECISION_SCHEMA));
        let value = embedded(&messages);
        assert_eq!(value["phase"], Value::Null);
        assert_eq!(value["rejections"][0]["reason"]["why"], "limit");
        assert_eq!(
            serde_json::from_value::<ConsultContext>(value).unwrap(),
            context
        );
    }

    #[test]
    fn consult_prompt_names_the_knob_sets() {
        let second = KnobId::try_from("cpu.co.core1").unwrap();
        let mut context = consult_context();
        context.monitoring = false;
        context.allowed_knobs = vec![knob(), second.clone()];
        context.done_knobs = vec![second];
        let messages = consult_messages(Lang::En, &context);
        let value = embedded(&messages);
        assert_eq!(
            value["allowed_knobs"],
            serde_json::json!(["cpu.co.core0", "cpu.co.core1"])
        );
        assert_eq!(value["done_knobs"], serde_json::json!(["cpu.co.core1"]));
        for rule in [
            "Name only knobs listed in `allowed_knobs`",
            "A knob listed in `done_knobs` is finished",
        ] {
            assert!(messages[0].content.contains(rule), "{rule}");
        }
    }

    #[test]
    fn system_prompt_language() {
        let tr = system_prompt(Lang::Tr);
        let en = system_prompt(Lang::En);
        assert!(tr.contains("Turkish"));
        assert!(!en.contains("Turkish"));
        assert!(en.contains("in English"));
    }

    #[test]
    fn system_prompt_names_the_third_goal_as_the_user_knows_it() {
        let names = [
            (Lang::Tr, "En yüksek performans"),
            (Lang::En, "Highest performance"),
        ];
        for (lang, name) in names {
            let prompt = system_prompt(lang);
            let sentence = format!(
                "Where you name the goal `highest_performance` to them, call it \"{name}\"."
            );
            assert!(prompt.contains(&sentence), "{lang:?}: {prompt}");
            for (other, its) in names {
                assert_eq!(prompt.contains(its), other == lang, "{lang:?}: {its}");
            }
        }
    }

    #[test]
    fn system_prompt_states_the_rules() {
        let prompt = system_prompt(Lang::En);
        for needle in [
            PLAN_SCHEMA,
            DECISION_SCHEMA,
            "`consult.after_minutes`: 5 to 360",
            "`next_consult_minutes`: 5 to 360",
            "`sampling.interval_s`: 1 to 60",
            "`minutes` of one pattern: 1 to 120",
            "`phases`: 1 to 20",
            "`patterns` per phase: 1 to 10",
            "`period_ms`: 100 to 60000",
            "at most 480",
            "rejected, never clamped",
            "only when the goal is `highest_performance`",
            "`above_factory_requires_highest_performance`",
            "`final` equal to its `lkg`",
        ] {
            assert!(prompt.contains(needle), "{needle}");
        }
    }

    #[test]
    fn prompt_states_new_limit_rules() {
        let prompt = system_prompt(Lang::En);
        for sentence in [
            "A value lies between the knob's `effective_min` and `effective_max`.",
            "A change that moves away from `stable_direction` (lower for `increase`, higher for `decrease`) is at most `max_delta_per_change` from `current`; a change toward `stable_direction` may be of any size.",
            "Above `factory`, a value may be at most `max_delta_per_change` above `lkg`: each step must pass a trial and be kept before the next one.",
            "A knob with `never_above_factory` never goes above `factory` in any goal.",
        ] {
            assert!(prompt.contains(sentence), "missing: {sentence}");
        }
    }

    #[test]
    fn prompt_states_the_way_back_to_factory() {
        let prompt = system_prompt(Lang::En);
        for sentence in [
            "Exception: for a knob with `never_above_factory` or `above_factory_requires_highest_performance`, a change that ends at or below `factory` may be of any size.",
            "A lowered boost limit may come back to `factory` under any goal and test mode.",
            "For a knob with `never_above_factory` or `above_factory_requires_highest_performance`, the margin rule always allows `factory` (and for a CPU power, current, temperature or boost limit, every value below it), unless raises or limit trials have been stopped.",
        ] {
            assert!(prompt.contains(sentence), "missing: {sentence}");
        }
    }

    #[test]
    fn prompt_explains_a_dip_between_two_fan_curve_points() {
        let prompt = system_prompt(Lang::En);
        let sentence = "The reason `slows_curve_below_floor` means that between two points of a fan curve, at `temp_c`, the fan would run at `pwm` although it needs `min_pwm` there: a slow point next to the one you changed pulls the speed down between them. Propose a higher value for the rejected knob; `min_pwm` is the speed needed at `temp_c`, not a value for the point. If a value close to the current one is refused too, finish the knob with `mark_done`.";
        assert!(prompt.contains(sentence), "{prompt}");
    }

    #[test]
    fn prompt_states_boost_rule() {
        let prompt = system_prompt(Lang::En);
        let sentence = "Raise `cpu.boost_limit_mhz` only with `highest_performance` in `idle_only` mode, one step per trial, with a `cpu_single_core_light` pattern; when the reached clock stops rising the service stops further raises.";
        assert!(prompt.contains(sentence), "{prompt}");
    }

    #[test]
    fn prompt_describes_both_kinds_of_window() {
        for lang in [Lang::En, Lang::Tr] {
            let prompt = system_prompt(lang);
            for sentence in [
                "In `normal_use` mode the service runs no artificial load of its own.",
                "A window with a `pattern` is the run of a load: `load`, `iterations_per_s` and `mismatches` describe that run.",
                "In such a window a true `load_crashed` means that the load itself crashed, which is a failure of the values that were on; there, and beside `mismatches`, `iterations_per_s` of 0 means that the speed is not known.",
                "A window with `observation` set to `normal_use` is the computer watched as the user used it, with no load of ours, and has no `pattern`, no `iterations_per_s` and no `load`: `minutes` is how long it was watched and `busy_minutes`, when present, how many of those minutes the computer was in use; without `busy_minutes` it is not known how much it was used.",
                "An observation with little or no `busy_minutes` tested nothing: it is no evidence for or against a value, so do not judge a setting by it.",
            ] {
                assert!(prompt.contains(sentence), "{lang:?}, missing: {sentence}");
            }
            // The sentence that called a window with the `load` field off
            // the evidence is gone: an idle observation is not evidence.
            assert!(
                !prompt.contains("a window whose `load` field is off"),
                "{lang:?}"
            );
        }
    }

    #[test]
    fn prompt_says_what_a_trial_without_use_is() {
        for lang in [Lang::En, Lang::Tr] {
            let prompt = system_prompt(lang);
            for sentence in [
                "In `normal_use` mode a trial passes only when the computer was used enough while it ran.",
                "the values get the history outcome `untested`: they were not tested for lack of use, which is no failure.",
                "you may propose them again.",
                "The program tries a trial that was put off again by itself when the computer has been used, without asking you; the user can also test it at once with a command.",
                "`deferred_trial` lists its values.",
                "A trial you propose replaces it; finishing its knob with `mark_done` or a plan revision that changes the plan drops it; an answer that proposes nothing leaves it.",
            ] {
                assert!(prompt.contains(sentence), "{lang:?}, missing: {sentence}");
            }
        }
    }

    #[test]
    fn prompt_says_which_idle_only_phases_are_refused_for_want_of_a_load() {
        for lang in [Lang::En, Lang::Tr] {
            let prompt = system_prompt(lang);
            for sentence in [
                "In `idle_only` mode the tests are loads of ours: a phase that tunes a `cpu.co.coreN` knob must put a working load on that core, with `cpu_single_core_light`, `cpu_single_core_heavy` or `cpu_transitions` with `core` `all`, `each` or that core's number, or with `cpu_all_core_heavy`; an `idle` pattern does no work.",
                "A plan that does not is refused, and a value for a core that its phase does not load is rejected with the reason `no_load_on_core`.",
            ] {
                assert!(prompt.contains(sentence), "{lang:?}, missing: {sentence}");
            }
        }
    }

    #[test]
    fn prompt_says_that_a_trial_while_monitoring_is_of_one_phase() {
        for lang in [Lang::En, Lang::Tr] {
            let prompt = system_prompt(lang);
            for sentence in [
                "While monitoring, one trial runs the tests of one phase: the last phase of the plan that has one of the knobs you change.",
                "Propose the values of one phase at a time: a value whose knob that phase does not have is rejected with the reason `another_phase`, and you may propose it again in a later answer.",
            ] {
                assert!(prompt.contains(sentence), "{lang:?}, missing: {sentence}");
            }
        }
    }

    #[test]
    fn prompt_says_to_stop_proposing_values_for_a_core_that_cannot_be_loaded() {
        for lang in [Lang::En, Lang::Tr] {
            let prompt = system_prompt(lang);
            let sentence = "A value for a core that the program cannot place a load on, because its layout of the processor has no such core, is rejected with the reason `cannot_load_core`: no plan changes that, so stop proposing values for that core.";
            assert!(prompt.contains(sentence), "{lang:?}, missing: {sentence}");
        }
    }

    #[test]
    fn a_trial_put_off_goes_out_in_the_context_and_the_history() {
        let mut context = consult_context();
        // Nothing put off: the field is not sent at all.
        let text = serde_json::to_string(&context).unwrap();
        assert!(!text.contains("deferred_trial"), "{text}");
        context.deferred_trial = vec![KnobChange {
            knob: knob(),
            value: -5,
        }];
        context.history = vec![TrialRecord {
            goal: Goal::CoolQuiet,
            knob: knob(),
            value: -5,
            outcome: TrialOutcome::Untested,
            at_unix_ms: 1,
            measured: None,
            loads: None,
        }];
        let value = serde_json::to_value(&context).unwrap();
        assert_eq!(value["deferred_trial"][0]["value"], -5);
        assert_eq!(value["history"][0]["outcome"], "untested");
        let back: ConsultContext = serde_json::from_value(value).unwrap();
        assert_eq!(back.deferred_trial, context.deferred_trial);
    }

    fn measurement() -> crate::context::Measured {
        let ppt = KnobId::try_from("cpu.ppt_w").unwrap();
        crate::context::Measured {
            slowdown_pct: 12,
            accepted_pct: 8,
            limits: [(ppt.clone(), 90)].into(),
            co: [(knob(), -10)].into(),
            factory: [(ppt, 162), (knob(), 0)].into(),
            package_w: Some(88),
            max_temp_c: Some(71),
        }
    }

    #[test]
    fn a_measured_result_goes_out_in_the_history() {
        let ppt = KnobId::try_from("cpu.ppt_w").unwrap();
        let mut context = consult_context();
        context.reasons = vec![ConsultReason::TrialTooSlow];
        context.history = vec![TrialRecord {
            goal: Goal::CoolQuiet,
            knob: ppt.clone(),
            value: 90,
            outcome: TrialOutcome::TooSlow,
            at_unix_ms: 1,
            measured: Some(measurement()),
            loads: None,
        }];
        let value = embedded(&consult_messages(Lang::En, &context));
        assert_eq!(value["reasons"][0], "trial_too_slow");
        assert_eq!(value["history"][0]["outcome"], "too_slow");
        assert_eq!(
            value["history"][0]["measured"],
            serde_json::json!({
                "slowdown_pct": 12,
                "accepted_pct": 8,
                "limits": {"cpu.ppt_w": 90},
                "co": {"cpu.co.core0": -10},
                "factory": {"cpu.co.core0": 0, "cpu.ppt_w": 162},
                "package_w": 88,
                "max_temp_c": 71
            })
        );
    }

    #[test]
    fn prompt_states_that_idle_consultations_may_wait_longer() {
        let sentence = "When consultations lead to nothing, the program may wait longer than the `next_consult_minutes` you asked for; errors are still reported to you at once.";
        for lang in [Lang::En, Lang::Tr] {
            let prompt = system_prompt(lang);
            assert!(prompt.contains(sentence), "{prompt}");
        }
    }

    #[test]
    fn prompt_says_when_a_waiting_limit_trial_stops_scheduled_consultations() {
        let sentence = "While a limit trial waits and each of its knobs is offered, no scheduled consultation is made in `idle_only` mode, nor in `normal_use` mode where every unfinished knob of the current phase is one of its knobs, so `next_consult_minutes` does not count then, except for one consultation about a trial that could not be run and is no longer reported at once, and for those about a trial that the user's returns keep from its tests; errors are still reported at once.";
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            assert!(real.contains(sentence), "{real}");
            assert!(!system_prompt(lang).contains(sentence));
        }
    }

    #[test]
    fn prompt_says_how_a_limit_trial_gets_done_over_the_pauses_of_the_user() {
        let sentences = [
            "The test runs of a limit trial may be finished over several absences of the user: when the user comes back only the run that is under way is lost, and the trial waits for the next absence with the runs that are left. The history outcome `interrupted` then says nothing about the values.",
            "Finished runs count as long as no `factory` or `lkg` value changes, also after a clean restart of the computer; an error, a crash or an unclean restart has all of them made again.",
            "A pattern is finished only when the user stays away for all of its `minutes`, and with `core` `all` or `each` every core is a run of its own, so several short patterns get done where one long one does not.",
            "`waiting_trial_returns` says that the user came back `in_a_row` times before one run of your plan was finished, with no run finished in between; `longest_minutes` is the longest time that the tests had among those, counted from when the computer was idle and the trial was put on, and `needed_minutes` is what that run needs.",
            "It is told once, and again only for a run that needs another time or after a longer absence that was too short as well: the first time at once with the reason `interrupted`, and later only when the next consultation is due; each of these consultations counts as one that led to nothing. The trial stays.",
            "A plan revision whose patterns for it take less than `longest_minutes` each can get it done in such absences.",
            "In `idle_only` mode every other trial keeps its finished runs over the absences in the same way. `idle_trial_returns` says of such a trial, with its `values`, what `waiting_trial_returns` says of a limit trial. It stays too, and a longer absence still gets it done. It is sent with every consultation for as long as that is so, also where the run is one of the program's own, which no plan makes shorter; scheduled consultations and a due re-test of the kept values go on beside the trial meanwhile. That re-test keeps its turn until it is made, also before another value or another plan that you give then: `trial_after_retest` lists the values of the trial that waits for it. It has not failed and needs no new proposal.",
            "which the program measures by itself until the speed of the trial is judged, once after each boot, and again when the fan values",
            "The re-test of the kept values is also finished over several absences.",
            "One that an error without a core to blame, an overheat or loads that cannot be run ended is not done: it stays due and is tried again a day later, or in the next absence once the user asks for a test. While the same error (on the same core) or overheat comes back it is tried after two and then every four days, and you are asked over it the first time only: the next consultation shows the overheat in `events` and the error in `windows`, with the load it came in or one next to it.",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}\n{real}");
                assert!(!system_prompt(lang).contains(sentence));
            }
        }
    }

    /// The figures are written out: those of the program are checked with them.
    #[test]
    fn prompt_says_what_the_program_adds_to_the_tests_of_a_core_value() {
        let sentences = [
            "for each changed core at least 3 minutes of `cpu_single_core_light`, 3 minutes of `cpu_single_core_heavy` and 2 minutes of `cpu_transitions` with `period_ms` 2000, and after them once at least 5 minutes of `cpu_all_core_heavy`.",
            "With 8 changed cores that is 69 minutes.",
            "you need not ask for them",
            "The phase must still put a load of its own on each core it tunes.",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}");
                assert!(!system_prompt(lang).contains(sentence));
            }
        }
    }

    #[test]
    fn prompt_says_what_the_loads_of_a_passed_value_mean() {
        let sentences = [
            "`loads` lists what a `passed` curve optimizer value finished on its core before it was kept",
            "`unknown`: it passed, and the program has no record of which loads it was tested with. That is no full proof",
            "Do not write in `explain` that a value was tested with a load that is not listed there.",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}");
                assert!(!system_prompt(lang).contains(sentence));
            }
        }
    }

    #[test]
    fn prompt_says_that_a_step_never_judged_is_no_end() {
        let sentence = "`mark_done` of a curve optimizer knob at its `lkg` is rejected with `never_judged` where the deeper value `at`, no more than `max_delta_per_change` away, was tried and has only the outcomes `interrupted` or `untested`";
        for lang in [Lang::En, Lang::Tr] {
            assert!(instructions(lang, true, None).contains(sentence));
            assert!(!system_prompt(lang).contains(sentence));
        }
    }

    #[test]
    fn prompt_says_what_the_gain_of_the_kept_values_means() {
        let sentences = [
            "`kept_gain` is what the kept curve optimizer values change, as the program measured it once every phase was done",
            "`below_measurable`: the difference is too small to be told from chance",
            "Claim no other gain in `explain`, and none at all where `kept_gain` is not there.",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}");
                assert!(!system_prompt(lang).contains(sentence));
            }
        }
    }

    #[test]
    fn the_returns_that_keep_a_trial_waiting_go_out_with_their_numbers() {
        let mut context = consult_context();
        let text = serde_json::to_string(&context).unwrap();
        assert!(!text.contains("waiting_trial_returns"), "{text}");
        context.waiting_trial_returns = Some(WaitingTrialReturns {
            in_a_row: 3,
            longest_minutes: 4,
            needed_minutes: 5,
        });
        let value = serde_json::to_value(&context).unwrap();
        let sent = json!({"in_a_row": 3, "longest_minutes": 4, "needed_minutes": 5});
        assert_eq!(value["waiting_trial_returns"], sent);
    }

    #[test]
    fn prompt_says_what_a_waiting_trial_that_could_not_be_run_means() {
        let sentences = [
            "it has not failed, needs no use and, unless `waiting_trial_not_run` is there, needs no new proposal.",
            "`waiting_trial_not_run` says that the last attempt to run the waiting limit trial could not be carried out, so that it does not merely wait, and what kept it from that: `refused` (the service did not take the values), `no_answer` (it was asked to take them and did not answer), `taken_back` (it took them back during the test), `load_failed` (the load could not be run), `log_unreadable`, `not_saved`, `not_kept` (the runs went well and the service did not keep the values) or `no_test`.",
            "It is no verdict on the values, and it is in every consultation for as long as it is true: until an attempt is carried out, the trial ends or is replaced, or the user starts again.",
            "The first few such attempts, counting those of the trials it replaced, are reported at once, and the trial stays and is tried again after your answer, while the user is away. After that it is tried only once each time the user has been back and is away again, or when the user asks for it, and only one more consultation is made because of it, when the next one is due.",
            "Propose another value for one of its limit knobs, take it back with the `lkg` value, or leave it if the cause may pass.",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}\n{real}");
                assert!(!system_prompt(lang).contains(sentence));
            }
        }
    }

    #[test]
    fn prompt_says_what_an_end_of_the_program_under_a_load_means() {
        let sentences = [
            "`interrupted` again and again for the same values can mean that their load ends the tuning program or its service each time while the computer goes on",
            "After three such ends exactly these values are refused with `load_ends_program` until the user has been away and is back or asks for a test: propose other values, or finish the knob at its `lkg` with `mark_done`.",
            "An attempt in whose load the program or its service ended is repeated without a report until the third.",
            "Loads that ended the program or its service three times count as loads that cannot be run.",
            "A value that the service again and again cannot write or read back is reported at once the first time only",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}\n{real}");
                assert!(!system_prompt(lang).contains(sentence));
            }
        }
    }

    /// A load runs apart from the program: one that crashes is not one that
    /// ended the program.
    #[test]
    fn prompt_says_that_a_crashed_load_is_a_failure_of_the_value() {
        let sentences = [
            "fails with a crash of the computer or of its load (`load_crashed`), a machine check or a wrong computation without naming a core",
            "A load that crashes while the program goes on is something else: its outcome is `load_crashed`, which is a failure of the value like `compute_mismatch`.",
            "`crashed`, `load_crashed`, `mce`, `compute_mismatch` or `thermal`, or `lkg` is below `factory`",
            "the computer crashed, overheated, raised a hardware error or computed wrongly, or its load crashed, while the program measured its speed",
        ];
        let margin = "Keep a margin from every value that failed (history outcome `mce`, `nvidia_xid`, `compute_mismatch`, `load_crashed`, `crashed` or `overheated`)";
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}\n{real}");
                assert!(!system_prompt(lang).contains(sentence));
            }
            for prompt in [&real, &system_prompt(lang)] {
                assert!(prompt.contains(margin), "{prompt}");
                assert!(prompt.contains(
                    "After two failed trials (crash, machine check, wrong computation, crash of the load or GPU error)"
                ));
                assert!(prompt.contains("`watch_logs`: any of `mce`, `nvidia_xid`, `compute_mismatch`. All three are always watched, and so is whether a load crashes."));
            }
        }
    }

    #[test]
    fn a_waiting_trial_that_could_not_be_run_goes_out_with_its_reason() {
        let mut context = consult_context();
        let text = serde_json::to_string(&context).unwrap();
        assert!(!text.contains("waiting_trial_not_run"), "{text}");
        context.waiting_trial_not_run = Some(NotRunReason::LoadFailed);
        let value = serde_json::to_value(&context).unwrap();
        assert_eq!(value["waiting_trial_not_run"], "load_failed");
    }

    #[test]
    fn prompt_says_what_ends_a_trial_that_waits_or_cannot_be_written() {
        let sentences = [
            "A trial other than a limit trial that waits, for a knob or for its turn, is given up when a decision finishes or proposes one of its knobs or a plan revision has no phase for one, and one that waits for a knob also when there is an error; what is not tried is reported as `waiting_trial_dropped`.",
            "A limit trial ends when the service cannot write or read back a value: `not_written` names that value, or every value of the trial where it cannot be told, with the history outcome `rejected`, which is no failure of the value; any other value of the trial is reported as `waiting_trial_dropped`.",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "{real}");
                assert!(!system_prompt(lang).contains(sentence));
            }
        }
    }

    #[test]
    fn prompt_states_co_recheck_rule() {
        let prompt = system_prompt(Lang::En);
        let sentence = "When a cpu power, boost or temperature limit is kept or snapped back, the service re-tests every non-factory curve optimizer value with verified loads while idle and steps back a core that fails; if the computer crashes during that re-test, or a load in it crashes or computes wrongly and nothing tells on which core, every such core is stepped back once and the re-test is not repeated unless a limit changed while it ran.";
        assert!(prompt.contains(sentence), "{prompt}");
    }

    #[test]
    fn prompt_shows_label() {
        let label = "core 0 (CCD 0, slot 0)";
        let state = KnobState {
            spec: KnobSpec {
                id: knob(),
                unit: Unit::Step,
                step: 1,
                hw_min: -50,
                hw_max: 30,
                safe_min: -40,
                safe_max: 10,
                max_delta_per_change: 5,
                stable_direction: Direction::Increase,
                min_margin_steps: 3,
                above_factory_requires_highest_performance: false,
                never_above_factory: false,
                factory_on_overheat: false,
                label: Some(label.into()),
                readback: true,
            },
            factory: 0,
            lkg: 0,
            current: 0,
            effective_min: -40,
            effective_max: 10,
        };
        let mut plan = plan_context();
        plan.knobs = vec![state.clone()];
        let mut consult = consult_context();
        consult.knobs = vec![state];

        for messages in [
            plan_messages(Lang::En, &plan),
            consult_messages(Lang::En, &consult),
        ] {
            assert!(
                messages[1].content.contains(label),
                "{}",
                messages[1].content
            );
            let value = embedded(&messages);
            assert_eq!(value["knobs"][0]["spec"]["label"], label);
        }
    }

    #[test]
    fn prompt_states_co_normal_use_rule() {
        let sentence =
            "In `normal_use` mode, curve optimizer values may only move toward `stable_direction`.";
        for real_hardware in [false, true] {
            let mut plan = plan_context();
            plan.real_hardware = real_hardware;
            let mut consult = consult_context();
            consult.real_hardware = real_hardware;
            for messages in [
                plan_messages(Lang::En, &plan),
                consult_messages(Lang::Tr, &consult),
            ] {
                assert_eq!(
                    messages[0].content.contains(sentence),
                    real_hardware,
                    "{real_hardware}"
                );
            }
        }
    }

    fn overheat_events() -> Vec<EventBrief> {
        let trip = EventKind::ThermalTrip {
            metric: MetricId::try_from("cpu.temp_c").unwrap(),
            value_c: 98.0,
            limit_c: 97.0,
            cooling: std::collections::BTreeMap::from([(knob(), vec![100])]),
        };
        let restored = |emergency| EventKind::CoolingRestored {
            knobs: vec![knob()],
            emergency,
            without_consent: true,
        };
        [
            trip,
            restored(CoolingEmergency::Overheat),
            restored(CoolingEmergency::TemperatureUnreadable),
        ]
        .iter()
        .map(EventBrief::from)
        .collect()
    }

    #[test]
    fn prompt_says_an_overheated_fan_setting_must_not_be_repeated() {
        let prompt = system_prompt(Lang::En);
        for sentence in [
            "that fan setting overheated",
            "the program wrote the factory fan values back",
            "Never set those values, or lower ones, again",
            "`factory` and any value beyond it toward `stable_direction` is always allowed",
        ] {
            assert!(prompt.contains(sentence), "missing: {sentence}");
        }
    }

    /// Every variant of an enum; `next` must match exhaustively, so a new
    /// variant fails to compile here.
    fn variants<T: Copy>(first: T, next: fn(T) -> Option<T>) -> Vec<T> {
        std::iter::successors(Some(first), |v| next(*v)).collect()
    }

    fn goals() -> Vec<Goal> {
        variants(Goal::CoolQuiet, |g| match g {
            Goal::CoolQuiet => Some(Goal::CoolPerformance),
            Goal::CoolPerformance => Some(Goal::HighestPerformance),
            Goal::HighestPerformance => None,
        })
    }

    fn modes() -> Vec<TestMode> {
        variants(TestMode::IdleOnly, |m| match m {
            TestMode::IdleOnly => Some(TestMode::NormalUse),
            TestMode::NormalUse => None,
        })
    }

    fn kinds() -> Vec<PatternKind> {
        use PatternKind::*;
        variants(CpuSingleCoreLight, |k| match k {
            CpuSingleCoreLight => Some(CpuSingleCoreHeavy),
            CpuSingleCoreHeavy => Some(CpuAllCoreHeavy),
            CpuAllCoreHeavy => Some(CpuTransitions),
            CpuTransitions => Some(Idle),
            Idle => None,
        })
    }

    fn log_sources() -> Vec<LogSource> {
        variants(LogSource::Mce, |l| match l {
            LogSource::Mce => Some(LogSource::NvidiaXid),
            LogSource::NvidiaXid => Some(LogSource::ComputeMismatch),
            LogSource::ComputeMismatch => None,
        })
    }

    fn triggers() -> Vec<ConsultTrigger> {
        variants(ConsultTrigger::PhaseEnd, |t| match t {
            ConsultTrigger::PhaseEnd => Some(ConsultTrigger::ErrorEvent),
            ConsultTrigger::ErrorEvent => None,
        })
    }

    fn keys(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, inner) in map {
                    found.push(key.clone());
                    keys(inner, found);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| keys(item, found)),
            _ => {}
        }
    }

    fn wire<T: Serialize>(items: &[T]) -> Vec<String> {
        items
            .iter()
            .map(|item| match serde_json::to_value(item).unwrap() {
                Value::String(name) => name,
                other => panic!("not a string: {other}"),
            })
            .collect()
    }

    /// A decision with every field of every nested type filled in.
    fn full_decision() -> Decision {
        let plan = Plan {
            schema: PLAN_SCHEMA.into(),
            goal: Goal::CoolQuiet,
            rationale: "r".into(),
            phases: vec![Phase {
                id: "p".into(),
                knobs: vec![knob()],
                strategy: "s".into(),
                test: PhaseTest {
                    mode: TestMode::IdleOnly,
                    patterns: vec![PlannedPattern {
                        kind: PatternKind::CpuTransitions,
                        core: CoreSelector::All,
                        minutes: 5,
                        period_ms: Some(500),
                    }],
                },
                sampling: Sampling {
                    interval_s: 2,
                    metrics: vec![MetricId::try_from("cpu.temp_c").unwrap()],
                },
                watch_logs: log_sources(),
                success: "s".into(),
                consult: ConsultRule {
                    after_minutes: 30,
                    on: triggers(),
                },
            }],
        };
        Decision {
            schema: DECISION_SCHEMA.into(),
            actions: vec![KnobChange {
                knob: knob(),
                value: -5,
            }],
            mark_done: vec![MarkDone {
                knob: knob(),
                final_value: -5,
            }],
            plan_revision: Some(plan.clone()),
            explain: "e".into(),
            next_consult_minutes: Some(30),
            max_slowdown_pct: Some(5),
        }
    }

    /// Every enum value a plan can hold.
    fn enum_names() -> Vec<String> {
        let mut names = wire(&goals());
        names.extend(wire(&modes()));
        names.extend(wire(&kinds()));
        names.extend(wire(&log_sources()));
        names.extend(wire(&triggers()));
        names.extend(wire(&[CoreSelector::All, CoreSelector::Each]));
        names.extend(wire(&[Direction::Increase, Direction::Decrease]));
        names
    }

    fn not_run_reasons() -> Vec<NotRunReason> {
        use NotRunReason::*;
        variants(Refused, |r| match r {
            Refused => Some(TakenBack),
            TakenBack => Some(LoadFailed),
            LoadFailed => Some(LogUnreadable),
            LogUnreadable => Some(NotSaved),
            NotSaved => Some(NotKept),
            NotKept => Some(NoTest),
            NoTest => Some(FailedAtFactory),
            FailedAtFactory => Some(NoAnswer),
            NoAnswer => Some(ExamFailed),
            ExamFailed => Some(ErrorLogged),
            ErrorLogged => Some(ComputerCrashed),
            ComputerCrashed => None,
        })
    }

    /// Every reason that can be sent is explained.
    #[test]
    fn prompt_names_every_reason_a_waiting_trial_could_not_be_run_for() {
        let real = instructions(Lang::En, true, None);
        for name in wire(&not_run_reasons()) {
            assert!(real.contains(&format!("`{name}`")), "{name}");
        }
    }

    /// What the program does by itself over a crash or an error is told, so
    /// that the model does not do it once more.
    #[test]
    fn prompt_says_what_steps_back_by_itself() {
        let sentences = [
            "While they are stopped, a boost limit kept above `factory` goes back to `factory` by itself",
            "A crash in ordinary use, with no trial under test, steps every kept curve optimizer value off `factory` and a boost limit kept above `factory` back one step by itself",
            "An error can be logged some minutes after it was raised",
        ];
        let real = instructions(Lang::En, true, None);
        let simulated = instructions(Lang::En, false, None);
        for sentence in sentences {
            assert!(real.contains(sentence), "{sentence}");
            assert!(!simulated.contains(sentence), "{sentence}");
        }
    }

    /// What a limit trial costs is told on real hardware, where it is
    /// measured, and nowhere else.
    #[test]
    fn prompt_says_what_a_limit_trial_may_cost_in_speed() {
        let sentences = [
            "The program measures the speed and holds the trial to it, see the decision rules.",
            "the total against the speed with every CPU knob at `factory`, including what the limits already kept cost",
            "Only `cool_quiet` lets you widen it: a number below 3, or none, counts as 3, and with the other goals it is always 3.",
            "The speed that a curve optimizer undervolt gains may pay for a lower power limit.",
            "`waiting_trial_max_slowdown_pct` is what the waiting trial may cost. Propose its values again with another `max_slowdown_pct` to change that; without the number it counts as 3 again.",
            "`accepted_pct` is the accepted loss it was judged by",
            "history outcome `too_slow`, and you are asked at once with the reason `trial_too_slow`",
            "A trial that moves limits only from `lkg` toward `factory` is measured and is never too slow, although a value that is known to be is not tried (see `known_too_slow`).",
            "Such a trial is kept as a step: a limit that it was to finish, named in `mark_done`, stays unfinished while it still costs more than is accepted",
            "that one may be what costs the speed: move the one that you lowered farther first",
            "its limits are rejected with `speed_not_measured`",
            "So does the second limit trial since the user started whose speed could not be measured.",
            "a plan revision that gives the phase such a pattern solves it",
            "A loss is shown rounded up to whole percent, so one that is shown as equal to `accepted_pct` was accepted.",
            "measured its speed with every CPU knob at `factory` and no fan slower than `factory`, before the trial was on",
            "During that measurement a fan kept slower than `factory` runs at `factory` and one kept faster runs as kept, so only a fan value faster than that can gain speed.",
            "and again when the fan values it would run with have changed",
            "from then on a boost value above it is rejected",
            "each time the next try of them waits twice as long, at most six hours: propose cooler values",
            "After the first limit trial since the user started that ended like that, the speed at `factory` is measured anew before the next one.",
            "A limit trial at `factory` values that overheats counts as a failure of the computer there",
            "So where every value above `lkg` overheats, propose `factory` itself instead of one more value below it",
            "propose it again although it has overheated once",
            "but not for one whose next try is put off for a time",
            "after its last trials, two or more of different values, all ended as `rejected`",
        ];
        for lang in [Lang::En, Lang::Tr] {
            let real = instructions(lang, true, None);
            for sentence in sentences {
                assert!(real.contains(sentence), "missing: {sentence}\n{real}");
                assert!(!system_prompt(lang).contains(sentence), "{sentence}");
            }
            // The measurement never slows a fan down, so the service takes it.
            assert!(!real.contains("a fan value nearer to `factory` first"));
            assert!(!real.contains("or a fan value slower than it"));
            let field = "- `max_slowdown_pct`: how much speed, in percent, the CPU limits in `actions` may cost, or null.";
            assert!(real.contains(field));
            let simulated = system_prompt(lang);
            assert!(simulated.contains(&format!(
                "{field} The speed is not measured here, so it changes nothing."
            )));
        }
    }

    fn outcomes() -> Vec<TrialOutcome> {
        use TrialOutcome::*;
        variants(Passed, |o| match o {
            Passed => Some(Mce),
            Mce => Some(NvidiaXid),
            NvidiaXid => Some(ComputeMismatch),
            ComputeMismatch => Some(LoadCrashed),
            LoadCrashed => Some(Crashed),
            Crashed => Some(Thermal),
            Thermal => Some(TrialOutcome::Rejected),
            TrialOutcome::Rejected => Some(Interrupted),
            Interrupted => Some(SteppedBack),
            SteppedBack => Some(Overheated),
            Overheated => Some(Untested),
            Untested => Some(TooSlow),
            TooSlow => None,
        })
    }

    /// A name the prompt quotes must still exist, so renaming a context or
    /// knob field cannot leave the prompt behind.
    #[test]
    fn system_prompt_quotes_only_existing_names() {
        let state = KnobState {
            spec: KnobSpec {
                id: knob(),
                unit: Unit::Step,
                step: 1,
                hw_min: -50,
                hw_max: 30,
                safe_min: -40,
                safe_max: 10,
                max_delta_per_change: 5,
                stable_direction: Direction::Increase,
                min_margin_steps: 3,
                above_factory_requires_highest_performance: false,
                never_above_factory: false,
                factory_on_overheat: false,
                label: None,
                readback: true,
            },
            factory: 0,
            lkg: 0,
            current: 0,
            effective_min: -40,
            effective_max: 10,
        };
        let mut plan_context = plan_context();
        plan_context.baseline_ends_program = true;
        plan_context.baseline_failed = true;
        plan_context.knobs = vec![state.clone()];
        // A window the context carries, so that its fields are known too.
        let window = |load| crate::context::WindowSummary {
            phase_id: "baseline".into(),
            pattern: aituner_schema::PatternKind::Idle,
            cpu: None,
            minutes: 1,
            load,
            busy_minutes: Some(1),
            core_busy_minutes: vec![crate::context::CoreBusy {
                core: 0,
                minutes: 1,
            }],
            metrics: Vec::new(),
            iterations_per_s: 0.0,
            mismatches: 0,
            load_crashed: load,
            kernel_errors: Vec::new(),
        };
        plan_context.baseline = [window(true), window(false)]
            .iter()
            .map(crate::context::WindowBrief::from)
            .collect();
        let mut consult_context = consult_context();
        consult_context.knobs = vec![state];
        consult_context.waiting_trial = vec![KnobChange {
            knob: knob(),
            value: -5,
        }];
        consult_context.waiting_trial_max_slowdown_pct = Some(3);
        consult_context.stopped = crate::context::Stopped {
            limit_trials_stopped: true,
            boost_raises_stopped: true,
            gpu_power_raises_stopped: true,
            held_trials: vec![consult_context.waiting_trial.clone()],
        };
        consult_context.waiting_trial_not_run = Some(NotRunReason::Refused);
        let returns = WaitingTrialReturns {
            in_a_row: 3,
            longest_minutes: 4,
            needed_minutes: 5,
        };
        consult_context.waiting_trial_returns = Some(returns);
        consult_context.trial_after_retest = consult_context.waiting_trial.clone();
        consult_context.idle_trial_returns = Some(IdleTrialReturns {
            values: consult_context.waiting_trial.clone(),
            returns,
        });
        let dropped = serde_json::to_value(Rejected::WaitingTrialDropped { knobs: Vec::new() });
        let dropped = dropped.unwrap()["kind"].as_str().map(str::to_owned);
        // A trial that was put off, so that its fields are known too.
        consult_context.deferred_trial = vec![KnobChange {
            knob: knob(),
            value: -5,
        }];

        let not_run = Rejected::TrialNotRun {
            values: Vec::new(),
            why: NotRunReason::NoTest,
        };
        let not_run = serde_json::to_value(not_run).unwrap();

        let mut known = Vec::new();
        known.extend(dropped);
        known.extend(not_run["kind"].as_str().map(str::to_owned));
        keys(&not_run, &mut known);
        keys(&serde_json::to_value(&plan_context).unwrap(), &mut known);
        keys(&serde_json::to_value(&consult_context).unwrap(), &mut known);
        keys(&serde_json::to_value(full_decision()).unwrap(), &mut known);
        known.extend(enum_names());
        known.extend(wire(&[NotOnRecord::Unknown]));
        known.extend(wire(&[
            NoDifference::BelowMeasurable,
            NoDifference::NotMeasured,
        ]));
        let figures = LoadGain {
            speed_pct: Difference::Of(1.0),
            package_w: Difference::Of(1.0),
            max_temp_c: Difference::Of(1.0),
        };
        consult_context.kept_gain = Some(KeptGain {
            all_core: figures,
            single_core: figures,
            core: 0,
        });
        keys(&serde_json::to_value(&consult_context).unwrap(), &mut known);
        known.extend(wire(&outcomes()));
        known.extend(wire(&not_run_reasons()));
        known.extend(wire(&[ConsultReason::TrialTooSlow]));
        let row = TrialRecord {
            goal: Goal::CoolQuiet,
            knob: knob(),
            value: -5,
            outcome: TrialOutcome::TooSlow,
            at_unix_ms: 1,
            measured: Some(measurement()),
            loads: Some(PassedLoads::Finished(vec![FinishedLoad {
                kind: PatternKind::CpuTransitions,
                period_ms: Some(2000),
                minutes: 2,
            }])),
        };
        keys(&serde_json::to_value(row).unwrap(), &mut known);
        // The reasons a value is rejected for, as they are told.
        for reason in [
            RejectReason::NoLoadOnCore,
            RejectReason::AnotherPhase,
            RejectReason::CannotLoadCore,
            RejectReason::LoweredSinceDecided,
            RejectReason::LimitTrialsStopped,
            RejectReason::GpuPowerLimitRaiseStopped,
            RejectReason::NeverJudged { at: -20 },
            RejectReason::LoadEndsProgram,
            RejectReason::TrialWaits,
            RejectReason::AlreadyKept,
            RejectReason::NotWritten,
            RejectReason::SpeedNotMeasured,
            RejectReason::NeverTried,
            RejectReason::TooSlowForGoal {
                slowdown_pct: 5,
                accepted_pct: 3,
            },
            RejectReason::KnownTooSlow {
                at: 65,
                slowdown_pct: 5,
                accepted_pct: 3,
            },
        ] {
            let refusal = Rejected::Action {
                knob: knob(),
                value: 0,
                reason,
            };
            let refusal = serde_json::to_value(refusal).unwrap();
            keys(&refusal, &mut known);
            known.extend(refusal["reason"]["why"].as_str().map(str::to_owned));
        }
        // The one reason of the service's own that the prompt explains.
        let dip = aituner_schema::Rejection::SlowsCurveBelowFloor {
            temp_c: 0,
            pwm: 0,
            min_pwm: 0,
        };
        let dip = serde_json::to_value(dip).unwrap();
        keys(&dip, &mut known);
        known.extend(dip["reason"].as_str().map(str::to_owned));
        // The events the prompt explains, with their fields and values.
        for event in overheat_events() {
            let value = serde_json::to_value(event).unwrap();
            keys(&value, &mut known);
            for field in ["type", "emergency"] {
                known.extend(value[field].as_str().map(str::to_owned));
            }
        }

        for real_hardware in [false, true] {
            let prompt = instructions(Lang::En, real_hardware, None);
            let quoted: Vec<&str> = prompt.split('`').skip(1).step_by(2).collect();
            assert!(quoted.contains(&"max_delta_per_change"), "{quoted:?}");
            for token in quoted {
                // Knob ids the prompt names are not context fields.
                if token == "cpu.co.coreN"
                    || token == "gpu.power_limit_w"
                    || crate::check::BOOST_KNOBS.contains(&token)
                {
                    continue;
                }
                for name in token.split('.') {
                    assert!(
                        known.iter().any(|k| k == name),
                        "real_hardware={real_hardware}: `{token}`"
                    );
                }
            }
        }
    }

    /// On real hardware a limit trial runs under the program's own load, so
    /// what the prompt says of `normal_use` and of a trial changes with it.
    #[test]
    fn only_the_real_hardware_prompt_speaks_of_the_waiting_limit_trial() {
        let (sim, real) = (
            instructions(Lang::En, false, None),
            instructions(Lang::En, true, None),
        );
        for said in [
            "`waiting_trial`",
            "it has not failed",
            "`waiting_trial_dropped`",
            "`trial_waits`",
            "phases may be reordered",
            "runs those re-tests itself",
            "is the exception to the rule below that a kept limit brings a re-test",
            "A re-test of the kept values waits",
            "`baseline_ends_program` says why `baseline` is empty",
            "`baseline_failed` says that the measurement could not be carried out six times in a row",
            "Each time without progress the next try waits twice as long, at most six hours.",
            "`never_tried`: ",
            "propose the `lkg` value itself in `actions`",
            "do not repeat it but propose another value",
            "is kept by naming that value",
            "`too_slow_for_goal`: ",
            "`factory` itself is never too slow",
            "`known_too_slow`: ",
            "While limit trials are stopped, none of this applies",
            "Leaving such a limit out of the plan finishes it too",
            "only where `mark_done` at its `lkg` would be accepted",
            "Otherwise keep it in a phase, whichever and in any order.",
            "puts the phase of that other limit first lets you try it",
            "another kept limit costs that speed",
            "leave the knob out with a `plan_revision`",
        ] {
            assert!(real.contains(said), "{said}");
            assert!(!sim.contains(said), "{said}");
        }
        for plain in [
            "In `normal_use` mode the service runs no artificial load of its own.",
            "In `normal_use` mode a trial passes only when",
        ] {
            assert!(sim.contains(plain), "{plain}");
            assert!(!real.contains(plain), "{plain}");
        }
        assert!(real.contains("except for a limit trial"), "{real}");
    }

    /// The struct literals fail to compile when a field is added, and the
    /// names come from serde, so a rename shows up as a missing name.
    #[test]
    fn system_prompt_spells_every_wire_name() {
        let mut names = Vec::new();
        keys(&serde_json::to_value(full_decision()).unwrap(), &mut names);
        names.extend(enum_names());
        assert!(names.iter().any(|n| n == "final"));
        assert!(names.iter().any(|n| n == "period_ms"));

        let prompt = system_prompt(Lang::En);
        for name in names {
            assert!(prompt.contains(&format!("`{name}`")), "`{name}`");
        }
    }

    #[test]
    fn prompt_tells_the_per_core_evidence_and_the_idle_test() {
        for lang in [Lang::En, Lang::Tr] {
            let prompt = system_prompt(lang);
            assert!(
                prompt.contains(
                    "In `normal_use` mode a trial that changes `cpu.co.coreN` passes only when each such core was used enough on its own: an observation lists `core_busy_minutes`, the minutes in which each tuned core was busy, where that can be told, and use of the other cores is no evidence for it."
                ),
                "{lang:?}: {prompt}"
            );
            assert!(
                prompt.contains(
                    "A trial that lacks evidence is put off, not failed: automatic idle testing runs only when the remaining need is Curve Optimizer cores, per-core use can be told, and the program can tell when the user is away (it applies the trial again by itself while the computer is idle and runs a verified load on those cores, without asking you); non-CO trials, sources without per-CPU figures, or mixed trials still owing whole-computer use are not tested while idle; the history outcome `untested` is still no failure."
                ),
                "{lang:?}: {prompt}"
            );
        }
    }

    #[test]
    fn consult_messages_distinguishes_deferred_idle_test_states() {
        let with_deferred = |state| {
            let mut ctx = consult_context();
            ctx.deferred_trial = vec![KnobChange {
                knob: knob(),
                value: -5,
            }];
            ctx.deferred_idle_test = state;
            consult_messages(Lang::En, &ctx)[0].content.clone()
        };

        let s_will = "For the current `deferred_trial`: the program can tell when the user is away and will also test its lacking cores by itself while the computer is idle.";
        let s_none = "For the current `deferred_trial`: this system cannot tell when the user is away, so it waits for use or for the user to test it at once.";
        let s_not_eligible = "For the current `deferred_trial`: this trial waits for the computer to be used while its setting is on; the program will not test it by itself while the user is away.";

        let a = with_deferred(DeferredIdleTest::WillTestWhileIdle);
        assert!(a.contains(s_will), "{a}");
        assert!(!a.contains(s_none), "{a}");
        assert!(!a.contains(s_not_eligible), "{a}");

        let b = with_deferred(DeferredIdleTest::NoIdleGate);
        assert!(b.contains(s_none), "{b}");
        assert!(!b.contains(s_will), "{b}");
        assert!(!b.contains(s_not_eligible), "{b}");

        let c = with_deferred(DeferredIdleTest::NotEligible);
        assert!(c.contains(s_not_eligible), "{c}");
        assert!(!c.contains(s_will), "{c}");
        assert!(!c.contains(s_none), "{c}");

        let mut empty = consult_context();
        empty.deferred_idle_test = DeferredIdleTest::WillTestWhileIdle;
        let none_deferred = consult_messages(Lang::En, &empty)[0].content.clone();
        assert!(!none_deferred.contains(s_will), "{none_deferred}");
        assert!(!none_deferred.contains(s_none), "{none_deferred}");
        assert!(!none_deferred.contains(s_not_eligible), "{none_deferred}");
    }

    #[test]
    fn prompt_explains_lowered_since_decided_on_real_hardware_only() {
        for real_hardware in [false, true] {
            let mut plan = plan_context();
            plan.real_hardware = real_hardware;
            let mut consult = consult_context();
            consult.real_hardware = real_hardware;
            for messages in [
                plan_messages(Lang::En, &plan),
                consult_messages(Lang::Tr, &consult),
            ] {
                assert_eq!(
                    messages[0].content.contains("`lowered_since_decided`"),
                    real_hardware,
                    "real_hardware={real_hardware}: {}",
                    messages[0].content
                );
            }
        }
    }

    #[test]
    fn prompt_states_gpu_power_limit_brake_and_real_limit_blame() {
        for real_hardware in [false, true] {
            let prompt = instructions(Lang::En, real_hardware, None);
            assert!(
                prompt.contains("`gpu_power_limit_raise_stopped`"),
                "missing gpu brake for real_hardware={real_hardware}"
            );
            assert!(
                prompt.contains("`gpu.power_limit_w`"),
                "missing gpu.power_limit_w for real_hardware={real_hardware}"
            );
            assert_eq!(
                prompt.contains("`limit_trials_stopped`"),
                real_hardware,
                "limit_trials_stopped mismatch for real_hardware={real_hardware}"
            );
            for (sentence, real_only) in [
                ("After two failed trials", false),
                ("that raised `gpu.power_limit_w` above its `lkg`", false),
                ("whatever else it changes", true),
                (
                    "such a failure with every CPU voltage value at factory",
                    true,
                ),
                ("The third such failure since the user started", true),
                ("and no boost above factory", true),
                ("Naming a knob of it at its `lkg` takes it back", false),
                (
                    "a fan or GPU value that is merely kept changes nothing",
                    true,
                ),
                ("a limit whose saved value is not offered", true),
                ("a crash while that re-test is due", true),
                ("A trial of a knob that is not offered is kept", true),
            ] {
                assert_eq!(
                    prompt.contains(sentence),
                    real_hardware || !real_only,
                    "{sentence:?} for real_hardware={real_hardware}"
                );
            }
        }
    }
}
