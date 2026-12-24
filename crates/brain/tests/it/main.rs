//! All integration tests of the brain, in one binary so that they share the
//! harness in `support`.

mod bench;
mod boost;
mod chains;
mod consult;
mod core_use;
mod crash_bound;
mod deaths;
mod e2e;
mod executor;
mod hwd_client;
mod idle_gate;
mod killed;
mod known_limits;
mod limit_blame;
mod limit_not_run;
mod limit_slot;
mod limit_slot_ends;
mod missing_knobs;
mod monitor;
mod nothing_tried;
mod pace;
mod pauses;
mod qualification;
mod recheck;
mod repeats;
mod scenario;
mod scripted_bench;
mod server;
mod speed;
mod support;
mod testnow;
mod trial;
mod trial_safety;
mod untested;
mod usage;
