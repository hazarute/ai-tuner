//! The commands that have arrived, and waiting without missing one.

use std::collections::VecDeque;
use std::future::Future;

use tokio::sync::mpsc;

use super::Command;
use crate::bench::{CancelToken, Interrupt};

/// The command channel with the commands read from it but not yet carried
/// out. Without a channel it counts as closed.
#[derive(Default)]
pub(super) struct Inbox {
    channel: Option<mpsc::Receiver<Command>>,
    queued: VecDeque<Command>,
    /// A request to test the trial that waits for use at once. It is no
    /// command that gives way to the work under way: only whoever waits for
    /// use takes it up.
    test_now: bool,
}

impl Inbox {
    pub(super) fn new(channel: mpsc::Receiver<Command>) -> Self {
        Self {
            channel: Some(channel),
            queued: VecDeque::new(),
            test_now: false,
        }
    }

    /// Takes in a command that has arrived: a request to test now is noted,
    /// the others wait their turn.
    fn take_in(&mut self, command: Command) {
        match command {
            Command::TestNow => self.test_now = true,
            other => self.queued.push_back(other),
        }
    }

    /// Notes a request to test now.
    pub(super) fn ask_test_now(&mut self) {
        self.test_now = true;
    }

    /// Whether a request to test now is waiting, which stays.
    fn test_now_asked(&mut self) -> bool {
        self.drain();
        self.test_now
    }

    /// Whether a request to test now is waiting, and forgets it.
    pub(super) fn take_test_now(&mut self) -> bool {
        self.drain();
        std::mem::take(&mut self.test_now)
    }

    /// Takes in every command that has already arrived.
    fn drain(&mut self) {
        while let Some(channel) = &mut self.channel {
            match channel.try_recv() {
                Ok(command) => self.take_in(command),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => self.channel = None,
            }
        }
    }

    /// The oldest command not yet carried out.
    pub(super) fn next(&mut self) -> Option<Command> {
        self.drain();
        self.queued.pop_front()
    }

    pub(super) fn is_closed(&mut self) -> bool {
        self.drain();
        self.channel.is_none()
    }

    /// Whether there is a command to carry out or the channel closed.
    pub(super) fn is_pending(&mut self) -> bool {
        self.is_closed() || !self.queued.is_empty()
    }

    /// Whether a stop is waiting to be carried out.
    pub(super) fn stop_queued(&mut self) -> bool {
        self.drain();
        self.queued.contains(&Command::Stop)
    }

    /// Whether whatever is running must end now.
    pub(super) fn stop_requested(&mut self) -> bool {
        self.is_closed() || self.queued.contains(&Command::Stop)
    }

    /// Returns once a stop is waiting or the channel closed. Other commands
    /// come in and wait their turn.
    pub(super) async fn until_stop(&mut self) {
        while !self.stop_requested() {
            self.arrival().await;
        }
    }

    /// Waits for one more command or for the channel to close.
    async fn arrival(&mut self) {
        let Some(channel) = &mut self.channel else {
            return;
        };
        match channel.recv().await {
            Some(command) => self.take_in(command),
            None => self.channel = None,
        }
    }

    /// Returns once [`Inbox::is_pending`].
    pub(super) async fn wait(&mut self) {
        if !self.is_pending() {
            self.arrival().await;
        }
    }

    /// The result of `work`, or `None` if a command came first. `work` is
    /// dropped then, so it must be something that may be abandoned.
    pub(super) async fn unless_command<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        if self.is_pending() {
            return None;
        }
        tokio::select! {
            biased;
            () = self.arrival() => None,
            done = work => Some(done),
        }
    }

    /// Sees `run` through to its end. Only a stop, or the channel closing,
    /// cancels it; other commands wait.
    pub(super) async fn during_run<T>(
        &mut self,
        cancel: &CancelToken,
        run: impl Future<Output = T>,
    ) -> T {
        self.during(cancel, false, run).await
    }

    /// [`Inbox::during_run`] for a run that only waits for use: nothing is
    /// being tested, so any command cuts it short, and so does a request to
    /// test now. They stay to be taken up.
    pub(super) async fn during_wait<T>(
        &mut self,
        cancel: &CancelToken,
        run: impl Future<Output = T>,
    ) -> T {
        self.during(cancel, true, run).await
    }

    async fn during<T>(
        &mut self,
        cancel: &CancelToken,
        cut_for_test_now: bool,
        run: impl Future<Output = T>,
    ) -> T {
        tokio::pin!(run);
        loop {
            if self.stop_requested()
                || (cut_for_test_now && (self.is_pending() || self.test_now_asked()))
            {
                cancel.cancel(Interrupt::Stopped);
            }
            let open = self.channel.is_some();
            tokio::select! {
                biased;
                () = self.arrival(), if open => {}
                done = &mut run => return done,
            }
        }
    }
}
