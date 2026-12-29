//! Dedicated PTY writer thread.
//!
//! All writes to a session's PTY master — keyboard input and parser-generated
//! responses (DSR/DA/cursor reports, etc.) — are routed through a single
//! [`PtyWriter`]. The actual `write_all` happens on a dedicated OS thread that is
//! *expected* to block: if the child stops draining its stdin and the PTY buffer
//! fills, that thread blocks instead of a tokio worker thread holding the terminal
//! lock. This prevents a wedged child from starving the gRPC runtime (the cause of
//! the daemon deadlock).
//!
//! A single FIFO channel preserves the relative ordering of input and responses.
//! The channel is bounded; if it fills (child wedged), further writes are dropped
//! and logged rather than blocking the enqueuer — bounding memory and never stalling
//! a worker thread. A terminal whose child has stopped reading is already
//! non-functional, so dropping further bytes is the correct degradation.

use cterm_core::{PtySize, PtyWriterHandle};
use parking_lot::Mutex;
use std::io::Write;
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::time::{Duration, Instant};

/// Maximum number of queued write/resize messages before new messages are dropped.
const WRITE_QUEUE_CAP: usize = 1024;
const BACKPRESSURE_POLL_INTERVAL: Duration = Duration::from_millis(2);

enum WriterCommand {
    Write(Vec<u8>),
    Resize(PtySize),
}

/// Routes PTY/SSH writes and (for SSH) window-change resizes to a dedicated
/// blocking writer thread.
pub struct PtyWriter {
    tx: Mutex<Option<SyncSender<WriterCommand>>>,
    handles_resize: bool,
}

impl PtyWriter {
    /// Spawn a writer thread that drains the queue into the given PTY/SSH `writer`.
    ///
    /// `session_id` is used only for logging. The thread exits when the [`PtyWriter`]
    /// is closed or dropped, or when a write fails (e.g. the child exited and the
    /// PTY closed).
    pub fn new(mut writer: PtyWriterHandle, session_id: String) -> Self {
        let handles_resize = writer.handles_resize();
        let (tx, rx) = sync_channel::<WriterCommand>(WRITE_QUEUE_CAP);

        std::thread::Builder::new()
            .name(format!("pty-writer-{session_id}"))
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WriterCommand::Write(data) => {
                            if let Err(e) = writer.write_all(&data) {
                                log::debug!("PTY writer for session {session_id} stopping: {e}");
                                break;
                            }
                        }
                        WriterCommand::Resize(size) => {
                            if let Err(e) = writer.resize(size) {
                                log::debug!("PTY resize for session {session_id} failed: {e}");
                            }
                        }
                    }
                }
                log::debug!("PTY writer thread exiting for session {session_id}");
            })
            .expect("failed to spawn PTY writer thread");

        Self {
            tx: Mutex::new(Some(tx)),
            handles_resize,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_callbacks(
        handles_resize: bool,
        session_id: String,
        mut on_write: impl FnMut(&[u8]) -> std::io::Result<()> + Send + 'static,
        mut on_resize: impl FnMut(PtySize) -> std::io::Result<()> + Send + 'static,
    ) -> Self {
        let (tx, rx) = sync_channel::<WriterCommand>(WRITE_QUEUE_CAP);

        std::thread::Builder::new()
            .name(format!("pty-writer-test-{session_id}"))
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WriterCommand::Write(data) => {
                            if on_write(&data).is_err() {
                                break;
                            }
                        }
                        WriterCommand::Resize(size) => {
                            let _ = on_resize(size);
                        }
                    }
                }
            })
            .expect("failed to spawn test PTY writer thread");

        Self {
            tx: Mutex::new(Some(tx)),
            handles_resize,
        }
    }

    fn sender(&self) -> Option<SyncSender<WriterCommand>> {
        self.tx.lock().clone()
    }

    /// Disconnect the writer queue so the background thread exits and drops its
    /// duplicated PTY master descriptor.
    pub fn close(&self) {
        let _ = self.tx.lock().take();
    }

    /// Whether resize operations should be enqueued on this writer thread.
    pub fn handles_resize(&self) -> bool {
        self.handles_resize
    }

    /// Enqueue a PTY resize without blocking.
    pub fn resize(&self, size: PtySize) {
        let Some(tx) = self.sender() else {
            return;
        };
        match tx.try_send(WriterCommand::Resize(size)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                log::warn!("PTY write queue full (resize dropped); backend stalled");
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Enqueue bytes to be written to the PTY. Never blocks: if the queue is full
    /// (child not draining), the write is dropped and logged.
    pub fn send(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let Some(tx) = self.sender() else {
            return;
        };
        match tx.try_send(WriterCommand::Write(data.to_vec())) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                log::warn!(
                    "PTY write queue full ({} bytes dropped); child not draining stdin",
                    data.len()
                );
            }
            Err(TrySendError::Disconnected(_)) => {
                // Writer thread has exited (PTY closed / child gone). Drop silently.
            }
        }
    }

    /// Enqueue an owned response without dropping it when the bounded queue is
    /// temporarily full. This is intended for a dedicated blocking worker,
    /// never a Tokio runtime thread. The deadline prevents a child which has
    /// stopped reading from wedging terminal-session shutdown forever.
    pub fn send_with_backpressure(&self, mut data: Vec<u8>, deadline: Instant) -> bool {
        if data.is_empty() {
            return true;
        }
        let Some(tx) = self.sender() else {
            return false;
        };
        loop {
            match tx.try_send(WriterCommand::Write(data)) {
                Ok(()) => return true,
                Err(TrySendError::Full(WriterCommand::Write(returned))) => {
                    if Instant::now() >= deadline {
                        log::warn!(
                            "PTY write queue remained full; aborting streamed OSC 5113 response"
                        );
                        return false;
                    }
                    data = returned;
                    std::thread::sleep(BACKPRESSURE_POLL_INTERVAL);
                }
                Err(TrySendError::Full(WriterCommand::Resize(_))) => unreachable!(),
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
    }
}
