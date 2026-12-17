//! Physical CCD/slot fuse decoding and topology-to-SMU core mapping.

use std::collections::{BTreeMap, BTreeSet};

use crate::access::{AccessError, Backend, Mailbox};
use crate::smu::{self, SmuStatus};
use crate::table::{self, Family};

/// Topology description of one physical core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreInfo {
    pub index: u32,
    pub logical_cpus: Vec<u32>,
    pub core_id: u32,
    pub l3_id: Option<u32>,
}

/// Physical SMU address `(ccd, slot)` of a core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreAddr {
    pub ccd: u32,
    pub slot: u32,
}

/// Decoded CCD and core-disable fuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuseMap {
    /// Active physical CCD index and its 8-bit disabled-slot mask.
    pub ccds: Vec<(u32, u8)>,
}

/// Decodes active CCD bitmask from `CCD_FUSE_PRESENT` and `CCD_FUSE_DOWN_EXT`.
pub fn decode_active_ccds(present: u32, second: u32) -> u8 {
    let present_bits = ((present >> 22) & 0x3) as u8;
    let down = (((present >> 30) & 0x3) | ((second & 0x3F) << 2)) as u8;
    present_bits & !down
}

fn read_smn_checked(b: &mut dyn Backend, addr: u32) -> Result<u32, String> {
    let val = b
        .smn_read(addr)
        .map_err(|e| format!("SMN read failed at {addr:#010x}: {e}"))?;
    if val == 0xFFFF_FFFF {
        return Err(format!("SMN read at {addr:#010x} returned 0xFFFF_FFFF"));
    }
    Ok(val)
}

/// Reads CCD and per-CCD core-disable fuses via interleaved double-reads.
pub fn read_fuse_map(b: &mut dyn Backend, family: Family) -> Result<FuseMap, String> {
    // Interleave PRESENT and DOWN_EXT reads so a stale driver buffer cannot repeat itself.
    let present_1 = read_smn_checked(b, table::CCD_FUSE_PRESENT)?;
    let second_1 = read_smn_checked(b, table::CCD_FUSE_DOWN_EXT)?;
    let present_2 = read_smn_checked(b, table::CCD_FUSE_PRESENT)?;
    let second_2 = read_smn_checked(b, table::CCD_FUSE_DOWN_EXT)?;

    if present_1 != present_2 {
        return Err(format!(
            "CCD present fuse disagreed across repeated reads: {present_1:#010x} vs {present_2:#010x}"
        ));
    }
    if second_1 != second_2 {
        return Err(format!(
            "CCD down-ext fuse disagreed across repeated reads: {second_1:#010x} vs {second_2:#010x}"
        ));
    }

    let active = decode_active_ccds(present_1, second_1);
    if active == 0 {
        return Err("fuse map reports zero active CCDs".into());
    }

    let mut ccds = Vec::new();
    for ccd in 0..8u32 {
        if (active & (1 << ccd)) == 0 {
            continue;
        }
        let addr = table::core_disable_fuse(family, ccd);
        let val_1 = read_smn_checked(b, addr)?;
        let sentinel = read_smn_checked(b, table::CCD_FUSE_PRESENT)?;
        if sentinel != present_1 {
            return Err(format!(
                "CCD present sentinel changed during CCD {ccd} fuse read"
            ));
        }
        let val_2 = read_smn_checked(b, addr)?;
        if val_1 != val_2 {
            return Err(format!(
                "core-disable fuse for CCD {ccd} disagreed across repeated reads: {val_1:#010x} vs {val_2:#010x}"
            ));
        }
        ccds.push((ccd, (val_1 & 0xFF) as u8));
    }

    Ok(FuseMap { ccds })
}

/// Maps logical topology cores to physical `(ccd, slot)` addresses, returning results in `index` order.
pub fn core_addresses(
    cores: &[CoreInfo],
    fuses: Result<&FuseMap, &str>,
) -> Result<Vec<CoreAddr>, String> {
    let mut seen_indices = BTreeSet::new();
    for c in cores {
        if !seen_indices.insert(c.index) {
            return Err(format!("duplicate topology core index {}", c.index));
        }
    }

    let fuse_map = match fuses {
        Ok(map) => map,
        Err(fuse_err) => return fallback_single_ccd(cores, fuse_err),
    };

    let mut groups: BTreeMap<u32, Vec<&CoreInfo>> = BTreeMap::new();
    for c in cores {
        let l3 = c.l3_id.ok_or_else(|| {
            format!(
                "topology core {} is missing L3 cache ID; refusing to guess CO mapping",
                c.index
            )
        })?;
        groups.entry(l3).or_default().push(c);
    }

    let mut ccds = fuse_map.ccds.clone();
    ccds.sort_by_key(|&(ccd, _)| ccd);

    if groups.len() != ccds.len() {
        return Err(format!(
            "topology reports {} L3 group(s) but fuses report {} active CCD(s)",
            groups.len(),
            ccds.len()
        ));
    }

    let mut mapped: Vec<(u32, CoreAddr)> = Vec::with_capacity(cores.len());
    for ((l3, mut group_cores), (ccd, disabled_mask)) in groups.into_iter().zip(ccds) {
        let active_slots: Vec<u32> = (0..8u32)
            .filter(|slot| (disabled_mask & (1 << slot)) == 0)
            .collect();
        if group_cores.len() != active_slots.len() {
            return Err(format!(
                "L3 group {l3} has {} core(s) but CCD {ccd} fuses report {} active slot(s)",
                group_cores.len(),
                active_slots.len()
            ));
        }

        group_cores.sort_by_key(|c| c.core_id);
        let mut seen_core_ids = BTreeSet::new();
        for (core, slot) in group_cores.into_iter().zip(active_slots) {
            if !seen_core_ids.insert(core.core_id) {
                return Err(format!(
                    "duplicate core_id {} in L3 group {l3}",
                    core.core_id
                ));
            }
            mapped.push((core.index, CoreAddr { ccd, slot }));
        }
    }

    mapped.sort_by_key(|&(index, _)| index);
    Ok(mapped.into_iter().map(|(_, addr)| addr).collect())
}

fn fallback_single_ccd(cores: &[CoreInfo], fuse_err: &str) -> Result<Vec<CoreAddr>, String> {
    if cores.len() != 8 {
        return Err(format!(
            "fuses unreadable ({fuse_err}) and fallback requires 8 cores, found {}",
            cores.len()
        ));
    }

    let first_l3 = cores[0].l3_id.ok_or_else(|| {
        format!("fuses unreadable ({fuse_err}) and core 0 is missing L3 cache ID")
    })?;

    let mut seen_core_ids = [false; 8];
    for c in cores {
        if c.l3_id != Some(first_l3) {
            return Err(format!(
                "fuses unreadable ({fuse_err}) and topology spans multiple or missing L3 groups"
            ));
        }
        let cid = usize::try_from(c.core_id).unwrap_or(usize::MAX);
        if cid >= 8 || seen_core_ids[cid] {
            return Err(format!(
                "fuses unreadable ({fuse_err}) and core_id {} is out of 0..8 or duplicated",
                c.core_id
            ));
        }
        seen_core_ids[cid] = true;
    }

    let mut ordered: Vec<&CoreInfo> = cores.iter().collect();
    ordered.sort_by_key(|c| c.index);
    Ok(ordered
        .into_iter()
        .map(|c| CoreAddr {
            ccd: 0,
            slot: c.core_id,
        })
        .collect())
}

/// Why [`probe_slots`] did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotProbeError {
    /// The SMU did not answer (busy, timed out, or did not process the
    /// command); asking again later may pass.
    NotReady(String),
    /// A slot behaved differently from what the fuses say.
    Mismatch(String),
}

impl std::fmt::Display for SlotProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotReady(m) | Self::Mismatch(m) => f.write_str(m),
        }
    }
}

fn is_busy(status: SmuStatus) -> bool {
    matches!(status, SmuStatus::RejectedBusy | SmuStatus::Timeout)
}

/// Probes all 8 slots on any harvested CCD (`disabled_mask != 0`) with read-only `CO_READ`.
pub fn probe_slots(b: &mut dyn Backend, fuses: &FuseMap) -> Result<(), SlotProbeError> {
    for &(ccd, disabled_mask) in &fuses.ccds {
        if disabled_mask == 0 {
            continue;
        }
        for slot in 0..8u32 {
            let addr = CoreAddr { ccd, slot };
            let arg = smu::co_read_arg(addr);
            let res = smu::send(b, Mailbox::Rsmu, table::CO_READ, [arg, 0, 0, 0, 0, 0]);
            let is_disabled = (disabled_mask & (1 << slot)) != 0;

            if is_disabled {
                match res {
                    Err(AccessError::Status { status, .. }) if !is_busy(status) => {}
                    Ok(out) if smu::echo_suspect(arg, out[0]) => {}
                    // The argument word of slot 0 of CCD 0 is 0, so the
                    // driver's answer to a rejected read (the argument,
                    // unchanged) is a 0 there.
                    Ok(out) if arg == 0 && out[0] == 0 => {}
                    Ok(_) => {
                        return Err(SlotProbeError::Mismatch(format!(
                            "disabled slot (CCD {ccd}, slot {slot}) unexpectedly responded to CO_READ"
                        )));
                    }
                    Err(AccessError::Status { .. }) => {
                        return Err(SlotProbeError::NotReady(format!(
                            "slot probe on disabled (CCD {ccd}, slot {slot}): SMU busy"
                        )));
                    }
                    Err(err) => {
                        return Err(SlotProbeError::Mismatch(format!(
                            "slot probe failed on disabled (CCD {ccd}, slot {slot}): {err}"
                        )));
                    }
                }
            } else {
                match res {
                    Ok(out) if !smu::echo_suspect(arg, out[0]) => {}
                    Ok(_) => {
                        return Err(SlotProbeError::NotReady(format!(
                            "enabled slot (CCD {ccd}, slot {slot}) echoed CO_READ argument"
                        )));
                    }
                    Err(AccessError::Status { status, .. }) if is_busy(status) => {
                        return Err(SlotProbeError::NotReady(format!(
                            "enabled slot (CCD {ccd}, slot {slot}) CO_READ: SMU busy"
                        )));
                    }
                    Err(err) => {
                        return Err(SlotProbeError::Mismatch(format!(
                            "enabled slot (CCD {ccd}, slot {slot}) failed CO_READ: {err}"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Formats the human-readable knob label for topology core `n` and physical `addr`.
pub fn co_label(n: u32, addr: CoreAddr) -> String {
    format!("core {n} (CCD {}, slot {})", addr.ccd, addr.slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeSmu, SmuCall};
    use crate::table::{CCD_FUSE_DOWN_EXT, CCD_FUSE_PRESENT, CO_READ, CO_WRITE, core_disable_fuse};

    fn make_core(index: u32, core_id: u32, l3_id: Option<u32>) -> CoreInfo {
        CoreInfo {
            index,
            logical_cpus: vec![index * 2, index * 2 + 1],
            core_id,
            l3_id,
        }
    }

    #[test]
    fn fuse_bits_decode() {
        assert_eq!(decode_active_ccds(0x00C0_0000, 0), 0b11);
        assert_eq!(decode_active_ccds(0x40C0_0000, 0), 0b10);
        assert_eq!(decode_active_ccds(0x0040_0000, 0), 0b01);
    }

    #[test]
    fn full_single_ccd_maps() {
        let cores: Vec<CoreInfo> = (0..8).map(|i| make_core(i, i, Some(0))).collect();
        let fuses = FuseMap { ccds: vec![(0, 0)] };
        let addrs = core_addresses(&cores, Ok(&fuses)).expect("maps");
        let expected: Vec<CoreAddr> = (0..8).map(|s| CoreAddr { ccd: 0, slot: s }).collect();
        assert_eq!(addrs, expected);
    }

    #[test]
    fn full_two_ccd_maps() {
        let mut cores = Vec::new();
        for i in 0..8 {
            cores.push(make_core(i, i, Some(0)));
        }
        for i in 0..8 {
            cores.push(make_core(8 + i, i, Some(1)));
        }
        let fuses = FuseMap {
            ccds: vec![(0, 0), (1, 0)],
        };
        let addrs = core_addresses(&cores, Ok(&fuses)).expect("maps");
        assert_eq!(addrs.len(), 16);
        assert_eq!(addrs[0], CoreAddr { ccd: 0, slot: 0 });
        assert_eq!(addrs[8], CoreAddr { ccd: 1, slot: 0 });
        assert_eq!(addrs[15], CoreAddr { ccd: 1, slot: 7 });
    }

    #[test]
    fn harvested_ccd_needs_slot_probe_agreement() {
        let cores: Vec<CoreInfo> = [0, 1, 2, 3, 5, 6]
            .into_iter()
            .enumerate()
            .map(|(idx, cid)| make_core(idx as u32, cid, Some(0)))
            .collect();
        let fuses = FuseMap {
            ccds: vec![(0, 0b1001_0000)],
        };
        let addrs = core_addresses(&cores, Ok(&fuses)).expect("maps");
        let slots: Vec<u32> = addrs.iter().map(|a| a.slot).collect();
        assert_eq!(slots, vec![0, 1, 2, 3, 5, 6]);

        let (mut fake, handle) = FakeSmu::new();
        handle.set_disabled_slots(0, 0b1001_0000);
        assert!(probe_slots(&mut fake, &fuses).is_ok());

        // Full CCDs do not get probed.
        handle.clear_log();
        let full = FuseMap { ccds: vec![(0, 0)] };
        assert!(probe_slots(&mut fake, &full).is_ok());
        assert!(handle.log().is_empty());

        // If SMU unexpectedly answers disabled slot 4 without rejecting or echoing, fail.
        handle.force_slot_ok(0, 4, true);
        assert!(probe_slots(&mut fake, &fuses).is_err());

        // Verify CO_READ was used when probing harvested CCD.
        assert!(handle.log().iter().any(|c| matches!(
            c,
            SmuCall::Command {
                mailbox: Mailbox::Rsmu,
                cmd: CO_READ,
                ..
            }
        )));
    }

    #[test]
    fn probe_slots_fails_closed_on_busy_and_timeout() {
        let fuses = FuseMap {
            ccds: vec![(0, 0b0000_0001)],
        };

        let (mut fake, handle) = FakeSmu::new();
        handle.set_disabled_slots(0, 0b0000_0001);
        handle.busy_for(4);
        assert!(probe_slots(&mut fake, &fuses).is_err());

        let (mut fake2, handle2) = FakeSmu::new();
        handle2.set_disabled_slots(0, 0b0000_0001);
        handle2.timeout_for(4);
        assert!(probe_slots(&mut fake2, &fuses).is_err());
    }

    #[test]
    fn slot_zero_fused_off_passes_the_probe_with_the_drivers_reject_form() {
        let fuses = FuseMap {
            ccds: vec![(0, 0b0000_0001)],
        };
        // The driver answers a rejected read with status OK and the argument
        // unchanged, which is a 0 for slot 0 of CCD 0.
        let (mut fake, handle) = FakeSmu::new();
        handle.driver_style(true);
        handle.set_disabled_slots(0, 0b0000_0001);
        assert_eq!(probe_slots(&mut fake, &fuses), Ok(()));
    }

    #[test]
    fn probe_slots_tells_not_ready_from_mismatch() {
        let fuses = FuseMap {
            ccds: vec![(0, 0b0000_0001)],
        };
        let (mut fake, handle) = FakeSmu::new();
        handle.set_disabled_slots(0, 0b0000_0001);
        handle.busy_for(4);
        assert!(matches!(
            probe_slots(&mut fake, &fuses),
            Err(SlotProbeError::NotReady(_))
        ));

        let (mut fake2, handle2) = FakeSmu::new();
        handle2.set_disabled_slots(0, 0b0000_0001);
        handle2.force_slot_ok(0, 0, true);
        fake2
            .command(
                Mailbox::Rsmu,
                CO_WRITE,
                [
                    smu::co_write_arg(CoreAddr { ccd: 0, slot: 0 }, -5),
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            )
            .unwrap();
        assert!(matches!(
            probe_slots(&mut fake2, &fuses),
            Err(SlotProbeError::Mismatch(_))
        ));
    }

    #[test]
    fn unreadable_fuses_fall_back_only_for_full_single_ccd() {
        let full8: Vec<CoreInfo> = (0..8).map(|i| make_core(i, i, Some(0))).collect();
        let addrs = core_addresses(&full8, Err("smn failed")).expect("fallback");
        assert_eq!(
            addrs,
            (0..8)
                .map(|i| CoreAddr { ccd: 0, slot: i })
                .collect::<Vec<_>>()
        );

        let six: Vec<CoreInfo> = (0..6).map(|i| make_core(i, i, Some(0))).collect();
        assert!(core_addresses(&six, Err("smn failed")).is_err());

        let two_l3: Vec<CoreInfo> = (0..8).map(|i| make_core(i, i % 4, Some(i / 4))).collect();
        assert!(core_addresses(&two_l3, Err("smn failed")).is_err());
    }

    #[test]
    fn fuse_reads_must_repeat() {
        let (mut fake, handle) = FakeSmu::new();
        handle.set_smn_sequence(CCD_FUSE_PRESENT, [0x0040_0000, 0x00C0_0000]);
        handle.set_smn(CCD_FUSE_DOWN_EXT, 0);
        assert!(read_fuse_map(&mut fake, Family::GraniteRidge).is_err());

        let (mut fake2, handle2) = FakeSmu::new();
        handle2.set_smn(CCD_FUSE_PRESENT, 0x0040_0000);
        handle2.set_smn(CCD_FUSE_DOWN_EXT, 0);
        handle2.set_smn_sequence(
            core_disable_fuse(Family::GraniteRidge, 0),
            [0x0000_0000, 0x0000_0010],
        );
        assert!(read_fuse_map(&mut fake2, Family::GraniteRidge).is_err());

        // Verify interleaved SMN reads on success.
        let (mut fake3, handle3) = FakeSmu::new();
        let map = read_fuse_map(&mut fake3, Family::GraniteRidge).expect("fuses");
        assert_eq!(map.ccds, vec![(0, 0)]);
        let smn_addrs: Vec<u32> = handle3
            .log()
            .into_iter()
            .filter_map(|c| match c {
                SmuCall::SmnRead { addr } => Some(addr),
                _ => None,
            })
            .collect();
        assert_eq!(
            smn_addrs,
            vec![
                CCD_FUSE_PRESENT,
                CCD_FUSE_DOWN_EXT,
                CCD_FUSE_PRESENT,
                CCD_FUSE_DOWN_EXT,
                core_disable_fuse(Family::GraniteRidge, 0),
                CCD_FUSE_PRESENT,
                core_disable_fuse(Family::GraniteRidge, 0),
            ]
        );

        // 0xFFFF_FFFF and SMN failure must error.
        handle3.set_smn(CCD_FUSE_PRESENT, 0xFFFF_FFFF);
        assert!(read_fuse_map(&mut fake3, Family::GraniteRidge).is_err());

        handle3.set_smn(CCD_FUSE_PRESENT, 0x0040_0000);
        handle3.fail_smn(true);
        assert!(read_fuse_map(&mut fake3, Family::GraniteRidge).is_err());
    }

    #[test]
    fn fuses_disagreeing_with_topology_close_co() {
        let cores8: Vec<CoreInfo> = (0..8).map(|i| make_core(i, i, Some(0))).collect();
        let six_slots = FuseMap {
            ccds: vec![(0, 0b1001_0000)],
        };
        assert!(core_addresses(&cores8, Ok(&six_slots)).is_err());

        let two_ccds = FuseMap {
            ccds: vec![(0, 0), (1, 0)],
        };
        assert!(core_addresses(&cores8, Ok(&two_ccds)).is_err());
    }

    #[test]
    fn missing_l3_closes_co() {
        let mut cores: Vec<CoreInfo> = (0..8).map(|i| make_core(i, i, Some(0))).collect();
        cores[3].l3_id = None;
        let fuses = FuseMap { ccds: vec![(0, 0)] };
        assert!(core_addresses(&cores, Ok(&fuses)).is_err());
        assert!(core_addresses(&cores, Err("unreadable")).is_err());
    }

    #[test]
    fn knob_n_is_topology_core_n() {
        // Non-contiguous core_ids in a harvested CCD still map to topology index order.
        let cores = vec![
            make_core(0, 2, Some(0)),
            make_core(1, 5, Some(0)),
            make_core(2, 1, Some(0)),
        ];
        // Active slots: 1, 3, 6 (mask disables 0, 2, 4, 5, 7 -> 0b1011_0101)
        let fuses = FuseMap {
            ccds: vec![(0, 0b1011_0101)],
        };
        let addrs = core_addresses(&cores, Ok(&fuses)).expect("maps");
        assert_eq!(
            addrs,
            vec![
                CoreAddr { ccd: 0, slot: 3 },
                CoreAddr { ccd: 0, slot: 6 },
                CoreAddr { ccd: 0, slot: 1 },
            ]
        );
    }

    #[test]
    fn co_label_format() {
        assert_eq!(
            co_label(3, CoreAddr { ccd: 1, slot: 4 }),
            "core 3 (CCD 1, slot 4)"
        );
    }
}
