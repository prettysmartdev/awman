//! The CLI's two-stage Ctrl-C.
//!
//! The CLI frontend owns the process's interrupt signal (design.md: Layer 2
//! never reads signals). One listener task, independent of the task running
//! the command, turns each Ctrl-C into the next stage:
//!
//! 1. The first cancels the invocation token Dispatch hands the command. A
//!    command that owns an agent stops it and removes its container before
//!    it returns; a relayed command forwards `Cancel` to the daemon; a local
//!    prompt returns at once (see `per_command::helpers::read_input_line`).
//! 2. The second forces. A command that finishes its own forced stop (the
//!    foreground daemon's `StopMode::Now`) claims this stage with
//!    [`CliInterrupt::claim_force`] and is left to finish it; otherwise the
//!    CLI exits with the interrupt status at once, as an unhandled SIGINT
//!    would, so a command that does not watch its token can always be
//!    killed.
//! 3. Any later Ctrl-C exits at once.
//!
//! A Ctrl-C typed at a raw-mode prompt never becomes a signal; the prompt
//! cancels the same token itself, so it counts as the first stage.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

/// The invocation's interrupt stages. Clones share them.
#[derive(Clone, Default)]
pub(crate) struct CliInterrupt {
    cancel: CancellationToken,
    force: CancellationToken,
    force_claimed: Arc<AtomicBool>,
}

/// What one Ctrl-C did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptStage {
    /// The command's token was cancelled.
    Cancelled,
    /// The command's claimed force token was cancelled.
    Forced,
    /// Nothing in the command handles this interrupt: exit 130.
    Exit,
}

impl CliInterrupt {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The token Dispatch hands the command (`Dispatch::with_cancellation`).
    pub(crate) fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Take the second stage: the next Ctrl-C after the first cancels the
    /// returned token instead of exiting the process.
    pub(crate) fn claim_force(&self) -> CancellationToken {
        self.force_claimed.store(true, Ordering::Release);
        self.force.clone()
    }

    /// Advance one stage.
    pub(crate) fn press(&self) -> InterruptStage {
        if !self.cancel.is_cancelled() {
            self.cancel.cancel();
            InterruptStage::Cancelled
        } else if self.force_claimed.load(Ordering::Acquire) && !self.force.is_cancelled() {
            self.force.cancel();
            InterruptStage::Forced
        } else {
            InterruptStage::Exit
        }
    }

    /// Listen for Ctrl-C on a task of its own, so the stages advance while
    /// the command task is blocked. Abort the handle once the command ends.
    pub(crate) fn listen(&self) -> tokio::task::JoinHandle<()> {
        let interrupt = self.clone();
        tokio::spawn(async move {
            let Ok(mut signals) = Interrupts::new() else {
                // No signal support: Ctrl-C keeps its default action.
                return;
            };
            while signals.recv().await {
                if interrupt.press() == InterruptStage::Exit {
                    std::process::exit(crate::data::command_status::CANCELLED_EXIT_CODE);
                }
            }
        })
    }
}

/// A persistent Ctrl-C stream, so no press between two waits is lost.
struct Interrupts {
    #[cfg(unix)]
    inner: tokio::signal::unix::Signal,
    #[cfg(windows)]
    inner: tokio::signal::windows::CtrlC,
}

impl Interrupts {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                inner: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                inner: tokio::signal::windows::ctrl_c()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    async fn recv(&mut self) -> bool {
        #[cfg(any(unix, windows))]
        {
            self.inner.recv().await.is_some()
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_interrupt_cancels_and_an_unclaimed_second_exits() {
        let interrupt = CliInterrupt::new();
        let token = interrupt.cancel_token();
        assert_eq!(interrupt.press(), InterruptStage::Cancelled);
        assert!(token.is_cancelled());
        assert_eq!(interrupt.press(), InterruptStage::Exit);
    }

    #[test]
    fn a_claimed_second_stage_forces_instead_of_exiting() {
        let interrupt = CliInterrupt::new();
        let force = interrupt.claim_force();
        assert_eq!(interrupt.press(), InterruptStage::Cancelled);
        assert!(!force.is_cancelled(), "the first stage only drains");
        assert_eq!(interrupt.press(), InterruptStage::Forced);
        assert!(force.is_cancelled());
        assert_eq!(interrupt.press(), InterruptStage::Exit);
    }

    #[test]
    fn a_prompt_cancelling_the_token_counts_as_the_first_stage() {
        let interrupt = CliInterrupt::new();
        interrupt.cancel_token().cancel();
        assert_eq!(interrupt.press(), InterruptStage::Exit);
    }
}
