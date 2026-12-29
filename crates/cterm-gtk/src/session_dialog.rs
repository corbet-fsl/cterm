//! Session picker dialog for attaching to daemon sessions

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, ButtonsType, Dialog, DialogFlags, Label, ListBox, ListBoxRow,
    MessageDialog, MessageType, Orientation, ResponseType, ScrolledWindow, Window,
};

/// Information about a daemon session for display
#[derive(Clone)]
pub struct SessionEntry {
    pub session_id: String,
    pub title: String,
    pub custom_title: String,
    pub cols: u32,
    pub rows: u32,
    pub child_pid: i32,
    pub attached_clients: u32,
    pub running: bool,
    pub has_foreground_process: bool,
    pub foreground_process_name: String,
}

impl SessionEntry {
    fn status_text(&self) -> &'static str {
        if !self.running {
            "Exited"
        } else if self.attached_clients > 0 {
            "Running · Attached"
        } else {
            "Running · Detached"
        }
    }

    fn display_title(&self) -> String {
        let base = if !self.custom_title.is_empty() {
            self.custom_title.as_str()
        } else if !self.title.is_empty() {
            self.title.as_str()
        } else {
            "Untitled"
        };
        if self.has_foreground_process && !self.foreground_process_name.is_empty() {
            format!("{base} ({})", self.foreground_process_name)
        } else {
            base.to_string()
        }
    }
}

/// Show the running shells dialog
///
/// Connects to the local daemon (without auto-starting it), lists available
/// sessions with an End button per row, and lets the user attach to a shell.
pub fn show_session_picker<F>(parent: &impl IsA<Window>, callback: F)
where
    F: Fn(String) + 'static,
{
    let dialog = Dialog::builder()
        .title("Running Shells")
        .transient_for(parent)
        .modal(true)
        .default_width(580)
        .default_height(380)
        .build();

    dialog.add_button("Close", ResponseType::Cancel);
    dialog.add_button("Attach", ResponseType::Ok);

    let content = dialog.content_area();
    content.set_spacing(12);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let info_label = Label::new(Some(
        "Running daemon shells — attach to open in a tab, or end a shell:",
    ));
    info_label.set_halign(Align::Start);
    content.append(&info_label);

    // Session list
    let scrolled = ScrolledWindow::builder()
        .vexpand(true)
        .min_content_height(200)
        .build();

    let list_box = ListBox::new();
    list_box.set_selection_mode(gtk4::SelectionMode::Single);
    scrolled.set_child(Some(&list_box));
    content.append(&scrolled);

    // Status label for loading/errors
    let status_label = Label::new(Some("Connecting to daemon..."));
    status_label.set_halign(Align::Start);
    content.append(&status_label);

    // Refresh button
    let refresh_btn = Button::with_label("Refresh");
    refresh_btn.set_halign(Align::End);
    content.append(&refresh_btn);

    // Store session data
    let sessions_data: Rc<RefCell<Vec<SessionEntry>>> = Rc::new(RefCell::new(Vec::new()));
    let parent_window = dialog.clone().upcast::<Window>();

    // Load sessions initially
    load_sessions(&list_box, &sessions_data, &status_label, &parent_window);

    // Refresh button handler
    {
        let list_box = list_box.clone();
        let sessions_data = Rc::clone(&sessions_data);
        let status_label = status_label.clone();
        let parent_window = parent_window.clone();
        refresh_btn.connect_clicked(move |_| {
            load_sessions(&list_box, &sessions_data, &status_label, &parent_window);
        });
    }

    // Handle response
    let sessions_data_resp = Rc::clone(&sessions_data);
    dialog.connect_response(move |dialog, response| {
        if response == ResponseType::Ok {
            if let Some(row) = list_box.selected_row() {
                let idx = row.index() as usize;
                let sessions = sessions_data_resp.borrow();
                if let Some(session) = sessions.get(idx) {
                    callback(session.session_id.clone());
                }
            }
        }
        dialog.close();
    });

    dialog.present();
}

/// Load sessions from the daemon in a background thread (never auto-starts it).
fn load_sessions(
    list_box: &ListBox,
    sessions_data: &Rc<RefCell<Vec<SessionEntry>>>,
    status_label: &Label,
    parent: &Window,
) {
    // Clear existing entries
    while let Some(child) = list_box.first_child() {
        list_box.remove(&child);
    }
    sessions_data.borrow_mut().clear();
    status_label.set_text("Checking running shells...");

    let list_box = list_box.clone();
    let sessions_data = Rc::clone(sessions_data);
    let status_label = status_label.clone();
    let parent = parent.clone();

    let (tx, rx) = std::sync::mpsc::channel::<SessionResult>();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();

        let result = match rt {
            Ok(rt) => rt.block_on(async {
                let socket_path = cterm_client::default_socket_path();
                let conn =
                    cterm_client::DaemonConnection::connect_unix(&socket_path, false).await?;
                let sessions = conn.list_sessions().await?;
                let entries: Vec<SessionEntry> = sessions
                    .into_iter()
                    .map(|s| SessionEntry {
                        session_id: s.session_id,
                        title: s.title,
                        custom_title: s.custom_title,
                        cols: s.cols,
                        rows: s.rows,
                        child_pid: s.child_pid,
                        attached_clients: s.attached_clients,
                        running: s.running,
                        has_foreground_process: s.has_foreground_process,
                        foreground_process_name: s.foreground_process_name,
                    })
                    .collect();
                Ok(entries)
            }),
            Err(e) => Err(cterm_client::ClientError::Connection(e.to_string())),
        };

        let _ = tx.send(result);
    });

    glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
        match rx.try_recv() {
            Ok(result) => {
                match result {
                    Ok(entries) => {
                        if entries.is_empty() {
                            status_label.set_text("No running shells.");
                        } else {
                            status_label.set_text(&format!("{} shell(s) found", entries.len()));
                            for entry in &entries {
                                let row = create_session_row(
                                    entry,
                                    &list_box,
                                    &sessions_data,
                                    &status_label,
                                    &parent,
                                );
                                list_box.append(&row);
                            }
                            if let Some(first_row) = list_box.row_at_index(0) {
                                list_box.select_row(Some(&first_row));
                            }
                        }
                        *sessions_data.borrow_mut() = entries;
                    }
                    Err(_) => {
                        status_label.set_text("No running shells (daemon is not running).");
                    }
                }
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
        }
    });
}

type SessionResult = std::result::Result<Vec<SessionEntry>, cterm_client::ClientError>;

/// Destroy a session in the background, prune it from saved layout, and reload.
fn end_session_and_refresh(
    session_id: String,
    list_box: &ListBox,
    sessions_data: &Rc<RefCell<Vec<SessionEntry>>>,
    status_label: &Label,
    parent: &Window,
) {
    status_label.set_text("Ending shell...");
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), cterm_client::ClientError>>();
    let sid_bg = session_id.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let result = match rt {
            Ok(rt) => rt.block_on(async {
                let socket_path = cterm_client::default_socket_path();
                let conn =
                    cterm_client::DaemonConnection::connect_unix(&socket_path, false).await?;
                conn.destroy_session(&sid_bg).await?;
                Ok(())
            }),
            Err(e) => Err(cterm_client::ClientError::Connection(e.to_string())),
        };
        if result.is_ok() {
            cterm_app::session_layout::prune_sessions_from_layout(&[session_id]);
        }
        let _ = tx.send(result);
    });

    let list_box = list_box.clone();
    let sessions_data = Rc::clone(sessions_data);
    let status_label = status_label.clone();
    let parent = parent.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
        match rx.try_recv() {
            Ok(Ok(())) => {
                load_sessions(&list_box, &sessions_data, &status_label, &parent);
                glib::ControlFlow::Break
            }
            Ok(Err(e)) => {
                status_label.set_text(&format!("Failed to end shell: {e}"));
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
        }
    });
}

/// Create a list row for a session entry with an End button.
fn create_session_row(
    session: &SessionEntry,
    list_box: &ListBox,
    sessions_data: &Rc<RefCell<Vec<SessionEntry>>>,
    status_label: &Label,
    parent: &Window,
) -> ListBoxRow {
    let row = ListBoxRow::new();

    let hbox = GtkBox::new(Orientation::Horizontal, 12);
    hbox.set_margin_top(6);
    hbox.set_margin_bottom(6);
    hbox.set_margin_start(8);
    hbox.set_margin_end(8);

    // Title and details
    let details_box = GtkBox::new(Orientation::Vertical, 2);
    details_box.set_hexpand(true);

    let title_label = Label::new(Some(&session.display_title()));
    title_label.set_halign(Align::Start);
    title_label.add_css_class("heading");
    details_box.append(&title_label);

    let pid_text = if session.child_pid > 0 {
        format!("pid {}", session.child_pid)
    } else {
        "pid -".to_string()
    };
    let info = format!(
        "{} · {}x{} · {} · {}",
        session.status_text(),
        session.cols,
        session.rows,
        pid_text,
        &session.session_id[..8.min(session.session_id.len())]
    );
    let info_label = Label::new(Some(&info));
    info_label.set_halign(Align::Start);
    info_label.add_css_class("dim-label");
    details_box.append(&info_label);

    hbox.append(&details_box);

    let end_btn = Button::with_label("End");
    end_btn.set_valign(Align::Center);
    end_btn.add_css_class("destructive-action");
    let sid = session.session_id.clone();
    let title = session.display_title();
    let has_fg = session.has_foreground_process;
    let fg_name = session.foreground_process_name.clone();
    let list_box_c = list_box.clone();
    let sessions_data_c = Rc::clone(sessions_data);
    let status_label_c = status_label.clone();
    let parent_c = parent.clone();
    end_btn.connect_clicked(move |_| {
        if has_fg {
            let sid = sid.clone();
            let list_box = list_box_c.clone();
            let sessions_data = Rc::clone(&sessions_data_c);
            let status_label = status_label_c.clone();
            let parent = parent_c.clone();
            let proc_name = if fg_name.is_empty() {
                "a process".to_string()
            } else {
                fg_name.clone()
            };
            crate::dialogs::show_close_confirmation_dialog(
                &parent_c,
                vec![(title.clone(), proc_name)],
                move |confirmed| {
                    if confirmed {
                        end_session_and_refresh(
                            sid.clone(),
                            &list_box,
                            &sessions_data,
                            &status_label,
                            &parent,
                        );
                    }
                },
            );
        } else {
            end_session_and_refresh(
                sid.clone(),
                &list_box_c,
                &sessions_data_c,
                &status_label_c,
                &parent_c,
            );
        }
    });
    hbox.append(&end_btn);

    row.set_child(Some(&hbox));
    row
}

/// Show the SSH connection dialog.
///
/// Prompts the user for a hostname (user@host), connects via SSH, attaches to
/// all existing sessions on the remote daemon, and creates one new session.
/// The callback receives a list of reconnected sessions (existing + new).
pub fn show_ssh_dialog<F>(
    parent: &impl IsA<Window>,
    cursor: cterm_client::CursorDefaults,
    callback: F,
) where
    F: Fn(Vec<cterm_app::daemon_reconnect::ReconnectedSession>) + 'static,
{
    let callback = Rc::new(callback);
    let dialog = Dialog::builder()
        .title("SSH Remote Terminal")
        .transient_for(parent)
        .modal(true)
        .default_width(400)
        .default_height(150)
        .build();

    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Connect", ResponseType::Ok);

    let content = dialog.content_area();
    content.set_spacing(12);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let label = Label::new(Some(
        "Host (e.g. user@hostname:port). Chain jump hosts with '>': bastion:2222>10.0.0.5",
    ));
    label.set_halign(Align::Start);
    content.append(&label);

    // Editable combo populated with previous connection strings (most recent
    // first), mirroring the macOS NSComboBox. The inner entry gets an inline
    // completion so typing a known host autofills the rest.
    let history = cterm_app::ssh_history::load();
    let combo = gtk4::ComboBoxText::with_entry();
    for hist in &history {
        combo.append_text(hist);
    }
    combo.set_hexpand(true);
    content.append(&combo);

    let entry = combo
        .child()
        .and_then(|c| c.downcast::<gtk4::Entry>().ok())
        .expect("ComboBoxText::with_entry always has an Entry child");
    entry.set_placeholder_text(Some("user@hostname:port or hostA>hostB"));
    entry.set_activates_default(true);

    // Inline autocompletion from the same history list.
    let completion = gtk4::EntryCompletion::new();
    let store = gtk4::ListStore::new(&[glib::types::Type::STRING]);
    for hist in &history {
        store.set(&store.append(), &[(0, hist)]);
    }
    completion.set_model(Some(&store));
    completion.set_text_column(0);
    completion.set_inline_completion(true);
    completion.set_popup_completion(true);
    entry.set_completion(Some(&completion));

    // Pre-fill with the most recent entry.
    if let Some(last) = history.first() {
        entry.set_text(last);
        entry.select_region(0, -1);
    }

    let status_label = Label::new(None);
    status_label.set_halign(Align::Start);
    content.append(&status_label);

    dialog.set_default_response(ResponseType::Ok);

    dialog.connect_response(move |dialog, response| {
        if response != ResponseType::Ok {
            dialog.close();
            return;
        }

        let host = entry.text().to_string();
        if host.is_empty() {
            status_label.set_text("Please enter a hostname.");
            return;
        }

        cterm_app::ssh_history::add(&host);

        // Close immediately — matches macOS, where the prompt dismisses as
        // soon as Connect is clicked and the connection proceeds in the
        // background (auth prompts appear as their own dialogs).
        dialog.close();

        let (tx, rx) = std::sync::mpsc::channel::<SshConnectResult>();
        let host_bg = host.clone();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();

            let result = match rt {
                Ok(rt) => rt.block_on(async {
                    let (conn, _tunnel) = cterm_client::DaemonConnection::connect_ssh_with_prompts(
                        &host_bg,
                        true,
                        crate::ssh_prompt::interactive_prompts(),
                    )
                    .await?;

                    // Attach to all existing running sessions
                    let mut sessions =
                        cterm_app::daemon_reconnect::reconnect_all_sessions_on(&conn).await?;

                    // If no sessions exist, create one
                    if sessions.is_empty() {
                        let handle = conn
                            .create_session(cterm_client::CreateSessionOpts {
                                cols: 80,
                                rows: 24,
                                cursor,
                                ..Default::default()
                            })
                            .await?;
                        sessions.push(cterm_app::daemon_reconnect::ReconnectedSession {
                            handle,
                            title: String::new(),
                            custom_title: String::new(),
                            tab_color: String::new(),
                            template_name: String::new(),
                            screen: None,
                        });
                    }

                    Ok(sessions)
                }),
                Err(e) => Err(cterm_client::ClientError::Connection(e.to_string())),
            };

            let _ = tx.send(result);
        });

        let callback = Rc::clone(&callback);
        let host_err = host.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
            match rx.try_recv() {
                Ok(result) => {
                    match result {
                        Ok(sessions) => callback(sessions),
                        Err(e) => {
                            log::error!("Failed to connect via SSH: {}", e);
                            let err_dialog = MessageDialog::new(
                                None::<&Window>,
                                DialogFlags::MODAL,
                                MessageType::Error,
                                ButtonsType::Ok,
                                format!("Failed to connect to {}: {}", host_err, e),
                            );
                            err_dialog.connect_response(|d, _| d.close());
                            err_dialog.present();
                        }
                    }
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    });

    dialog.present();
}

type SshConnectResult = std::result::Result<
    Vec<cterm_app::daemon_reconnect::ReconnectedSession>,
    cterm_client::ClientError,
>;
