//! Read-only diagnostic probe report and process UID helper.

use serde::Serialize;

use crate::access::{AccessError, Backend, Mailbox};
use crate::cores::{self, CoreAddr, CoreInfo, FuseMap};
use crate::module::{CO_HW_MAX, CO_HW_MIN, writes_allowed};
use crate::smu;
use crate::table::{self, PmLayout, Verified};

/// Serializable CPU identification snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdentityReport {
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
    pub model_name: String,
    pub cores: u32,
}

/// Serializable topology entry for one physical core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreInfoReport {
    pub index: u32,
    pub logical_cpus: Vec<u32>,
    pub core_id: u32,
    pub l3_id: Option<u32>,
}

/// Raw SMN core-disable fuse reading for one active CCD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreDisableFuseRaw {
    pub ccd: u32,
    pub smn_addr: u32,
    pub value: Result<u32, String>,
}

/// Raw SMN fuse values read via `smn_read` only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FuseRawReport {
    pub present: Result<u32, String>,
    pub down_ext: Result<u32, String>,
    pub core_disable: Vec<CoreDisableFuseRaw>,
}

/// Decoded active slots and disabled mask for one CCD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CcdFusesReport {
    pub ccd: u32,
    pub disabled_mask: u8,
    pub active_slots: Vec<u32>,
}

/// Topology core mapped to its physical SMU `(ccd, slot)` address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoreAddrReport {
    pub core_index: u32,
    pub ccd: u32,
    pub slot: u32,
    pub label: String,
}

/// Result of read-only harvested-CCD slot probing (`CO_READ` across all 8 slots).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum SlotProbeStatus {
    SkippedNoHarvestedCcd,
    SkippedFusesUnreadable(String),
    Passed,
    Failed(String),
}

/// Topology vs. fuse cross-check details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopologyComparisonReport {
    pub topology_cores: Result<Vec<CoreInfoReport>, String>,
    pub core_addresses: Result<Vec<CoreAddrReport>, String>,
    pub slot_probe: SlotProbeStatus,
    pub x3d: Option<bool>,
}

/// Decoded Curve Optimizer reading from `CO_READ` (`0xD5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoCoreReadValue {
    pub raw: u32,
    pub decoded: i32,
    pub echo_suspect: bool,
}

/// Per-core Curve Optimizer diagnostic reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoCoreReadReport {
    pub core_index: u32,
    pub ccd: u32,
    pub slot: u32,
    pub label: String,
    pub reading: Result<CoCoreReadValue, String>,
}

/// Power and thermal limits decoded from the PM table.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PmLimitsReport {
    pub ppt_limit_w: Result<f32, String>,
    pub ppt_value_w: Result<f32, String>,
    pub tdc_limit_a: Result<f32, String>,
    pub edc_limit_a: Result<f32, String>,
    pub tctl_limit_c: Result<f32, String>,
}

/// Complete read-only Ryzen diagnostic probe report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProbeReport {
    pub identity: Result<IdentityReport, String>,
    pub family: Result<String, String>,
    pub codename: Result<u32, String>,
    pub pm_version: Result<u32, String>,
    pub fuses_raw: FuseRawReport,
    pub fuses_decoded: Result<Vec<CcdFusesReport>, String>,
    pub topology: TopologyComparisonReport,
    pub co_labels: Vec<String>,
    pub co_closed_reason: Option<String>,
    pub co_reads: Result<Vec<CoCoreReadReport>, String>,
    pub boost_mhz: Result<u32, String>,
    pub pm_limits: Result<PmLimitsReport, String>,
    pub tctl_c: Result<f64, String>,
    pub pm_first_64: Result<Vec<Option<f32>>, String>,
}

/// Parses the `Uid:` line from `/proc/self/status` and returns the effective UID (2nd field).
pub fn effective_uid_from_status(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|field| field.parse::<u32>().ok())
}

/// Collects a read-only diagnostic snapshot without sending any write or forbidden SMU commands.
pub fn probe_report(backend: &mut dyn Backend, cores: Result<&[CoreInfo], &str>) -> ProbeReport {
    let identity_res = backend.identity();
    let identity = identity_res
        .as_ref()
        .map(|id| IdentityReport {
            family: id.family,
            model: id.model,
            stepping: id.stepping,
            model_name: id.model_name.clone(),
            cores: id.cores,
        })
        .map_err(ToString::to_string);

    let family_opt = identity_res
        .as_ref()
        .ok()
        .and_then(|id| table::family_of(id.family, id.model));
    let family = match &identity_res {
        Err(e) => Err(e.to_string()),
        Ok(id) => match family_opt {
            Some(fam) => Ok(format!("{fam:?}")),
            None => Err(format!(
                "unsupported CPUID family {:#x} model {:#x}",
                id.family, id.model
            )),
        },
    };
    let x3d = identity_res
        .as_ref()
        .ok()
        .map(|id| id.model_name.to_ascii_uppercase().contains("X3D"));

    let codename = backend.codename().map_err(|e| e.to_string());

    // SMU commands, SMN reads and PM table reads go to the driver only on a
    // CPU this module knows and whose driver codename matches: on any other
    // part the meaning of these numbers is not known.
    let skip_reason: Option<String> = match (&identity_res, family_opt, &codename) {
        (Err(e), _, _) => Some(format!("not read: CPU identity unreadable ({e})")),
        (Ok(id), None, _) => Some(format!(
            "not read: unsupported CPUID family {:#x} model {:#x}",
            id.family, id.model
        )),
        (Ok(_), Some(fam), Ok(c)) if *c == fam.codename() => None,
        (Ok(_), Some(_), _) => Some("not read: driver missing or codename mismatch".into()),
    };

    let pm_res = match &skip_reason {
        Some(reason) => Err(AccessError::NotPresent(reason.clone())),
        None => backend.pm_table(),
    };
    let pm_version = pm_res
        .as_ref()
        .map(|pm| pm.version)
        .map_err(ToString::to_string);
    let pm_limits = match (&pm_res, family_opt) {
        (Err(e), _) => Err(e.to_string()),
        (Ok(_), None) => Err("CPU family unknown; cannot select PM layout".into()),
        (Ok(pm), Some(fam)) => match PmLayout::for_version(fam, pm.version) {
            Some(layout) => Ok(PmLimitsReport {
                ppt_limit_w: layout.ppt_limit(&pm.bytes).map_err(|e| e.to_string()),
                ppt_value_w: layout.ppt_value(&pm.bytes).map_err(|e| e.to_string()),
                tdc_limit_a: layout.tdc_limit(&pm.bytes).map_err(|e| e.to_string()),
                edc_limit_a: layout.edc_limit(&pm.bytes).map_err(|e| e.to_string()),
                tctl_limit_c: layout.tctl_limit(&pm.bytes).map_err(|e| e.to_string()),
            }),
            None => Err(format!(
                "unknown PM table layout for {fam:?} version {:#010x}",
                pm.version
            )),
        },
    };
    let pm_first_64 = pm_res
        .as_ref()
        .map(|pm| {
            pm.bytes
                .as_chunks::<4>()
                .0
                .iter()
                .take(64)
                .map(|&arr| {
                    let val = f32::from_le_bytes(arr);
                    val.is_finite().then_some(val)
                })
                .collect::<Vec<_>>()
        })
        .map_err(ToString::to_string);

    let present_raw = match &skip_reason {
        Some(reason) => Err(reason.clone()),
        None => backend
            .smn_read(table::CCD_FUSE_PRESENT)
            .map_err(|e| e.to_string()),
    };
    let down_ext_raw = match &skip_reason {
        Some(reason) => Err(reason.clone()),
        None => backend
            .smn_read(table::CCD_FUSE_DOWN_EXT)
            .map_err(|e| e.to_string()),
    };
    let mut core_disable_raw = Vec::new();
    if let (Ok(p), Ok(d), Some(fam)) = (&present_raw, &down_ext_raw, family_opt)
        && *p != 0xFFFF_FFFF
        && *d != 0xFFFF_FFFF
    {
        let active = cores::decode_active_ccds(*p, *d);
        for ccd in 0..8u32 {
            if (active & (1 << ccd)) != 0 {
                let smn_addr = table::core_disable_fuse(fam, ccd);
                let value = backend.smn_read(smn_addr).map_err(|e| e.to_string());
                core_disable_raw.push(CoreDisableFuseRaw {
                    ccd,
                    smn_addr,
                    value,
                });
            }
        }
    }
    let fuses_raw = FuseRawReport {
        present: present_raw,
        down_ext: down_ext_raw,
        core_disable: core_disable_raw,
    };

    let fuse_map_res: Result<FuseMap, String> = match (&skip_reason, family_opt) {
        (None, Some(fam)) => cores::read_fuse_map(backend, fam),
        (Some(reason), _) => Err(reason.clone()),
        (None, None) => Err("CPU family unknown; cannot read per-CCD fuses".into()),
    };
    let fuses_decoded = fuse_map_res
        .as_ref()
        .map(|fm| {
            fm.ccds
                .iter()
                .map(|&(ccd, disabled_mask)| CcdFusesReport {
                    ccd,
                    disabled_mask,
                    active_slots: (0..8u32)
                        .filter(|slot| (disabled_mask & (1 << slot)) == 0)
                        .collect(),
                })
                .collect::<Vec<_>>()
        })
        .map_err(Clone::clone);

    let topology_cores = cores
        .map(|list| {
            list.iter()
                .map(|c| CoreInfoReport {
                    index: c.index,
                    logical_cpus: c.logical_cpus.clone(),
                    core_id: c.core_id,
                    l3_id: c.l3_id,
                })
                .collect::<Vec<_>>()
        })
        .map_err(ToString::to_string);

    let mapped_cores_res: Result<Vec<(u32, CoreAddr)>, String> = match cores {
        _ if skip_reason.is_some() => Err(skip_reason.clone().unwrap_or_default()),
        Err(e) => Err(e.to_string()),
        Ok([]) => Err("topology reports zero cores".into()),
        Ok(core_list) => {
            cores::core_addresses(core_list, fuse_map_res.as_ref().map_err(String::as_str)).map(
                |addrs| {
                    // `core_addresses` orders addresses by ascending `CoreInfo::index`.
                    let mut indices: Vec<u32> = core_list.iter().map(|c| c.index).collect();
                    indices.sort_unstable();
                    indices.into_iter().zip(addrs).collect()
                },
            )
        }
    };

    let core_addresses = mapped_cores_res
        .as_ref()
        .map(|pairs| {
            pairs
                .iter()
                .map(|&(core_index, addr)| CoreAddrReport {
                    core_index,
                    ccd: addr.ccd,
                    slot: addr.slot,
                    label: cores::co_label(core_index, addr),
                })
                .collect::<Vec<_>>()
        })
        .map_err(Clone::clone);

    let slot_probe = match &fuse_map_res {
        Err(e) => SlotProbeStatus::SkippedFusesUnreadable(e.clone()),
        Ok(fm) if !fm.ccds.iter().any(|&(_, mask)| mask != 0) => {
            SlotProbeStatus::SkippedNoHarvestedCcd
        }
        Ok(fm) => match cores::probe_slots(backend, fm) {
            Ok(()) => SlotProbeStatus::Passed,
            Err(e) => SlotProbeStatus::Failed(e.to_string()),
        },
    };

    let co_reads = match &mapped_cores_res {
        Err(e) => Err(e.clone()),
        Ok(pairs) => Ok(pairs
            .iter()
            .map(|&(core_index, addr)| {
                let arg = smu::co_read_arg(addr);
                let reading =
                    smu::send(backend, Mailbox::Rsmu, table::CO_READ, [arg, 0, 0, 0, 0, 0])
                        .map(|out| CoCoreReadValue {
                            raw: out[0],
                            decoded: smu::decode_co(out[0]),
                            echo_suspect: smu::echo_suspect(arg, out[0]),
                        })
                        .map_err(|e| e.to_string());
                CoCoreReadReport {
                    core_index,
                    ccd: addr.ccd,
                    slot: addr.slot,
                    label: cores::co_label(core_index, addr),
                    reading,
                }
            })
            .collect::<Vec<_>>()),
    };

    let co_closed_reason = if identity_res.is_err() {
        Some("co (cpu identity unreadable)".into())
    } else if family_opt.is_none() {
        Some("co (unsupported cpu family)".into())
    } else if !matches!(codename, Ok(c) if family_opt.is_some_and(|f| c == f.codename())) {
        Some("co (driver missing or codename mismatch)".into())
    } else if !family_opt.is_some_and(|f| Verified::for_family(f).co) {
        Some("co (unverified)".into())
    } else if x3d == Some(true) {
        Some("co (X3D)".into())
    } else if identity_res
        .as_ref()
        .is_ok_and(|id| !writes_allowed(&id.model_name))
    {
        Some("co (model name is not a Ryzen model)".into())
    } else if let Err(e) = cores {
        Some(format!("co (topology unavailable: {e})"))
    } else if cores.is_ok_and(<[CoreInfo]>::is_empty) {
        Some("co (topology unavailable: no cores)".into())
    } else if let Err(ref e) = mapped_cores_res {
        Some(format!("co (fuse/topology mismatch: {e})"))
    } else if let SlotProbeStatus::Failed(ref e) = slot_probe {
        Some(format!("co (slot probe failed: {e})"))
    } else if let Ok(ref reads) = co_reads
        && reads.iter().any(|r| match &r.reading {
            Err(_) => true,
            Ok(v) => v.echo_suspect || !(CO_HW_MIN..=CO_HW_MAX).contains(&v.decoded),
        })
    {
        Some("co (unreadable, echoed, or out of range)".into())
    } else {
        None
    };

    let co_labels = if co_closed_reason.is_none() {
        mapped_cores_res
            .as_ref()
            .map(|pairs| {
                pairs
                    .iter()
                    .map(|&(idx, addr)| cores::co_label(idx, addr))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let boost_mhz = match &skip_reason {
        Some(reason) => Err(reason.clone()),
        None => smu::send(backend, Mailbox::Rsmu, table::BOOST_READ, [0; 6])
            .map(|out| out[0])
            .map_err(|e| e.to_string()),
    };

    let tctl_c = backend.tctl_c().map_err(|e| e.to_string()).and_then(|v| {
        if v.is_finite() {
            Ok(v)
        } else {
            Err(format!("non-finite tctl_c: {v}"))
        }
    });

    ProbeReport {
        identity,
        family,
        codename,
        pm_version,
        fuses_raw,
        fuses_decoded,
        topology: TopologyComparisonReport {
            topology_cores,
            core_addresses,
            slot_probe,
            x3d,
        },
        co_labels,
        co_closed_reason,
        co_reads,
        boost_mhz,
        pm_limits,
        tctl_c,
        pm_first_64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::CpuIdentity;
    use crate::cores::CoreInfo;
    use crate::fake::{FakeSmu, SmuCall};
    use crate::sysfs::SysfsBackend;
    use crate::table::{Family, PmLayout, WRITE_COMMANDS};
    use tempfile::TempDir;

    fn make_cores(count: u32, l3_id: Option<u32>) -> Vec<CoreInfo> {
        (0..count)
            .map(|i| CoreInfo {
                index: i,
                logical_cpus: vec![i * 2, i * 2 + 1],
                core_id: i,
                l3_id,
            })
            .collect()
    }

    #[test]
    fn probe_sends_no_write_command() {
        let (mut fake, handle) = FakeSmu::new();
        let cores = make_cores(8, Some(0));
        let report = probe_report(&mut fake, Ok(&cores));

        assert!(report.identity.is_ok());
        assert_eq!(report.family.as_deref(), Ok("GraniteRidge"));
        assert!(report.co_closed_reason.is_none());
        assert_eq!(report.co_labels.len(), 8);
        assert_eq!(report.co_labels[0], "core 0 (CCD 0, slot 0)");

        let log = handle.log();
        assert!(
            log.iter().any(|c| matches!(
                c,
                SmuCall::Command {
                    cmd: table::CO_READ,
                    ..
                }
            )),
            "the probe must have read something on a supported CPU: {log:?}"
        );
        for call in log {
            if let SmuCall::Command { mailbox, cmd, .. } = call {
                assert!(
                    !WRITE_COMMANDS.contains(&(mailbox, cmd)),
                    "probe sent forbidden write command {cmd:#x} on {mailbox:?}"
                );
            }
        }
    }

    #[test]
    fn probe_on_unsupported_family_touches_neither_smu_nor_smn() {
        let (mut fake, handle) = FakeSmu::new();
        handle.set_identity(CpuIdentity {
            family: 0x19,
            model: 0x21,
            stepping: 0,
            model_name: "Unsupported 8-Core".into(),
            cores: 8,
        });
        handle.set_codename(12);
        let cores = make_cores(8, Some(0));
        let report = probe_report(&mut fake, Ok(&cores));
        assert!(report.family.is_err());
        assert!(handle.log().is_empty(), "{:?}", handle.log());
        assert!(report.co_reads.is_err());
        assert!(report.boost_mhz.is_err());
        assert!(report.fuses_raw.present.is_err());
        assert!(report.pm_version.is_err());
        let reason = report.co_closed_reason.as_deref().unwrap();
        assert!(reason.contains("unsupported cpu family"), "{reason}");
    }

    #[test]
    fn probe_with_wrong_codename_touches_neither_smu_nor_smn() {
        let (mut fake, handle) = FakeSmu::new();
        handle.set_codename(99);
        let cores = make_cores(8, Some(0));
        let report = probe_report(&mut fake, Ok(&cores));
        assert_eq!(report.codename, Ok(99));
        assert!(handle.log().is_empty(), "{:?}", handle.log());
        assert!(report.co_reads.is_err());
        assert!(report.boost_mhz.is_err());
        assert!(report.pm_limits.is_err());
        assert!(report.fuses_decoded.is_err());
    }

    #[test]
    fn probe_names_a_non_ryzen_model_as_closed() {
        let (mut fake, handle) = FakeSmu::new();
        handle.set_identity(CpuIdentity {
            family: 0x1A,
            model: 0x44,
            stepping: 0,
            model_name: "AMD EPYC Test 8-Core Processor".into(),
            cores: 8,
        });
        let cores = make_cores(8, Some(0));
        let report = probe_report(&mut fake, Ok(&cores));
        assert!(report.co_labels.is_empty());
        assert!(
            report
                .co_closed_reason
                .as_deref()
                .is_some_and(|r| r.contains("not a Ryzen"))
        );
    }

    #[test]
    fn probe_reports_unreadable_fields_without_failing() {
        let (mut fake, handle) = FakeSmu::new();
        handle.not_present(true);

        let report = probe_report(&mut fake, Err("sysfs topology missing"));
        assert!(report.identity.is_err());
        assert!(report.family.is_err());
        assert!(report.codename.is_err());
        assert!(report.pm_version.is_err());
        assert!(report.fuses_raw.present.is_err());
        assert!(report.fuses_raw.down_ext.is_err());
        assert!(report.fuses_decoded.is_err());
        assert!(report.topology.topology_cores.is_err());
        assert!(report.topology.core_addresses.is_err());
        assert!(report.co_labels.is_empty());
        assert!(report.co_closed_reason.is_some());
        assert!(report.co_reads.is_err());
        assert!(report.boost_mhz.is_err());
        assert!(report.pm_limits.is_err());
        assert!(report.tctl_c.is_err());
        assert!(report.pm_first_64.is_err());

        let json = serde_json::to_string_pretty(&report).expect("serializes cleanly");
        assert!(json.contains("sysfs topology missing"));
    }

    #[test]
    fn probe_reports_fuse_disagreement() {
        let (mut fake, handle) = FakeSmu::new();
        // Fuses say 6 active slots on CCD 0, topology reports 8 cores.
        handle.set_disabled_slots(0, 0b1001_0000);
        let cores = make_cores(8, Some(0));

        let report = probe_report(&mut fake, Ok(&cores));
        assert!(report.fuses_decoded.is_ok());
        assert!(report.topology.core_addresses.is_err());
        assert!(report.co_labels.is_empty());
        let reason = report
            .co_closed_reason
            .as_deref()
            .expect("co should be closed on fuse disagreement");
        assert!(
            reason.contains("fuse/topology mismatch"),
            "unexpected close reason: {reason}"
        );
    }

    #[test]
    fn probe_effective_uid_from_status() {
        let root_status = "Name:\taituner-ryzen-probe\nUmask:\t0022\nState:\tR (running)\nTgid:\t123\nPid:\t123\nUid:\t1000\t0\t0\t0\nGid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(effective_uid_from_status(root_status), Some(0));

        let user_status = "Name:\ttest\nUid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(effective_uid_from_status(user_status), Some(1000));

        assert_eq!(effective_uid_from_status("Uid:\t0\n"), None);
        assert_eq!(effective_uid_from_status("UidExtra:\t0\t0\t0\t0\n"), None);
        assert_eq!(effective_uid_from_status("Name:\tmissing\n"), None);
        assert_eq!(effective_uid_from_status("Uid:\t0\tnotnum\t0\t0\n"), None);
    }

    #[test]
    fn probe_sorts_unsorted_cores_and_detects_echo_and_non_finite_pm() {
        let (mut fake, handle) = FakeSmu::new();
        // Reverse core order in input slice.
        let mut cores = make_cores(8, Some(0));
        cores.reverse();

        // Put a NaN in PM table first 64 floats (at offset 0x10).
        handle.set_pm_limit(0x10, f32::NAN);
        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();
        handle.set_pm_limit(layout.ppt_limit, 142.0);
        handle.echo_reads(true);

        let report = probe_report(&mut fake, Ok(&cores));
        let co_reads = report.co_reads.as_ref().expect("co reads attempted");
        assert_eq!(co_reads.len(), 8);
        assert_eq!(co_reads[0].core_index, 0);
        assert_eq!(co_reads[0].slot, 0);
        assert_eq!(co_reads[7].core_index, 7);
        assert_eq!(co_reads[7].slot, 7);
        // Slot 0 has co_read_arg == 0, so echo_suspect is false; slots 1..=7 echo non-zero args.
        assert!(!co_reads[0].reading.as_ref().unwrap().echo_suspect);
        assert!(
            co_reads[1..]
                .iter()
                .all(|c| c.reading.as_ref().is_ok_and(|v| v.echo_suspect))
        );
        assert!(report.co_closed_reason.is_some());
        assert!(report.co_labels.is_empty());

        let first_64 = report.pm_first_64.as_ref().expect("pm_first_64");
        assert_eq!(first_64.len(), 64);
        assert_eq!(first_64[0x10 / 4], None);
        assert_eq!(first_64[layout.ppt_limit / 4], Some(142.0));

        let json = serde_json::to_string_pretty(&report).expect("NaN converted to null");
        assert!(json.contains("null"));
    }

    #[test]
    fn probe_x3d_closes_co_but_still_reads_diagnostic_values() {
        let (mut fake, handle) = FakeSmu::new();
        handle.set_identity(CpuIdentity {
            family: 0x1A,
            model: 0x44,
            stepping: 0,
            model_name: "AMD Ryzen Test 8-Core X3D Processor".into(),
            cores: 8,
        });
        let cores = make_cores(8, Some(0));
        let report = probe_report(&mut fake, Ok(&cores));

        assert_eq!(report.topology.x3d, Some(true));
        assert!(report.co_labels.is_empty());
        assert_eq!(report.co_closed_reason.as_deref(), Some("co (X3D)"));
        assert!(report.co_reads.is_ok());
        assert_eq!(report.boost_mhz, Ok(5000));
        assert!(report.fuses_raw.present.is_ok());
        assert_eq!(
            report.fuses_raw.present.as_ref().ok().copied(),
            Some(0x0040_0000)
        );
        assert_eq!(report.fuses_raw.down_ext.as_ref().ok().copied(), Some(0));
    }

    #[test]
    fn probe_codename_mismatch_or_missing_closes_co() {
        let (mut fake, handle) = FakeSmu::new();
        handle.set_codename(99);
        let cores = make_cores(8, Some(0));
        let report = probe_report(&mut fake, Ok(&cores));

        assert_eq!(report.codename, Ok(99));
        assert!(report.co_labels.is_empty());
        assert_eq!(
            report.co_closed_reason.as_deref(),
            Some("co (driver missing or codename mismatch)")
        );

        let tmp = TempDir::new().unwrap();
        let proc_dir = tmp.path().join("proc");
        std::fs::create_dir_all(&proc_dir).unwrap();
        std::fs::write(
            proc_dir.join("cpuinfo"),
            b"processor\t: 0\ncpu family\t: 26\nmodel\t\t: 68\nmodel name\t: AMD Ryzen Test 8-Core Processor\nstepping\t: 0\ncpu cores\t: 8\n",
        )
        .unwrap();
        let mut sysfs = SysfsBackend::new(tmp.path());
        let missing_report = probe_report(&mut sysfs, Ok(&cores));
        assert!(missing_report.codename.is_err());
        assert!(missing_report.co_labels.is_empty());
        assert_eq!(
            missing_report.co_closed_reason.as_deref(),
            Some("co (driver missing or codename mismatch)")
        );
    }

    #[test]
    fn probe_runs_slot_probe_on_harvested_ccd() {
        let (mut fake, handle) = FakeSmu::new();
        handle.set_disabled_slots(0, 0b1001_0000);
        let cores: Vec<CoreInfo> = [0, 1, 2, 3, 5, 6]
            .into_iter()
            .enumerate()
            .map(|(idx, cid)| CoreInfo {
                index: idx as u32,
                logical_cpus: vec![idx as u32 * 2, idx as u32 * 2 + 1],
                core_id: cid,
                l3_id: Some(0),
            })
            .collect();

        let report = probe_report(&mut fake, Ok(&cores));
        assert_eq!(report.topology.slot_probe, SlotProbeStatus::Passed);
        assert!(report.co_closed_reason.is_none());
        assert_eq!(report.co_labels.len(), 6);

        // If disabled slot unexpectedly responds OK, slot probe fails and CO closes.
        handle.force_slot_ok(0, 4, true);
        let failed_report = probe_report(&mut fake, Ok(&cores));
        assert!(matches!(
            failed_report.topology.slot_probe,
            SlotProbeStatus::Failed(_)
        ));
        assert!(failed_report.co_labels.is_empty());
        assert!(
            failed_report
                .co_closed_reason
                .as_deref()
                .is_some_and(|r| r.contains("slot probe failed"))
        );
    }
}
