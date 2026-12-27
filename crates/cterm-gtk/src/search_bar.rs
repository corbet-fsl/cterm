//! Non-modal search bar floating over one terminal pane.
//!
//! Every [`crate::terminal_widget::TerminalWidget`] owns one bar, so splits and
//! tabs each keep their own query, options and highlights.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{
    gdk, glib, Align, Box as GtkBox, Button, DrawingArea, Entry, EventControllerKey, Label,
    Orientation, Overlay, PropagationPhase, ToggleButton,
};
use parking_lot::Mutex;

use cterm_core::term::Terminal;
use cterm_core::{Screen, SearchResult};

use crate::terminal_widget::CellDimensions;

/// Style class of the bar; also how the window recognizes focus inside it.
const SEARCH_BAR_CLASS: &str = "search-bar";

/// Gap between the bar and the pane edges, in pixels.
const BAR_MARGIN: i32 = 6;

/// Which match a search run should make active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// The newest match at or above the anchor line: used while typing.
    Anchor,
    Next,
    Previous,
}

/// Index of the match to activate. `matches` are ordered by line and column,
/// `current` is the position of the match that was active before this run and
/// `anchor` the line the search started from.
fn select_match(
    matches: &[SearchResult],
    current: Option<(usize, usize)>,
    anchor: usize,
    pick: Pick,
) -> Option<usize> {
    let last = matches.len().checked_sub(1)?;
    let position = |found: &SearchResult| (found.line, found.col);
    Some(match (pick, current) {
        (Pick::Next, Some(current)) => {
            let after = matches.partition_point(|found| position(found) <= current);
            if after > last {
                0
            } else {
                after
            }
        }
        (Pick::Previous, Some(current)) => matches
            .partition_point(|found| position(found) < current)
            .checked_sub(1)
            .unwrap_or(last),
        _ => matches
            .partition_point(|found| found.line <= anchor)
            .saturating_sub(1),
    })
}

/// Text of the "n of m" label.
fn counter_text(query: &str, valid: bool, active: Option<usize>, total: usize) -> String {
    if query.is_empty() {
        String::new()
    } else if !valid {
        "Invalid regex".to_string()
    } else {
        match active {
            Some(active) if total > 0 => format!("{} of {total}", active + 1),
            _ => "No matches".to_string(),
        }
    }
}

/// Scroll offset which shows `line`. The offset is kept while the line is
/// already visible below the `covered` top rows, otherwise the line is
/// centered as far as the buffer allows.
fn reveal_offset(
    line: usize,
    scrollback_len: usize,
    rows: usize,
    offset: usize,
    covered: usize,
) -> usize {
    let first = scrollback_len.saturating_sub(offset);
    if line >= first.saturating_add(covered) && line < first.saturating_add(rows) {
        offset
    } else {
        scrollback_len.saturating_sub(line.saturating_sub(rows / 2))
    }
}

/// Rows covered by the floating bar, clamped to half the viewport.
fn covered_rows(bar_height: i32, cell_height: f64, rows: usize) -> usize {
    if bar_height <= 0 || !cell_height.is_finite() || cell_height <= 0.0 {
        return 0;
    }
    ((f64::from(bar_height) / cell_height).ceil() as usize).min(rows / 2)
}

struct Inner {
    overlay: Overlay,
    bar: GtkBox,
    entry: Entry,
    case_toggle: ToggleButton,
    regex_toggle: ToggleButton,
    counter: Label,
    terminal: Arc<Mutex<Terminal>>,
    drawing_area: DrawingArea,
    cell_dims: Rc<RefCell<CellDimensions>>,
    /// Buffer line the search-as-you-type starts from.
    anchor: Cell<usize>,
}

/// Handle to the search bar of one pane.
pub(crate) struct SearchBar {
    inner: Rc<Inner>,
}

impl SearchBar {
    /// Wrap `drawing_area` in an overlay which carries the (hidden) bar.
    pub(crate) fn new(
        drawing_area: &DrawingArea,
        terminal: Arc<Mutex<Terminal>>,
        cell_dims: Rc<RefCell<CellDimensions>>,
    ) -> Self {
        let bar = GtkBox::new(Orientation::Horizontal, 4);
        bar.add_css_class(SEARCH_BAR_CLASS);
        bar.set_halign(Align::End);
        bar.set_valign(Align::Start);
        bar.set_margin_top(BAR_MARGIN);
        bar.set_margin_bottom(BAR_MARGIN);
        bar.set_margin_start(BAR_MARGIN);
        bar.set_margin_end(BAR_MARGIN);
        bar.set_visible(false);

        let entry = Entry::builder()
            .placeholder_text("Find")
            .width_chars(12)
            .build();
        let counter = Label::new(None);
        counter.set_width_chars(10);

        let case_toggle = ToggleButton::with_label("Aa");
        case_toggle.set_tooltip_text(Some("Case sensitive"));
        let regex_toggle = ToggleButton::with_label(".*");
        regex_toggle.set_tooltip_text(Some("Regular expression"));
        let previous = Button::with_label("↑");
        previous.set_tooltip_text(Some("Previous match (Shift+Enter)"));
        let next = Button::with_label("↓");
        next.set_tooltip_text(Some("Next match (Enter)"));
        let close = Button::with_label("×");
        close.set_tooltip_text(Some("Close (Escape)"));

        bar.append(&entry);
        bar.append(&counter);
        bar.append(&case_toggle);
        bar.append(&regex_toggle);
        bar.append(&previous);
        bar.append(&next);
        bar.append(&close);
        // Clicking a button must leave the caret in the entry.
        for button in [
            case_toggle.upcast_ref::<gtk4::Widget>(),
            regex_toggle.upcast_ref(),
            previous.upcast_ref(),
            next.upcast_ref(),
            close.upcast_ref(),
        ] {
            button.set_focus_on_click(false);
        }

        let overlay = Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.set_child(Some(drawing_area));
        overlay.add_overlay(&bar);
        overlay.set_clip_overlay(&bar, true);

        let inner = Rc::new(Inner {
            overlay,
            bar,
            entry,
            case_toggle,
            regex_toggle,
            counter,
            terminal,
            drawing_area: drawing_area.clone(),
            cell_dims,
            anchor: Cell::new(0),
        });

        // Signal handlers hold weak references: the widgets live inside
        // `Inner`, so strong ones would keep a closed pane alive.
        let weak = Rc::downgrade(&inner);
        inner.entry.connect_changed({
            let weak = weak.clone();
            move |_| with(&weak, |inner| inner.run(Pick::Anchor))
        });
        for toggle in [&inner.case_toggle, &inner.regex_toggle] {
            let weak = weak.clone();
            toggle.connect_toggled(move |_| with(&weak, |inner| inner.run(Pick::Anchor)));
        }
        for (button, pick) in [(previous, Pick::Previous), (next, Pick::Next)] {
            let weak = weak.clone();
            button.connect_clicked(move |_| with(&weak, |inner| inner.run(pick)));
        }
        close.connect_clicked({
            let weak = weak.clone();
            move |_| with(&weak, Inner::close)
        });

        // Capture phase: the entry would otherwise activate on Return before
        // Shift can be told apart.
        let enter = EventControllerKey::new();
        enter.set_propagation_phase(PropagationPhase::Capture);
        enter.connect_key_pressed({
            let weak = weak.clone();
            move |_, key, _, state| match key {
                gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter
                    if !state.intersects(
                        gdk::ModifierType::CONTROL_MASK
                            | gdk::ModifierType::ALT_MASK
                            | gdk::ModifierType::SUPER_MASK,
                    ) =>
                {
                    let pick = if state.contains(gdk::ModifierType::SHIFT_MASK) {
                        Pick::Previous
                    } else {
                        Pick::Next
                    };
                    with(&weak, |inner| inner.run(pick));
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        inner.entry.add_controller(enter);

        let escape = EventControllerKey::new();
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                with(&weak, Inner::close);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        inner.bar.add_controller(escape);

        Self { inner }
    }

    /// The pane widget: terminal plus floating bar.
    pub(crate) fn container(&self) -> &Overlay {
        &self.inner.overlay
    }

    /// The bar itself, for focus tracking.
    pub(crate) fn bar(&self) -> &GtkBox {
        &self.inner.bar
    }

    /// Show the bar and focus the query, selected so that typing replaces it.
    pub(crate) fn open(&self) {
        let inner = &self.inner;
        if !inner.bar.is_visible() {
            inner.anchor.set(viewport_bottom(&inner.terminal.lock()));
            inner.bar.set_visible(true);
            inner.run(Pick::Anchor);
        }
        inner.entry.grab_focus();
        inner.entry.select_region(0, -1);
    }

    /// Find Next / Find Previous. A closed bar reopens with its last query.
    pub(crate) fn step(&self, forward: bool) {
        if self.inner.bar.is_visible() {
            self.inner
                .run(if forward { Pick::Next } else { Pick::Previous });
        } else if !self.inner.entry.text().is_empty() {
            self.open();
        }
    }
}

/// Whether `widget` is a search bar or sits inside one.
pub(crate) fn is_in_search_bar(widget: &gtk4::Widget) -> bool {
    std::iter::successors(Some(widget.clone()), |widget| widget.parent())
        .any(|widget| widget.has_css_class(SEARCH_BAR_CLASS))
}

fn with(inner: &Weak<Inner>, action: impl FnOnce(&Inner)) {
    if let Some(inner) = inner.upgrade() {
        action(&inner);
    }
}

/// Buffer line at the bottom edge of the viewport.
fn viewport_bottom(terminal: &Terminal) -> usize {
    terminal
        .screen()
        .visible_row_to_absolute_line(terminal.rows().saturating_sub(1))
}

impl Inner {
    /// Search again (output may have arrived since the last run), activate a
    /// match, scroll to it and update the counter.
    fn run(&self, pick: Pick) {
        let query = self.entry.text().to_string();
        let case_sensitive = self.case_toggle.is_active();
        let regex = self.regex_toggle.is_active();
        let valid = Screen::find_pattern_is_valid(&query, regex);

        let (active, total) = {
            let mut terminal = self.terminal.lock();
            let current = terminal
                .screen()
                .active_find_match()
                .map(|found| (found.line, found.col));
            let matches = terminal.find(&query, case_sensitive, regex);
            let total = matches.len();
            let active = select_match(&matches, current, self.anchor.get(), pick);
            let line = active.map(|index| matches[index].line);
            terminal.screen_mut().set_find_matches(matches);
            if let (Some(index), Some(line)) = (active, line) {
                terminal.screen_mut().set_find_active(index);
                if pick != Pick::Anchor {
                    self.anchor.set(line);
                }
                self.reveal(&mut terminal, line);
            }
            (active, total)
        };

        self.counter
            .set_text(&counter_text(&query, valid, active, total));
        if valid {
            self.entry.remove_css_class("error");
        } else {
            self.entry.add_css_class("error");
        }
        self.drawing_area.queue_draw();
    }

    /// Scroll `line` into view and keep the bar from covering it.
    fn reveal(&self, terminal: &mut Terminal, line: usize) {
        let bar_height = self.bar.measure(Orientation::Vertical, -1).1;
        let cell_height = self.cell_dims.borrow().height;
        let rows = terminal.rows();
        // `measure` includes the margins.
        let covered = covered_rows(bar_height, cell_height, rows);
        let scrollback_len = terminal.screen().scrollback().len();
        let offset = reveal_offset(
            line,
            scrollback_len,
            rows,
            terminal.screen().scroll_offset,
            covered,
        );
        let first = scrollback_len.saturating_sub(offset);
        terminal.scroll_to_line(first);
        // The oldest rows cannot be scrolled out from under the bar.
        self.bar
            .set_valign(if line.saturating_sub(first) < covered {
                Align::End
            } else {
                Align::Start
            });
    }

    /// Hide the bar, drop the highlights and hand focus back to the terminal.
    fn close(&self) {
        self.bar.set_visible(false);
        self.bar.set_valign(Align::Start);
        self.terminal.lock().screen_mut().clear_find_matches();
        self.drawing_area.queue_draw();
        // Outside the terminal lock: focus handlers take it again.
        self.drawing_area.grab_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(positions: &[(usize, usize)]) -> Vec<SearchResult> {
        positions
            .iter()
            .map(|&(line, col)| SearchResult { line, col, len: 1 })
            .collect()
    }

    #[test]
    fn typing_picks_the_newest_match_at_or_above_the_anchor() {
        let found = matches(&[(2, 0), (5, 1), (5, 7), (9, 0)]);
        assert_eq!(select_match(&found, None, 8, Pick::Anchor), Some(2));
        assert_eq!(select_match(&found, None, 9, Pick::Anchor), Some(3));
        assert_eq!(select_match(&found, Some((9, 0)), 4, Pick::Anchor), Some(0));
        // Everything is below the anchor: the first one.
        assert_eq!(select_match(&found, None, 1, Pick::Anchor), Some(0));
        assert_eq!(select_match(&[], None, 1, Pick::Anchor), None);
    }

    #[test]
    fn next_and_previous_move_from_the_current_position_and_wrap() {
        let found = matches(&[(2, 0), (5, 1), (5, 7)]);
        assert_eq!(select_match(&found, Some((5, 1)), 0, Pick::Next), Some(2));
        assert_eq!(select_match(&found, Some((5, 7)), 0, Pick::Next), Some(0));
        assert_eq!(
            select_match(&found, Some((5, 1)), 0, Pick::Previous),
            Some(0)
        );
        assert_eq!(
            select_match(&found, Some((2, 0)), 0, Pick::Previous),
            Some(2)
        );
        // The current match is gone (overwritten by output): its neighbours.
        assert_eq!(select_match(&found, Some((4, 0)), 0, Pick::Next), Some(1));
        assert_eq!(
            select_match(&found, Some((4, 0)), 0, Pick::Previous),
            Some(0)
        );
        // No current match at all: start at the anchor.
        assert_eq!(select_match(&found, None, 3, Pick::Next), Some(0));
        assert_eq!(select_match(&[], Some((4, 0)), 0, Pick::Next), None);
    }

    #[test]
    fn counter_reports_position_emptiness_and_bad_patterns() {
        assert_eq!(counter_text("", true, None, 0), "");
        assert_eq!(counter_text("(", false, None, 0), "Invalid regex");
        assert_eq!(counter_text("a", true, None, 0), "No matches");
        assert_eq!(counter_text("a", true, Some(0), 3), "1 of 3");
        assert_eq!(counter_text("a", true, Some(2), 3), "3 of 3");
    }

    #[test]
    fn reveal_keeps_visible_lines_and_centers_the_rest() {
        // 100 lines of scrollback, 20 rows, at the bottom: lines 100..120.
        assert_eq!(reveal_offset(110, 100, 20, 0, 3), 0);
        assert_eq!(reveal_offset(119, 100, 20, 0, 3), 0);
        // Under the bar, or above the viewport: centered.
        assert_eq!(reveal_offset(101, 100, 20, 0, 3), 9);
        assert_eq!(reveal_offset(50, 100, 20, 0, 3), 60);
        // Below a scrolled-up viewport.
        assert_eq!(reveal_offset(90, 100, 20, 60, 3), 20);
        // The ends of the buffer cannot be centered.
        assert_eq!(reveal_offset(1, 100, 20, 0, 3), 100);
        assert_eq!(reveal_offset(119, 100, 20, 100, 3), 0);
        assert_eq!(reveal_offset(0, 0, 20, 0, 3), 0);
    }

    #[test]
    fn covered_rows_handles_invalid_sizes_and_clamps() {
        assert_eq!(covered_rows(0, 16.0, 24), 0);
        assert_eq!(covered_rows(-4, 16.0, 24), 0);
        assert_eq!(covered_rows(32, 0.0, 24), 0);
        assert_eq!(covered_rows(32, f64::NAN, 24), 0);
        assert_eq!(covered_rows(33, 16.0, 24), 3);
        assert_eq!(covered_rows(500, 16.0, 10), 5);
        assert_eq!(covered_rows(32, 16.0, 1), 0);
    }
}
