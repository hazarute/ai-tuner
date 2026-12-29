//! The integration tests of the brain, in one binary so that they share the
//! harness in `support`. Those that start a process are in `../load`: a new
//! process holds every open socket and lock of this one for a moment, and the
//! tests here open the same ones again at once.

mod asked_again;
mod boost;
mod chains;
mod consult;
mod core_proof;
mod core_use;
mod crash_bound;
mod deaths;
mod e2e;
mod executor;
mod hwd_client;
mod idle_gate;
mod kept_gain;
mod killed;
mod known_limits;
mod late_errors;
mod limit_blame;
mod limit_not_run;
mod limit_slot;
mod limit_slot_ends;
mod load_crash;
mod missing_knobs;
mod model_shut;
mod monitor;
mod not_tried;
mod nothing_tried;
mod ordinary_crash;
mod pace;
mod pauses;
mod qualification;
mod recheck;
mod repeats;
mod scenario;
mod scripted_bench;
mod server;
mod speed;
mod stopped;
mod stopping_early;
mod support;
mod testnow;
mod trial;
mod trial_safety;
mod two_weeks;
mod unsaved_calls;
mod untested;
mod usage;
mod waits;
