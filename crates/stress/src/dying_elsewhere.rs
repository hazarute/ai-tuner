//! In the place of `dying` on systems without signals: nothing is told of the
//! end of a process.

use std::process::ExitStatus;

pub(crate) fn signal_of(_status: ExitStatus) -> Option<u32> {
    None
}

pub(crate) fn name_of(_signal: u32) -> Option<&'static str> {
    None
}

pub(crate) fn tell_deaths() -> std::io::Result<()> {
    Ok(())
}
