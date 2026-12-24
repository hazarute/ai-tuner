//! Running an executor inside a test.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::BoxFuture;
use aituner_brain::{
    Clock, Command, ExecOutcome, Executor, HelloInfo, HwdClient, HwdError, ManualClock,
};
use aituner_schema::{
    ApiError, BrainStatus, Event, EventKind, Goal, KnobChange, KnobState, Sample, Status,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

/// Upper bound in real time for anything a test waits for.
const REAL_LIMIT: Duration = Duration::from_secs(20);
/// How often a waiting test looks again when the status does not change.
const LOOK_AGAIN: Duration = Duration::from_millis(5);

pub struct ExecHarness {
    pub commands: mpsc::Sender<Command>,
    pub status: watch::Receiver<BrainStatus>,
    pub clock: Arc<ManualClock>,
    pub task: JoinHandle<ExecOutcome>,
}

/// Starts `exec` in the background. `clock` is the one it was built with.
pub fn spawn_executor(mut exec: Executor, clock: Arc<ManualClock>) -> ExecHarness {
    let (commands, inbox) = mpsc::channel(8);
    let status = exec.subscribe();
    let task = tokio::spawn(async move { exec.run(inbox).await });
    ExecHarness {
        commands,
        status,
        clock,
        task,
    }
}

impl ExecHarness {
    pub async fn send(&self, command: Command) {
        self.commands
            .send(command)
            .await
            .expect("the executor runs");
    }

    /// What closes the command channel when it is dropped, and the executor.
    pub fn into_parts(self) -> (mpsc::Sender<Command>, tokio::task::JoinHandle<ExecOutcome>) {
        (self.commands, self.task)
    }

    /// Closes the command channel and waits for the executor to return.
    pub async fn close(self) -> ExecOutcome {
        drop(self.commands);
        tokio::time::timeout(REAL_LIMIT, self.task)
            .await
            .expect("the executor ends")
            .expect("the executor does not panic")
    }
}

/// Waits until `pred` holds for the status, failing when more than
/// `max_sim` of simulated time passes first.
pub async fn run_until(
    h: &mut ExecHarness,
    pred: impl Fn(&BrainStatus) -> bool,
    max_sim: Duration,
) -> BrainStatus {
    let start = h.clock.now_unix_ms();
    let wait = async {
        loop {
            let status = h.status.borrow_and_update().clone();
            if pred(&status) {
                return status;
            }
            let passed = Duration::from_millis(h.clock.now_unix_ms() - start);
            assert!(
                passed <= max_sim,
                "not reached after {passed:?}: {status:?}"
            );
            assert!(!h.task.is_finished(), "the executor ended: {status:?}");
            let _ = tokio::time::timeout(LOOK_AGAIN, h.status.changed()).await;
        }
    };
    match tokio::time::timeout(REAL_LIMIT, wait).await {
        Ok(status) => status,
        Err(_) => panic!("not reached in real time: {:?}", *h.status.borrow()),
    }
}

type Hook = Box<dyn Fn() + Send>;
type WhichEvents = fn(&EventKind) -> bool;

/// Counts every call made to the daemon, can make some of them fail and can
/// look around as one is made.
pub struct CountingHwd {
    inner: Arc<dyn HwdClient>,
    counts: Mutex<BTreeMap<&'static str, usize>>,
    failing: Mutex<BTreeSet<&'static str>>,
    losing_reply: Mutex<BTreeSet<&'static str>>,
    refusing: Mutex<BTreeMap<&'static str, ApiError>>,
    hooks: Mutex<BTreeMap<&'static str, Hook>>,
    real_hardware: Mutex<Option<bool>>,
    /// The name the simulator's boost knob goes by, where not its own.
    renamed_boost: Mutex<Option<&'static str>>,
    boost_factory: Mutex<Option<i32>>,
    co_hidden: Mutex<bool>,
    hidden_knob: Mutex<Option<String>>,
    lkg_stable_in: Mutex<Option<u64>>,
    kept_values_pending: Mutex<bool>,
    previous_version: Mutex<bool>,
    restarted: Mutex<Option<String>>,
    injected_events: Mutex<Vec<EventKind>>,
    /// The clock of the test and the time on it at which each event of the
    /// daemon was first seen, by sequence number.
    clock: Mutex<Option<Arc<ManualClock>>>,
    event_times: Mutex<BTreeMap<u64, u64>>,
    lost_events: Mutex<Option<WhichEvents>>,
}

impl CountingHwd {
    pub fn new(inner: Arc<dyn HwdClient>) -> Self {
        Self {
            inner,
            counts: Mutex::default(),
            failing: Mutex::default(),
            losing_reply: Mutex::default(),
            refusing: Mutex::default(),
            hooks: Mutex::default(),
            real_hardware: Mutex::default(),
            renamed_boost: Mutex::default(),
            boost_factory: Mutex::default(),
            co_hidden: Mutex::default(),
            hidden_knob: Mutex::default(),
            lkg_stable_in: Mutex::default(),
            kept_values_pending: Mutex::default(),
            previous_version: Mutex::default(),
            restarted: Mutex::default(),
            injected_events: Mutex::default(),
            clock: Mutex::default(),
            event_times: Mutex::default(),
            lost_events: Mutex::default(),
        }
    }

    /// Puts the daemon's own factory back into the state it is told to
    /// expect.
    fn restore_boost_factory(&self, expected: &mut [KnobState]) {
        if self.boost_factory.lock().unwrap().is_some() {
            for state in expected {
                if state.spec.id.as_str() == "cpu.boost_override_mhz" {
                    state.factory = 0;
                }
            }
        }
    }

    /// Gives the daemon's events the time of `clock`: the daemon itself only
    /// knows the time of the computer the test runs on.
    pub fn follow_clock(&self, clock: Arc<ManualClock>) {
        *self.clock.lock().unwrap() = Some(clock);
    }

    /// Dates every event logged since the last look to now. For what the
    /// daemon did by itself, before the test lets time pass.
    pub async fn date_events(&self) {
        let events = self.inner.events_since(0).await.unwrap();
        self.date(&events);
    }

    fn date(&self, events: &[Event]) {
        let Some(clock) = &*self.clock.lock().unwrap() else {
            return;
        };
        let mut times = self.event_times.lock().unwrap();
        for event in events {
            times.entry(event.seq).or_insert(clock.now_unix_ms());
        }
    }

    /// Dates the events of `kind` that are logged by now to `at_unix_ms`.
    pub async fn date_events_to(&self, at_unix_ms: u64, kind: WhichEvents) {
        let events = self.inner.events_since(0).await.unwrap();
        let mut times = self.event_times.lock().unwrap();
        for event in events.iter().filter(|e| kind(&e.kind)) {
            times.insert(event.seq, at_unix_ms);
        }
    }

    /// Leaves the events for which `lost` holds out of the daemon's log.
    pub fn lose_events(&self, lost: WhichEvents) {
        *self.lost_events.lock().unwrap() = Some(lost);
    }

    pub fn inject_event(&self, kind: EventKind) {
        self.injected_events.lock().unwrap().push(kind);
    }

    /// How often `method` was called.
    pub fn count(&self, method: &str) -> usize {
        self.counts
            .lock()
            .unwrap()
            .get(method)
            .copied()
            .unwrap_or(0)
    }

    /// Leaves out of the status and of an error what the daemon has told only
    /// of late.
    pub fn pretend_previous_version(&self) {
        *self.previous_version.lock().unwrap() = true;
    }

    /// The status tells of a start of the daemon that followed no shutdown.
    pub fn pretend_restarted(&self, id: &str) {
        *self.restarted.lock().unwrap() = Some(id.to_owned());
    }

    pub fn pretend_real_hardware(&self) {
        *self.real_hardware.lock().unwrap() = Some(true);
    }

    /// Leaves the curve-optimizer knobs out of the list the daemon gives, as
    /// a boot without its driver does, or puts them back.
    pub fn hide_co_knobs(&self, hidden: bool) {
        *self.co_hidden.lock().unwrap() = hidden;
    }

    /// Leaves one knob out of the list the daemon gives.
    pub fn hide_knob(&self, knob: &str) {
        *self.hidden_knob.lock().unwrap() = Some(knob.to_owned());
    }

    /// Lists the knob of [`CountingHwd::hide_knob`] again.
    pub fn show_hidden_knob(&self) {
        *self.hidden_knob.lock().unwrap() = None;
    }

    pub fn pretend_ryzen_boost(&self) {
        *self.renamed_boost.lock().unwrap() = Some("cpu.boost_limit_mhz");
    }

    /// Presents the simulator's boost knob as the package power limit, which
    /// the simulator does not have.
    pub fn pretend_boost_is_ppt(&self) {
        *self.renamed_boost.lock().unwrap() = Some("cpu.ppt_w");
    }

    /// Says the boost knob's factory value is `factory`, so that the kept
    /// value can lie below it, which the simulator's own factory of 0 does
    /// not allow.
    pub fn pretend_boost_factory(&self, factory: i32) {
        *self.boost_factory.lock().unwrap() = Some(factory);
    }

    /// Makes the status say the kept value counts as stable only in `secs`,
    /// or what the daemon says again.
    pub fn pretend_lkg_stable_in(&self, secs: Option<u64>) {
        *self.lkg_stable_in.lock().unwrap() = secs;
    }

    /// Makes the status say that the kept values are not written yet, or that
    /// they are.
    pub fn pretend_kept_values_pending(&self, pending: bool) {
        *self.kept_values_pending.lock().unwrap() = pending;
    }

    /// Makes `method` answer that the daemon is unavailable, or stop doing so.
    pub fn set_failing(&self, method: &'static str, failing: bool) {
        let mut set = self.failing.lock().unwrap();
        if failing {
            set.insert(method);
        } else {
            set.remove(method);
        }
    }

    /// Makes the daemon answer every call of `method` with `error`.
    pub fn set_refusing(&self, method: &'static str, error: ApiError) {
        self.refusing.lock().unwrap().insert(method, error);
    }

    /// Lets `method` through to the daemon again.
    pub fn set_refusing_none(&self, method: &'static str) {
        self.refusing.lock().unwrap().remove(method);
    }

    /// Executes the next call successfully but loses its reply.
    pub fn lose_next_reply(&self, method: &'static str) {
        self.losing_reply.lock().unwrap().insert(method);
    }

    /// Calls `hook` on every call of `method`, before it reaches the daemon.
    pub fn on_call(&self, method: &'static str, hook: Hook) {
        self.hooks.lock().unwrap().insert(method, hook);
    }

    fn call<'a, T: Send + 'a>(
        &'a self,
        method: &'static str,
        inner: BoxFuture<'a, Result<T, HwdError>>,
    ) -> BoxFuture<'a, Result<T, HwdError>> {
        Box::pin(async move {
            *self.counts.lock().unwrap().entry(method).or_default() += 1;
            if let Some(hook) = self.hooks.lock().unwrap().get(method) {
                hook();
            }
            if self.failing.lock().unwrap().contains(method) {
                return Err(HwdError::Unavailable("made to fail".into()));
            }
            let refusal = self.refusing.lock().unwrap().get(method).cloned();
            if let Some(error) = refusal {
                return Err(HwdError::Api(error));
            }
            let mut result = inner.await;
            if let Err(HwdError::Api(ApiError::Hardware { wrote, .. })) = &mut result
                && *self.previous_version.lock().unwrap()
            {
                *wrote = None;
            }
            let result = result?;
            if self.losing_reply.lock().unwrap().remove(method) {
                return Err(HwdError::Unavailable("reply was lost".into()));
            }
            Ok(result)
        })
    }
}

impl HwdClient for CountingHwd {
    fn hello(&self) -> BoxFuture<'_, Result<HelloInfo, HwdError>> {
        self.call("hello", self.inner.hello())
    }
    fn status(&self) -> BoxFuture<'_, Result<Status, HwdError>> {
        Box::pin(async move {
            let mut status = self.call("status", self.inner.status()).await?;
            if let Some(real) = *self.real_hardware.lock().unwrap() {
                status.real_hardware = real;
            }
            if let Some(secs) = *self.lkg_stable_in.lock().unwrap() {
                status.lkg_stable_in_s = Some(secs);
            }
            if let Some(id) = &*self.restarted.lock().unwrap() {
                status.unclean_start_id = Some(id.clone());
            }
            if *self.previous_version.lock().unwrap() {
                status.unclean_start_id = None;
            }
            status.kept_values_pending |= *self.kept_values_pending.lock().unwrap();
            Ok(status)
        })
    }
    fn knobs(&self) -> BoxFuture<'_, Result<Vec<KnobState>, HwdError>> {
        Box::pin(async move {
            let mut knobs = self.call("knobs", self.inner.knobs()).await?;
            if let Some(hidden) = self.hidden_knob.lock().unwrap().as_deref() {
                knobs.retain(|k| k.spec.id.as_str() != hidden);
            }
            if let Some(factory) = *self.boost_factory.lock().unwrap() {
                for knob in &mut knobs {
                    if knob.spec.id.as_str() == "cpu.boost_override_mhz" {
                        knob.factory = factory;
                    }
                }
            }
            if let Some(name) = *self.renamed_boost.lock().unwrap() {
                for knob in &mut knobs {
                    if knob.spec.id.as_str() == "cpu.boost_override_mhz" {
                        knob.spec.id = name.parse().unwrap();
                    }
                }
            }
            if *self.co_hidden.lock().unwrap() {
                knobs.retain(|knob| !knob.spec.id.as_str().starts_with("cpu.co."));
            }
            Ok(knobs)
        })
    }
    fn telemetry(&self) -> BoxFuture<'_, Result<Vec<Sample>, HwdError>> {
        self.call("telemetry", self.inner.telemetry())
    }
    fn set_goal(&self, goal: Goal) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("set_goal", self.inner.set_goal(goal))
    }
    fn set_goal_if_no_candidate(&self, goal: Goal) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("set_goal", self.inner.set_goal_if_no_candidate(goal))
    }
    fn set_goal_if_reset_unchanged(
        &self,
        goal: Goal,
        factory_reset_id: String,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call(
            "set_goal",
            self.inner
                .set_goal_if_reset_unchanged(goal, factory_reset_id),
        )
    }
    fn apply_candidate(&self, changes: Vec<KnobChange>) -> BoxFuture<'_, Result<(), HwdError>> {
        let mut changes = changes;
        if let Some(name) = *self.renamed_boost.lock().unwrap() {
            for change in &mut changes {
                if change.knob.as_str() == name {
                    change.knob = "cpu.boost_override_mhz".parse().unwrap();
                }
            }
        }
        self.call("apply_candidate", self.inner.apply_candidate(changes))
    }
    fn apply_candidate_if_unchanged(
        &self,
        mut changes: Vec<KnobChange>,
        mut expected: Vec<KnobState>,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        if let Some(name) = *self.renamed_boost.lock().unwrap() {
            for change in &mut changes {
                if change.knob.as_str() == name {
                    change.knob = "cpu.boost_override_mhz".parse().unwrap();
                }
            }
            for state in &mut expected {
                if state.spec.id.as_str() == name {
                    state.spec.id = "cpu.boost_override_mhz".parse().unwrap();
                }
            }
        }
        self.call(
            "apply_candidate",
            self.inner.apply_candidate_if_unchanged(changes, expected),
        )
    }
    fn reserve_candidate(&self) -> BoxFuture<'_, Result<String, HwdError>> {
        self.call("reserve_candidate", self.inner.reserve_candidate())
    }
    fn apply_reserved_candidate(
        &self,
        id: String,
        mut changes: Vec<KnobChange>,
        mut expected: Vec<KnobState>,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        if let Some(name) = *self.renamed_boost.lock().unwrap() {
            for change in &mut changes {
                if change.knob.as_str() == name {
                    change.knob = "cpu.boost_override_mhz".parse().unwrap();
                }
            }
            for state in &mut expected {
                if state.spec.id.as_str() == name {
                    state.spec.id = "cpu.boost_override_mhz".parse().unwrap();
                }
            }
        }
        self.restore_boost_factory(&mut expected);
        self.call(
            "apply_candidate",
            self.inner.apply_reserved_candidate(id, changes, expected),
        )
    }
    fn promote_owned(&self, candidate_id: String) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("promote", self.inner.promote_owned(candidate_id))
    }
    fn revert_owned(&self, candidate_id: String) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("revert", self.inner.revert_owned(candidate_id))
    }
    fn mark_failed_owned(
        &self,
        candidate_id: String,
        note: String,
    ) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call(
            "mark_failed",
            self.inner.mark_failed_owned(candidate_id, note),
        )
    }
    fn promote(&self) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("promote", self.inner.promote())
    }
    fn revert(&self) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("revert", self.inner.revert())
    }
    fn mark_failed(&self, note: String) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("mark_failed", self.inner.mark_failed(note))
    }
    fn heartbeat(&self) -> BoxFuture<'_, Result<(), HwdError>> {
        self.call("heartbeat", self.inner.heartbeat())
    }
    fn events_since(&self, seq: u64) -> BoxFuture<'_, Result<Vec<Event>, HwdError>> {
        Box::pin(async move {
            let mut events = self
                .call("events_since", self.inner.events_since(seq))
                .await?;
            self.date(&events);
            for event in &mut events {
                if let Some(at) = self.event_times.lock().unwrap().get(&event.seq) {
                    event.at_unix_ms = *at;
                }
            }
            if let Some(lost) = *self.lost_events.lock().unwrap() {
                events.retain(|e| !lost(&e.kind));
            }
            let extra: Vec<_> = self.injected_events.lock().unwrap().drain(..).collect();
            let start_seq = events.last().map_or(seq, |e| e.seq) + 1;
            for (next_seq, kind) in (start_seq..).zip(extra) {
                events.push(Event {
                    seq: next_seq,
                    at_unix_ms: 0,
                    candidate_id: None,
                    kind,
                });
            }
            Ok(events)
        })
    }
}
