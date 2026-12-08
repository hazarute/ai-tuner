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
}

impl Inbox {
    pub(super) fn new(channel: mpsc::Receiver<Command>) -> Self {
        Self {
            channel: Some(channel),
            queued: VecDeque::new(),
        }
    }

    /// Takes in every command that has already arrived.
    fn drain(&mut self) {
        while let Some(channel) = &mut self.channel {
            match channel.try_recv() {
                Ok(command) => self.queued.push_back(command),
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

    /// Waits for one more command or for the channel to close.
    async fn arrival(&mut self) {
        let Some(channel) = &mut self.channel else {
            return;
        };
        match channel.recv().await {
            Some(command) => self.queued.push_back(command),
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
        tokio::pin!(run);
        loop {
            if self.stop_requested() {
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
