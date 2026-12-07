//! Running external programs behind a trait so tests never touch the system.

use aituner_platform::PlatformError;

/// Result of a finished program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs an external program and waits for it to finish.
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput, PlatformError>;
}

/// Runs real programs on this computer.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealRunner;

impl CommandRunner for RealRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput, PlatformError> {
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .map_err(|e| PlatformError::Command {
                program: program.to_string(),
                message: e.to_string(),
            })?;
        Ok(CommandOutput {
            // A program killed by a signal has no exit code.
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(test)]
pub(crate) use fake::FakeRunner;

#[cfg(test)]
mod fake {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    type Effect = Box<dyn Fn() + Send + Sync>;

    struct Expected {
        program: String,
        args: Vec<String>,
        output: Result<CommandOutput, PlatformError>,
        effect: Option<Effect>,
    }

    /// Test runner: expected calls are consumed in order, any other call panics.
    #[derive(Default)]
    pub(crate) struct FakeRunner {
        expected: Mutex<VecDeque<Expected>>,
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl FakeRunner {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Expects the next call and answers with `output`.
        pub(crate) fn expect(
            self,
            program: &str,
            args: &[&str],
            output: Result<CommandOutput, PlatformError>,
        ) -> Self {
            self.push(program, args, output, None)
        }

        /// Like `expect`, and runs `effect` when the call happens.
        pub(crate) fn expect_with(
            self,
            program: &str,
            args: &[&str],
            output: Result<CommandOutput, PlatformError>,
            effect: impl Fn() + Send + Sync + 'static,
        ) -> Self {
            self.push(program, args, output, Some(Box::new(effect)))
        }

        fn push(
            self,
            program: &str,
            args: &[&str],
            output: Result<CommandOutput, PlatformError>,
            effect: Option<Effect>,
        ) -> Self {
            self.expected.lock().unwrap().push_back(Expected {
                program: program.to_string(),
                args: args.iter().map(|a| a.to_string()).collect(),
                output,
                effect,
            });
            self
        }

        /// Panics when an expected call never happened.
        pub(crate) fn assert_done(&self) {
            let left = self.expected.lock().unwrap().len();
            assert_eq!(left, 0, "{left} expected call(s) never happened");
        }

        /// Calls made so far, in order.
        pub(crate) fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput, PlatformError> {
            let args_owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            self.calls
                .lock()
                .unwrap()
                .push((program.to_string(), args_owned.clone()));
            // Take the expectation out first so panics and effects never run
            // while a lock is held.
            let next = self.expected.lock().unwrap().pop_front();
            let Some(expected) = next else {
                panic!("unexpected call: {program} {args_owned:?}");
            };
            assert!(
                expected.program == program && expected.args == args_owned,
                "unexpected call: {program} {args_owned:?}, expected {} {:?}",
                expected.program,
                expected.args
            );
            if let Some(effect) = &expected.effect {
                effect();
            }
            expected.output
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn fake_runner_records_and_answers_in_order() {
            let ok = CommandOutput {
                status: 0,
                stdout: "a".into(),
                stderr: String::new(),
            };
            let runner = FakeRunner::new().expect("x", &["1"], Ok(ok.clone()));
            assert_eq!(runner.run("x", &["1"]), Ok(ok));
            assert_eq!(
                runner.calls(),
                vec![("x".to_string(), vec!["1".to_string()])]
            );
        }

        #[test]
        fn fake_runner_runs_effect_when_call_happens() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};
            let ok = CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            };
            let flag = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&flag);
            let runner = FakeRunner::new().expect_with("x", &[], Ok(ok), move || {
                seen.store(true, Ordering::SeqCst);
            });
            assert!(!flag.load(Ordering::SeqCst));
            runner.run("x", &[]).unwrap();
            assert!(flag.load(Ordering::SeqCst));
        }

        #[test]
        #[should_panic(expected = "never happened")]
        fn fake_runner_assert_done_panics_when_calls_are_left() {
            FakeRunner::new()
                .expect(
                    "x",
                    &[],
                    Ok(CommandOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }),
                )
                .assert_done();
        }

        #[test]
        #[should_panic(expected = "unexpected call")]
        fn fake_runner_panics_on_unexpected_call() {
            let _ = FakeRunner::new().run("x", &[]);
        }
    }
}
