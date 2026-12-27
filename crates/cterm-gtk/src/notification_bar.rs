//! Notification bar for file transfer UI
//!
//! Shows a dismissible notification when files are received via iTerm2 protocol.
//! Format: "Received file: Name.bin (1.2 MB)" [Save] [Save As...] [Discard]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cterm_ui::format_size;
use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, Label, Orientation};

/// Notification bar height in pixels
pub const NOTIFICATION_BAR_HEIGHT: i32 = 32;

/// Callback type for save actions
type SaveCallback = Rc<RefCell<Option<Box<dyn Fn(u64)>>>>;
/// Callback type for save-as actions
type SaveAsCallback = Rc<RefCell<Option<Box<dyn Fn(u64)>>>>;
/// Callback type for discard actions
type DiscardCallback = Rc<RefCell<Option<Box<dyn Fn(u64)>>>>;

/// Notification bar widget for file transfers
#[derive(Clone)]
pub struct NotificationBar {
    /// Main container widget
    container: GtkBox,
    /// Label showing file name and size
    label: Label,
    /// Save button (kept for potential future use)
    #[allow(dead_code)]
    save_button: Button,
    /// Save As button (kept for potential future use)
    #[allow(dead_code)]
    save_as_button: Button,
    /// Discard button (kept for potential future use)
    #[allow(dead_code)]
    discard_button: Button,
    /// Current file ID
    file_id: Rc<Cell<u64>>,
    /// Save callback
    on_save: SaveCallback,
    /// Save As callback
    on_save_as: SaveAsCallback,
    /// Discard callback
    on_discard: DiscardCallback,
}

impl NotificationBar {
    /// Create a new notification bar
    pub fn new() -> Self {
        // Create main container
        let container = GtkBox::new(Orientation::Horizontal, 8);
        container.set_height_request(NOTIFICATION_BAR_HEIGHT);
        container.add_css_class("notification-bar");

        // Styling is applied globally via app.rs CSS

        // Create label
        let label = Label::new(None);
        label.set_hexpand(true);
        label.set_halign(gtk4::Align::Start);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        container.append(&label);

        // Create Save button
        let save_button = Button::with_label("Save");
        container.append(&save_button);

        // Create Save As button
        let save_as_button = Button::with_label("Save As...");
        container.append(&save_as_button);

        // Create Discard button
        let discard_button = Button::with_label("Discard");
        container.append(&discard_button);

        // Initially hidden
        container.set_visible(false);

        let file_id = Rc::new(Cell::new(0u64));
        let on_save: SaveCallback = Rc::new(RefCell::new(None));
        let on_save_as: SaveAsCallback = Rc::new(RefCell::new(None));
        let on_discard: DiscardCallback = Rc::new(RefCell::new(None));

        // Connect button signals
        {
            let file_id = Rc::clone(&file_id);
            let on_save = Rc::clone(&on_save);
            save_button.connect_clicked(move |_| {
                let id = file_id.get();
                if let Some(ref cb) = *on_save.borrow() {
                    cb(id);
                }
            });
        }

        {
            let file_id = Rc::clone(&file_id);
            let on_save_as = Rc::clone(&on_save_as);
            save_as_button.connect_clicked(move |_| {
                let id = file_id.get();
                if let Some(ref cb) = *on_save_as.borrow() {
                    cb(id);
                }
            });
        }

        {
            let file_id = Rc::clone(&file_id);
            let on_discard = Rc::clone(&on_discard);
            discard_button.connect_clicked(move |_| {
                let id = file_id.get();
                if let Some(ref cb) = *on_discard.borrow() {
                    cb(id);
                }
            });
        }

        Self {
            container,
            label,
            save_button,
            save_as_button,
            discard_button,
            file_id,
            on_save,
            on_save_as,
            on_discard,
        }
    }

    /// Get the widget to add to the UI
    pub fn widget(&self) -> &GtkBox {
        &self.container
    }

    /// Show notification for a received file
    pub fn show_file(&self, id: u64, name: Option<&str>, size: usize) {
        self.file_id.set(id);

        let display_name = name.unwrap_or("unnamed file");
        let size_str = format_size(size);
        let text = format!("Received file: {} ({})", display_name, size_str);

        self.label.set_text(&text);
        self.container.set_visible(true);

        log::debug!("Showing notification for file {} (id={})", display_name, id);
    }

    /// Hide the notification bar
    pub fn hide(&self) {
        self.container.set_visible(false);
        self.file_id.set(0);
    }

    /// Check if the notification bar is visible
    #[allow(dead_code)]
    pub fn is_visible(&self) -> bool {
        self.container.is_visible()
    }

    /// Get the current file ID
    #[allow(dead_code)]
    pub fn file_id(&self) -> u64 {
        self.file_id.get()
    }

    /// Set callback for Save button
    pub fn set_on_save<F>(&self, callback: F)
    where
        F: Fn(u64) + 'static,
    {
        *self.on_save.borrow_mut() = Some(Box::new(callback));
    }

    /// Set callback for Save As button
    pub fn set_on_save_as<F>(&self, callback: F)
    where
        F: Fn(u64) + 'static,
    {
        *self.on_save_as.borrow_mut() = Some(Box::new(callback));
    }

    /// Set callback for Discard button
    pub fn set_on_discard<F>(&self, callback: F)
    where
        F: Fn(u64) + 'static,
    {
        *self.on_discard.borrow_mut() = Some(Box::new(callback));
    }
}

impl Default for NotificationBar {
    fn default() -> Self {
        Self::new()
    }
}

/// A configuration or theme load error surfaced to the user in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigNotice {
    pub path: PathBuf,
    pub message: String,
}

/// Format one notice line compactly while preserving the file path, location,
/// and error reason (dropping TOML snippet gutter lines).
pub fn format_notice_line(path: &Path, error: &str) -> String {
    let mut parts = Vec::new();
    for line in error.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('|')
            || trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
                && trimmed
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .trim_start()
                    .starts_with('|')
        {
            continue;
        }
        parts.push(trimmed);
    }
    let summary = if parts.is_empty() {
        error.trim().to_string()
    } else {
        parts.join(" — ")
    };
    format!("{}: {}", path.display(), summary)
}

/// Format a batch of config/theme notices into `(visible_summary, full_tooltip)`.
/// Returns `None` when there are no notices.
pub fn format_notices_text(notices: &[ConfigNotice]) -> Option<(String, String)> {
    if notices.is_empty() {
        return None;
    }

    let summary_lines: Vec<String> = notices
        .iter()
        .map(|n| format_notice_line(&n.path, &n.message))
        .collect();
    let visible = if summary_lines.len() == 1 {
        format!("Configuration error — {}", summary_lines[0])
    } else {
        format!(
            "Configuration errors ({}):\n{}",
            summary_lines.len(),
            summary_lines.join("\n")
        )
    };

    let full_tooltip = notices
        .iter()
        .map(|n| format!("{}: {}", n.path.display(), n.message.trim()))
        .collect::<Vec<_>>()
        .join("\n\n");

    Some((visible, full_tooltip))
}

/// Callback type for notice dismissal
type DismissCallback = Rc<RefCell<Option<Box<dyn Fn()>>>>;

/// Dismissable banner shown when `config.toml` or a custom theme fails to parse.
#[derive(Clone)]
pub struct ConfigNoticeBar {
    container: GtkBox,
    label: Label,
    on_dismiss: DismissCallback,
}

impl ConfigNoticeBar {
    /// Create a new config notice bar (initially hidden).
    pub fn new() -> Self {
        let container = GtkBox::new(Orientation::Horizontal, 8);
        container.add_css_class("config-notice-bar");

        let label = Label::new(None);
        label.set_hexpand(true);
        label.set_halign(gtk4::Align::Start);
        label.set_wrap(true);
        label.set_xalign(0.0);
        label.set_focusable(false);
        container.append(&label);

        let dismiss_button = Button::with_label("Dismiss");
        dismiss_button.set_focusable(false);
        dismiss_button.set_valign(gtk4::Align::Center);
        container.append(&dismiss_button);

        container.set_visible(false);

        let on_dismiss: DismissCallback = Rc::new(RefCell::new(None));
        {
            let container = container.clone();
            let on_dismiss = Rc::clone(&on_dismiss);
            dismiss_button.connect_clicked(move |_| {
                container.set_visible(false);
                if let Some(ref cb) = *on_dismiss.borrow() {
                    cb();
                }
            });
        }

        Self {
            container,
            label,
            on_dismiss,
        }
    }

    /// Get the underlying widget to embed in the window layout.
    pub fn widget(&self) -> &GtkBox {
        &self.container
    }

    /// Display one or more configuration/theme notices, or hide if empty.
    pub fn show_notices(&self, notices: &[ConfigNotice]) {
        if let Some((summary, tooltip)) = format_notices_text(notices) {
            self.label.set_text(&summary);
            self.label.set_tooltip_text(Some(&tooltip));
            self.container.set_visible(true);
        } else {
            self.hide();
        }
    }

    /// Hide the notice bar.
    pub fn hide(&self) {
        self.container.set_visible(false);
        self.label.set_text("");
        self.label.set_tooltip_text(None);
    }

    /// Set a callback invoked after the user dismisses the notice.
    pub fn set_on_dismiss<F>(&self, callback: F)
    where
        F: Fn() + 'static,
    {
        *self.on_dismiss.borrow_mut() = Some(Box::new(callback));
    }
}

impl Default for ConfigNoticeBar {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_notices_text_returns_none_when_empty() {
        assert_eq!(format_notices_text(&[]), None);
    }

    #[test]
    fn format_notice_line_compacts_toml_snippet_lines() {
        let error =
            "TOML parse error at line 3, column 5\n  |\n3 | bad = [\n  |       ^\nunclosed array";
        let line = format_notice_line(Path::new("/tmp/config.toml"), error);
        assert!(line.contains("/tmp/config.toml"));
        assert!(line.contains("line 3, column 5"));
        assert!(line.contains("unclosed array"));
        assert!(!line.contains("3 | bad = ["));
    }

    #[test]
    fn format_notices_text_includes_all_files_and_errors() {
        let notices = vec![
            ConfigNotice {
                path: PathBuf::from("/tmp/config.toml"),
                message: "invalid value".into(),
            },
            ConfigNotice {
                path: PathBuf::from("/tmp/themes/broken.toml"),
                message: "invalid hex color '#zzz'".into(),
            },
        ];
        let (summary, tooltip) = format_notices_text(&notices).expect("notices expected");
        assert!(summary.contains("Configuration errors (2):"));
        assert!(summary.contains("/tmp/config.toml: invalid value"));
        assert!(summary.contains("/tmp/themes/broken.toml: invalid hex color '#zzz'"));
        assert!(tooltip.contains("/tmp/config.toml: invalid value"));
        assert!(tooltip.contains("/tmp/themes/broken.toml: invalid hex color '#zzz'"));
    }

    #[test]
    fn format_notices_text_single_config_error() {
        let notices = vec![ConfigNotice {
            path: PathBuf::from("/tmp/config.toml"),
            message: "expected newline".into(),
        }];
        let (summary, _tooltip) = format_notices_text(&notices).expect("notice expected");
        assert_eq!(
            summary,
            "Configuration error — /tmp/config.toml: expected newline"
        );
    }
}
