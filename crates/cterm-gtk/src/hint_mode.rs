//! Keyboard hints on GTK: the per-pane mode, its overlay and the hand-over to
//! the desktop opener. Matching, labels and the check of what may be opened
//! are in `cterm_core::hints`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::rc::Rc;

use cterm_core::color::Rgb;
use cterm_core::hints::{
    collect_visible_hints, open_target, HintAction, HintKey, HintKind, HintMatch, HintSession,
    HintStep, OpenTarget,
};
use cterm_core::Screen;
use gtk4::prelude::*;
use gtk4::{cairo, gdk, pango};

use crate::terminal_widget::CellDimensions;

const KINDS: &[HintKind] = &[HintKind::Url, HintKind::FilePath];

const LABEL_BACKGROUND: (f64, f64, f64) = (1.0, 0.83, 0.25);
const LABEL_TEXT: (f64, f64, f64) = (0.0, 0.0, 0.0);
const TYPED_TEXT: (f64, f64, f64) = (0.55, 0.42, 0.1);

#[derive(Default)]
struct State {
    session: Option<HintSession>,
    /// Hardware keys that hint mode took and that are still down. Their
    /// autorepeat must not reach the program after the mode has ended.
    held: HashSet<u32>,
    input_method: Option<gtk4::IMMulticontext>,
}

/// Hint mode of one terminal pane, shared by its input and draw closures.
#[derive(Clone, Default)]
pub(crate) struct HintMode(Rc<RefCell<State>>);

impl HintMode {
    pub(crate) fn set_input_method(&self, input_method: gtk4::IMMulticontext) {
        self.0.borrow_mut().input_method = Some(input_method);
    }

    pub(crate) fn is_active(&self) -> bool {
        self.0.borrow().session.is_some()
    }

    pub(crate) fn session(&self) -> Option<HintSession> {
        self.0.borrow().session.clone()
    }

    /// Enter the mode over what `screen` shows. The action that is already on
    /// is switched off instead. Stays off when nothing matches.
    pub(crate) fn start(&self, screen: &Screen, action: HintAction) {
        let on = self.0.borrow().session.as_ref().map(HintSession::action);
        let session = if on == Some(action) {
            None
        } else {
            HintSession::new(collect_visible_hints(screen, KINDS), action)
        };
        self.0.borrow_mut().session = session;
    }

    /// Drop what the input method was composing. Its callbacks look at this
    /// state, so nothing may be borrowed here.
    pub(crate) fn reset_input_method(&self) {
        let input_method = self.0.borrow().input_method.clone();
        if let Some(input_method) = input_method {
            input_method.reset();
        }
    }

    pub(crate) fn cancel(&self) {
        self.0.borrow_mut().session = None;
    }

    /// Leave the mode and forget held keys, whose release may never arrive
    /// once focus is gone.
    pub(crate) fn reset(&self) {
        let mut state = self.0.borrow_mut();
        state.session = None;
        state.held.clear();
    }

    pub(crate) fn hold(&self, keycode: u32) {
        self.0.borrow_mut().held.insert(keycode);
    }

    pub(crate) fn is_held(&self, keycode: u32) -> bool {
        self.0.borrow().held.contains(&keycode)
    }

    pub(crate) fn release(&self, keycode: u32) {
        self.0.borrow_mut().held.remove(&keycode);
    }

    /// Apply a key press to the running session. The mode is over when the
    /// step is not [`HintStep::Pending`].
    pub(crate) fn press(&self, key: HintKey, action_override: Option<HintAction>) -> HintStep {
        let mut state = self.0.borrow_mut();
        let Some(session) = state.session.as_mut() else {
            return HintStep::Cancel;
        };
        let step = session.press(key, action_override);
        if step != HintStep::Pending {
            state.session = None;
        }
        step
    }
}

/// Keys that only change what another key means.
pub(crate) fn is_modifier_key(keyval: gdk::Key) -> bool {
    use gdk::Key;
    matches!(
        keyval,
        Key::Shift_L
            | Key::Shift_R
            | Key::Shift_Lock
            | Key::Caps_Lock
            | Key::Num_Lock
            | Key::Control_L
            | Key::Control_R
            | Key::Alt_L
            | Key::Alt_R
            | Key::Meta_L
            | Key::Meta_R
            | Key::Super_L
            | Key::Super_R
            | Key::Hyper_L
            | Key::Hyper_R
            | Key::ISO_Level3_Shift
            | Key::ISO_Level5_Shift
            | Key::ISO_Next_Group
            | Key::Mode_switch
    )
}

/// What a key press means in hint mode; `None` for a bare modifier.
/// Shift asks to copy and Ctrl asks to paste in any mode.
pub(crate) fn hint_key(
    keyval: gdk::Key,
    state: gdk::ModifierType,
) -> Option<(HintKey, Option<HintAction>)> {
    use gdk::ModifierType as M;
    if is_modifier_key(keyval) {
        return None;
    }
    if state.intersects(M::ALT_MASK | M::SUPER_MASK | M::META_MASK | M::HYPER_MASK) {
        return Some((HintKey::Other, None));
    }
    let shift = state.contains(M::SHIFT_MASK)
        || (!state.contains(M::LOCK_MASK) && keyval.to_unicode().is_some_and(char::is_uppercase));
    let ctrl = state.contains(M::CONTROL_MASK);
    if shift && ctrl {
        return Some((HintKey::Other, None));
    }
    let action_override = if shift {
        Some(HintAction::Copy)
    } else if ctrl {
        Some(HintAction::Paste)
    } else {
        None
    };
    let key = match keyval {
        gdk::Key::BackSpace => HintKey::Backspace,
        _ => keyval
            .to_unicode()
            .filter(char::is_ascii_alphabetic)
            .map_or(HintKey::Other, HintKey::Char),
    };
    Some((key, action_override))
}

/// The hints on screen now. Output may have moved or changed text since the
/// mode was entered; a label is only good while its text is where it was.
pub(crate) fn shown_hints(screen: &Screen) -> Vec<HintMatch> {
    collect_visible_hints(screen, KINDS)
}

/// Draw the labels of the running session over their matches.
pub(crate) fn draw_overlay(
    cr: &cairo::Context,
    layout: &pango::Layout,
    screen: &Screen,
    session: &HintSession,
    cell: CellDimensions,
    underline: Rgb,
) {
    let shown = shown_hints(screen);
    let top = screen.visible_row_to_absolute_line(0);
    let (columns, rows) = (screen.width(), screen.height());
    if columns == 0 || rows == 0 {
        return;
    }
    for hint in session.candidates().filter(|hint| hint.is_among(&shown)) {
        let Some(row) = hint.line.checked_sub(top) else {
            continue;
        };

        let (r, g, b) = underline.to_f64();
        cr.set_source_rgb(r, g, b);
        for offset in hint.col..hint.col + hint.len {
            let cell_row = row + offset / columns;
            if cell_row < rows {
                cr.rectangle(
                    (offset % columns) as f64 * cell.width,
                    (cell_row + 1) as f64 * cell.height - 2.0,
                    cell.width,
                    2.0,
                );
            }
        }
        cr.fill().ok();

        let width = hint.label.len();
        let x = hint.col.min(columns.saturating_sub(width)) as f64 * cell.width;
        let y = row as f64 * cell.height;
        let (r, g, b) = LABEL_BACKGROUND;
        cr.set_source_rgb(r, g, b);
        cr.rectangle(x, y, width as f64 * cell.width, cell.height);
        cr.fill().ok();

        for (index, letter) in hint.label.chars().enumerate() {
            let (r, g, b) = if index < session.typed().len() {
                TYPED_TEXT
            } else {
                LABEL_TEXT
            };
            cr.set_source_rgb(r, g, b);
            layout.set_text(letter.encode_utf8(&mut [0; 4]));
            cr.move_to(x + index as f64 * cell.width, y);
            pangocairo::functions::show_layout(cr, layout);
        }
    }
}

/// Open a chosen hint, if it is something that may be opened.
pub(crate) fn open_hint(hint: &HintMatch) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let result = match open_target(hint.kind, &hint.text, home.as_deref()) {
        Ok(OpenTarget::Url(url)) => launch(OsStr::new(&url)),
        Ok(OpenTarget::Path(path)) => launch(path.as_os_str()),
        Ok(OpenTarget::Folder(folder)) => {
            log::warn!("Not handing this type of file to the opener, showing its folder");
            launch(folder.as_os_str())
        }
        Err(refusal) => {
            log::warn!("Not opening the hint: {refusal}");
            return;
        }
    };
    if let Err(error) = result {
        log::error!("Failed to start the opener: {error}");
    }
}

/// Start the desktop opener with the target as its single argument.
#[cfg(not(windows))]
fn launch(target: &OsStr) -> std::io::Result<()> {
    open::that_detached(target)
}

/// `open` goes through `cmd.exe` here, which would read the target as part of
/// a command line.
#[cfg(windows)]
fn launch(target: &OsStr) -> std::io::Result<()> {
    std::process::Command::new("rundll32")
        .arg("url.dll,FileProtocolHandler")
        .arg(target)
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_type_labels_and_everything_else_leaves() {
        let none = gdk::ModifierType::empty();
        let shift = gdk::ModifierType::SHIFT_MASK;
        let lock = gdk::ModifierType::LOCK_MASK;
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let alt = gdk::ModifierType::ALT_MASK;
        assert_eq!(
            hint_key(gdk::Key::a, none),
            Some((HintKey::Char('a'), None))
        );
        assert_eq!(
            hint_key(gdk::Key::A, shift),
            Some((HintKey::Char('A'), Some(HintAction::Copy)))
        );
        assert_eq!(
            hint_key(gdk::Key::A, none),
            Some((HintKey::Char('A'), Some(HintAction::Copy)))
        );
        assert_eq!(
            hint_key(gdk::Key::A, lock),
            Some((HintKey::Char('A'), None))
        );
        assert_eq!(
            hint_key(gdk::Key::a, ctrl),
            Some((HintKey::Char('a'), Some(HintAction::Paste)))
        );
        assert_eq!(
            hint_key(gdk::Key::A, ctrl | lock),
            Some((HintKey::Char('A'), Some(HintAction::Paste)))
        );
        assert_eq!(
            hint_key(gdk::Key::A, ctrl | shift),
            Some((HintKey::Other, None))
        );
        assert_eq!(hint_key(gdk::Key::a, alt), Some((HintKey::Other, None)));
        assert_eq!(
            hint_key(gdk::Key::BackSpace, none),
            Some((HintKey::Backspace, None))
        );
        assert_eq!(
            hint_key(gdk::Key::BackSpace, shift),
            Some((HintKey::Backspace, Some(HintAction::Copy)))
        );
        assert_eq!(
            hint_key(gdk::Key::BackSpace, ctrl),
            Some((HintKey::Backspace, Some(HintAction::Paste)))
        );
        for key in [gdk::Key::Escape, gdk::Key::Return, gdk::Key::_1] {
            assert_eq!(hint_key(key, none), Some((HintKey::Other, None)));
        }
        assert_eq!(hint_key(gdk::Key::Shift_L, none), None);
        assert_eq!(hint_key(gdk::Key::Control_R, ctrl), None);
        assert_eq!(hint_key(gdk::Key::Alt_L, alt), None);
    }
}
