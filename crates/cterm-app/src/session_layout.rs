//! Persisted window/tab/split layout for detached daemon sessions.
//!
//! When a window closes with `on_window_close = "keep"` (or during normal
//! tab/pane mutations so a sudden compositor restart keeps the same topology),
//! the frontend saves its [`WindowUpgradeState`] keyed by a stable `window_id`.
//! On the next start, [`plan_local_restore`] reconciles the saved layout with
//! the daemon's live session list:
//! - Running sessions with `attached_clients == 0` are claimed into the
//!   [`RestorePlan`], preserving window, tab, split, and title state.
//! - Running sessions with `attached_clients > 0` are left untouched (never
//!   stolen or duplicated), and their saved layout entry stays on disk.
//! - Any running unattached session not present in the saved layout is
//!   appended as a tab so nothing stays hidden.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::upgrade::{PaneUpgradeState, TabUpgradeState, WindowUpgradeState};
use cterm_proto::proto::SessionInfo;
use cterm_ui::PaneLayout;

/// Saved layout entry for a single window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedWindowEntry {
    pub window_id: String,
    pub state: WindowUpgradeState,
}

/// On-disk store of saved window layouts for detached daemon sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedLayout {
    pub format_version: u32,
    #[serde(default)]
    pub windows: Vec<SavedWindowEntry>,
}

impl DetachedLayout {
    pub const FORMAT_VERSION: u32 = 1;

    pub fn new() -> Self {
        Self {
            format_version: Self::FORMAT_VERSION,
            windows: Vec::new(),
        }
    }
}

impl Default for DetachedLayout {
    fn default() -> Self {
        Self::new()
    }
}

/// Result of reconciling saved window layouts against live daemon sessions.
#[derive(Debug, Clone, Default)]
pub struct RestorePlan {
    pub windows: Vec<WindowUpgradeState>,
}

impl RestorePlan {
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }
}

/// Return the layout file path corresponding to `socket_path`.
///
/// On Unix, places `<socket_stem>.layout.json` next to the Unix socket.
/// On Windows, named pipes cannot hold sibling files, so stores
/// `ctermd.layout.json` in the cterm config directory.
pub fn layout_file_path_for(socket_path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        socket_path.with_extension("layout.json")
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        crate::config::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("ctermd.layout.json")
    }
}

/// Default layout file path for the current user's local daemon.
pub fn default_layout_file_path() -> PathBuf {
    layout_file_path_for(&cterm_client::default_socket_path())
}

/// Extract a tab's `(PaneLayout, Vec<PaneUpgradeState>)`, falling back to the
/// legacy single-pane `tab.session_id` field when `pane_layout`/`panes` are
/// absent or mismatched.
fn extract_tab_panes(tab: &TabUpgradeState) -> Option<(PaneLayout, Vec<PaneUpgradeState>)> {
    if let Some(layout) = tab.pane_layout.clone() {
        let pane_ids = layout.pane_ids();
        if !tab.panes.is_empty() && pane_ids.len() == tab.panes.len() {
            return Some((layout, tab.panes.clone()));
        }
    }
    let session_id = tab.session_id.clone()?;
    let mut pane = PaneUpgradeState::new(Some(session_id));
    pane.title = tab.title.clone();
    pane.title_locked = tab.custom_title.is_some();
    pane.template_name = tab.template_name.clone();
    pane.cwd = tab.cwd.clone();
    pane.keep_open = tab.keep_open;
    Some((PaneLayout::new(), vec![pane]))
}

/// Apply live daemon session metadata onto a surviving pane record while
/// keeping saved fallbacks and `launch_context`.
fn refresh_pane_from_info(mut pane: PaneUpgradeState, info: &SessionInfo) -> PaneUpgradeState {
    if !info.custom_title.is_empty() {
        pane.title = info.custom_title.clone();
        pane.title_locked = true;
    } else if !pane.title_locked && !info.title.is_empty() {
        pane.title = info.title.clone();
    }
    if !info.template_name.is_empty() {
        pane.template_name = Some(info.template_name.clone());
    }
    pane
}

/// Prune `layout` and `panes` down to only the panes matching `keep`.
/// Returns `None` if no panes survive.
fn filter_tab_panes(
    tab: &TabUpgradeState,
    mut keep: impl FnMut(&str) -> Option<PaneUpgradeState>,
) -> Option<TabUpgradeState> {
    let (mut layout, pane_states) = extract_tab_panes(tab)?;
    let pane_ids = layout.pane_ids();

    let mut kept_pairs = Vec::new();
    let mut drop_ids = Vec::new();
    for (pane_id, pane) in pane_ids.into_iter().zip(pane_states) {
        if let Some(sid) = pane.session_id.as_deref() {
            if let Some(updated) = keep(sid) {
                kept_pairs.push((pane_id, updated));
                continue;
            }
        }
        drop_ids.push(pane_id);
    }

    if kept_pairs.is_empty() {
        return None;
    }

    for pane_id in drop_ids {
        let _ = layout.close(pane_id);
    }

    let final_ids = layout.pane_ids();
    let kept_map: HashMap<_, _> = kept_pairs.into_iter().collect();
    let final_panes: Vec<PaneUpgradeState> = final_ids
        .into_iter()
        .filter_map(|id| kept_map.get(&id).cloned())
        .collect();
    if final_panes.is_empty() {
        return None;
    }

    let active_pane_idx = layout
        .pane_ids()
        .iter()
        .position(|id| *id == layout.active())
        .unwrap_or(0);
    let active_pane = &final_panes[active_pane_idx];

    let mut out = tab.clone();
    out.session_id = active_pane.session_id.clone();
    out.title = if out.custom_title.is_some() {
        out.custom_title.clone().unwrap_or_default()
    } else if !active_pane.title.is_empty() {
        active_pane.title.clone()
    } else {
        out.title
    };
    out.pane_layout = Some(layout);
    out.panes = final_panes;
    Some(out)
}

/// Build a single-pane tab record for a running unattached session that was
/// not present in any saved layout entry.
fn unlisted_session_tab(info: &SessionInfo, tab_id: u64) -> TabUpgradeState {
    let custom_title = (!info.custom_title.is_empty()).then(|| info.custom_title.clone());
    let title = if let Some(ref custom) = custom_title {
        custom.clone()
    } else if !info.title.is_empty() {
        info.title.clone()
    } else {
        "Terminal".to_string()
    };
    let mut tab = TabUpgradeState::new(tab_id);
    tab.title = title.clone();
    tab.custom_title = custom_title.clone();
    tab.color = (!info.tab_color.is_empty()).then(|| info.tab_color.clone());
    tab.template_name = (!info.template_name.is_empty()).then(|| info.template_name.clone());
    tab.session_id = Some(info.session_id.clone());
    tab.pane_layout = Some(PaneLayout::new());

    let mut pane = PaneUpgradeState::new(Some(info.session_id.clone()));
    pane.title = title;
    pane.title_locked = custom_title.is_some();
    pane.template_name = tab.template_name.clone();
    tab.panes = vec![pane];
    tab
}

/// Return the restore lock file path corresponding to `socket_path`.
///
/// Held exclusively while a starting client reconciles `DetachedLayout` and
/// opens its `stream_output` streams, preventing concurrent launches from
/// claiming the same `attached_clients == 0` sessions.
pub fn restore_lock_path_for(socket_path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        socket_path.with_extension("restore.lock")
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        crate::config::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("ctermd.restore.lock")
    }
}

/// Active startup restore holding an exclusive inter-process lock until all
/// restored panes have opened their daemon output streams.
pub struct LocalRestore {
    pub plan: RestorePlan,
    _lock: Option<std::fs::File>,
}

/// Wait for all stream-ready receivers against a single shared deadline.
pub fn wait_for_stream_ready(
    receivers: Vec<std::sync::mpsc::Receiver<()>>,
    timeout: std::time::Duration,
) {
    if receivers.is_empty() {
        return;
    }
    let deadline = std::time::Instant::now() + timeout;
    for rx in receivers {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = rx.recv_timeout(remaining);
    }
}

/// Reconcile a saved [`DetachedLayout`] against the daemon's current session
/// list.
///
/// Returns `(plan, remaining_saved)`:
/// - `plan` contains every running session with `attached_clients == 0`,
///   grouped back into its saved windows, tabs, and split trees. Unlisted
///   running unattached sessions are appended so nothing stays hidden.
/// - `remaining_saved` preserves saved entries for all **live running**
///   sessions (both already attached and newly claimed, deduplicated) so a
///   subsequent crash never loses the window/tab/split layout. Only dead
///   sessions are pruned.
pub fn reconcile_restore(
    saved: &DetachedLayout,
    all_daemon_sessions: &[SessionInfo],
) -> (RestorePlan, DetachedLayout) {
    let mut claimable_order = Vec::new();
    let mut claimable: HashMap<String, &SessionInfo> = HashMap::new();
    let mut live_running: HashMap<&str, &SessionInfo> = HashMap::new();

    for info in all_daemon_sessions {
        if !info.running {
            continue;
        }
        live_running.insert(info.session_id.as_str(), info);
        if info.attached_clients == 0 && !claimable.contains_key(&info.session_id) {
            claimable_order.push(info.session_id.clone());
            claimable.insert(info.session_id.clone(), info);
        }
    }

    let mut plan = RestorePlan::default();
    let mut remaining = DetachedLayout::new();
    let mut kept_ids: HashSet<String> = HashSet::new();
    let mut next_tab_id: u64 = 1;

    for entry in &saved.windows {
        let mut restore_tabs = Vec::new();
        let mut restore_active = 0usize;
        let mut keep_tabs = Vec::new();
        let mut keep_active = 0usize;

        for (tab_idx, tab) in entry.state.tabs.iter().enumerate() {
            next_tab_id = next_tab_id.max(tab.id.saturating_add(1));

            // Retain every live running pane in remaining_saved (deduplicated)
            // so a crash after startup restore preserves window/tab/split topology.
            if let Some(mut kept_tab) = filter_tab_panes(tab, |sid| {
                let info = *live_running.get(sid)?;
                if !kept_ids.insert(sid.to_string()) {
                    return None;
                }
                let pane = extract_tab_panes(tab)
                    .and_then(|(_, panes)| {
                        panes
                            .into_iter()
                            .find(|p| p.session_id.as_deref() == Some(sid))
                    })
                    .unwrap_or_else(|| PaneUpgradeState::new(Some(sid.to_string())));
                Some(refresh_pane_from_info(pane, info))
            }) {
                if let Some(active_sid) = kept_tab.session_id.as_deref() {
                    if let Some(info) = live_running.get(active_sid) {
                        if !info.tab_color.is_empty() {
                            kept_tab.color = Some(info.tab_color.clone());
                        }
                        if !info.custom_title.is_empty() {
                            kept_tab.custom_title = Some(info.custom_title.clone());
                            kept_tab.title = info.custom_title.clone();
                        }
                    }
                }
                if tab_idx == entry.state.active_tab {
                    keep_active = keep_tabs.len();
                }
                keep_tabs.push(kept_tab);
            }

            // Claim unattached panes into the restore plan.
            if let Some(mut restored_tab) = filter_tab_panes(tab, |sid| {
                let info = claimable.remove(sid)?;
                let pane = extract_tab_panes(tab)
                    .and_then(|(_, panes)| {
                        panes
                            .into_iter()
                            .find(|p| p.session_id.as_deref() == Some(sid))
                    })
                    .unwrap_or_else(|| PaneUpgradeState::new(Some(sid.to_string())));
                Some(refresh_pane_from_info(pane, info))
            }) {
                // Refresh live tab color/custom_title from the active pane's session.
                if let Some(active_sid) = restored_tab.session_id.as_deref() {
                    if let Some(info) = live_running.get(active_sid) {
                        if !info.tab_color.is_empty() {
                            restored_tab.color = Some(info.tab_color.clone());
                        }
                        if !info.custom_title.is_empty() {
                            restored_tab.custom_title = Some(info.custom_title.clone());
                            restored_tab.title = info.custom_title.clone();
                        }
                    }
                }
                if tab_idx == entry.state.active_tab {
                    restore_active = restore_tabs.len();
                }
                restore_tabs.push(restored_tab);
            }
        }

        if !restore_tabs.is_empty() {
            let mut win = entry.state.clone();
            win.tabs = restore_tabs;
            win.active_tab = restore_active.min(win.tabs.len() - 1);
            plan.windows.push(win);
        }

        if !keep_tabs.is_empty() {
            let mut win = entry.state.clone();
            win.tabs = keep_tabs;
            win.active_tab = keep_active.min(win.tabs.len() - 1);
            remaining.windows.push(SavedWindowEntry {
                window_id: entry.window_id.clone(),
                state: win,
            });
        }
    }

    // Append any running unattached sessions that were not in the saved layout.
    let mut unlisted_tabs = Vec::new();
    for sid in claimable_order {
        if let Some(info) = claimable.remove(&sid) {
            unlisted_tabs.push(unlisted_session_tab(info, next_tab_id));
            next_tab_id = next_tab_id.saturating_add(1);
        }
    }
    if !unlisted_tabs.is_empty() {
        if let Some(last_window) = plan.windows.last_mut() {
            last_window.tabs.extend(unlisted_tabs);
        } else {
            let mut win = WindowUpgradeState::new();
            win.tabs = unlisted_tabs;
            win.active_tab = 0;
            plan.windows.push(win);
        }
    }

    (plan, remaining)
}

/// Load a [`DetachedLayout`] from `path`, returning an empty layout if the
/// file is missing or unreadable/corrupt.
pub fn load_layout_at(path: &Path) -> DetachedLayout {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return DetachedLayout::new(),
    };
    match serde_json::from_slice::<DetachedLayout>(&bytes) {
        Ok(layout) if layout.format_version == DetachedLayout::FORMAT_VERSION => layout,
        Ok(layout) => {
            log::warn!(
                "Ignoring detached layout {} with unsupported format_version {}",
                path.display(),
                layout.format_version
            );
            DetachedLayout::new()
        }
        Err(error) => {
            log::warn!(
                "Ignoring corrupt detached layout {}: {error}",
                path.display()
            );
            DetachedLayout::new()
        }
    }
}

/// Atomically persist `layout` to `path`. Removes the file if `windows` is empty.
pub fn save_layout_at(path: &Path, layout: &DetachedLayout) -> std::io::Result<()> {
    if layout.windows.is_empty() {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let data = serde_json::to_vec_pretty(layout)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&data)?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Collect every non-empty session ID referenced by a [`WindowUpgradeState`].
fn collect_window_session_ids(state: &WindowUpgradeState) -> HashSet<String> {
    let mut ids = HashSet::new();
    for tab in &state.tabs {
        if let Some(ref sid) = tab.session_id {
            if !sid.is_empty() {
                ids.insert(sid.clone());
            }
        }
        for pane in &tab.panes {
            if let Some(ref sid) = pane.session_id {
                if !sid.is_empty() {
                    ids.insert(sid.clone());
                }
            }
        }
    }
    ids
}

/// Remove any session IDs in `remove_ids` from a [`DetachedLayout`].
fn prune_ids_in_place(layout: &mut DetachedLayout, remove_ids: &HashSet<String>) {
    if remove_ids.is_empty() {
        return;
    }
    let mut kept_windows = Vec::with_capacity(layout.windows.len());
    for mut entry in std::mem::take(&mut layout.windows) {
        let mut kept_tabs = Vec::with_capacity(entry.state.tabs.len());
        let mut new_active = 0usize;
        for (idx, tab) in entry.state.tabs.iter().enumerate() {
            if let Some(filtered) = filter_tab_panes(tab, |sid| {
                if remove_ids.contains(sid) {
                    return None;
                }
                let pane = extract_tab_panes(tab)
                    .and_then(|(_, panes)| {
                        panes
                            .into_iter()
                            .find(|p| p.session_id.as_deref() == Some(sid))
                    })
                    .unwrap_or_else(|| PaneUpgradeState::new(Some(sid.to_string())));
                Some(pane)
            }) {
                if idx == entry.state.active_tab {
                    new_active = kept_tabs.len();
                }
                kept_tabs.push(filtered);
            }
        }
        if !kept_tabs.is_empty() {
            entry.state.tabs = kept_tabs;
            entry.state.active_tab = new_active.min(entry.state.tabs.len() - 1);
            kept_windows.push(entry);
        }
    }
    layout.windows = kept_windows;
}

/// Insert or replace `window_id`'s layout entry at `path`, pruning any session
/// IDs owned by `state` from older entries so each session belongs to at most
/// one saved window.
pub fn upsert_window_layout_at(
    path: &Path,
    window_id: &str,
    state: WindowUpgradeState,
) -> std::io::Result<()> {
    let mut layout = load_layout_at(path);
    layout.windows.retain(|entry| entry.window_id != window_id);
    let owned = collect_window_session_ids(&state);
    prune_ids_in_place(&mut layout, &owned);
    if !state.tabs.is_empty() {
        layout.windows.push(SavedWindowEntry {
            window_id: window_id.to_string(),
            state,
        });
    }
    save_layout_at(path, &layout)
}

/// Remove `window_id`'s entry from the layout file at `path`.
pub fn remove_window_layout_at(path: &Path, window_id: &str) -> std::io::Result<()> {
    let mut layout = load_layout_at(path);
    let before = layout.windows.len();
    layout.windows.retain(|entry| entry.window_id != window_id);
    if layout.windows.len() != before {
        save_layout_at(path, &layout)?;
    }
    Ok(())
}

/// Remove specific session IDs from the layout file at `path`.
pub fn prune_sessions_from_layout_at(path: &Path, session_ids: &[String]) -> std::io::Result<()> {
    if session_ids.is_empty() {
        return Ok(());
    }
    let mut layout = load_layout_at(path);
    let remove_ids: HashSet<String> = session_ids.iter().cloned().collect();
    prune_ids_in_place(&mut layout, &remove_ids);
    save_layout_at(path, &layout)
}

/// Best-effort wrapper around [`upsert_window_layout_at`] using the default path.
pub fn upsert_window_layout(window_id: &str, state: WindowUpgradeState) {
    let path = default_layout_file_path();
    if let Err(error) = upsert_window_layout_at(&path, window_id, state) {
        log::warn!("Failed to save detached layout {}: {error}", path.display());
    }
}

/// Best-effort wrapper around [`remove_window_layout_at`] using the default path.
pub fn remove_window_layout(window_id: &str) {
    let path = default_layout_file_path();
    if let Err(error) = remove_window_layout_at(&path, window_id) {
        log::warn!(
            "Failed to remove detached layout {}: {error}",
            path.display()
        );
    }
}

/// Best-effort wrapper around [`prune_sessions_from_layout_at`] using the default path.
pub fn prune_sessions_from_layout(session_ids: &[String]) {
    let path = default_layout_file_path();
    if let Err(error) = prune_sessions_from_layout_at(&path, session_ids) {
        log::warn!(
            "Failed to prune detached layout {}: {error}",
            path.display()
        );
    }
}

fn acquire_restore_lock(lock_path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(lock_path, std::fs::Permissions::from_mode(0o600));
    }
    file.lock()?;
    Ok(file)
}

/// Acquire the inter-process restore lock for `socket_path`, inspect the
/// daemon without auto-starting it, and compute the restore plan while keeping
/// live layout entries on disk.
///
/// The returned [`LocalRestore`] holds the lock until dropped so concurrent
/// launches wait until the first window opens its `stream_output` streams.
pub async fn begin_local_restore_at(socket_path: &Path) -> Option<LocalRestore> {
    let lock_path = restore_lock_path_for(socket_path);
    let lock_file = tokio::task::spawn_blocking(move || acquire_restore_lock(&lock_path))
        .await
        .ok()?
        .ok()?;
    let conn = cterm_client::DaemonConnection::connect_unix(socket_path, false)
        .await
        .ok()?;
    let sessions = conn.list_sessions().await.ok()?;
    let layout_path = layout_file_path_for(socket_path);
    let saved = load_layout_at(&layout_path);
    let (plan, remaining) = reconcile_restore(&saved, &sessions);
    if let Err(error) = save_layout_at(&layout_path, &remaining) {
        log::warn!(
            "Failed to update detached layout {}: {error}",
            layout_path.display()
        );
    }
    (!plan.is_empty()).then_some(LocalRestore {
        plan,
        _lock: Some(lock_file),
    })
}

/// Check the local daemon (without auto-starting it), holding the inter-process
/// restore lock until the caller drops the returned [`LocalRestore`].
pub async fn begin_local_restore() -> Option<LocalRestore> {
    let socket_path = cterm_client::default_socket_path();
    begin_local_restore_at(&socket_path).await
}

/// Check the local daemon (without auto-starting it) and compute the windows,
/// tabs, and split panes to restore for running unattached sessions.
pub async fn plan_local_restore() -> Option<RestorePlan> {
    begin_local_restore().await.map(|restore| restore.plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cterm_ui::{SplitDirection, SplitPlacement, SplitRatio, SplitRequest};

    fn session(id: &str, title: &str, running: bool, attached_clients: u32) -> SessionInfo {
        SessionInfo {
            session_id: id.to_string(),
            cols: 80,
            rows: 24,
            title: title.to_string(),
            running,
            child_pid: 123,
            attached_clients,
            custom_title: String::new(),
            tab_color: String::new(),
            template_name: String::new(),
            has_foreground_process: false,
            foreground_process_name: String::new(),
            alerted: false,
        }
    }

    fn split_layout_two_panes() -> PaneLayout {
        let mut layout = PaneLayout::new();
        let first = layout.active();
        layout
            .split(
                first,
                SplitRequest {
                    direction: SplitDirection::Horizontal,
                    placement: SplitPlacement::Second,
                    ratio: SplitRatio::HALF,
                },
            )
            .unwrap();
        layout
    }

    #[test]
    fn restores_window_with_tabs_splits_custom_titles_and_active_tab() {
        let layout = split_layout_two_panes();
        let mut tab0 = TabUpgradeState::new(1);
        tab0.title = "shell-a".into();
        tab0.session_id = Some("s1".into());

        let mut tab1 = TabUpgradeState::new(2);
        tab1.title = "Editor".into();
        tab1.custom_title = Some("Editor".into());
        tab1.session_id = Some("s2".into());
        tab1.pane_layout = Some(layout.clone());
        let mut p1 = PaneUpgradeState::new(Some("s2".into()));
        p1.title = "left".into();
        let mut p2 = PaneUpgradeState::new(Some("s3".into()));
        p2.title = "right".into();
        tab1.panes = vec![p1, p2];

        let mut win = WindowUpgradeState::new();
        win.tabs = vec![tab0, tab1];
        win.active_tab = 1;

        let saved = DetachedLayout {
            format_version: DetachedLayout::FORMAT_VERSION,
            windows: vec![SavedWindowEntry {
                window_id: "w1".into(),
                state: win,
            }],
        };

        let mut s2 = session("s2", "vim", true, 0);
        s2.custom_title = "Editor Live".into();
        let daemon = vec![
            session("s1", "bash", true, 0),
            s2,
            session("s3", "cargo", true, 0),
        ];

        let (plan, remaining) = reconcile_restore(&saved, &daemon);
        // Live sessions remain persisted on disk so a subsequent crash does not
        // lose the window/tab/split topology.
        assert_eq!(remaining.windows.len(), 1);
        assert_eq!(remaining.windows[0].state.tabs.len(), 2);
        assert_eq!(remaining.windows[0].state.active_tab, 1);
        assert_eq!(plan.windows.len(), 1);
        let restored = &plan.windows[0];
        assert_eq!(restored.active_tab, 1);
        assert_eq!(restored.tabs.len(), 2);
        assert_eq!(restored.tabs[0].session_id.as_deref(), Some("s1"));
        assert_eq!(restored.tabs[1].panes.len(), 2);
        assert_eq!(restored.tabs[1].panes[0].title, "Editor Live");
        assert!(restored.tabs[1].panes[0].title_locked);
        assert_eq!(
            restored.tabs[1]
                .pane_layout
                .as_ref()
                .unwrap()
                .pane_ids()
                .len(),
            2
        );
    }

    #[test]
    fn partial_split_survival_prunes_only_dead_pane() {
        let layout = split_layout_two_panes();
        let mut tab = TabUpgradeState::new(1);
        tab.session_id = Some("dead".into());
        tab.pane_layout = Some(layout);
        tab.panes = vec![
            PaneUpgradeState::new(Some("dead".into())),
            PaneUpgradeState::new(Some("alive".into())),
        ];
        let mut win = WindowUpgradeState::new();
        win.tabs = vec![tab];

        let saved = DetachedLayout {
            format_version: DetachedLayout::FORMAT_VERSION,
            windows: vec![SavedWindowEntry {
                window_id: "w1".into(),
                state: win,
            }],
        };
        let daemon = vec![
            session("dead", "sh", false, 0),
            session("alive", "zsh", true, 0),
        ];

        let (plan, remaining) = reconcile_restore(&saved, &daemon);
        // Only the dead pane is pruned; the surviving live pane stays on disk.
        assert_eq!(remaining.windows.len(), 1);
        assert_eq!(remaining.windows[0].state.tabs[0].panes.len(), 1);
        assert_eq!(
            remaining.windows[0].state.tabs[0].panes[0]
                .session_id
                .as_deref(),
            Some("alive")
        );
        assert_eq!(plan.windows.len(), 1);
        let restored_tab = &plan.windows[0].tabs[0];
        assert_eq!(restored_tab.panes.len(), 1);
        assert_eq!(restored_tab.panes[0].session_id.as_deref(), Some("alive"));
        assert_eq!(restored_tab.session_id.as_deref(), Some("alive"));
        assert_eq!(restored_tab.pane_layout.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn unlisted_running_unattached_sessions_are_appended() {
        let saved = DetachedLayout::new();
        let daemon = vec![
            session("orphan-1", "bash", true, 0),
            session("orphan-2", "zsh", true, 0),
            session("gone", "sh", false, 0),
        ];

        let (plan, remaining) = reconcile_restore(&saved, &daemon);
        assert!(remaining.windows.is_empty());
        assert_eq!(plan.windows.len(), 1);
        assert_eq!(plan.windows[0].tabs.len(), 2);
        assert_eq!(
            plan.windows[0].tabs[0].session_id.as_deref(),
            Some("orphan-1")
        );
        assert_eq!(
            plan.windows[0].tabs[1].session_id.as_deref(),
            Some("orphan-2")
        );
    }

    #[test]
    fn attached_sessions_are_not_stolen_and_stay_in_remaining() {
        let mut win1 = WindowUpgradeState::new();
        let mut t1 = TabUpgradeState::new(1);
        t1.session_id = Some("busy".into());
        win1.tabs = vec![t1];

        let mut win2 = WindowUpgradeState::new();
        let mut t2 = TabUpgradeState::new(2);
        t2.session_id = Some("free".into());
        win2.tabs = vec![t2];

        let saved = DetachedLayout {
            format_version: DetachedLayout::FORMAT_VERSION,
            windows: vec![
                SavedWindowEntry {
                    window_id: "w-busy".into(),
                    state: win1,
                },
                SavedWindowEntry {
                    window_id: "w-free".into(),
                    state: win2,
                },
            ],
        };
        let daemon = vec![
            session("busy", "nvim", true, 1),
            session("free", "bash", true, 0),
        ];

        let (plan, remaining) = reconcile_restore(&saved, &daemon);
        assert_eq!(plan.windows.len(), 1);
        assert_eq!(plan.windows[0].tabs[0].session_id.as_deref(), Some("free"));
        assert_eq!(remaining.windows.len(), 2);
        assert_eq!(remaining.windows[0].window_id, "w-busy");
        assert_eq!(
            remaining.windows[0].state.tabs[0].session_id.as_deref(),
            Some("busy")
        );
        assert_eq!(remaining.windows[1].window_id, "w-free");
        assert_eq!(
            remaining.windows[1].state.tabs[0].session_id.as_deref(),
            Some("free")
        );
    }

    #[test]
    fn multiple_closed_windows_restore_without_duplicates() {
        let mut win1 = WindowUpgradeState::new();
        let mut t1 = TabUpgradeState::new(1);
        t1.session_id = Some("shared".into());
        win1.tabs = vec![t1];

        let mut win2 = WindowUpgradeState::new();
        let mut t2 = TabUpgradeState::new(2);
        t2.session_id = Some("shared".into());
        let mut t3 = TabUpgradeState::new(3);
        t3.session_id = Some("other".into());
        win2.tabs = vec![t2, t3];

        let saved = DetachedLayout {
            format_version: DetachedLayout::FORMAT_VERSION,
            windows: vec![
                SavedWindowEntry {
                    window_id: "w1".into(),
                    state: win1,
                },
                SavedWindowEntry {
                    window_id: "w2".into(),
                    state: win2,
                },
            ],
        };
        let daemon = vec![
            session("shared", "bash", true, 0),
            session("other", "fish", true, 0),
        ];

        let (plan, _) = reconcile_restore(&saved, &daemon);
        let all_ids: Vec<_> = plan
            .windows
            .iter()
            .flat_map(|w| w.tabs.iter())
            .filter_map(|t| t.session_id.as_deref())
            .collect();
        assert_eq!(all_ids, vec!["shared", "other"]);
    }

    #[test]
    fn dead_only_sessions_produce_empty_plan_and_remaining() {
        let mut win = WindowUpgradeState::new();
        let mut t = TabUpgradeState::new(1);
        t.session_id = Some("dead".into());
        win.tabs = vec![t];
        let saved = DetachedLayout {
            format_version: DetachedLayout::FORMAT_VERSION,
            windows: vec![SavedWindowEntry {
                window_id: "w1".into(),
                state: win,
            }],
        };
        let (plan, remaining) = reconcile_restore(&saved, &[session("dead", "sh", false, 0)]);
        assert!(plan.is_empty());
        assert!(remaining.windows.is_empty());
    }

    #[test]
    fn persistence_upsert_prune_remove_and_delete_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ctermd.layout.json");

        let mut win = WindowUpgradeState::new();
        let mut t1 = TabUpgradeState::new(1);
        t1.session_id = Some("s1".into());
        let mut t2 = TabUpgradeState::new(2);
        t2.session_id = Some("s2".into());
        win.tabs = vec![t1, t2];

        upsert_window_layout_at(&path, "w1", win).unwrap();
        assert!(path.exists());
        let loaded = load_layout_at(&path);
        assert_eq!(loaded.windows.len(), 1);
        assert_eq!(loaded.windows[0].state.tabs.len(), 2);

        // Moving s1 to w2 prunes s1 from w1.
        let mut win2 = WindowUpgradeState::new();
        let mut t3 = TabUpgradeState::new(3);
        t3.session_id = Some("s1".into());
        win2.tabs = vec![t3];
        upsert_window_layout_at(&path, "w2", win2).unwrap();
        let loaded = load_layout_at(&path);
        assert_eq!(loaded.windows.len(), 2);
        assert_eq!(loaded.windows[0].state.tabs.len(), 1);
        assert_eq!(
            loaded.windows[0].state.tabs[0].session_id.as_deref(),
            Some("s2")
        );

        prune_sessions_from_layout_at(&path, &["s2".to_string()]).unwrap();
        let loaded = load_layout_at(&path);
        assert_eq!(loaded.windows.len(), 1);
        assert_eq!(loaded.windows[0].window_id, "w2");

        remove_window_layout_at(&path, "w2").unwrap();
        assert!(!path.exists());
    }
}
