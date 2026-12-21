//! SMU command table, verified family flags, PM table layouts, and SMN fuse addresses.

use crate::access::{AccessError, Mailbox};

/// Supported Ryzen desktop CPU families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    Raphael,
    GraniteRidge,
}

impl Family {
    /// Returns the expected `ryzen_smu` driver codename for this CPU family.
    pub const fn codename(self) -> u32 {
        match self {
            Self::Raphael => CODENAME_RAPHAEL,
            Self::GraniteRidge => CODENAME_GRANITE_RIDGE,
        }
    }
}

/// Maps CPUID `(family, model)` to a supported [`Family`].
pub fn family_of(family: u32, model: u32) -> Option<Family> {
    match (family, model) {
        (0x19, 0x61) => Some(Family::Raphael),
        (0x1A, 0x44) => Some(Family::GraniteRidge),
        _ => None,
    }
}

pub const CODENAME_RAPHAEL: u32 = 20;
pub const CODENAME_GRANITE_RIDGE: u32 = 23;

pub const CO_READ: u32 = 0xD5;
pub const CO_WRITE: u32 = 0x06;
pub const BOOST_READ: u32 = 0x6E;
pub const BOOST_WRITE: u32 = 0x70;
pub const PPT_WRITE: u32 = 0x56;
pub const TDC_WRITE: u32 = 0x57;
pub const EDC_WRITE: u32 = 0x58;
pub const TCTL_WRITE: u32 = 0x59;

/// Commands the product never sends (PBO scalar and MP1 write counterparts).
pub const NEVER_SENT: &[(Mailbox, u32)] = &[
    (Mailbox::Rsmu, 0x6D),
    (Mailbox::Rsmu, 0x5B),
    (Mailbox::Mp1, 0x2F),
    (Mailbox::Mp1, 0x3E),
    (Mailbox::Mp1, 0x3C),
    (Mailbox::Mp1, 0x3D),
    (Mailbox::Mp1, 0x3F),
];

/// The only commands the module sends: the reads and the six writes in use.
/// Everything else, including write numbers this list does not name, is
/// refused by [`crate::smu::send`].
pub const ALLOWED_COMMANDS: &[(Mailbox, u32)] = &[
    (Mailbox::Rsmu, CO_READ),
    (Mailbox::Rsmu, CO_WRITE),
    (Mailbox::Rsmu, BOOST_READ),
    (Mailbox::Rsmu, BOOST_WRITE),
    (Mailbox::Rsmu, PPT_WRITE),
    (Mailbox::Rsmu, TDC_WRITE),
    (Mailbox::Rsmu, EDC_WRITE),
    (Mailbox::Rsmu, TCTL_WRITE),
];

/// Write commands plus all [`NEVER_SENT`] commands.
pub const WRITE_COMMANDS: &[(Mailbox, u32)] = &[
    (Mailbox::Rsmu, CO_WRITE),
    (Mailbox::Rsmu, BOOST_WRITE),
    (Mailbox::Rsmu, PPT_WRITE),
    (Mailbox::Rsmu, TDC_WRITE),
    (Mailbox::Rsmu, EDC_WRITE),
    (Mailbox::Rsmu, TCTL_WRITE),
    (Mailbox::Rsmu, 0x6D),
    (Mailbox::Rsmu, 0x5B),
    (Mailbox::Mp1, 0x2F),
    (Mailbox::Mp1, 0x3E),
    (Mailbox::Mp1, 0x3C),
    (Mailbox::Mp1, 0x3D),
    (Mailbox::Mp1, 0x3F),
];

/// Returns true when `(mailbox, cmd)` is listed in [`WRITE_COMMANDS`].
pub fn is_write_command(mailbox: Mailbox, cmd: u32) -> bool {
    WRITE_COMMANDS.contains(&(mailbox, cmd))
}

pub const CCD_FUSE_PRESENT: u32 = 0x5D3BC;
pub const CCD_FUSE_DOWN_EXT: u32 = 0x5D3C0;

/// SMN address of the core-disable fuse for physical `ccd`.
pub fn core_disable_fuse(family: Family, ccd: u32) -> u32 {
    let base: u32 = match family {
        Family::GraniteRidge => 0x304A_03DC,
        Family::Raphael => 0x3008_1CD0,
    };
    base.wrapping_add(ccd.wrapping_mul(0x0200_0000))
}

/// Known PM table byte offsets and expected size for a supported PM version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PmLayout {
    pub version: u32,
    pub size: usize,
    pub ppt_limit: usize,
    pub ppt_value: usize,
    pub tdc_limit: usize,
    pub tctl_limit: usize,
    pub edc_limit: usize,
}

impl PmLayout {
    /// Returns the PM table layout for `(family, version)` if known.
    pub const fn for_version(family: Family, version: u32) -> Option<Self> {
        let size = match (family, version) {
            (Family::GraniteRidge, 0x00620105 | 0x00621101 | 0x00621102) => 0x724,
            (Family::GraniteRidge, 0x00620205 | 0x00621201 | 0x00621202) => 0x994,
            _ => return None,
        };
        Some(Self {
            version,
            size,
            ppt_limit: 0x008,
            ppt_value: 0x00C,
            tdc_limit: 0x020,
            tctl_limit: 0x028,
            edc_limit: 0x0FC,
        })
    }

    /// Reads a little-endian `f32` at `offset` after validating table length and finiteness.
    pub fn read_f32(&self, bytes: &[u8], offset: usize) -> Result<f32, AccessError> {
        if bytes.len() != self.size {
            return Err(AccessError::Malformed(format!(
                "PM table length {} does not match expected {:#x} for version {:#010x}",
                bytes.len(),
                self.size,
                self.version
            )));
        }
        let end = offset
            .checked_add(4)
            .ok_or_else(|| AccessError::Malformed("PM table offset overflow".into()))?;
        let slice = bytes.get(offset..end).ok_or_else(|| {
            AccessError::Malformed(format!("PM table offset {offset:#x} out of bounds"))
        })?;
        let arr: [u8; 4] = slice
            .try_into()
            .map_err(|_| AccessError::Malformed("PM table slice length mismatch".into()))?;
        let val = f32::from_le_bytes(arr);
        if !val.is_finite() {
            return Err(AccessError::Malformed(format!(
                "PM table value at {offset:#x} is not finite: {val}"
            )));
        }
        Ok(val)
    }

    pub fn ppt_limit(&self, bytes: &[u8]) -> Result<f32, AccessError> {
        self.read_f32(bytes, self.ppt_limit)
    }

    pub fn ppt_value(&self, bytes: &[u8]) -> Result<f32, AccessError> {
        self.read_f32(bytes, self.ppt_value)
    }

    pub fn tdc_limit(&self, bytes: &[u8]) -> Result<f32, AccessError> {
        self.read_f32(bytes, self.tdc_limit)
    }

    pub fn tctl_limit(&self, bytes: &[u8]) -> Result<f32, AccessError> {
        self.read_f32(bytes, self.tctl_limit)
    }

    pub fn edc_limit(&self, bytes: &[u8]) -> Result<f32, AccessError> {
        self.read_f32(bytes, self.edc_limit)
    }
}

/// Knob families the unverified experimental feature can unlock on a CPU family
/// that does not have them measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiedFamily {
    BoostUp,
    PowerLimits,
    TempLimit,
}

/// Per-family verified capability flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verified {
    pub co: bool,
    pub boost_down: bool,
    pub boost_up: bool,
    pub power_limits: bool,
    pub temp_limit: bool,
    pub pm_versions: &'static [u32],
}

const GRANITE_RIDGE_PM_VERSIONS: &[u32] = &[
    0x00620105, 0x00621101, 0x00621102, 0x00620205, 0x00621201, 0x00621202,
];

impl Verified {
    /// Returns the measured/verified capabilities for `family`.
    pub const fn for_family(family: Family) -> Self {
        match family {
            Family::GraniteRidge => Self {
                co: true,
                boost_down: true,
                boost_up: true,
                power_limits: true,
                temp_limit: true,
                pm_versions: &[0x00620105],
            },
            Family::Raphael => Self {
                co: false,
                boost_down: false,
                boost_up: false,
                power_limits: false,
                temp_limit: false,
                pm_versions: &[],
            },
        }
    }

    /// Enables all families and all known PM versions (for tests).
    pub const fn all() -> Self {
        Self {
            co: true,
            boost_down: true,
            boost_up: true,
            power_limits: true,
            temp_limit: true,
            pm_versions: GRANITE_RIDGE_PM_VERSIONS,
        }
    }

    /// Starts from `for_family(family)` and enables a single unverified knob family.
    ///
    /// Every knob family of Granite Ridge is measured, so there this adds
    /// nothing.
    pub const fn with_one(family: Family, feature: UnverifiedFamily) -> Self {
        let mut v = Self::for_family(family);
        match feature {
            UnverifiedFamily::BoostUp => v.boost_up = true,
            UnverifiedFamily::PowerLimits => v.power_limits = true,
            UnverifiedFamily::TempLimit => v.temp_limit = true,
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_detection() {
        assert_eq!(family_of(0x19, 0x61), Some(Family::Raphael));
        assert_eq!(family_of(0x1A, 0x44), Some(Family::GraniteRidge));
        assert_eq!(family_of(0x19, 0x21), None);
        assert_eq!(family_of(0x1B, 0x44), None);
    }

    #[test]
    fn pm_layout_known_versions() {
        for v in [0x00620105, 0x00621101, 0x00621102] {
            let layout = PmLayout::for_version(Family::GraniteRidge, v).expect("layout");
            assert_eq!(layout.size, 0x724);
            assert_eq!(layout.ppt_limit, 0x008);
            assert_eq!(layout.ppt_value, 0x00C);
            assert_eq!(layout.tdc_limit, 0x020);
            assert_eq!(layout.tctl_limit, 0x028);
            assert_eq!(layout.edc_limit, 0x0FC);
        }
        for v in [0x00620205, 0x00621201, 0x00621202] {
            let layout = PmLayout::for_version(Family::GraniteRidge, v).expect("layout");
            assert_eq!(layout.size, 0x994);
            assert_eq!(layout.ppt_limit, 0x008);
            assert_eq!(layout.edc_limit, 0x0FC);
        }
        assert!(PmLayout::for_version(Family::GraniteRidge, 0x12345678).is_none());
        assert!(PmLayout::for_version(Family::Raphael, 0x00620105).is_none());

        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();
        let mut buf = vec![0u8; layout.size];
        buf[layout.ppt_limit..layout.ppt_limit + 4].copy_from_slice(&142.0f32.to_le_bytes());
        assert!((layout.ppt_limit(&buf).unwrap() - 142.0).abs() < 1e-6);
        assert!(layout.ppt_limit(&[0u8; 16]).is_err());
    }

    #[test]
    fn granite_ridge_verified_paths_match_measurement() {
        assert_eq!(
            Verified::for_family(Family::GraniteRidge),
            Verified {
                co: true,
                boost_down: true,
                boost_up: true,
                power_limits: true,
                temp_limit: true,
                pm_versions: &[0x00620105],
            }
        );
        assert_eq!(
            Verified::for_family(Family::Raphael),
            Verified {
                co: false,
                boost_down: false,
                boost_up: false,
                power_limits: false,
                temp_limit: false,
                pm_versions: &[],
            }
        );
    }

    #[test]
    fn verified_with_one_adds_only_that_family() {
        let gr = Verified::for_family(Family::GraniteRidge);
        assert!(gr.co);
        assert!(gr.boost_down);
        assert!(gr.boost_up);
        assert!(gr.power_limits);
        assert!(gr.temp_limit);
        assert_eq!(gr.pm_versions, &[0x00620105]);

        let raph = Verified::for_family(Family::Raphael);
        assert!(!raph.co);
        assert!(!raph.boost_down);
        assert!(!raph.boost_up);
        assert!(!raph.power_limits);
        assert!(!raph.temp_limit);
        assert!(raph.pm_versions.is_empty());

        // Every path of Granite Ridge is measured, so one more adds nothing.
        for feature in [
            UnverifiedFamily::BoostUp,
            UnverifiedFamily::PowerLimits,
            UnverifiedFamily::TempLimit,
        ] {
            assert_eq!(Verified::with_one(Family::GraniteRidge, feature), gr);
        }

        assert_eq!(
            Verified::with_one(Family::Raphael, UnverifiedFamily::BoostUp),
            Verified {
                boost_up: true,
                ..raph
            }
        );
        assert_eq!(
            Verified::with_one(Family::Raphael, UnverifiedFamily::PowerLimits),
            Verified {
                power_limits: true,
                ..raph
            }
        );
        assert_eq!(
            Verified::with_one(Family::Raphael, UnverifiedFamily::TempLimit),
            Verified {
                temp_limit: true,
                ..raph
            }
        );

        let all = Verified::all();
        assert!(all.co && all.boost_down && all.boost_up && all.power_limits && all.temp_limit);
        assert_eq!(all.pm_versions.len(), 6);
    }

    #[test]
    fn core_disable_fuse_addresses_are_pinned() {
        assert_eq!(core_disable_fuse(Family::GraniteRidge, 0), 0x304A_03DC);
        assert_eq!(core_disable_fuse(Family::GraniteRidge, 1), 0x324A_03DC);
        assert_eq!(core_disable_fuse(Family::Raphael, 0), 0x3008_1CD0);
        assert_eq!(core_disable_fuse(Family::Raphael, 1), 0x3208_1CD0);
        assert_eq!(CCD_FUSE_PRESENT, 0x5D3BC);
        assert_eq!(CCD_FUSE_DOWN_EXT, 0x5D3C0);
    }

    #[test]
    fn command_lists_are_pinned() {
        let writes = [
            (Mailbox::Rsmu, 0x06),
            (Mailbox::Rsmu, 0x70),
            (Mailbox::Rsmu, 0x56),
            (Mailbox::Rsmu, 0x57),
            (Mailbox::Rsmu, 0x58),
            (Mailbox::Rsmu, 0x59),
        ];
        let reads = [(Mailbox::Rsmu, 0xD5), (Mailbox::Rsmu, 0x6E)];
        let mut allowed: Vec<_> = writes.iter().chain(&reads).copied().collect();
        allowed.sort_by_key(|&(m, c)| (m as u8, c));
        let mut listed = ALLOWED_COMMANDS.to_vec();
        listed.sort_by_key(|&(m, c)| (m as u8, c));
        assert_eq!(listed, allowed);

        for w in writes {
            assert!(is_write_command(w.0, w.1), "{w:?}");
        }
        for r in reads {
            assert!(!is_write_command(r.0, r.1), "{r:?}");
        }
        let never = [
            (Mailbox::Rsmu, 0x6D),
            (Mailbox::Rsmu, 0x5B),
            (Mailbox::Mp1, 0x2F),
            (Mailbox::Mp1, 0x3E),
            (Mailbox::Mp1, 0x3C),
            (Mailbox::Mp1, 0x3D),
            (Mailbox::Mp1, 0x3F),
        ];
        assert_eq!(NEVER_SENT, never);
        for n in never {
            assert!(is_write_command(n.0, n.1), "{n:?}");
            assert!(!ALLOWED_COMMANDS.contains(&n), "{n:?}");
        }
        assert_eq!(WRITE_COMMANDS.len(), writes.len() + never.len());
    }
}
