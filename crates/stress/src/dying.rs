//! What a process says as a deadly signal ends it: which one it was, and on
//! which CPU.

use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use libc::{SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGSYS, SIGTRAP, c_int};

/// The signals that an unstable CPU can make a program die of. SIGKILL,
/// SIGTERM and the like come from outside.
///
/// A program ends itself with SIGABRT also where it gets no memory. That is
/// taken for a crash on purpose: a CPU that spoils the size of what is asked
/// for ends it in the same way, nothing tells the two apart, and a value that
/// is blamed wrongly does less harm than one that is kept wrongly.
const DEADLY: [(c_int, &str); 7] = [
    (SIGILL, "SIGILL"),
    (SIGTRAP, "SIGTRAP"),
    (SIGABRT, "SIGABRT"),
    (SIGBUS, "SIGBUS"),
    (SIGFPE, "SIGFPE"),
    (SIGSEGV, "SIGSEGV"),
    (SIGSYS, "SIGSYS"),
];

/// The signal that ended a process, if one did.
pub(crate) fn signal_of(status: ExitStatus) -> Option<u32> {
    status.signal().map(i32::unsigned_abs)
}

/// The name of `signal`, if it is one that an unstable CPU can make a program
/// die of.
pub(crate) fn name_of(signal: u32) -> Option<&'static str> {
    let mut deadly = DEADLY.iter();
    let found = deadly.find(|(deadly, _)| deadly.unsigned_abs() == signal);
    found.map(|(_, name)| *name)
}

/// From now on each deadly signal ends this process, with one line on the
/// standard output before it: a [`Told::Died`](crate::child::Told).
///
/// The first one does. The standard library has a handler of its own for
/// SIGSEGV and SIGBUS, which lets the program try again what failed: a fault
/// that does not come again would leave no trace.
#[cfg(target_os = "linux")]
pub(crate) fn tell_deaths() -> std::io::Result<()> {
    type Handler = extern "C" fn(c_int, *mut libc::siginfo_t, *mut libc::c_void);
    let handler: Handler = tell_and_die;
    for (signal, _) in DEADLY {
        // SAFETY: a `sigaction` of zeros is a valid one, and the handler has
        // the form that SA_SIGINFO asks for. On its own stack, which the
        // standard library gives each thread, it runs also when the one of
        // the thread is full.
        let set = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as libc::sighandler_t;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            // With all of them blocked, a fault in the handler itself ends
            // the process at once.
            libc::sigfillset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut())
        };
        if set != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn tell_deaths() -> std::io::Result<()> {
    Ok(())
}

/// Says on which CPU `signal` came, and dies of it.
///
/// It may interrupt anything, a thread that holds a lock or the memory
/// allocator too: it calls the system only, and takes no memory.
#[cfg(target_os = "linux")]
extern "C" fn tell_and_die(signal: c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // SAFETY: the kernel gives a valid `info` to a handler with SA_SIGINFO,
    // and that of a signal which a process sent has a `si_pid`. The rest are
    // calls that a signal handler may make, with pointers to what lives here.
    unsafe {
        let code = (*info).si_code;
        // Who sends a signal does so from another CPU, and any thread may get
        // it. One that the program raises itself, as it aborts, comes at once.
        let own = code == libc::SI_TKILL && (*info).si_pid() == libc::getpid();
        let cpu = match code > 0 || own {
            true => u32::try_from(libc::sched_getcpu()).ok(),
            false => None,
        };
        let words = LastWords::new(signal.unsigned_abs(), cpu);
        libc::write(
            libc::STDOUT_FILENO,
            words.bytes.as_ptr().cast(),
            words.length,
        );

        // Only now, so that a second thread with the same fault says its own.
        libc::signal(signal, libc::SIG_DFL);
        let mut only: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut only);
        libc::sigaddset(&mut only, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &only, std::ptr::null_mut());
        libc::raise(signal);
        // Not reached. To go on would hide the fault.
        libc::_exit(128 + signal);
    }
}

/// The line that is said, made without the memory allocator.
#[cfg(target_os = "linux")]
struct LastWords {
    bytes: [u8; 64],
    length: usize,
}

#[cfg(target_os = "linux")]
impl LastWords {
    /// It begins on a line of its own, whatever was just being written.
    fn new(signal: u32, cpu: Option<u32>) -> Self {
        let mut words = Self {
            bytes: [0; 64],
            length: 0,
        };
        words.say(b"\n{\"Died\":{\"signal\":");
        words.count(signal);
        words.say(b",\"cpu\":");
        match cpu {
            Some(cpu) => words.count(cpu),
            None => words.say(b"null"),
        }
        words.say(b"}}\n");
        words
    }

    fn say(&mut self, text: &[u8]) {
        for &byte in text {
            if let Some(at) = self.bytes.get_mut(self.length) {
                *at = byte;
                self.length += 1;
            }
        }
    }

    fn count(&mut self, number: u32) {
        let mut unit = 1_000_000_000;
        while unit > 1 && number < unit {
            unit /= 10;
        }
        while unit > 0 {
            self.say(&[b'0' + (number / unit % 10) as u8]);
            unit /= 10;
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::child::Told;

    #[test]
    fn the_last_words_are_a_line_that_can_be_read() {
        for signal in [0, 7, 11, 31, u32::MAX] {
            for cpu in [None, Some(0), Some(9), Some(10), Some(1005), Some(u32::MAX)] {
                let words = LastWords::new(signal, cpu);
                let said = std::str::from_utf8(&words.bytes[..words.length]).unwrap();
                let line = said.strip_prefix('\n').unwrap().strip_suffix('\n').unwrap();
                let told: Told = serde_json::from_str(line).unwrap();
                assert_eq!(told, Told::Died { signal, cpu });
            }
        }
    }
}
