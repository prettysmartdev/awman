//! CLI presentation for `awman attach`.
use async_trait::async_trait;
use std::io::{IsTerminal, Write};
use tokio_util::sync::CancellationToken;

use crate::command::commands::attach::{initial_client_frames, AttachCommandFrontend};
use crate::command::error::CommandError;
use crate::command::terminals::{ReplayEffect, ReplayFeed, ReplayFilter, LAGGED_MESSAGE};
use crate::data::ids::TerminalId;
use crate::data::terminal::{DetachReason, HostOutputPolicy, TerminalClientFrame, TerminalFrame};
use crate::engine::remote::terminal_client::TerminalStream;
use crate::frontend::cli::command_frontend::RawModeGuard;
use crate::frontend::cli::CliFrontend;
use crate::frontend::terminal_output_filter::HostOutputFilter;

/// The host filter when stdout is a TTY; bytes pass unchanged to a pipe.
/// One instance serves the producer stream (history and live output); a
/// second, same policy, filters snapshot repaints so they never disturb the
/// stream's mid-sequence state (WI 0105).
struct CliFilter(Option<(HostOutputFilter, HostOutputFilter)>);

impl ReplayFilter for CliFilter {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        match &mut self.0 {
            Some((filter, _)) => filter.feed(chunk, out),
            None => out.extend_from_slice(chunk),
        }
    }
    fn finish(&mut self, out: &mut Vec<u8>) {
        if let Some((filter, _)) = &mut self.0 {
            filter.finish(out);
        }
    }
    fn feed_snapshot(&mut self, screen: &[u8], out: &mut Vec<u8>) {
        match &mut self.0 {
            Some((_, filter)) => {
                filter.feed(screen, out);
                filter.finish(out);
            }
            None => out.extend_from_slice(screen),
        }
    }
}

fn output_filter(tty: bool, policy: HostOutputPolicy) -> CliFilter {
    CliFilter(tty.then(|| (HostOutputFilter::new(policy), HostOutputFilter::new(policy))))
}

// Ctrl-C and Ctrl-\\ remain viewer controls even for a read-only session. Preserve the
// input preceding it; no byte following the detach key is sent to the agent.
fn input_before_detach(bytes: &[u8]) -> (&[u8], bool) {
    match bytes.iter().position(|b| matches!(*b, 0x03 | 0x1c)) {
        Some(at) => (&bytes[..at], true),
        None => (bytes, false),
    }
}

#[cfg(unix)]
fn spawn_input(
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    stop: CancellationToken,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        use std::io::Read;
        use std::os::fd::AsFd;
        let mut stdin = std::io::stdin();
        let mut buffer = [0; 1024];
        while !stop.is_cancelled() {
            // A bounded poll avoids Tokio's permanently blocked stdin worker
            // keeping the process alive after the viewer detaches.
            let ready = {
                let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
                poll(&mut fds, PollTimeout::from(50u16)).unwrap_or(0)
            };
            if ready < 0 {
                break;
            }
            if ready == 0 {
                continue;
            }
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => loop {
                    if stop.is_cancelled() {
                        return;
                    }
                    match tx.try_send(buffer[..n].to_vec()) {
                        Ok(()) => break,
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            std::thread::park_timeout(std::time::Duration::from_millis(10))
                        }
                    }
                },
            }
        }
    })
}

#[cfg(not(unix))]
fn spawn_input(
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    stop: CancellationToken,
) -> std::thread::JoinHandle<()> {
    // A blocked OS reader is detached at teardown; unlike tokio::io::stdin
    // it cannot keep the async runtime waiting for its blocking pool to exit.
    std::thread::spawn(move || {
        use std::io::Read;
        let mut stdin = std::io::stdin();
        let mut buffer = [0; 1024];
        while !stop.is_cancelled() {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stop.is_cancelled() || tx.blocking_send(buffer[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

#[async_trait]
impl AttachCommandFrontend for CliFrontend {
    fn begin_attach(&mut self, _: &TerminalId) -> CancellationToken {
        // A child of the invocation's token: the CLI's Ctrl-C (its first
        // stage) detaches; the command's own cancel stays local to it.
        let cancel = self.interrupt.cancel_token().child_token();
        self.attach_cancel = Some(cancel.clone());
        self.attach_hangup = CancellationToken::new();
        self.attach_exit_code
            .store(0, std::sync::atomic::Ordering::Relaxed);
        cancel
    }
    fn hangup(&self) -> CancellationToken {
        self.attach_hangup.clone()
    }
    fn bind_terminal(
        &mut self,
        _slot: crate::command::commands::attach::AttachSlot,
        mut stream: TerminalStream,
        read_only: bool,
        policy: HostOutputPolicy,
    ) -> Result<tokio::task::JoinHandle<()>, CommandError> {
        let tty = std::io::stdout().is_terminal();
        if std::io::stdin().is_terminal() {
            self.raw_mode_guard =
                Some(RawModeGuard::enable().map_err(|e| CommandError::Other(e.to_string()))?);
        }
        let cancel = self.attach_cancel.clone().unwrap_or_default();
        let exit_code = self.attach_exit_code.clone();
        let hangup = self.attach_hangup.clone();
        Ok(tokio::spawn(async move {
            let mut filter = output_filter(tty, policy);
            let (input_tx, mut input_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
            let stop = CancellationToken::new();
            let _stop_on_drop = stop.clone().drop_guard();
            let input = spawn_input(input_tx, stop.clone());
            let hup = hangup_signal();
            tokio::pin!(hup);
            let mut resize_tick = tokio::time::interval(std::time::Duration::from_millis(100));
            let mut writable = !read_only;
            let mut feed = ReplayFeed::new();
            let mut last_size = crossterm::terminal::size().ok();
            // Only a TTY has a screen to fit; a pipe gets the snapshot as is.
            if let (true, Some((cols, rows))) = (tty, last_size) {
                feed.set_viewer_size(cols, rows);
            }
            for frame in initial_client_frames(read_only, last_size) {
                if stream.send(frame).await.is_err() {
                    hangup.cancel();
                }
            }
            let mut reason = DetachReason::User;
            loop {
                tokio::select! {
                    biased;
                    _ = hangup.cancelled() => { reason = DetachReason::Hangup; break; }
                    _ = cancel.cancelled() => break,
                    _ = &mut hup => { reason = DetachReason::Hangup; break; }
                    _ = resize_tick.tick(), if writable => {
                        let size = crossterm::terminal::size().ok();
                        if size != last_size {
                            if let Some((cols, rows)) = size {
                                if tty { feed.set_viewer_size(cols, rows); }
                                if stream.send(TerminalClientFrame::Resize { cols, rows }).await.is_err() { reason = DetachReason::Hangup; break; }
                            }
                            last_size = size;
                        }
                    }
                    Some(bytes) = input_rx.recv() => {
                        let (bytes, detach) = input_before_detach(&bytes);
                        if !read_only && !bytes.is_empty() {
                            if !writable {
                                if stream.send(TerminalClientFrame::TakeControl).await.is_err() { reason = DetachReason::Hangup; break; }
                                writable = true;
                            }
                            if stream.send(TerminalClientFrame::Input { bytes: bytes.to_vec() }).await.is_err() { reason = DetachReason::Hangup; break; }
                        }
                        if detach { break; }
                    }
                    frame = stream.next() => match frame {
                        Ok(Some(frame @ (TerminalFrame::History { .. } | TerminalFrame::Snapshot { .. } | TerminalFrame::Output { .. } | TerminalFrame::Lagged))) => {
                            // History is written raw (after the filter) so the
                            // host emulator applies the program's own modes and
                            // keeps it in its own scrollback.
                            let mut safe = Vec::new();
                            match feed.apply(&frame, &mut filter, &mut safe) {
                                ReplayEffect::FirstLag => eprint!("awman: {LAGGED_MESSAGE}\r\n"),
                                ReplayEffect::Truncated => eprint!("awman: {}\r\n", crate::command::terminals::TRUNCATED_MESSAGE),
                                ReplayEffect::None => {}
                            }
                            if safe.is_empty() { continue; }
                            let mut out = std::io::stdout().lock();
                            if out.write_all(&safe).and_then(|_| out.flush()).is_err() { reason = DetachReason::Hangup; break; }
                        }
                        Ok(Some(TerminalFrame::Exit { code })) => { exit_code.store(code, std::sync::atomic::Ordering::Relaxed); break; }
                        Ok(Some(TerminalFrame::ControlState { holder, yours })) => {
                            if writable && !yours && holder.is_some() { eprintln!("awman: terminal control transferred; type to reclaim it"); }
                            writable = yours && !read_only;
                        }
                        Ok(Some(TerminalFrame::Error { code, .. })) => {
                            if writable && matches!(code.as_str(), "control_held" | "input_not_allowed") {
                                writable = false;
                                eprintln!("awman: terminal control unavailable; type to retry");
                            }
                        }
                        Ok(Some(TerminalFrame::AutomationState { snapshot })) => { if snapshot.status_support == crate::data::automation::StatusSupport::BestEffort { eprintln!("awman: Best-effort automation status"); } }
                        Ok(Some(TerminalFrame::Resize { .. } | TerminalFrame::TurnAccepted { .. } | TerminalFrame::TurnResult { .. } | TerminalFrame::ExecutionClosed { .. } | TerminalFrame::ExecutionReplaced { .. } | TerminalFrame::CredentialUpdateState { .. } | TerminalFrame::OperationError { .. })) => {}
                        Ok(None) | Err(_) => { reason = DetachReason::Hangup; break; }
                    }
                }
            }
            stop.cancel();
            drop(input_rx);
            #[cfg(unix)]
            let _ = input.join();
            #[cfg(not(unix))]
            drop(input);
            let mut safe = Vec::new();
            filter.finish(&mut safe);
            if !safe.is_empty() {
                let _ = std::io::stdout().lock().write_all(&safe);
            }
            let _ = stream.send(TerminalClientFrame::Detached { reason }).await;
            let _ = stream.close().await;
            if reason == DetachReason::Hangup {
                hangup.cancel();
            } else {
                cancel.cancel();
            }
        }))
    }
    fn end_attach(&mut self) {
        self.raw_mode_guard.take();
        if let Some(cancel) = self.attach_cancel.take() {
            cancel.cancel();
        }
    }
    fn terminal_exit_code(&self) -> i32 {
        self.attach_exit_code
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

async fn hangup_signal() {
    #[cfg(unix)]
    if let Ok(mut signal) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        signal.recv().await;
        return;
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::input_before_detach;

    #[test]
    fn raw_detach_shortcuts_are_consumed_before_terminal_input() {
        for shortcut in [0x03, 0x1c] {
            let input = [b'a', shortcut, b'b'];
            assert_eq!(input_before_detach(&input), (b"a".as_slice(), true));
        }
        assert_eq!(input_before_detach(b"abc"), (b"abc".as_slice(), false));
    }
}
