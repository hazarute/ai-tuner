//! Fake in-memory SMU backend and test control handle.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::access::{AccessError, Backend, CpuIdentity, Mailbox, PmTable};
use crate::smu::{self, SmuStatus};
use crate::table::{
    self, BOOST_READ, BOOST_WRITE, CCD_FUSE_DOWN_EXT, CCD_FUSE_PRESENT, CO_READ, CO_WRITE,
    CODENAME_GRANITE_RIDGE, EDC_WRITE, Family, PPT_WRITE, PmLayout, TCTL_WRITE, TDC_WRITE,
};

/// Recorded interaction with [`FakeSmu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmuCall {
    Command {
        mailbox: Mailbox,
        cmd: u32,
        args: [u32; 6],
    },
    SmnRead {
        addr: u32,
    },
    PmTable,
}

struct FakeState {
    identity: CpuIdentity,
    codename: u32,
    present: bool,
    ignore_writes: bool,
    echo_reads: bool,
    driver_style: bool,
    busy_remaining: usize,
    timeout_remaining: usize,
    fail_smn: bool,
    co: BTreeMap<(u32, u32), i32>,
    disabled_slots: BTreeMap<u32, u8>,
    forced_ok_slots: BTreeSet<(u32, u32)>,
    boost_mhz: u32,
    pm_version: u32,
    pm_bytes: Vec<u8>,
    frozen_pm: Option<(usize, PmTable)>,
    empty_pm_reads: usize,
    smn: BTreeMap<u32, u32>,
    smn_sequences: BTreeMap<u32, VecDeque<u32>>,
    tctl_c: f64,
    freqs: BTreeMap<u32, f64>,
    log: Vec<SmuCall>,
    pauses: Vec<Duration>,
}

fn lock(state: &Mutex<FakeState>) -> MutexGuard<'_, FakeState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn default_pm_bytes(version: u32) -> Vec<u8> {
    let layout = PmLayout::for_version(Family::GraniteRidge, version)
        .expect("default PM version must have a known layout");
    let mut bytes = vec![0u8; layout.size];
    write_pm_f32(&mut bytes, layout.ppt_limit, 1000.0);
    write_pm_f32(&mut bytes, layout.ppt_value, 50.0);
    write_pm_f32(&mut bytes, layout.tdc_limit, 500.0);
    write_pm_f32(&mut bytes, layout.tctl_limit, 95.0);
    write_pm_f32(&mut bytes, layout.edc_limit, 500.0);
    bytes
}

fn write_pm_f32(bytes: &mut [u8], offset: usize, value: f32) {
    if let Some(slice) = offset
        .checked_add(4)
        .and_then(|end| bytes.get_mut(offset..end))
    {
        slice.copy_from_slice(&value.to_le_bytes());
    }
}

/// In-memory [`Backend`] for unit and integration tests.
#[derive(Clone)]
pub struct FakeSmu {
    state: Arc<Mutex<FakeState>>,
}

/// Test-side control handle sharing state with a [`FakeSmu`].
#[derive(Clone)]
pub struct FakeSmuHandle {
    state: Arc<Mutex<FakeState>>,
}

impl FakeSmu {
    /// Creates a [`FakeSmu`] initialized as a single full Granite Ridge 8-core CCD.
    pub fn new() -> (Self, FakeSmuHandle) {
        let pm_version = 0x00620105;
        let pm_bytes = default_pm_bytes(pm_version);

        let mut co = BTreeMap::new();
        for slot in 0..8u32 {
            co.insert((0, slot), 0);
        }

        let mut smn = BTreeMap::new();
        smn.insert(CCD_FUSE_PRESENT, 0x0040_0000);
        smn.insert(CCD_FUSE_DOWN_EXT, 0);
        smn.insert(table::core_disable_fuse(Family::GraniteRidge, 0), 0);

        let mut freqs = BTreeMap::new();
        for cpu in 0..16u32 {
            freqs.insert(cpu, 4500.0);
        }

        let state = Arc::new(Mutex::new(FakeState {
            identity: CpuIdentity {
                family: 0x1A,
                model: 0x44,
                stepping: 0,
                model_name: "AMD Ryzen Test 8-Core Processor".into(),
                cores: 8,
            },
            codename: CODENAME_GRANITE_RIDGE,
            present: true,
            ignore_writes: false,
            echo_reads: false,
            driver_style: false,
            busy_remaining: 0,
            timeout_remaining: 0,
            fail_smn: false,
            co,
            disabled_slots: BTreeMap::new(),
            forced_ok_slots: BTreeSet::new(),
            boost_mhz: 5000,
            pm_version,
            pm_bytes,
            frozen_pm: None,
            empty_pm_reads: 0,
            smn,
            smn_sequences: BTreeMap::new(),
            tctl_c: 45.0,
            freqs,
            log: Vec::new(),
            pauses: Vec::new(),
        }));

        let handle = FakeSmuHandle {
            state: Arc::clone(&state),
        };
        (Self { state }, handle)
    }

    pub fn handle(&self) -> FakeSmuHandle {
        FakeSmuHandle {
            state: Arc::clone(&self.state),
        }
    }
}

impl FakeSmuHandle {
    pub fn ignore_writes(&self, ignore: bool) {
        lock(&self.state).ignore_writes = ignore;
    }

    pub fn echo_reads(&self, echo: bool) {
        lock(&self.state).echo_reads = echo;
    }

    /// Answers a busy or timed-out command like the real driver does: status
    /// OK, the argument registers unchanged, and the command not carried out.
    pub fn driver_style(&self, on: bool) {
        lock(&self.state).driver_style = on;
    }

    pub fn busy_for(&self, count: usize) {
        lock(&self.state).busy_remaining = count;
    }

    pub fn timeout_for(&self, count: usize) {
        lock(&self.state).timeout_remaining = count;
    }

    pub fn not_present(&self, missing: bool) {
        lock(&self.state).present = !missing;
    }

    pub fn set_tctl(&self, tctl_c: f64) {
        lock(&self.state).tctl_c = tctl_c;
    }

    pub fn set_pm_limit(&self, offset: usize, value: f32) {
        let mut st = lock(&self.state);
        write_pm_f32(&mut st.pm_bytes, offset, value);
    }

    pub fn set_pm_version(&self, version: u32) {
        let mut st = lock(&self.state);
        st.pm_version = version;
        if let Some(layout) = PmLayout::for_version(Family::GraniteRidge, version) {
            st.pm_bytes.resize(layout.size, 0);
        }
    }

    pub fn set_smn(&self, addr: u32, val: u32) {
        let mut st = lock(&self.state);
        st.smn.insert(addr, val);
        st.smn_sequences.remove(&addr);
    }

    pub fn set_smn_sequence(&self, addr: u32, vals: impl IntoIterator<Item = u32>) {
        let mut st = lock(&self.state);
        st.smn_sequences.insert(addr, vals.into_iter().collect());
    }

    pub fn fail_smn(&self, fail: bool) {
        lock(&self.state).fail_smn = fail;
    }

    pub fn set_freq(&self, cpu: u32, mhz: f64) {
        lock(&self.state).freqs.insert(cpu, mhz);
    }

    pub fn set_identity(&self, identity: CpuIdentity) {
        lock(&self.state).identity = identity;
    }

    pub fn set_codename(&self, codename: u32) {
        lock(&self.state).codename = codename;
    }

    pub fn set_disabled_slots(&self, ccd: u32, disabled_mask: u8) {
        let mut st = lock(&self.state);
        st.disabled_slots.insert(ccd, disabled_mask);
        if let Some(family) = table::family_of(st.identity.family, st.identity.model) {
            st.smn.insert(
                table::core_disable_fuse(family, ccd),
                u32::from(disabled_mask),
            );
        }
    }

    pub fn force_slot_ok(&self, ccd: u32, slot: u32, allow: bool) {
        let mut st = lock(&self.state);
        if allow {
            st.forced_ok_slots.insert((ccd, slot));
        } else {
            st.forced_ok_slots.remove(&(ccd, slot));
        }
    }

    /// Makes the next `count` PM table reads come back empty, as the driver
    /// does when its transfer command fails.
    pub fn empty_pm_reads(&self, count: usize) {
        lock(&self.state).empty_pm_reads = count;
    }

    /// Cuts or pads the PM table to `len` bytes.
    pub fn set_pm_len(&self, len: usize) {
        lock(&self.state).pm_bytes.resize(len, 0);
    }

    /// Snapshots the current PM table and returns that snapshot for the next `count` reads.
    pub fn freeze_pm_reads(&self, count: usize) {
        let mut st = lock(&self.state);
        if count == 0 {
            st.frozen_pm = None;
        } else {
            let snap = PmTable {
                version: st.pm_version,
                bytes: st.pm_bytes.clone(),
            };
            st.frozen_pm = Some((count, snap));
        }
    }

    pub fn log(&self) -> Vec<SmuCall> {
        lock(&self.state).log.clone()
    }

    pub fn clear_log(&self) {
        lock(&self.state).log.clear();
    }

    pub fn pauses(&self) -> Vec<Duration> {
        lock(&self.state).pauses.clone()
    }

    pub fn clear_pauses(&self) {
        lock(&self.state).pauses.clear();
    }
}

fn is_slot_disabled(st: &FakeState, ccd: u32, slot: u32) -> bool {
    if st.forced_ok_slots.contains(&(ccd, slot)) {
        return false;
    }
    let mask = st.disabled_slots.get(&ccd).copied().unwrap_or(0);
    slot < 8 && (mask & (1 << slot)) != 0
}

/// Milliwatts or milliamperes as the PM table shows them. The SMU of a 9700X
/// reports a limit of 1000 as 1000.00006, which is what this rounding gives.
fn milli_to_pm(milli: u32) -> f32 {
    milli as f32 * 0.001
}

impl Backend for FakeSmu {
    fn identity(&self) -> Result<CpuIdentity, AccessError> {
        let st = lock(&self.state);
        if !st.present {
            return Err(AccessError::NotPresent("fake SMU not present".into()));
        }
        Ok(st.identity.clone())
    }

    fn codename(&self) -> Result<u32, AccessError> {
        let st = lock(&self.state);
        if !st.present {
            return Err(AccessError::NotPresent("fake SMU not present".into()));
        }
        Ok(st.codename)
    }

    fn command(
        &mut self,
        mailbox: Mailbox,
        cmd: u32,
        args: [u32; 6],
    ) -> Result<[u32; 6], AccessError> {
        let mut st = lock(&self.state);
        if !st.present {
            return Err(AccessError::NotPresent("fake SMU not present".into()));
        }
        st.log.push(SmuCall::Command { mailbox, cmd, args });

        if st.busy_remaining > 0 {
            st.busy_remaining -= 1;
            if st.driver_style {
                return Ok(args);
            }
            return Err(AccessError::Status {
                mailbox,
                cmd,
                status: SmuStatus::RejectedBusy,
            });
        }
        if st.timeout_remaining > 0 {
            st.timeout_remaining -= 1;
            if st.driver_style {
                return Ok(args);
            }
            return Err(AccessError::Status {
                mailbox,
                cmd,
                status: SmuStatus::Timeout,
            });
        }

        if st.echo_reads && mailbox == Mailbox::Rsmu && (cmd == CO_READ || cmd == BOOST_READ) {
            return Ok(args);
        }

        match (mailbox, cmd) {
            (Mailbox::Rsmu, CO_READ) => {
                let ccd = (args[0] >> 28) & 0xF;
                let slot = (args[0] >> 20) & 0xF;
                if is_slot_disabled(&st, ccd, slot) {
                    if st.driver_style {
                        return Ok(args);
                    }
                    return Err(AccessError::Status {
                        mailbox,
                        cmd,
                        status: SmuStatus::InvalidArg,
                    });
                }
                let val = st.co.get(&(ccd, slot)).copied().unwrap_or(0);
                let mut out = args;
                // The driver returns the 16-bit margin sign-extended to 32 bits.
                out[0] = i32::from(val as i16) as u32;
                Ok(out)
            }
            (Mailbox::Rsmu, CO_WRITE) => {
                let ccd = (args[0] >> 28) & 0xF;
                let slot = (args[0] >> 20) & 0xF;
                if is_slot_disabled(&st, ccd, slot) {
                    return Err(AccessError::Status {
                        mailbox,
                        cmd,
                        status: SmuStatus::InvalidArg,
                    });
                }
                let val = smu::decode_co(args[0]);
                if !st.ignore_writes {
                    st.co.insert((ccd, slot), val);
                }
                Ok(args)
            }
            (Mailbox::Rsmu, BOOST_READ) => {
                let mut out = args;
                out[0] = st.boost_mhz;
                Ok(out)
            }
            (Mailbox::Rsmu, BOOST_WRITE) => {
                if !st.ignore_writes {
                    st.boost_mhz = args[0];
                }
                Ok(args)
            }
            (Mailbox::Rsmu, PPT_WRITE) => {
                if !st.ignore_writes {
                    write_pm_f32(&mut st.pm_bytes, 0x008, milli_to_pm(args[0]));
                }
                Ok(args)
            }
            (Mailbox::Rsmu, TDC_WRITE) => {
                if !st.ignore_writes {
                    write_pm_f32(&mut st.pm_bytes, 0x020, milli_to_pm(args[0]));
                }
                Ok(args)
            }
            (Mailbox::Rsmu, EDC_WRITE) => {
                if !st.ignore_writes {
                    write_pm_f32(&mut st.pm_bytes, 0x0FC, milli_to_pm(args[0]));
                }
                Ok(args)
            }
            (Mailbox::Rsmu, TCTL_WRITE) => {
                if !st.ignore_writes {
                    write_pm_f32(&mut st.pm_bytes, 0x028, args[0] as f32);
                }
                Ok(args)
            }
            _ => Err(AccessError::Status {
                mailbox,
                cmd,
                status: SmuStatus::UnknownCommand,
            }),
        }
    }

    fn pm_table(&mut self) -> Result<PmTable, AccessError> {
        let mut st = lock(&self.state);
        if !st.present {
            return Err(AccessError::NotPresent("fake SMU not present".into()));
        }
        st.log.push(SmuCall::PmTable);
        // Reading the table takes a transfer command through the mailbox: a
        // busy or timed-out SMU leaves the driver with nothing to hand out.
        let st = &mut *st;
        if let Some(left) = [
            &mut st.busy_remaining,
            &mut st.timeout_remaining,
            &mut st.empty_pm_reads,
        ]
        .into_iter()
        .find(|left| **left > 0)
        {
            *left -= 1;
            return Ok(PmTable {
                version: st.pm_version,
                bytes: Vec::new(),
            });
        }
        if let Some((remaining, snap)) = st.frozen_pm.take() {
            if remaining > 1 {
                st.frozen_pm = Some((remaining - 1, snap.clone()));
            }
            return Ok(snap);
        }
        Ok(PmTable {
            version: st.pm_version,
            bytes: st.pm_bytes.clone(),
        })
    }

    fn smn_read(&mut self, addr: u32) -> Result<u32, AccessError> {
        let mut st = lock(&self.state);
        if !st.present {
            return Err(AccessError::NotPresent("fake SMU not present".into()));
        }
        st.log.push(SmuCall::SmnRead { addr });
        if st.fail_smn {
            return Err(AccessError::Io(format!(
                "simulated SMN failure at {addr:#x}"
            )));
        }
        if let Some(seq) = st.smn_sequences.get_mut(&addr)
            && let Some(next) = seq.pop_front()
        {
            return Ok(next);
        }
        Ok(st.smn.get(&addr).copied().unwrap_or(0))
    }

    fn tctl_c(&mut self) -> Result<f64, AccessError> {
        let st = lock(&self.state);
        if !st.present {
            return Err(AccessError::NotPresent("fake SMU not present".into()));
        }
        Ok(st.tctl_c)
    }

    fn core_freq_mhz(&mut self, cpu: u32) -> Result<f64, AccessError> {
        let st = lock(&self.state);
        if !st.present {
            return Err(AccessError::NotPresent("fake SMU not present".into()));
        }
        st.freqs
            .get(&cpu)
            .copied()
            .ok_or_else(|| AccessError::NotPresent(format!("cpu {cpu} frequency missing")))
    }

    fn pause(&mut self, d: Duration) {
        lock(&self.state).pauses.push(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::CoreAddr;

    #[test]
    fn fake_supports_freeze_ignore_echo_and_not_present() {
        let (mut fake, handle) = FakeSmu::new();
        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();

        handle.set_pm_limit(layout.ppt_limit, 120.0);
        handle.freeze_pm_reads(2);
        handle.set_pm_limit(layout.ppt_limit, 80.0);

        let r1 = fake.pm_table().unwrap();
        let r2 = fake.pm_table().unwrap();
        let r3 = fake.pm_table().unwrap();
        assert!((layout.ppt_limit(&r1.bytes).unwrap() - 120.0).abs() < 1e-6);
        assert!((layout.ppt_limit(&r2.bytes).unwrap() - 120.0).abs() < 1e-6);
        assert!((layout.ppt_limit(&r3.bytes).unwrap() - 80.0).abs() < 1e-6);

        let arg = smu::co_write_arg(CoreAddr { ccd: 0, slot: 1 }, -15);
        handle.ignore_writes(true);
        fake.command(Mailbox::Rsmu, CO_WRITE, [arg, 0, 0, 0, 0, 0])
            .unwrap();
        let read_arg = smu::co_read_arg(CoreAddr { ccd: 0, slot: 1 });
        let out = fake
            .command(Mailbox::Rsmu, CO_READ, [read_arg, 0, 0, 0, 0, 0])
            .unwrap();
        assert_eq!(smu::decode_co(out[0]), 0);

        handle.echo_reads(true);
        let echoed = fake
            .command(Mailbox::Rsmu, CO_READ, [read_arg, 0, 0, 0, 0, 0])
            .unwrap();
        assert!(smu::echo_suspect(read_arg, echoed[0]));

        handle.not_present(true);
        assert!(matches!(fake.codename(), Err(AccessError::NotPresent(_))));
    }
}
