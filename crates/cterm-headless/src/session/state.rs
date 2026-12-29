//! Session state management

use crate::bridge::{PtyReader, PtyReaderShutdown, PtyWriter};
use crate::error::Result;
use cterm_app::{TtyTransferApprovalRequest, TtyTransferDirection};
use cterm_core::screen::ScreenConfig;
use cterm_core::term::TerminalEvent;
#[cfg(unix)]
use cterm_core::Pty;
use cterm_core::{FileTransferAction, FileTransferCommand, PtyConfig, PtySize, Terminal};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{broadcast, watch};

#[cfg(all(test, unix))]
use super::transfer_policy::DaemonTransferContext;
use super::transfer_policy::SharedTransferContext;
use super::tty_transfer::TtyTransferController;

/// Try to reap `pid` without blocking; returns `true` if reaped or unknown.
#[cfg(unix)]
fn try_reap_pid(pid: i32) -> bool {
    let mut status: libc::c_int = 0;
    loop {
        let ret = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if ret == pid {
            return true;
        }
        if ret == -1 {
            let err = std::io::Error::last_os_error().raw_os_error();
            if err == Some(libc::EINTR) {
                continue;
            }
            return true;
        }
        return false;
    }
}

/// Signal process groups for a terminating local child PID.
#[cfg(unix)]
fn signal_process_groups(pid: i32, fg_pgid: Option<i32>, signal: i32) {
    let own_pgid = unsafe { libc::getpgrp() };
    let send_cont = signal == libc::SIGHUP || signal == libc::SIGTERM;
    if let Some(pg) = fg_pgid.filter(|&pg| pg > 0 && pg != pid && pg != own_pgid) {
        unsafe {
            libc::kill(-pg, signal);
            if send_cont {
                libc::kill(-pg, libc::SIGCONT);
            }
        }
    }
    if pid > 0 && pid != own_pgid {
        unsafe {
            libc::kill(-pid, signal);
            if send_cont {
                libc::kill(-pid, libc::SIGCONT);
            }
        }
    }
    if pid > 0 {
        unsafe {
            libc::kill(pid, signal);
            if send_cont {
                libc::kill(pid, libc::SIGCONT);
            }
        }
    }
}

/// Reap a child that reached EOF without blocking Tokio runtime teardown.
/// Uses a detached OS thread so a surviving child can never wedge `Runtime::drop`.
#[cfg(unix)]
fn spawn_reap_pid(pid: i32) {
    if pid <= 0 || try_reap_pid(pid) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name(format!("pty-reaper-{pid}"))
        .spawn(move || {
            let mut status: libc::c_int = 0;
            loop {
                let ret = unsafe { libc::waitpid(pid, &mut status, 0) };
                if ret == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                {
                    continue;
                }
                break;
            }
        });
}

/// Bounded terminator/reaper for an explicitly destroyed local session.
///
/// Polls `waitpid(WNOHANG)` briefly, escalates to `SIGKILL` across the child's
/// process groups if it ignores the initial signal, and always returns within
/// ~1s so `Runtime::drop` can never hang.
#[cfg(unix)]
fn spawn_terminate_reaper(pid: i32, fg_pgid: Option<i32>, signal: i32) {
    if pid <= 0 || try_reap_pid(pid) {
        return;
    }
    tokio::task::spawn_blocking(move || {
        let poll_interval = std::time::Duration::from_millis(10);
        if signal != libc::SIGKILL {
            for attempt in 0..50 {
                if try_reap_pid(pid) {
                    return;
                }
                if attempt == 5 {
                    signal_process_groups(pid, fg_pgid, signal);
                }
                std::thread::sleep(poll_interval);
            }
            signal_process_groups(pid, fg_pgid, libc::SIGKILL);
        } else {
            signal_process_groups(pid, fg_pgid, libc::SIGKILL);
        }
        for _ in 0..50 {
            if try_reap_pid(pid) {
                return;
            }
            std::thread::sleep(poll_interval);
        }
        log::warn!("Timed out waiting for terminated child pid {pid} to exit");
    });
}

const OUTPUT_HISTORY_MAX_CHUNKS: usize = 1024;
const OUTPUT_HISTORY_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Output chunk with monotonic sequence number and timestamp
#[derive(Clone, Debug)]
pub struct OutputData {
    pub seq: u64,
    pub data: Vec<u8>,
    pub timestamp_ms: u64,
}

#[derive(Default)]
struct OutputHistory {
    chunks: VecDeque<OutputData>,
    last_seq: u64,
    total_bytes: usize,
}

impl OutputHistory {
    fn push(&mut self, data: Vec<u8>, timestamp_ms: u64) -> OutputData {
        self.last_seq = self.last_seq.saturating_add(1);
        let chunk = OutputData {
            seq: self.last_seq,
            data,
            timestamp_ms,
        };
        self.total_bytes = self.total_bytes.saturating_add(chunk.data.len());
        self.chunks.push_back(chunk.clone());
        while self.chunks.len() > OUTPUT_HISTORY_MAX_CHUNKS
            || (self.chunks.len() > 1 && self.total_bytes > OUTPUT_HISTORY_MAX_BYTES)
        {
            if let Some(evicted) = self.chunks.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.data.len());
            }
        }
        chunk
    }

    fn replay_after(&self, after_seq: u64) -> std::result::Result<Vec<OutputData>, u64> {
        if after_seq == self.last_seq {
            return Ok(Vec::new());
        }
        if after_seq > self.last_seq {
            return Err(after_seq - self.last_seq);
        }
        let needed_first = after_seq.saturating_add(1);
        let Some(first) = self.chunks.front() else {
            return Err(self.last_seq - after_seq);
        };
        if first.seq > needed_first {
            return Err(first.seq - needed_first);
        }
        Ok(self
            .chunks
            .iter()
            .filter(|chunk| chunk.seq > after_seq)
            .cloned()
            .collect())
    }
}

/// Reply to an interactive SSH prompt (host key / password / passphrase).
#[derive(Clone, Debug, Default)]
pub struct PromptReply {
    /// For host-key prompts: whether the key was accepted.
    pub accept: bool,
    /// For password/passphrase prompts: the entered secret (None = cancelled).
    pub secret: Option<String>,
}

#[derive(Clone)]
struct TtyTransferPrompt {
    event: crate::proto::TtyFileTransferApprovalEvent,
    expires_at: tokio::time::Instant,
}

impl TtyTransferPrompt {
    fn event_with_remaining_time(
        &self,
        now: tokio::time::Instant,
    ) -> Option<crate::proto::TtyFileTransferApprovalEvent> {
        let remaining = self.expires_at.checked_duration_since(now)?;
        if remaining.is_zero() {
            return None;
        }
        let mut event = self.event.clone();
        event.expires_in_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        Some(event)
    }
}

/// Session state wrapping a Terminal instance
/// Decided-policy same-TTY pre-authorizations for one session.
///
/// Exact transfer ids plus a single next-request wildcard. Every entry is
/// single-use: consumption removes it, so exactly one dialog skip happens
/// per mint. Never snapshotted or persisted.
#[derive(Debug, Default)]
struct TransferPreAuthSet {
    exact: HashSet<String>,
    wildcard_armed: bool,
}

impl TransferPreAuthSet {
    fn insert(&mut self, transfer_id: Option<String>) {
        match transfer_id {
            Some(id) => {
                self.exact.insert(id);
            }
            None => {
                self.wildcard_armed = true;
            }
        }
    }

    /// Consume the pre-authorization matching `transfer_id`, if any. An
    /// exact binding wins over the wildcard so arming "next" never steals
    /// a transfer another entry names exactly.
    fn consume(&mut self, transfer_id: &str) -> bool {
        if self.exact.remove(transfer_id) {
            return true;
        }
        if self.wildcard_armed {
            self.wildcard_armed = false;
            return true;
        }
        false
    }

    fn revoke(&mut self, transfer_id: Option<&str>) -> bool {
        match transfer_id {
            Some(id) => self.exact.remove(id),
            None => std::mem::replace(&mut self.wildcard_armed, false),
        }
    }

    fn list(&self) -> Vec<Option<String>> {
        let mut entries: Vec<Option<String>> = self.exact.iter().cloned().map(Some).collect();
        entries.sort();
        if self.wildcard_armed {
            entries.push(None);
        }
        entries
    }

    fn is_empty(&self) -> bool {
        self.exact.is_empty() && !self.wildcard_armed
    }
}

pub struct SessionState {
    /// The terminal instance
    terminal: RwLock<Terminal>,

    /// Session ID
    pub id: String,

    /// Broadcast sender for output data
    output_tx: broadcast::Sender<OutputData>,

    /// Bounded recent output history keyed by monotonic sequence number.
    /// Always locked after `terminal` when both locks are held.
    output_history: parking_lot::Mutex<OutputHistory>,

    /// Broadcast sender for terminal events (isolated from ContentChanged)
    event_tx: broadcast::Sender<TerminalEvent>,

    /// Broadcast sender for screen-update signals (ContentChanged, TitleChanged)
    screen_event_tx: broadcast::Sender<TerminalEvent>,

    /// Sticky process exit status so high-rate events can never drop it
    exit_tx: watch::Sender<Option<u32>>,

    /// Number of currently attached clients
    attached_clients: AtomicU32,

    /// User-set custom title (overrides OSC title for display)
    custom_title: RwLock<String>,

    /// Tab color override (CSS hex, e.g. "#ff0000")
    tab_color: RwLock<String>,

    /// Template name used to create this session
    template_name: RwLock<String>,

    /// Whether this session has an unacknowledged bell alert
    alerted: std::sync::atomic::AtomicBool,

    /// Human-readable session name (for latch named sessions)
    session_name: RwLock<Option<String>>,

    /// True while an SSH session is still establishing its connection (no PTY
    /// yet). Keeps the session from being reaped as "dead" during connect.
    connecting: std::sync::atomic::AtomicBool,

    /// True once the session has exited (reader EOF, connect failure, or
    /// explicit destroy). Stops liveness checks from returning `true` for SSH
    /// sessions whose channel stream was moved into the reader task.
    exited: AtomicBool,

    /// Broadcast of interactive SSH prompts (host key / password / passphrase)
    /// raised during connect; consumed by `StreamEvents` and surfaced to the UI.
    prompt_tx: broadcast::Sender<crate::proto::SessionPromptEvent>,

    /// Pending prompts awaiting a `RespondPrompt`, keyed by prompt id.
    prompt_registry: parking_lot::Mutex<HashMap<String, std::sync::mpsc::Sender<PromptReply>>>,

    /// Monotonic counter for generating prompt ids.
    prompt_counter: AtomicU64,

    /// Per-session OSC 5113 authorization/filesystem actor. `None` records a
    /// fail-closed initialization failure.
    tty_transfer: OnceLock<Option<TtyTransferController>>,

    /// Daemon-wide transfer consent context (operator config plus the daemon
    /// keypair). Installed by the [`SessionManager`](super::SessionManager)
    /// before the reader starts; sessions built directly in tests keep the
    /// stock always-prompt default.
    transfer_context: RwLock<SharedTransferContext>,

    /// Whether new transfer commands may enter the non-serializable actor.
    tty_transfer_accepting: AtomicBool,

    /// Live OSC 5113 approval events for attached native clients.
    tty_transfer_prompt_tx: broadcast::Sender<crate::proto::TtyFileTransferApprovalEvent>,

    /// Decided-policy same-TTY pre-authorizations: exact transfer ids plus
    /// one next-request wildcard. In-memory only — entries die with the
    /// session and never survive daemon relaunch or snapshots.
    transfer_preauths: parking_lot::Mutex<TransferPreAuthSet>,

    /// Current bounded approval set, replayed to reconnecting subscribers.
    tty_transfer_prompt_registry: parking_lot::Mutex<HashMap<u64, TtyTransferPrompt>>,

    /// Dedicated off-thread writer for the PTY master. All input and parser responses
    /// are routed here so blocking PTY writes never stall a tokio worker thread or run
    /// under the terminal lock. Initialized lazily in `start_reader`, once the PTY
    /// exists (which for SSH sessions is only after the connection is established).
    pty_writer: OnceLock<PtyWriter>,

    /// Shutdown handle for the local PTY reader wakeup pipe so explicit destroy
    /// closes the final duped master FD immediately.
    reader_shutdown: parking_lot::Mutex<Option<PtyReaderShutdown>>,

    /// Fast-path flag used by the synchronized-update watchdog so idle
    /// sessions do not require taking the terminal lock.
    sync_update_active: AtomicBool,
}

impl SessionState {
    /// Install native cursor defaults before daemon-authoritative parsing starts.
    pub fn configure_cursor(&self, style: cterm_core::CursorStyle, blink: bool) {
        self.terminal
            .write()
            .screen_mut()
            .configure_cursor(style, blink);
    }

    /// Replace the palette used for daemon-authoritative OSC color replies.
    pub fn set_base_palette(&self, palette: cterm_core::ColorPalette) {
        self.terminal.write().set_base_palette(palette);
    }

    /// Update native frontend state and forward any enabled change reports.
    pub fn set_frontend_state(&self, state: cterm_core::FrontendState) {
        let responses = self.terminal.write().set_frontend_state_collecting(state);
        self.send_terminal_responses(responses);
    }

    /// Current state last reported by the native frontend.
    pub fn frontend_state(&self) -> cterm_core::FrontendState {
        self.terminal.read().screen().frontend_state()
    }

    /// Create a new session with the given configuration
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        size: PtySize,
        shell: Option<String>,
        args: Vec<String>,
        cwd: Option<std::path::PathBuf>,
        env: Vec<(String, String)>,
        term: Option<String>,
        scrollback_lines: usize,
    ) -> Result<Arc<Self>> {
        let size = size.normalized();
        let cols = size.cols as usize;
        let rows = size.rows as usize;
        let pty_config = PtyConfig {
            size,
            shell,
            args,
            cwd,
            env,
            term,
        };

        let screen_config = ScreenConfig { scrollback_lines };
        let terminal = Terminal::with_shell(cols, rows, screen_config, &pty_config)?;

        // Create broadcast channels
        let (output_tx, _) = broadcast::channel(1024);
        let (event_tx, _) = broadcast::channel(256);
        let (screen_event_tx, _) = broadcast::channel(256);
        let (exit_tx, _) = watch::channel(None);

        let state = Arc::new(Self {
            terminal: RwLock::new(terminal),
            id,
            output_tx,
            output_history: parking_lot::Mutex::new(OutputHistory::default()),
            event_tx,
            screen_event_tx,
            exit_tx,
            attached_clients: AtomicU32::new(0),
            custom_title: RwLock::new(String::new()),
            tab_color: RwLock::new(String::new()),
            template_name: RwLock::new(String::new()),
            session_name: RwLock::new(None),
            alerted: std::sync::atomic::AtomicBool::new(false),
            connecting: std::sync::atomic::AtomicBool::new(false),
            exited: AtomicBool::new(false),
            prompt_tx: broadcast::channel(16).0,
            prompt_registry: parking_lot::Mutex::new(HashMap::new()),
            prompt_counter: AtomicU64::new(0),
            tty_transfer: OnceLock::new(),
            transfer_context: RwLock::new(SharedTransferContext::default()),
            tty_transfer_accepting: AtomicBool::new(true),
            tty_transfer_prompt_tx: broadcast::channel(32).0,
            tty_transfer_prompt_registry: parking_lot::Mutex::new(HashMap::new()),
            transfer_preauths: parking_lot::Mutex::new(TransferPreAuthSet::default()),
            pty_writer: OnceLock::new(),
            reader_shutdown: parking_lot::Mutex::new(None),
            sync_update_active: AtomicBool::new(false),
        });

        Ok(state)
    }

    /// Create a placeholder session for a native SSH connection that is still
    /// being established. It has a screen but no PTY yet; [`Self::is_running`]
    /// reports it as alive (via the `connecting` flag) so it is not reaped while
    /// connecting. Call [`Self::spawn_ssh_connect`] to drive the connection.
    pub fn new_ssh_connecting(id: String, size: PtySize, scrollback_lines: usize) -> Arc<Self> {
        let size = size.normalized();
        let cols = size.cols as usize;
        let rows = size.rows as usize;
        let screen_config = ScreenConfig { scrollback_lines };
        let mut terminal = Terminal::new(cols, rows, screen_config);
        terminal.screen_mut().set_cell_width_hint(size.cell_width());
        terminal
            .screen_mut()
            .set_cell_height_hint(size.cell_height());

        let (output_tx, _) = broadcast::channel(1024);
        let (event_tx, _) = broadcast::channel(256);
        let (screen_event_tx, _) = broadcast::channel(256);
        let (exit_tx, _) = watch::channel(None);
        let (prompt_tx, _) = broadcast::channel(16);

        Arc::new(Self {
            terminal: RwLock::new(terminal),
            id,
            output_tx,
            output_history: parking_lot::Mutex::new(OutputHistory::default()),
            event_tx,
            screen_event_tx,
            exit_tx,
            attached_clients: AtomicU32::new(0),
            custom_title: RwLock::new(String::new()),
            tab_color: RwLock::new(String::new()),
            template_name: RwLock::new(String::new()),
            session_name: RwLock::new(None),
            alerted: std::sync::atomic::AtomicBool::new(false),
            connecting: std::sync::atomic::AtomicBool::new(true),
            exited: AtomicBool::new(false),
            prompt_tx,
            prompt_registry: parking_lot::Mutex::new(HashMap::new()),
            prompt_counter: AtomicU64::new(0),
            tty_transfer: OnceLock::new(),
            transfer_context: RwLock::new(SharedTransferContext::default()),
            tty_transfer_accepting: AtomicBool::new(true),
            tty_transfer_prompt_tx: broadcast::channel(32).0,
            tty_transfer_prompt_registry: parking_lot::Mutex::new(HashMap::new()),
            transfer_preauths: parking_lot::Mutex::new(TransferPreAuthSet::default()),
            pty_writer: OnceLock::new(),
            reader_shutdown: parking_lot::Mutex::new(None),
            sync_update_active: AtomicBool::new(false),
        })
    }

    /// Drive the SSH connection on a background task. Interactive prompts (host
    /// key, password, passphrase) are surfaced via [`Self::subscribe_prompts`]
    /// and answered with [`Self::respond_prompt`]. On success the PTY is
    /// attached and the reader started; on failure a `ProcessExited` event is
    /// broadcast.
    pub fn spawn_ssh_connect(
        self: &Arc<Self>,
        mut ssh_config: cterm_core::SshConfig,
        size: PtySize,
    ) {
        let size = size.normalized();
        let state = Arc::clone(self);

        tokio::spawn(async move {
            // Bind interactive prompt callbacks to this session.
            ssh_config.host_key_prompt = Some(state.host_key_prompt_callback());
            ssh_config.password_prompt = Some(state.password_prompt_callback());
            ssh_config.passphrase_prompt = Some(state.passphrase_prompt_callback());

            let connect_state = Arc::clone(&state);
            let result = tokio::task::spawn_blocking(move || {
                let _ = &connect_state; // keep the session alive for callbacks
                cterm_core::Pty::connect_ssh(ssh_config, size)
            })
            .await;

            state.connecting.store(false, Ordering::Relaxed);

            match result {
                Ok(Ok(pty)) => {
                    if state.exited.load(Ordering::Acquire) {
                        if let Some(closer) = pty.take_ssh_closer() {
                            drop(pty);
                            tokio::task::spawn_blocking(move || {
                                let _ = closer.close_channel();
                            });
                        }
                        return;
                    }
                    if state.pty_writer.get().is_none() {
                        if let Some(writer) = pty.try_clone_writer() {
                            let _ = state
                                .pty_writer
                                .set(PtyWriter::new(writer, state.id.clone()));
                        }
                    }
                    state.terminal.write().set_pty(pty);
                    if let Err(e) = state.start_reader() {
                        log::error!("Failed to start SSH reader for {}: {}", state.id, e);
                    }
                }
                Ok(Err(e)) => {
                    state.exited.store(true, Ordering::Release);
                    log::warn!("SSH connect failed for {}: {}", state.id, e);
                    state
                        .process_output(format!("\r\nSSH connection failed: {e}\r\n").as_bytes())
                        .await;
                    state.broadcast_event(TerminalEvent::ProcessExited(1));
                }
                Err(e) => {
                    state.exited.store(true, Ordering::Release);
                    log::error!("SSH connect task panicked for {}: {}", state.id, e);
                    state.broadcast_event(TerminalEvent::ProcessExited(1));
                }
            }
        });
    }

    /// Whether this session is still establishing its SSH connection.
    pub fn is_connecting(&self) -> bool {
        self.connecting.load(Ordering::Relaxed)
    }

    /// Subscribe to interactive SSH prompts for this session.
    pub fn subscribe_prompts(&self) -> broadcast::Receiver<crate::proto::SessionPromptEvent> {
        self.prompt_tx.subscribe()
    }

    /// Emit a prompt and return a receiver that resolves when the client
    /// replies via [`Self::respond_prompt`]. Runs on the (blocking) connect
    /// thread, which parks on the returned receiver.
    fn emit_prompt(
        &self,
        event: crate::proto::SessionPromptEvent,
    ) -> std::sync::mpsc::Receiver<PromptReply> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.prompt_registry
            .lock()
            .insert(event.prompt_id.clone(), tx);
        let _ = self.prompt_tx.send(event);
        rx
    }

    /// Deliver a reply to a pending prompt. Returns false if unknown/expired.
    pub fn respond_prompt(&self, prompt_id: &str, reply: PromptReply) -> bool {
        if let Some(tx) = self.prompt_registry.lock().remove(prompt_id) {
            tx.send(reply).is_ok()
        } else {
            false
        }
    }

    /// Install the daemon-wide transfer consent context. Called by the session
    /// manager after construction and before the reader (and its transfer
    /// worker) starts, so the worker consults the operator config and keypair.
    pub fn set_transfer_context(&self, context: SharedTransferContext) {
        *self.transfer_context.write() = context;
    }

    /// The transfer consent context this session's worker evaluates under.
    pub fn transfer_context(&self) -> SharedTransferContext {
        self.transfer_context.read().clone()
    }

    /// Mint a decided-policy same-TTY pre-authorization: `Some` transfer id
    /// binds exactly that transfer, `None` arms the next session-start in
    /// this session. Minting is an explicit operator action over the daemon
    /// socket; the binding is by named session, and entries die with it.
    pub fn preauthorize_transfer(&self, transfer_id: Option<String>) {
        self.transfer_preauths.lock().insert(transfer_id);
    }

    /// Consume the pre-authorization matching `transfer_id` for one dialog
    /// skip. Exact bindings win over the armed wildcard; consumption removes
    /// the entry so each mint skips at most one dialog.
    pub fn consume_transfer_preauth(&self, transfer_id: &str) -> bool {
        self.transfer_preauths.lock().consume(transfer_id)
    }

    /// Live pre-authorizations: exact transfer ids sorted, with the armed
    /// next-request wildcard (if any) last as `None`.
    pub fn list_transfer_preauths(&self) -> Vec<Option<String>> {
        self.transfer_preauths.lock().list()
    }

    /// Revoke a pre-authorization before it is consumed: one exact transfer
    /// id, or the armed wildcard when absent. Returns whether anything was
    /// armed for that scope.
    pub fn revoke_transfer_preauth(&self, transfer_id: Option<&str>) -> bool {
        self.transfer_preauths.lock().revoke(transfer_id)
    }

    /// Whether any pre-authorization is live for this session.
    pub fn has_transfer_preauth(&self) -> bool {
        !self.transfer_preauths.lock().is_empty()
    }

    /// Subscribe to current and future OSC 5113 consent requests.
    ///
    /// The live receiver is created while the registry is locked, then the
    /// bounded snapshot is copied. A request therefore appears in at least one
    /// side of the returned pair, never neither.
    pub fn subscribe_tty_transfer_prompts(
        &self,
    ) -> (
        Vec<crate::proto::TtyFileTransferApprovalEvent>,
        broadcast::Receiver<crate::proto::TtyFileTransferApprovalEvent>,
    ) {
        let registry = self.tty_transfer_prompt_registry.lock();
        let rx = self.tty_transfer_prompt_tx.subscribe();
        let now = tokio::time::Instant::now();
        let mut snapshot: Vec<_> = registry
            .values()
            .filter_map(|prompt| prompt.event_with_remaining_time(now))
            .collect();
        snapshot.sort_by_key(|event| event.request_id);
        (snapshot, rx)
    }

    /// Deliver an approval decision to the actor that owns the exact pending
    /// token. Queue admission alone is not reported as authorization success.
    pub async fn respond_tty_transfer_approval(&self, request_id: u64, approve: bool) -> bool {
        if !self
            .tty_transfer_prompt_registry
            .lock()
            .contains_key(&request_id)
        {
            return false;
        }
        let Some(controller) = self.tty_transfer.get().and_then(Option::as_ref) else {
            return false;
        };
        controller.respond(request_id, approve).await
    }

    /// Abort all OSC 5113 work and wait until filesystem staging has been
    /// discarded. Idempotent when the per-session executor never started.
    pub async fn shutdown_tty_transfers(&self) {
        if let Some(controller) = self.tty_transfer.get().and_then(Option::as_ref) {
            controller.shutdown().await;
        }
        self.tty_transfer_prompt_registry.lock().clear();
    }

    pub fn quiesce_tty_transfers(&self) {
        self.tty_transfer_accepting.store(false, Ordering::SeqCst);
        if let Some(controller) = self.tty_transfer.get().and_then(Option::as_ref) {
            controller.quiesce();
        }
    }

    pub fn resume_tty_transfers(&self) {
        self.tty_transfer_accepting.store(true, Ordering::SeqCst);
        if let Some(controller) = self.tty_transfer.get().and_then(Option::as_ref) {
            controller.resume();
        }
    }

    pub fn has_active_tty_transfers(&self) -> bool {
        self.tty_transfer
            .get()
            .and_then(Option::as_ref)
            .is_some_and(TtyTransferController::has_work)
    }

    pub(super) fn register_tty_transfer_prompt(
        &self,
        request: TtyTransferApprovalRequest,
        expires_at: tokio::time::Instant,
    ) {
        let direction = match request.direction {
            TtyTransferDirection::Send => crate::proto::TtyFileTransferDirection::Send,
            TtyTransferDirection::Receive => crate::proto::TtyFileTransferDirection::Receive,
        };
        let event = crate::proto::TtyFileTransferApprovalEvent {
            request_id: request.request_id,
            transfer_id: request.session_id,
            direction: direction as i32,
            paths: request.paths,
            expires_in_ms: 0,
            max_files: super::tty_transfer::DEFAULT_MAX_FILES_PER_SESSION as u32,
            max_file_bytes: super::tty_transfer::DEFAULT_MAX_FILE_BYTES,
            max_session_bytes: super::tty_transfer::DEFAULT_MAX_SESSION_BYTES,
        };
        let prompt = TtyTransferPrompt { event, expires_at };
        let mut registry = self.tty_transfer_prompt_registry.lock();
        let Some(event) = prompt.event_with_remaining_time(tokio::time::Instant::now()) else {
            return;
        };
        registry.insert(event.request_id, prompt);
        let _ = self.tty_transfer_prompt_tx.send(event);
    }

    pub(super) fn clear_tty_transfer_prompt(&self, request_id: u64) {
        self.tty_transfer_prompt_registry.lock().remove(&request_id);
    }

    fn next_prompt_id(&self) -> String {
        format!(
            "{}-{}",
            self.id,
            self.prompt_counter.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn host_key_prompt_callback(self: &Arc<Self>) -> cterm_core::HostKeyPrompt {
        let state = Arc::clone(self);
        Arc::new(move |req: cterm_core::HostKeyRequest| {
            let prompt_id = state.next_prompt_id();
            let kind = if req.changed {
                crate::proto::PromptKind::HostkeyChanged
            } else {
                crate::proto::PromptKind::HostkeyUnknown
            };
            let rx = state.emit_prompt(crate::proto::SessionPromptEvent {
                prompt_id,
                kind: kind as i32,
                host: req.host,
                port: req.port as u32,
                key_type: req.key_type,
                fingerprint: req.fingerprint,
                text: String::new(),
            });
            rx.recv().map(|r| r.accept).unwrap_or(false)
        })
    }

    fn password_prompt_callback(self: &Arc<Self>) -> cterm_core::PasswordPrompt {
        let state = Arc::clone(self);
        Arc::new(move |text: &str| {
            let prompt_id = state.next_prompt_id();
            let rx = state.emit_prompt(crate::proto::SessionPromptEvent {
                prompt_id,
                kind: crate::proto::PromptKind::Password as i32,
                host: String::new(),
                port: 0,
                key_type: String::new(),
                fingerprint: String::new(),
                text: text.to_string(),
            });
            rx.recv().ok().and_then(|r| r.secret)
        })
    }

    fn passphrase_prompt_callback(self: &Arc<Self>) -> cterm_core::PassphrasePrompt {
        let state = Arc::clone(self);
        Arc::new(move |path: &str| {
            let prompt_id = state.next_prompt_id();
            let rx = state.emit_prompt(crate::proto::SessionPromptEvent {
                prompt_id,
                kind: crate::proto::PromptKind::Passphrase as i32,
                host: String::new(),
                port: 0,
                key_type: String::new(),
                fingerprint: String::new(),
                text: format!("Enter passphrase for {path}"),
            });
            rx.recv().ok().and_then(|r| r.secret)
        })
    }

    /// Reconstruct a session from a raw PTY file descriptor (used during relaunch).
    ///
    /// # Safety
    /// The caller must ensure `fd` is a valid PTY master FD and `child_pid` is correct.
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn from_raw_fd(
        id: String,
        fd: i32,
        child_pid: i32,
        cols: usize,
        rows: usize,
        custom_title: String,
        tab_color: String,
        template_name: String,
        scrollback_lines: usize,
    ) -> Result<Arc<Self>> {
        let pty = Pty::from_raw_fd(fd, child_pid);
        let screen_config = ScreenConfig { scrollback_lines };
        let mut terminal = Terminal::new(cols, rows, screen_config);
        terminal.set_pty(pty);

        let (output_tx, _) = broadcast::channel(1024);
        let (event_tx, _) = broadcast::channel(256);
        let (screen_event_tx, _) = broadcast::channel(256);
        let (exit_tx, _) = watch::channel(None);

        let state = Arc::new(Self {
            terminal: RwLock::new(terminal),
            id,
            output_tx,
            output_history: parking_lot::Mutex::new(OutputHistory::default()),
            event_tx,
            screen_event_tx,
            exit_tx,
            attached_clients: AtomicU32::new(0),
            custom_title: RwLock::new(custom_title),
            tab_color: RwLock::new(tab_color),
            template_name: RwLock::new(template_name),
            session_name: RwLock::new(None),
            alerted: std::sync::atomic::AtomicBool::new(false),
            connecting: std::sync::atomic::AtomicBool::new(false),
            exited: AtomicBool::new(false),
            prompt_tx: broadcast::channel(16).0,
            prompt_registry: parking_lot::Mutex::new(HashMap::new()),
            prompt_counter: AtomicU64::new(0),
            tty_transfer: OnceLock::new(),
            transfer_context: RwLock::new(SharedTransferContext::default()),
            tty_transfer_accepting: AtomicBool::new(true),
            tty_transfer_prompt_tx: broadcast::channel(32).0,
            tty_transfer_prompt_registry: parking_lot::Mutex::new(HashMap::new()),
            transfer_preauths: parking_lot::Mutex::new(TransferPreAuthSet::default()),
            pty_writer: OnceLock::new(),
            reader_shutdown: parking_lot::Mutex::new(None),
            sync_update_active: AtomicBool::new(false),
        });

        Ok(state)
    }

    /// Start the PTY reader task
    pub fn start_reader(self: &Arc<Self>) -> Result<Arc<Self>> {
        let pty_reader = self.terminal.read().pty_reader_handle();

        if let Some(reader) = pty_reader {
            self.tty_transfer
                .get_or_init(|| match TtyTransferController::spawn(self) {
                    Ok(controller) if !self.tty_transfer_accepting.load(Ordering::SeqCst) => {
                        controller.quiesce();
                        Some(controller)
                    }
                    Ok(controller) => Some(controller),
                    Err(error) => {
                        log::error!("OSC 5113 is unavailable for session {}: {error}", self.id);
                        None
                    }
                });
            // Now that a PTY exists, spin up the dedicated writer thread (owns its own
            // dup'd master fd or SSH writer handle). Idempotent: a no-op if already initialized.
            if self.pty_writer.get().is_none() {
                if let Some(writer) = self.terminal.read().pty_writer() {
                    let _ = self.pty_writer.set(PtyWriter::new(writer, self.id.clone()));
                }
            }

            let state = Arc::clone(self);
            let sync_state = Arc::downgrade(self);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(16));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    let Some(state) = sync_state.upgrade() else {
                        break;
                    };
                    if state.exited.load(Ordering::Acquire) {
                        break;
                    }
                    if !state.sync_update_active.load(Ordering::Relaxed) {
                        continue;
                    }
                    let mut term = state.terminal.write();
                    let expired = term.expire_synchronized_update();
                    state.sync_update_active.store(
                        term.synchronized_update_deadline().is_some(),
                        Ordering::Relaxed,
                    );
                    drop(term);
                    if expired {
                        state.broadcast_event(TerminalEvent::ContentChanged);
                    }
                }
            });
            // Spawn the reader task - it will run until the PTY closes or is shut down.
            let (pty_reader, mut shutdown) = PtyReader::new_with_shutdown(reader);
            if self.exited.load(Ordering::Acquire) {
                shutdown.shutdown();
            } else {
                *self.reader_shutdown.lock() = Some(shutdown);
            }
            tokio::spawn(async move {
                pty_reader.run(Arc::clone(&state)).await;
                if let Some(writer) = state.pty_writer.get() {
                    writer.close();
                }
                let _ = state.reader_shutdown.lock().take();
                state.exited.store(true, Ordering::Release);
                let exit_code = state.reap_after_eof();
                // Notify subscribers that the process has exited
                log::debug!(
                    "PTY closed for session {}, broadcasting ProcessExited({})",
                    state.id,
                    exit_code
                );
                state.broadcast_event(TerminalEvent::ProcessExited(exit_code));
            });
        }

        Ok(Arc::clone(self))
    }

    /// Increment the attached client count
    pub fn attach(&self) {
        self.attached_clients.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement the attached client count
    pub fn detach(&self) {
        // Stale UI cleanup can race after a failed reconnect. Keep detach
        // idempotent instead of wrapping the public count to `u32::MAX`.
        let _ = self
            .attached_clients
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_sub(1))
            });
    }

    /// Get the number of currently attached clients
    pub fn attached_clients(&self) -> u32 {
        self.attached_clients.load(Ordering::Relaxed)
    }

    /// Get the terminal dimensions
    pub fn dimensions(&self) -> (usize, usize) {
        let term = self.terminal.read();
        (term.cols(), term.rows())
    }

    /// Get the terminal title
    pub fn title(&self) -> String {
        self.terminal.read().title().to_string()
    }

    /// Get the user-set custom title
    pub fn custom_title(&self) -> String {
        self.custom_title.read().clone()
    }

    /// Set a custom title (empty string to clear)
    pub fn set_custom_title(&self, title: String) {
        *self.custom_title.write() = title;
    }

    /// Get the tab color override
    pub fn tab_color(&self) -> String {
        self.tab_color.read().clone()
    }

    /// Set the tab color override (empty string to clear)
    pub fn set_tab_color(&self, color: String) {
        *self.tab_color.write() = color;
    }

    /// Get the template name
    pub fn template_name(&self) -> String {
        self.template_name.read().clone()
    }

    /// Set the template name
    pub fn set_template_name(&self, name: String) {
        *self.template_name.write() = name;
    }

    /// Get the human-readable session name (for latch)
    pub fn session_name(&self) -> Option<String> {
        self.session_name.read().clone()
    }

    /// Set the human-readable session name
    pub fn set_session_name(&self, name: Option<String>) {
        *self.session_name.write() = name;
    }

    /// Whether this session has an unacknowledged bell alert.
    pub fn is_alerted(&self) -> bool {
        self.alerted.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Set the alerted state and broadcast a bell event if newly alerted.
    pub fn set_alerted(&self, alerted: bool) {
        let was_alerted = self
            .alerted
            .swap(alerted, std::sync::atomic::Ordering::Relaxed);
        if alerted && !was_alerted {
            self.broadcast_event(TerminalEvent::Bell);
        }
    }

    /// Check if the terminal is still running
    pub fn is_running(&self) -> bool {
        if self.exited.load(Ordering::Acquire) {
            return false;
        }
        // A session still establishing its SSH connection has no PTY yet but
        // must not be treated as dead.
        self.connecting.load(Ordering::Relaxed) || self.terminal.write().is_running()
    }

    fn reap_after_eof(&self) -> u32 {
        let (exit_code, pending_pid) = {
            let mut term = self.terminal.write();
            let Some(pty) = term.pty_mut() else {
                return 0;
            };
            let _ = pty.take_ssh_closer();
            if let Ok(Some(code)) = pty.try_wait() {
                (code.max(0) as u32, None)
            } else {
                #[cfg(unix)]
                let pid = pty.take_unreaped_pid();
                #[cfg(not(unix))]
                let pid: Option<i32> = None;
                (0, pid)
            }
        };
        #[cfg(unix)]
        if let Some(pid) = pending_pid {
            spawn_reap_pid(pid);
        }
        #[cfg(not(unix))]
        let _ = pending_pid;
        exit_code
    }

    /// Mark the session exited, tear down its SSH channel and `-L` forwards or
    /// signal its local child process group(s), close all duped PTY master FDs
    /// (owning PTY, writer thread, and reader poll loop), and reap the local PID
    /// with a bounded off-thread reaper so no `<defunct>` shell or hanging
    /// `Runtime::drop` can leak.
    pub fn terminate_and_reap(&self, signal: i32) {
        self.exited.store(true, Ordering::Release);
        self.prompt_registry.lock().clear();

        let pty = self.terminal.write().take_pty();
        let Some(mut pty) = pty else {
            if let Some(writer) = self.pty_writer.get() {
                writer.close();
            }
            if let Some(mut shutdown) = self.reader_shutdown.lock().take() {
                shutdown.shutdown();
            }
            return;
        };

        if let Some(closer) = pty.take_ssh_closer() {
            drop(pty);
            if let Some(writer) = self.pty_writer.get() {
                writer.close();
            }
            if let Some(mut shutdown) = self.reader_shutdown.lock().take() {
                shutdown.shutdown();
            }
            tokio::task::spawn_blocking(move || {
                let _ = closer.close_channel();
            });
            return;
        }

        #[cfg(unix)]
        let fg_pgid = pty.foreground_process_group();
        let _ = pty.terminate(signal);
        #[cfg(unix)]
        let pending_pid = pty.take_unreaped_pid();
        drop(pty);
        if let Some(writer) = self.pty_writer.get() {
            writer.close();
        }
        if let Some(mut shutdown) = self.reader_shutdown.lock().take() {
            shutdown.shutdown();
        }
        #[cfg(unix)]
        if let Some(pid) = pending_pid {
            spawn_terminate_reaper(pid, fg_pgid, signal);
        }
    }

    /// Get the child process ID
    pub fn child_pid(&self) -> Option<i32> {
        self.terminal.read().child_pid()
    }

    /// Build the proto `SessionInfo` snapshot for this session.
    pub fn to_session_info(&self) -> crate::proto::SessionInfo {
        let (cols, rows) = self.dimensions();
        crate::proto::SessionInfo {
            session_id: self.id.clone(),
            cols: cols as u32,
            rows: rows as u32,
            title: self.title(),
            running: self.is_running(),
            child_pid: self.child_pid().unwrap_or(0),
            attached_clients: self.attached_clients(),
            custom_title: self.custom_title(),
            tab_color: self.tab_color(),
            template_name: self.template_name(),
            has_foreground_process: self.has_foreground_process(),
            foreground_process_name: self.foreground_process_name().unwrap_or_default(),
            alerted: self.is_alerted(),
        }
    }

    /// Check if a non-shell foreground process is running (PID-based).
    #[cfg(unix)]
    pub fn has_foreground_process(&self) -> bool {
        self.terminal.read().has_foreground_process()
    }

    /// Check if a non-shell foreground process is running (stub for non-Unix).
    #[cfg(not(unix))]
    pub fn has_foreground_process(&self) -> bool {
        false
    }

    /// Get the name of the foreground process (for display only).
    #[cfg(unix)]
    pub fn foreground_process_name(&self) -> Option<String> {
        self.terminal.read().foreground_process_name()
    }

    /// Get the name of the foreground process (stub for non-Unix).
    #[cfg(not(unix))]
    pub fn foreground_process_name(&self) -> Option<String> {
        None
    }

    /// Write input to the terminal.
    ///
    /// Routes through the dedicated PTY writer thread so the (potentially blocking)
    /// write never runs on a tokio worker thread or under the terminal lock.
    pub fn write_input(&self, data: &[u8]) -> Result<usize> {
        match self.pty_writer.get() {
            Some(writer) => writer.send(data),
            // No PTY writer yet (e.g. SSH session still connecting): fall back to a
            // direct write, which is a no-op unless a write_fn is configured.
            None => {
                self.terminal.write().write(data)?;
            }
        }
        Ok(data.len())
    }

    /// Resize the terminal
    pub fn resize(&self, cols: usize, rows: usize) {
        self.resize_with_pixels(cols, rows, 0, 0);
    }

    /// Resize the terminal with total pixel dimensions from the UI.
    ///
    /// For SSH sessions whose writer thread handles resizes, only the screen
    /// resize runs under `self.terminal.write()` and the window-change request
    /// is queued off-thread so a stalled connection never blocks the lock.
    pub fn resize_with_pixels(
        &self,
        cols: usize,
        rows: usize,
        pixel_width: u16,
        pixel_height: u16,
    ) {
        if let Some(writer) = self.pty_writer.get().filter(|w| w.handles_resize()) {
            let size = self.terminal.write().resize_screen_with_pixels(
                cols,
                rows,
                pixel_width,
                pixel_height,
            );
            writer.resize(size);
        } else {
            self.terminal
                .write()
                .resize_with_pixels(cols, rows, pixel_width, pixel_height);
        }
    }

    /// Send a signal to the child process
    pub fn send_signal(&self, signal: i32) -> Result<()> {
        self.terminal.read().send_signal(signal)?;
        Ok(())
    }

    /// Process PTY output data.
    ///
    /// Parses under the terminal lock, then releases it BEFORE sending any
    /// parser-generated responses (DSR/DA/cursor reports) to the PTY writer thread.
    /// This guarantees the terminal lock is never held across a (potentially blocking)
    /// PTY write — the root cause of the daemon deadlock this avoids.
    pub async fn process_output(&self, data: &[u8]) -> Vec<TerminalEvent> {
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.process_output_with_timestamp(data.to_vec(), timestamp_ms)
            .await
    }

    /// Process PTY output data and atomically record + broadcast the raw chunk
    /// while holding the terminal lock so `snapshot_screen` and
    /// `subscribe_output_after` share a consistent sequence boundary.
    pub async fn process_output_with_timestamp(
        &self,
        data: Vec<u8>,
        timestamp_ms: u64,
    ) -> Vec<TerminalEvent> {
        let (events, responses, commands) = {
            let mut term = self.terminal.write();
            let (events, responses, commands) = term.process_collecting_with_file_transfers(&data);
            self.sync_update_active.store(
                term.synchronized_update_deadline().is_some(),
                Ordering::Relaxed,
            );
            {
                let mut history = self.output_history.lock();
                let chunk = history.push(data, timestamp_ms);
                let _ = self.output_tx.send(chunk);
            }
            (events, responses, commands)
        }; // terminal lock released here

        self.send_terminal_responses(responses);

        for command in commands {
            if !self.tty_transfer_accepting.load(Ordering::SeqCst) {
                self.send_tty_transfer_error(&command, "EBUSY:Daemon relaunch in progress");
                continue;
            }
            let Some(controller) = self.tty_transfer.get().and_then(Option::as_ref) else {
                self.send_tty_transfer_error(
                    &command,
                    "ENOTSUP:Local transfer executor is unavailable",
                );
                continue;
            };
            if let Err(command) = controller.submit(command).await {
                self.send_tty_transfer_error(&command, "EIO:Local transfer executor stopped");
            }
        }

        events
    }

    fn send_tty_transfer_error(&self, command: &FileTransferCommand, status: &str) {
        if command.quiet >= 2 {
            return;
        }
        let response = FileTransferCommand {
            action: FileTransferAction::Status,
            id: command.id.clone(),
            file_id: command.file_id.clone(),
            bypass: None,
            quiet: 0,
            mtime: None,
            permissions: None,
            size: None,
            name: None,
            status: Some(status.to_string()),
            parent: None,
            data: Vec::new(),
            compression: None,
            file_type: None,
            transmission_type: None,
        };
        if let Ok(bytes) = response.encode() {
            self.send_tty_transfer_response(&bytes);
        }
    }

    pub(super) fn send_tty_transfer_response(&self, response: &[u8]) {
        match self.pty_writer.get() {
            Some(writer) => writer.send(response),
            None => {
                if let Err(error) = self.terminal.write().write(response) {
                    log::error!("Failed to send OSC 5113 response to PTY: {error}");
                }
            }
        }
    }

    /// Reliably enqueue one streamed OSC 5113 packet from the transfer
    /// filesystem's blocking worker. Unlike ordinary terminal reports, file
    /// contents must not be silently dropped when the PTY queue is full.
    pub(super) fn send_tty_transfer_response_with_backpressure(
        &self,
        response: Vec<u8>,
        deadline: std::time::Instant,
    ) -> bool {
        match self.pty_writer.get() {
            Some(writer) => writer.send_with_backpressure(response, deadline),
            None => self.terminal.write().write(&response).is_ok(),
        }
    }

    fn send_terminal_responses(&self, responses: Vec<Vec<u8>>) {
        if responses.is_empty() {
            return;
        }
        let response = responses.concat();
        match self.pty_writer.get() {
            Some(writer) => writer.send(&response),
            None => {
                // No PTY writer yet: write responses directly (no-op without a PTY).
                let mut term = self.terminal.write();
                if let Err(error) = term.write(&response) {
                    log::error!("Failed to send response to PTY: {error}");
                }
            }
        }
    }

    fn record_process_exited(&self, exit_code: u32) {
        self.exited.store(true, Ordering::Release);
        self.exit_tx.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(exit_code);
                true
            }
        });
    }

    /// Capture a screen snapshot stamped with the output sequence already
    /// applied to the screen (locks `terminal` then `output_history`).
    pub fn snapshot_screen(&self, include_scrollback: bool) -> crate::proto::GetScreenResponse {
        let term = self.terminal.read();
        let seq = self.output_history.lock().last_seq;
        let mut screen = crate::convert::screen_to_proto(term.screen(), include_scrollback);
        screen.output_sequence = seq;
        screen
    }

    /// Broadcast a terminal event to subscribers, isolating high-rate
    /// `ContentChanged` notifications and sticky `ProcessExited` status from
    /// the general event broadcast channel.
    pub fn broadcast_event(&self, event: TerminalEvent) {
        match event {
            TerminalEvent::ProcessExited(code) => self.record_process_exited(code),
            TerminalEvent::ContentChanged => {
                let _ = self.screen_event_tx.send(TerminalEvent::ContentChanged);
            }
            TerminalEvent::TitleChanged(_) => {
                let _ = self.screen_event_tx.send(event.clone());
                let _ = self.event_tx.send(event);
            }
            other => {
                let _ = self.event_tx.send(other);
            }
        }
    }

    /// Subscribe to output stream, optionally replaying retained chunks after
    /// `after_seq`. Returns `Err(missed)` if the requested cursor fell out of
    /// the retention buffer or is ahead of the session's sequence counter.
    pub fn subscribe_output_after(
        &self,
        after_seq: Option<u64>,
    ) -> std::result::Result<(Vec<OutputData>, broadcast::Receiver<OutputData>), u64> {
        let history = self.output_history.lock();
        let replay = match after_seq {
            Some(seq) => history.replay_after(seq)?,
            None => Vec::new(),
        };
        let rx = self.output_tx.subscribe();
        Ok((replay, rx))
    }

    /// Subscribe to output stream without replay
    pub fn subscribe_output(&self) -> broadcast::Receiver<OutputData> {
        self.output_tx.subscribe()
    }

    /// Subscribe to event stream (excludes high-rate `ContentChanged`)
    pub fn subscribe_events(&self) -> broadcast::Receiver<TerminalEvent> {
        self.event_tx.subscribe()
    }

    /// Subscribe to screen-update events (`ContentChanged` and `TitleChanged`)
    pub fn subscribe_screen_events(&self) -> broadcast::Receiver<TerminalEvent> {
        self.screen_event_tx.subscribe()
    }

    /// Subscribe to the sticky process exit status
    pub fn subscribe_exit(&self) -> watch::Receiver<Option<u32>> {
        self.exit_tx.subscribe()
    }

    /// Handle a key press and return the escape sequence
    pub fn handle_key(
        &self,
        key: cterm_core::term::Key,
        modifiers: cterm_core::term::Modifiers,
    ) -> Option<Vec<u8>> {
        self.terminal.read().handle_key(key, modifiers)
    }

    /// Get a reference to the terminal (for reading screen state)
    pub fn with_terminal<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&Terminal) -> R,
    {
        let term = self.terminal.read();
        f(&term)
    }

    /// Get a mutable reference to the terminal
    pub fn with_terminal_mut<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Terminal) -> R,
    {
        let mut term = self.terminal.write();
        f(&mut term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::sync::Mutex;

    /// Drive one session-start command through a session whose worker evaluates
    /// under `context`, capturing PTY response bytes. Returns the session, the
    /// captured writes, and the approval subscription (created before the
    /// command was submitted, so a published prompt cannot be missed).
    #[cfg(unix)]
    async fn drive_transfer_start(
        session_name: &str,
        context: DaemonTransferContext,
        command: FileTransferCommand,
    ) -> (
        Arc<SessionState>,
        Arc<Mutex<Vec<u8>>>,
        tokio::sync::broadcast::Receiver<crate::proto::TtyFileTransferApprovalEvent>,
    ) {
        let session =
            SessionState::new_ssh_connecting(session_name.to_string(), PtySize::default(), 0);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&writes);
        session.with_terminal_mut(|terminal| {
            terminal.set_write_fn(Box::new(move |data| {
                observed.lock().unwrap().extend_from_slice(data);
                Ok(())
            }));
        });
        session.set_transfer_context(Arc::new(context));
        let controller = TtyTransferController::spawn(&session).unwrap();
        assert!(session.tty_transfer.set(Some(controller)).is_ok());
        let (_, approvals) = session.subscribe_tty_transfer_prompts();
        session.process_output(&command.encode().unwrap()).await;
        (session, writes, approvals)
    }

    /// Wait until the captured PTY bytes decode to at least `count` transfer
    /// responses, or fail the test on timeout.
    #[cfg(unix)]
    async fn wait_for_transfer_responses(
        writes: &Arc<Mutex<Vec<u8>>>,
        count: usize,
    ) -> Vec<FileTransferCommand> {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let responses = decode_transfer_responses(&writes.lock().unwrap());
                if responses.len() >= count {
                    break responses;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for daemon transfer responses")
    }

    #[cfg(unix)]
    fn send_start(id: &str, bypass: Option<String>) -> FileTransferCommand {
        FileTransferCommand {
            action: FileTransferAction::Send,
            id: id.into(),
            file_id: None,
            bypass,
            quiet: 0,
            mtime: None,
            permissions: None,
            size: None,
            name: None,
            status: None,
            parent: None,
            data: Vec::new(),
            compression: None,
            file_type: None,
            transmission_type: None,
        }
    }

    /// The daemon consults the consent seam: an explicitly allowed direction
    /// plus a verifying credential auto-approves with an `OK` and never
    /// publishes a prompt.
    #[cfg(unix)]
    #[tokio::test]
    async fn allow_policy_auto_approves_without_prompting() {
        let context = DaemonTransferContext::with_keypair(
            cterm_app::TransferConfig {
                bypass_password: Some("s3cret".into()),
                send: Some(cterm_app::TransferConsentMode::Allow),
                receive: None,
            },
            cterm_app::TransferBypassKeypair::from_private_bytes([7u8; 32]),
        );
        let credential = cterm_app::encode_bypass_credential("daemon-allow", "s3cret");
        let (session, writes, mut approvals) = drive_transfer_start(
            "daemon-allow",
            context,
            send_start("daemon-allow", Some(credential)),
        )
        .await;

        let responses = wait_for_transfer_responses(&writes, 1).await;
        assert_eq!(responses[0].status.as_deref(), Some("OK"));
        // Let a wrongly published prompt arrive if one was emitted, then prove
        // none was: the approval set stays empty and the session is approved.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(matches!(
            approvals.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(session.subscribe_tty_transfer_prompts().0.is_empty());
        // The session was approved, not refused: transfer work is live.
        assert!(session.has_active_tty_transfers());
        session.shutdown_tty_transfers().await;
    }

    /// An explicit direction deny hard-refuses with `EPERM` and never
    /// publishes a prompt, even for a verifying credential.
    #[cfg(unix)]
    #[tokio::test]
    async fn deny_policy_refuses_without_prompting() {
        let context = DaemonTransferContext::with_keypair(
            cterm_app::TransferConfig {
                bypass_password: Some("s3cret".into()),
                send: Some(cterm_app::TransferConsentMode::Deny),
                receive: None,
            },
            cterm_app::TransferBypassKeypair::from_private_bytes([7u8; 32]),
        );
        let credential = cterm_app::encode_bypass_credential("daemon-deny", "s3cret");
        let (session, writes, mut approvals) = drive_transfer_start(
            "daemon-deny",
            context,
            send_start("daemon-deny", Some(credential)),
        )
        .await;

        let responses = wait_for_transfer_responses(&writes, 1).await;
        assert_eq!(
            responses[0].status.as_deref(),
            Some("EPERM:User refused the transfer")
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(matches!(
            approvals.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(session.subscribe_tty_transfer_prompts().0.is_empty());
        assert!(!session.has_active_tty_transfers());
        session.shutdown_tty_transfers().await;
    }

    /// A wrong password keeps the consent prompt even with `allow` configured:
    /// the worker publishes exactly one approval request and honors its denial.
    #[cfg(unix)]
    #[tokio::test]
    async fn wrong_password_still_prompts_despite_allow() {
        let context = DaemonTransferContext::with_keypair(
            cterm_app::TransferConfig {
                bypass_password: Some("s3cret".into()),
                send: Some(cterm_app::TransferConsentMode::Allow),
                receive: None,
            },
            cterm_app::TransferBypassKeypair::from_private_bytes([7u8; 32]),
        );
        let credential = cterm_app::encode_bypass_credential("daemon-wrong", "wrong-guess");
        let (session, writes, mut approvals) = drive_transfer_start(
            "daemon-wrong",
            context,
            send_start("daemon-wrong", Some(credential)),
        )
        .await;

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), approvals.recv())
            .await
            .expect("wrong-password transfer must still prompt")
            .expect("approval channel closed");
        assert_eq!(event.transfer_id, "daemon-wrong");
        assert!(writes.lock().unwrap().is_empty());
        assert!(
            session
                .respond_tty_transfer_approval(event.request_id, false)
                .await
        );
        let responses = wait_for_transfer_responses(&writes, 1).await;
        assert_eq!(
            responses[0].status.as_deref(),
            Some("EPERM:User refused the transfer")
        );
        session.shutdown_tty_transfers().await;
    }

    #[test]
    fn transfer_preauth_store_is_single_use_exact_and_wildcard() {
        let mut set = TransferPreAuthSet::default();
        assert!(set.is_empty());

        // Exact bindings win over the armed wildcard.
        set.insert(Some("a".to_string()));
        assert!(!set.consume("b"), "unknown ids consume nothing");
        assert!(set.consume("a"));
        assert!(set.is_empty());

        set.insert(Some("a".to_string()));
        set.insert(None);
        assert!(!set.is_empty());
        assert_eq!(
            set.list(),
            vec![Some("a".to_string()), None],
            "exact ids sort first, wildcard last"
        );
        assert!(set.consume("a"));
        assert!(!set.is_empty(), "wildcard stays armed");
        assert_eq!(set.list(), vec![None]);
        // The wildcard covers exactly one start.
        assert!(set.consume("anything"));
        assert!(set.is_empty());

        // Revocation is scoped and reports whether anything was armed.
        set.insert(Some("x".to_string()));
        set.insert(None);
        assert!(!set.revoke(Some("y")));
        assert!(set.revoke(Some("x")));
        assert!(!set.revoke(Some("x")));
        assert!(set.revoke(None));
        assert!(!set.revoke(None));
        assert!(set.is_empty());
    }

    /// A wildcard pre-authorization skips exactly one dialog: the first
    /// session-start auto-approves with no prompt published, the next one
    /// prompts again.
    #[cfg(unix)]
    #[tokio::test]
    async fn preauth_wildcard_skips_one_dialog_then_prompts() {
        use std::sync::Mutex;

        let session =
            SessionState::new_ssh_connecting("preauth-once".to_string(), PtySize::default(), 0);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&writes);
        session.with_terminal_mut(|terminal| {
            terminal.set_write_fn(Box::new(move |data| {
                observed.lock().unwrap().extend_from_slice(data);
                Ok(())
            }));
        });
        session.set_transfer_context(Arc::new(DaemonTransferContext::with_defaults()));
        let controller = TtyTransferController::spawn(&session).unwrap();
        assert!(session.tty_transfer.set(Some(controller)).is_ok());
        let (_, approvals) = session.subscribe_tty_transfer_prompts();
        let mut approvals = approvals;
        session.preauthorize_transfer(None);

        session
            .process_output(&send_start("first", None).encode().unwrap())
            .await;
        // Auto-approved: an OK response and no published prompt, consumed.
        let responses = wait_for_transfer_responses(&writes, 1).await;
        assert_eq!(responses[0].status.as_deref(), Some("OK"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            matches!(
                approvals.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "pre-authorized start must not publish a prompt"
        );
        assert!(
            session.subscribe_tty_transfer_prompts().0.is_empty(),
            "no approval may be pending after a pre-authorized start"
        );
        assert!(
            !session.has_transfer_preauth(),
            "the wildcard is consumed by one skip"
        );

        // The next start prompts again.
        session
            .process_output(&send_start("second", None).encode().unwrap())
            .await;
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), approvals.recv())
            .await
            .expect("second start must prompt again")
            .expect("approval channel closed");
        assert_eq!(event.transfer_id, "second");
        session.shutdown_tty_transfers().await;
    }

    /// An exact pre-authorization ignores other transfer ids (leaving the
    /// entry armed) and skips only its own start.
    #[cfg(unix)]
    #[tokio::test]
    async fn preauth_exact_binding_ignores_other_ids() {
        let session =
            SessionState::new_ssh_connecting("preauth-exact".to_string(), PtySize::default(), 0);
        session.preauthorize_transfer(Some("wanted".to_string()));
        let context = DaemonTransferContext::with_defaults();
        session.set_transfer_context(Arc::new(context));
        let controller = TtyTransferController::spawn(&session).unwrap();
        assert!(session.tty_transfer.set(Some(controller)).is_ok());
        let (_, approvals) = session.subscribe_tty_transfer_prompts();
        let mut approvals = approvals;

        session
            .process_output(&send_start("other", None).encode().unwrap())
            .await;
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), approvals.recv())
            .await
            .expect("non-matching start must prompt")
            .expect("approval channel closed");
        assert_eq!(event.transfer_id, "other");
        assert!(
            session
                .respond_tty_transfer_approval(event.request_id, false)
                .await,
            "denial must be accepted"
        );
        assert_eq!(
            session.list_transfer_preauths(),
            vec![Some("wanted".to_string())],
            "a non-matching start must not consume the binding"
        );

        session
            .process_output(&send_start("wanted", None).encode().unwrap())
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            matches!(
                approvals.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "the bound start must not publish a prompt"
        );
        assert!(!session.has_transfer_preauth());
        session.shutdown_tty_transfers().await;
    }

    #[cfg(unix)]
    fn decode_transfer_responses(bytes: &[u8]) -> Vec<FileTransferCommand> {
        let mut responses = Vec::new();
        let mut remaining = bytes;
        while let Some(start) = remaining
            .windows(b"\x1b]5113;".len())
            .position(|window| window == b"\x1b]5113;")
        {
            remaining = &remaining[start + b"\x1b]5113;".len()..];
            let Some(end) = remaining.windows(2).position(|window| window == b"\x1b\\") else {
                break;
            };
            let body = &remaining[..end];
            let mut fields = vec![&b"5113"[..]];
            fields.extend(body.split(|byte| *byte == b';'));
            responses.push(
                cterm_core::parse_file_transfer_command(&fields)
                    .expect("daemon emitted a valid OSC 5113 response"),
            );
            remaining = &remaining[end + 2..];
        }
        responses
    }

    #[test]
    fn detach_count_saturates_at_zero() {
        let session =
            SessionState::new_ssh_connecting("attachment-count".to_string(), PtySize::default(), 0);

        session.detach();
        assert_eq!(session.attached_clients(), 0);

        session.attach();
        session.detach();
        session.detach();
        assert_eq!(session.attached_clients(), 0);
    }

    #[test]
    fn cursor_defaults_are_authoritative_before_child_output() {
        let session =
            SessionState::new_ssh_connecting("cursor-defaults".to_string(), PtySize::default(), 0);
        session.configure_cursor(cterm_core::CursorStyle::Bar, false);

        let (_, responses) =
            session.with_terminal_mut(|terminal| terminal.process_collecting(b"\x1bP$q q\x1b\\"));

        assert_eq!(responses, vec![b"\x1bP1$r6 q\x1b\\".to_vec()]);
    }

    #[tokio::test]
    async fn transfer_prompt_is_replayed_and_exactly_one_decision_succeeds() {
        let session = SessionState::new_ssh_connecting(
            "tty-transfer-consent".to_string(),
            PtySize::default(),
            0,
        );
        let controller = TtyTransferController::spawn(&session).unwrap();
        assert!(session.tty_transfer.set(Some(controller)).is_ok());
        let (_, mut live) = session.subscribe_tty_transfer_prompts();

        session
            .process_output(b"\x1b]5113;ac=send;id=consent-test\x1b\\")
            .await;
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), live.recv())
            .await
            .expect("approval event timed out")
            .expect("approval channel closed");
        assert_eq!(event.transfer_id, "consent-test");
        assert_eq!(
            event.direction,
            crate::proto::TtyFileTransferDirection::Send as i32
        );
        assert!((1..=60_000).contains(&event.expires_in_ms));

        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let (snapshot, _) = session.subscribe_tty_transfer_prompts();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].request_id, event.request_id);
        assert_eq!(snapshot[0].transfer_id, event.transfer_id);
        assert!(snapshot[0].expires_in_ms < event.expires_in_ms);
        assert!(
            session
                .respond_tty_transfer_approval(event.request_id, false)
                .await
        );
        assert!(
            !session
                .respond_tty_transfer_approval(event.request_id, true)
                .await
        );
        assert!(session.subscribe_tty_transfer_prompts().0.is_empty());
        session.shutdown_tty_transfers().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approved_receive_streams_only_the_listed_file_through_the_daemon_actor() {
        use std::io::Write as _;
        use std::sync::Mutex;

        let mut source = tempfile::NamedTempFile::new().unwrap();
        let contents = vec![b'r'; cterm_core::MAX_FILE_TRANSFER_CHUNK_BYTES * 2 + 37];
        source.write_all(&contents).unwrap();
        source.as_file().sync_all().unwrap();
        let source_path = source.path().to_str().unwrap().to_string();

        let session = SessionState::new_ssh_connecting(
            "tty-transfer-receive".to_string(),
            PtySize::default(),
            0,
        );
        let writes = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&writes);
        session.with_terminal_mut(|terminal| {
            terminal.set_write_fn(Box::new(move |data| {
                observed.lock().unwrap().extend_from_slice(data);
                Ok(())
            }));
        });
        let controller = TtyTransferController::spawn(&session).unwrap();
        assert!(session.tty_transfer.set(Some(controller)).is_ok());
        let (_, mut approvals) = session.subscribe_tty_transfer_prompts();

        let mut start = FileTransferCommand {
            action: FileTransferAction::Receive,
            id: "receive-actor".into(),
            file_id: None,
            bypass: None,
            quiet: 0,
            mtime: None,
            permissions: None,
            size: Some(1),
            name: None,
            status: None,
            parent: None,
            data: Vec::new(),
            compression: None,
            file_type: None,
            transmission_type: None,
        };
        let mut query = start.clone();
        query.action = FileTransferAction::File;
        query.size = None;
        query.file_id = Some("spec-0".into());
        query.name = Some(source_path);
        let mut request_bytes = start.encode().unwrap();
        request_bytes.extend(query.encode().unwrap());
        session.process_output(&request_bytes).await;

        let approval = tokio::time::timeout(std::time::Duration::from_secs(1), approvals.recv())
            .await
            .expect("receive approval timed out")
            .expect("receive approval channel closed");
        assert_eq!(
            approval.direction,
            crate::proto::TtyFileTransferDirection::Receive as i32
        );
        assert_eq!(approval.paths, [query.name.clone().unwrap()]);
        assert!(
            session
                .respond_tty_transfer_approval(approval.request_id, true)
                .await
        );

        let listing = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let responses = decode_transfer_responses(&writes.lock().unwrap());
                if responses.len() >= 3 {
                    break responses;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("receive metadata listing timed out");
        assert_eq!(listing[0].status.as_deref(), Some("OK"));
        assert_eq!(listing[1].action, FileTransferAction::File);
        assert_eq!(listing[1].size, Some(contents.len() as u64));
        assert_eq!(listing[2].status.as_deref(), Some("OK"));
        assert!(listing[2]
            .name
            .as_deref()
            .is_some_and(|home| home.starts_with('/')));

        writes.lock().unwrap().clear();
        let mut data_request = start.clone();
        data_request.action = FileTransferAction::File;
        data_request.size = None;
        data_request.file_id = Some("local-0".into());
        data_request.name = listing[1].name.clone();
        session
            .process_output(&data_request.encode().unwrap())
            .await;
        let packets = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let responses = decode_transfer_responses(&writes.lock().unwrap());
                if responses
                    .last()
                    .is_some_and(|packet| packet.action == FileTransferAction::EndData)
                {
                    break responses;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("receive data stream timed out");
        assert!(packets
            .iter()
            .all(|packet| packet.data.len() <= cterm_core::MAX_FILE_TRANSFER_CHUNK_BYTES));
        assert_eq!(
            packets
                .into_iter()
                .flat_map(|packet| packet.data)
                .collect::<Vec<_>>(),
            contents
        );

        start.action = FileTransferAction::Finished;
        start.size = None;
        session.process_output(&start.encode().unwrap()).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while session.has_active_tty_transfers() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("receive session did not close");
        session.shutdown_tty_transfers().await;
    }

    #[test]
    fn stalled_ssh_writer_does_not_block_terminal_lock() {
        let session =
            SessionState::new_ssh_connecting("stalled-writer".to_string(), PtySize::default(), 0);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);

        let writer = PtyWriter::from_callbacks(
            true,
            session.id.clone(),
            move |_data| {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                Ok(())
            },
            |_size| Ok(()),
        );
        assert!(session.pty_writer.set(writer).is_ok());

        // Queue a write that blocks inside the writer thread.
        assert_eq!(session.write_input(b"hello").unwrap(), 5);
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("writer thread did not begin blocked write");

        // While the writer thread is stalled, subsequent writes, resizes, and
        // terminal-lock probes must return immediately.
        assert_eq!(session.write_input(b"world").unwrap(), 5);
        session.resize_with_pixels(100, 30, 800, 480);
        assert_eq!(session.dimensions(), (100, 30));
        assert!(session.is_running());

        let _ = release_tx.send(());
    }

    #[cfg(unix)]
    #[test]
    fn destroy_session_ignoring_sighup_drops_runtime_promptly() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let pid = rt.block_on(async {
                let manager = crate::session::SessionManager::new();
                let session = manager
                    .create_session(
                        80,
                        24,
                        Some("/bin/sh".to_string()),
                        vec!["-c".to_string(), "trap '' HUP; sleep 60".to_string()],
                        None,
                        Vec::new(),
                        None,
                    )
                    .unwrap();
                let pid = session.child_pid().expect("child pid");
                // Allow /bin/sh to install the HUP trap before destroy.
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                manager.destroy_session(&session.id, None).await.unwrap();
                pid
            });
            drop(rt);
            // Process must be gone after bounded reaper completes.
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("destroy_session or Runtime::drop hung for SIGHUP-ignoring child");
    }

    #[cfg(unix)]
    #[test]
    fn destroy_session_with_detached_grandchild_holding_pty_drops_runtime_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("grandchild.pid");
        let pid_file_str = pid_file.display().to_string();
        let script = format!(
            "(setsid sleep 60 </dev/tty >/dev/tty 2>&1 & echo $! > '{pid_file_str}') & wait"
        );

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let manager = crate::session::SessionManager::new();
                let session = manager
                    .create_session(
                        80,
                        24,
                        Some("/bin/sh".to_string()),
                        vec!["-c".to_string(), script],
                        None,
                        Vec::new(),
                        None,
                    )
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                manager.destroy_session(&session.id, None).await.unwrap();
            });
            drop(rt);
            let _ = done_tx.send(());
        });
        let result = done_rx.recv_timeout(std::time::Duration::from_secs(5));
        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(gc_pid) = raw.trim().parse::<i32>() {
                unsafe {
                    libc::kill(gc_pid, libc::SIGKILL);
                }
            }
        }
        result.expect("destroy_session or Runtime::drop hung with grandchild holding slave PTY");
    }
}
