//! Windowless `cterm sessions` / `ctermd sessions` management command.
//!
//! Lists or ends running daemon sessions over the daemon's local socket/pipe
//! without opening a window, usable over SSH or from scripts. Never auto-starts
//! `ctermd`.

use anyhow::{Context, Result};
use serde::Serialize;

use crate::cli::{SessionsAction, SessionsCommand};
use cterm_proto::proto::SessionInfo;

/// JSON representation emitted by `sessions list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionJson {
    pub session_id: String,
    pub pid: i32,
    pub cols: u32,
    pub rows: u32,
    pub running: bool,
    pub attached_clients: u32,
    pub state: &'static str,
    pub title: String,
    pub custom_title: String,
    pub foreground_process: String,
}

impl From<&SessionInfo> for SessionJson {
    fn from(info: &SessionInfo) -> Self {
        Self {
            session_id: info.session_id.clone(),
            pid: info.child_pid,
            cols: info.cols,
            rows: info.rows,
            running: info.running,
            attached_clients: info.attached_clients,
            state: session_state_label(info),
            title: info.title.clone(),
            custom_title: info.custom_title.clone(),
            foreground_process: if info.has_foreground_process {
                info.foreground_process_name.clone()
            } else {
                String::new()
            },
        }
    }
}

/// Human-readable attachment/liveness label for a daemon session.
pub fn session_state_label(info: &SessionInfo) -> &'static str {
    if !info.running {
        "exited"
    } else if info.attached_clients > 0 {
        "attached"
    } else {
        "detached"
    }
}

/// Display title preferring user custom title, then shell/OSC title, then
/// `"Untitled"`, appending the active foreground program when known.
pub fn session_display_title(info: &SessionInfo) -> String {
    let base = if !info.custom_title.is_empty() {
        info.custom_title.as_str()
    } else if !info.title.is_empty() {
        info.title.as_str()
    } else {
        "Untitled"
    };
    if info.has_foreground_process && !info.foreground_process_name.is_empty() {
        format!("{base} ({})", info.foreground_process_name)
    } else {
        base.to_string()
    }
}

/// Resolve a full session ID or unique prefix against `sessions`.
pub fn resolve_session_id(
    sessions: &[SessionInfo],
    query: &str,
) -> std::result::Result<String, String> {
    if let Some(exact) = sessions.iter().find(|s| s.session_id == query) {
        return Ok(exact.session_id.clone());
    }
    let matches: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|s| s.session_id.starts_with(query))
        .collect();
    match matches.as_slice() {
        [] => Err(format!("no session matching '{query}'")),
        [only] => Ok(only.session_id.clone()),
        many => {
            let ids: Vec<&str> = many
                .iter()
                .map(|s| {
                    let end = s.session_id.len().min(12);
                    &s.session_id[..end]
                })
                .collect();
            Err(format!(
                "ambiguous session prefix '{query}' matches: {}",
                ids.join(", ")
            ))
        }
    }
}

/// Format sessions as a plain-text aligned table.
pub fn format_sessions_table(sessions: &[SessionInfo]) -> String {
    if sessions.is_empty() {
        return "No running sessions.".to_string();
    }
    let mut lines = Vec::with_capacity(sessions.len() + 1);
    lines.push(format!(
        "{:<10} {:>7} {:<9} {:<9} {}",
        "ID", "PID", "SIZE", "STATE", "TITLE"
    ));
    for info in sessions {
        let short_id = &info.session_id[..info.session_id.len().min(8)];
        let pid = if info.child_pid > 0 {
            info.child_pid.to_string()
        } else {
            "-".to_string()
        };
        let size = format!("{}x{}", info.cols, info.rows);
        let state = session_state_label(info);
        let title = session_display_title(info);
        lines.push(format!(
            "{short_id:<10} {pid:>7} {size:<9} {state:<9} {title}"
        ));
    }
    lines.join("\n")
}

/// Run a `sessions` command against the local or explicitly specified daemon.
pub fn run(command: &SessionsCommand) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start sessions-command runtime")?;
    runtime.block_on(run_async(command))
}

async fn run_async(command: &SessionsCommand) -> Result<()> {
    let default_socket = cterm_client::default_socket_path();
    let is_default_socket = command.socket.is_none();
    let socket_path = command.socket.as_deref().unwrap_or(&default_socket);

    let action = command
        .action
        .as_ref()
        .unwrap_or(&SessionsAction::List { json: false });

    let conn = match cterm_client::DaemonConnection::connect_unix(socket_path, false).await {
        Ok(conn) => conn,
        Err(error @ cterm_client::ClientError::PermissionDenied(_)) => {
            return Err(error.into());
        }
        Err(error) => match action {
            SessionsAction::List { json: true } => {
                println!("[]");
                return Ok(());
            }
            SessionsAction::List { json: false } => {
                println!("No running sessions (daemon is not running).");
                return Ok(());
            }
            SessionsAction::End { all: true, .. } => {
                println!("No running sessions (daemon is not running).");
                return Ok(());
            }
            SessionsAction::End {
                session_id: Some(id),
                ..
            } => {
                anyhow::bail!("daemon is not running (session '{id}' not found): {error}");
            }
            SessionsAction::End {
                session_id: None,
                all: false,
                ..
            } => {
                anyhow::bail!("specify a session id or --all");
            }
        },
    };

    match action {
        SessionsAction::List { json } => {
            let sessions = conn.list_sessions().await?;
            if *json {
                let items: Vec<SessionJson> = sessions.iter().map(SessionJson::from).collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&items).context("failed to serialize sessions")?
                );
            } else {
                println!("{}", format_sessions_table(&sessions));
            }
        }
        SessionsAction::End {
            session_id,
            all,
            signal,
        } => {
            let sessions = conn.list_sessions().await?;
            let targets: Vec<String> = if *all {
                sessions.into_iter().map(|s| s.session_id).collect()
            } else {
                let query = session_id
                    .as_deref()
                    .context("specify a session id or --all")?;
                let id = resolve_session_id(&sessions, query).map_err(anyhow::Error::msg)?;
                vec![id]
            };

            if targets.is_empty() {
                println!("No running sessions.");
                return Ok(());
            }

            let mut ended = Vec::with_capacity(targets.len());
            for id in &targets {
                conn.destroy_session_with_signal(id, *signal).await?;
                ended.push(id.clone());
                println!("Ended session {}", &id[..id.len().min(8)]);
            }

            if is_default_socket {
                crate::session_layout::prune_sessions_from_layout(&ended);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, title: &str, custom: &str, running: bool, attached: u32) -> SessionInfo {
        SessionInfo {
            session_id: id.to_string(),
            cols: 80,
            rows: 24,
            title: title.to_string(),
            running,
            child_pid: 4242,
            attached_clients: attached,
            custom_title: custom.to_string(),
            tab_color: String::new(),
            template_name: String::new(),
            has_foreground_process: false,
            foreground_process_name: String::new(),
            alerted: false,
        }
    }

    #[test]
    fn resolve_session_id_handles_exact_prefix_missing_and_ambiguous() {
        let sessions = vec![
            sample("abcdef11-0000-0000-0000-000000000001", "a", "", true, 0),
            sample("abcdef22-0000-0000-0000-000000000002", "b", "", true, 1),
            sample("12345678-0000-0000-0000-000000000003", "c", "", true, 0),
        ];

        assert_eq!(
            resolve_session_id(&sessions, "12345678-0000-0000-0000-000000000003").unwrap(),
            "12345678-0000-0000-0000-000000000003"
        );
        assert_eq!(
            resolve_session_id(&sessions, "abcdef1").unwrap(),
            "abcdef11-0000-0000-0000-000000000001"
        );
        assert!(resolve_session_id(&sessions, "nope")
            .unwrap_err()
            .contains("no session"));
        assert!(resolve_session_id(&sessions, "abcdef")
            .unwrap_err()
            .contains("ambiguous"));
    }

    #[test]
    fn state_label_and_display_title_reflect_session_info() {
        let mut s = sample("11111111", "bash", "", true, 0);
        assert_eq!(session_state_label(&s), "detached");
        assert_eq!(session_display_title(&s), "bash");

        s.attached_clients = 2;
        s.custom_title = "Build".into();
        s.has_foreground_process = true;
        s.foreground_process_name = "cargo".into();
        assert_eq!(session_state_label(&s), "attached");
        assert_eq!(session_display_title(&s), "Build (cargo)");

        s.running = false;
        assert_eq!(session_state_label(&s), "exited");
    }

    #[test]
    fn format_sessions_table_outputs_header_and_rows() {
        assert_eq!(format_sessions_table(&[]), "No running sessions.");
        let table = format_sessions_table(&[
            sample("abcdef11-9999", "bash", "Work", true, 1),
            sample("12345678-9999", "", "", true, 0),
        ]);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].contains("ID") && lines[0].contains("STATE") && lines[0].contains("TITLE")
        );
        assert!(
            lines[1].contains("abcdef11")
                && lines[1].contains("attached")
                && lines[1].contains("Work")
        );
        assert!(
            lines[2].contains("12345678")
                && lines[2].contains("detached")
                && lines[2].contains("Untitled")
        );
    }

    #[cfg(unix)]
    #[test]
    fn sessions_cli_does_not_mask_permission_denied_for_list_or_end_all() {
        let dir = tempfile::tempdir().unwrap();
        let real_sock = dir.path().join("real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real_sock).unwrap();
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&real_sock, &link).unwrap();

        let list_cmd = SessionsCommand {
            socket: Some(link.clone()),
            action: Some(SessionsAction::List { json: true }),
        };
        assert!(
            run(&list_cmd).is_err(),
            "list must fail on symlink socket instead of printing []"
        );

        let end_all_cmd = SessionsCommand {
            socket: Some(link),
            action: Some(SessionsAction::End {
                session_id: None,
                all: true,
                signal: None,
            }),
        };
        assert!(
            run(&end_all_cmd).is_err(),
            "end --all must fail on symlink socket instead of succeeding"
        );
    }
}
