//! Async PTY reader task

use crate::session::SessionState;
use cterm_core::PtyReaderHandle;
use std::io::Read;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Signals a running [`PtyReader`] to stop polling its local Unix PTY master FD
/// and drop it immediately.
pub struct PtyReaderShutdown {
    #[cfg(unix)]
    wake_w: Option<std::fs::File>,
}

impl PtyReaderShutdown {
    /// Wake the reader so it exits its blocking poll and drops the PTY FD.
    pub fn shutdown(&mut self) {
        #[cfg(unix)]
        let _ = self.wake_w.take();
    }
}

/// PTY reader that bridges blocking PTY reads to async.
pub struct PtyReader {
    reader: PtyReaderHandle,
    #[cfg(unix)]
    wake_r: Option<std::fs::File>,
}

#[cfg(unix)]
fn create_wake_pipe() -> std::io::Result<(std::fs::File, std::fs::File)> {
    use std::os::unix::io::FromRawFd;

    let mut fds: [libc::c_int; 2] = [-1, -1];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    for &fd in &fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        }
    }
    Ok(unsafe {
        (
            std::fs::File::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    })
}

impl PtyReader {
    /// Create a new PTY reader along with a shutdown handle that interrupts
    /// blocking local Unix PTY reads so the final master FD closes promptly.
    pub fn new_with_shutdown(reader: PtyReaderHandle) -> (Self, PtyReaderShutdown) {
        #[cfg(unix)]
        {
            if matches!(reader, PtyReaderHandle::Local(_)) {
                match create_wake_pipe() {
                    Ok((wake_r, wake_w)) => {
                        return (
                            Self {
                                reader,
                                wake_r: Some(wake_r),
                            },
                            PtyReaderShutdown {
                                wake_w: Some(wake_w),
                            },
                        );
                    }
                    Err(error) => {
                        log::warn!("Failed to create PTY reader wakeup pipe: {error}");
                    }
                }
            }
            (
                Self {
                    reader,
                    wake_r: None,
                },
                PtyReaderShutdown { wake_w: None },
            )
        }
        #[cfg(not(unix))]
        {
            (Self { reader }, PtyReaderShutdown {})
        }
    }

    /// Run the reader loop, broadcasting output to the session
    pub async fn run(self, session: Arc<SessionState>) {
        // The reader handle is not cloneable, so we hand ownership into each
        // blocking read and take it back out, threading it through the loop.
        let mut reader = Some(self.reader);
        #[cfg(unix)]
        let mut wake_r = self.wake_r;

        loop {
            let mut active_reader = match reader.take() {
                Some(r) => r,
                None => break,
            };
            #[cfg(unix)]
            let active_wake = wake_r.take();

            #[cfg(unix)]
            let read_result = tokio::task::spawn_blocking(move || {
                use std::os::unix::io::AsRawFd;

                let mut buf = [0u8; 8192];
                if let (PtyReaderHandle::Local(file), Some(wake)) =
                    (&mut active_reader, active_wake.as_ref())
                {
                    let mut fds = [
                        libc::pollfd {
                            fd: file.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wake.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    loop {
                        let ret = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
                        if ret < 0
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {
                            continue;
                        }
                        if ret < 0 {
                            return (
                                Err(std::io::Error::last_os_error()),
                                buf,
                                active_reader,
                                active_wake,
                            );
                        }
                        // Check shutdown pipe first so destroy always exits
                        // promptly and drops the final duped master FD.
                        if fds[1].revents != 0 {
                            return (Ok(0), buf, active_reader, active_wake);
                        }
                        break;
                    }
                }
                let n = active_reader.read(&mut buf);
                (n, buf, active_reader, active_wake)
            })
            .await;

            #[cfg(not(unix))]
            let read_result = tokio::task::spawn_blocking(move || {
                let mut buf = [0u8; 8192];
                let n = active_reader.read(&mut buf);
                (n, buf, active_reader)
            })
            .await;

            #[cfg(unix)]
            let (n, data, returned, returned_wake) = match read_result {
                Ok(quad) => quad,
                Err(e) => {
                    log::error!("spawn_blocking panicked: {}", e);
                    break;
                }
            };
            #[cfg(unix)]
            {
                reader = Some(returned);
                wake_r = returned_wake;
            }

            #[cfg(not(unix))]
            let (n, data, returned) = match read_result {
                Ok(triple) => triple,
                Err(e) => {
                    log::error!("spawn_blocking panicked: {}", e);
                    break;
                }
            };
            #[cfg(not(unix))]
            {
                reader = Some(returned);
            }

            match n.map(|n| (n, data)) {
                Ok((0, _)) => {
                    // EOF - PTY closed or reader shutdown requested
                    log::debug!("PTY reader got EOF for session {}", session.id);
                    break;
                }
                Ok((n, data)) => {
                    let data = data[..n].to_vec();
                    let timestamp_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);

                    // Process the data through the terminal and atomically
                    // record + broadcast the raw output chunk under the lock.
                    let events = session
                        .process_output_with_timestamp(data, timestamp_ms)
                        .await;

                    // Broadcast events; set alerted state on bell
                    for event in &events {
                        if matches!(event, cterm_core::term::TerminalEvent::Bell) {
                            session.set_alerted(true);
                        }
                    }
                    for event in events {
                        session.broadcast_event(event);
                    }
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    log::debug!("PTY read error for session {}: {}", session.id, e);
                    break;
                }
            }
        }

        // Explicitly drop the reader handle before async shutdown cleanup so
        // the kernel closes the master PTY FD immediately.
        drop(reader);
        #[cfg(unix)]
        drop(wake_r);

        session.shutdown_tty_transfers().await;
        log::debug!("PTY reader task exiting for session {}", session.id);
    }
}
