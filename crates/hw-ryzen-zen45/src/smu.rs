//! SMU protocol helpers: status decoding, retries, argument encoding, and echo detection.

use std::time::Duration;

use crate::access::{AccessError, Backend, Mailbox};
use crate::cores::CoreAddr;
use crate::table::ALLOWED_COMMANDS;

/// Settle delay after SMU writes before reading back telemetry or registers.
pub const SMU_SETTLE: Duration = Duration::from_millis(150);

/// Pause between retries when the SMU reports busy or timeout.
pub const RETRY_PAUSE: Duration = Duration::from_millis(20);

/// Maximum number of retries after an initial `RejectedBusy` or `Timeout` status.
pub const MAX_RETRIES: usize = 3;

/// Pause between the bounded waits while the device is not ready at start.
pub const READY_WAIT_PAUSE: Duration = Duration::from_millis(100);

/// Number of bounded waits (after the first read) before a device that is
/// still not ready is given up on; the construction of a module spends this
/// once, not once per read.
pub const READY_WAIT_ATTEMPTS: usize = 30;

/// Status returned by the SMU mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmuStatus {
    Ok,
    Failed,
    UnknownCommand,
    RejectedPrereq,
    RejectedBusy,
    Timeout,
    InvalidArg,
    UnsupportedPlatform,
    Other(u32),
}

impl SmuStatus {
    pub fn from_u32(raw: u32) -> Self {
        match raw {
            1 => Self::Ok,
            0xFF => Self::Failed,
            0xFE => Self::UnknownCommand,
            0xFD => Self::RejectedPrereq,
            0xFC => Self::RejectedBusy,
            0xFB => Self::Timeout,
            0xFA => Self::InvalidArg,
            0xF9 => Self::UnsupportedPlatform,
            other => Self::Other(other),
        }
    }

    pub fn to_u32(self) -> u32 {
        match self {
            Self::Ok => 1,
            Self::Failed => 0xFF,
            Self::UnknownCommand => 0xFE,
            Self::RejectedPrereq => 0xFD,
            Self::RejectedBusy => 0xFC,
            Self::Timeout => 0xFB,
            Self::InvalidArg => 0xFA,
            Self::UnsupportedPlatform => 0xF9,
            Self::Other(raw) => raw,
        }
    }
}

impl From<u32> for SmuStatus {
    fn from(raw: u32) -> Self {
        Self::from_u32(raw)
    }
}

/// Sends an SMU command from [`crate::table::ALLOWED_COMMANDS`] only, retrying `RejectedBusy`/`Timeout`.
pub fn send(
    backend: &mut dyn Backend,
    mailbox: Mailbox,
    cmd: u32,
    args: [u32; 6],
) -> Result<[u32; 6], AccessError> {
    if !ALLOWED_COMMANDS.contains(&(mailbox, cmd)) {
        return Err(AccessError::Malformed(format!(
            "command {cmd:#x} on {mailbox:?} is not on the allow list"
        )));
    }

    for attempt in 0..=MAX_RETRIES {
        match backend.command(mailbox, cmd, args) {
            Ok(res) => return Ok(res),
            Err(AccessError::Status {
                status: SmuStatus::RejectedBusy | SmuStatus::Timeout,
                ..
            }) if attempt < MAX_RETRIES => {
                backend.pause(RETRY_PAUSE);
            }
            Err(err) => return Err(err),
        }
    }

    unreachable!("retry loop always returns on attempt == MAX_RETRIES")
}

/// Encodes a Curve Optimizer write argument for physical `addr` and signed margin `m`.
pub fn co_write_arg(addr: CoreAddr, m: i32) -> u32 {
    co_read_arg(addr) | u32::from((m as i16) as u16)
}

/// Encodes a Curve Optimizer read argument for physical `addr`.
pub fn co_read_arg(addr: CoreAddr) -> u32 {
    ((addr.ccd & 0xF) << 28) | ((addr.slot & 0xF) << 20)
}

/// Decodes a signed 16-bit Curve Optimizer margin from the low 16 bits of `raw`.
pub fn decode_co(raw: u32) -> i32 {
    i32::from((raw as u16) as i16)
}

/// Scales a non-negative value in base units (W, A) to milli-units (mW, mA).
pub fn milli(v: i32) -> Result<u32, AccessError> {
    let base = u32::try_from(v).map_err(|_| {
        AccessError::Malformed(format!("milli value must be non-negative, got {v}"))
    })?;
    base.checked_mul(1000).ok_or_else(|| {
        AccessError::Malformed(format!("milli value {v} overflows u32 when scaled by 1000"))
    })
}

/// Returns true when the SMU echoed a non-zero argument word unchanged.
pub fn echo_suspect(sent: u32, got: u32) -> bool {
    sent != 0 && got == sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeSmu;
    use crate::table::{CO_READ, NEVER_SENT};

    #[test]
    fn co_args_match_measured_encoding() {
        let addr = CoreAddr { ccd: 0, slot: 3 };
        assert_eq!(co_write_arg(addr, -5), 0x0030_FFFB);
        assert_eq!(co_read_arg(addr), 0x0030_0000);
        assert_eq!(decode_co(0xFFFF_FFFB), -5);
        assert_eq!(decode_co(0x0000_0005), 5);
        assert_eq!(decode_co(0x0000_0000), 0);

        let ccd1 = CoreAddr { ccd: 1, slot: 2 };
        assert_eq!(co_write_arg(ccd1, -10), 0x1020_FFF6);
        assert_eq!(co_read_arg(ccd1), 0x1020_0000);
    }

    #[test]
    fn milli_encoding() {
        assert_eq!(milli(100).unwrap(), 100_000);
        assert_eq!(milli(0).unwrap(), 0);
        assert_eq!(milli(142).unwrap(), 142_000);
        assert!(matches!(milli(-1), Err(AccessError::Malformed(_))));
        assert!(matches!(milli(5_000_000), Err(AccessError::Malformed(_))));
    }

    #[test]
    fn status_codes_decode() {
        assert_eq!(SmuStatus::from_u32(1), SmuStatus::Ok);
        assert_eq!(SmuStatus::from_u32(0xFF), SmuStatus::Failed);
        assert_eq!(SmuStatus::from_u32(0xFE), SmuStatus::UnknownCommand);
        assert_eq!(SmuStatus::from_u32(0xFD), SmuStatus::RejectedPrereq);
        assert_eq!(SmuStatus::from_u32(0xFC), SmuStatus::RejectedBusy);
        assert_eq!(SmuStatus::from_u32(0xFB), SmuStatus::Timeout);
        assert_eq!(SmuStatus::from_u32(0xFA), SmuStatus::InvalidArg);
        assert_eq!(SmuStatus::from_u32(0xF9), SmuStatus::UnsupportedPlatform);
        assert_eq!(SmuStatus::from_u32(0x42), SmuStatus::Other(0x42));
    }

    #[test]
    fn send_retries_busy_three_times() {
        let (mut fake, handle) = FakeSmu::new();
        handle.busy_for(3);
        let res = send(&mut fake, Mailbox::Rsmu, CO_READ, [0; 6]);
        assert!(res.is_ok());
        assert_eq!(handle.pauses(), vec![RETRY_PAUSE; 3]);
        assert_eq!(handle.log().len(), 4);

        handle.clear_log();
        handle.clear_pauses();
        handle.busy_for(4);
        let err = send(&mut fake, Mailbox::Rsmu, CO_READ, [0; 6]).unwrap_err();
        assert_eq!(
            err,
            AccessError::Status {
                mailbox: Mailbox::Rsmu,
                cmd: CO_READ,
                status: SmuStatus::RejectedBusy,
            }
        );
        assert_eq!(handle.pauses(), vec![RETRY_PAUSE; 3]);
        assert_eq!(handle.log().len(), 4);
    }

    #[test]
    fn send_retries_timeout() {
        let (mut fake, handle) = FakeSmu::new();
        handle.timeout_for(2);
        let res = send(&mut fake, Mailbox::Rsmu, CO_READ, [0; 6]);
        assert!(res.is_ok());
        assert_eq!(handle.pauses(), vec![RETRY_PAUSE; 2]);
        assert_eq!(handle.log().len(), 3);
    }

    #[test]
    fn send_refuses_never_sent_commands() {
        let (mut fake, handle) = FakeSmu::new();
        for &(mailbox, cmd) in NEVER_SENT {
            let err = send(&mut fake, mailbox, cmd, [0; 6]).unwrap_err();
            assert!(matches!(err, AccessError::Malformed(_)));
        }
        assert!(handle.log().is_empty());
    }

    #[test]
    fn send_refuses_every_command_not_on_the_allow_list() {
        let (mut fake, handle) = FakeSmu::new();
        // Write numbers the repository's own notes name, never sent today.
        let mut unlisted: Vec<(Mailbox, u32)> = vec![(Mailbox::Rsmu, 0x07), (Mailbox::Mp1, 0x35)];
        unlisted.extend((0x50..=0x55).map(|c| (Mailbox::Rsmu, c)));
        unlisted.extend((0x50..=0x57).map(|c| (Mailbox::Mp1, c)));
        // A listed number on the other mailbox is a different command.
        unlisted.push((Mailbox::Mp1, CO_READ));
        for (mailbox, cmd) in unlisted {
            let err = send(&mut fake, mailbox, cmd, [0; 6]).unwrap_err();
            assert!(
                matches!(err, AccessError::Malformed(_)),
                "{mailbox:?} {cmd:#x}"
            );
        }
        assert!(handle.log().is_empty());
        for &(mailbox, cmd) in crate::table::ALLOWED_COMMANDS {
            assert!(!matches!(
                send(&mut fake, mailbox, cmd, [0; 6]),
                Err(AccessError::Malformed(_))
            ));
        }
    }

    #[test]
    fn echo_detection() {
        assert!(!echo_suspect(0, 0));
        assert!(echo_suspect(0x0030_0000, 0x0030_0000));
        assert!(!echo_suspect(0x0030_0000, 0xFFFF_FFFB));
    }
}
