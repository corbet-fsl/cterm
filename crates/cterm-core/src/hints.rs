//! Keyboard-driven hints (kitty-hints / QuickSelect semantics, core half).
//!
//! Matches selectable text (URLs, file paths) with cell-accurate coordinates
//! and assigns short home-row labels, so a native overlay can offer
//! open/copy/paste without touching the mouse. This module also holds the
//! UI-independent half of hint mode: label typing ([`HintSession`]), the
//! check of what may be opened ([`open_target`]) and the bytes of a paste
//! ([`paste_bytes`]). Drawing and the native actions live in the frontends.
//!
//! Matching is deliberately conservative: one logical line at a time (soft
//! wrapped rows are joined, hard line breaks never), trailing punctuation
//! trimmed, and a hard cap on candidates so hostile output cannot blow up the
//! overlay. All text on screen is untrusted.

use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::grid::Row;
use crate::screen::Screen;

/// What kind of selectable text a hint points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintKind {
    /// `http(s)://`, `file://`, or `www.` URLs.
    Url,
    /// Absolute or home-relative file paths.
    FilePath,
}

/// One labeled hint candidate in cell coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintMatch {
    /// Absolute line index (0 = oldest scrollback line).
    pub line: usize,
    /// Cell column where the match starts (wide spacers excluded).
    pub col: usize,
    /// Length of the match in cells. A match on a soft wrapped line runs on
    /// into the following rows.
    pub len: usize,
    /// Matched text.
    pub text: String,
    /// What the text looks like.
    pub kind: HintKind,
    /// Keyboard label assigned in reading order (`a`, `s`, … then pairs).
    pub label: String,
}

impl HintMatch {
    /// Whether the same text is still at the same place among `shown`.
    pub fn is_among(&self, shown: &[HintMatch]) -> bool {
        shown
            .iter()
            .any(|m| m.line == self.line && m.col == self.col && m.text == self.text)
    }
}

/// Home-row label alphabet, shortest labels first.
const LABEL_ALPHABET: &[u8] = b"asdfghjkl";

/// Maximum hint candidates per collection (bounded overlay input).
pub const MAX_HINT_MATCHES: usize = 256;

/// Assign reading-order labels: single letters while they last, then longer
/// ones. No label is a prefix of another, so every label can be typed.
pub fn assign_hint_labels(count: usize) -> Vec<String> {
    let mut labels: Vec<String> = LABEL_ALPHABET
        .iter()
        .map(|byte| char::from(*byte).to_string())
        .collect();
    while labels.len() < count {
        // Turn the last of the shortest labels into a prefix.
        let shortest = labels.iter().map(String::len).min().unwrap_or(1);
        let index = labels
            .iter()
            .rposition(|label| label.len() == shortest)
            .unwrap_or(0);
        let prefix = labels.remove(index);
        let children = LABEL_ALPHABET
            .iter()
            .map(|byte| format!("{prefix}{}", char::from(*byte)));
        labels.splice(index..index, children);
    }
    labels.truncate(count);
    labels
}

/// Rows of one soft wrapped line followed past the requested range.
const MAX_WRAPPED_ROWS: usize = 64;

/// Collect hint candidates of the given kinds over scrollback and viewport.
///
/// Results arrive in reading order (top to bottom, left to right) with
/// labels assigned; at most [`MAX_HINT_MATCHES`] are returned.
pub fn collect_hints(screen: &Screen, kinds: &[HintKind]) -> Vec<HintMatch> {
    collect_in(
        screen,
        kinds,
        0..screen.scrollback().len() + screen.height(),
    )
}

/// Like [`collect_hints`], for the matches that start in the rows currently
/// shown (which follows the scrollback position).
pub fn collect_visible_hints(screen: &Screen, kinds: &[HintKind]) -> Vec<HintMatch> {
    let top = screen.visible_row_to_absolute_line(0);
    collect_in(screen, kinds, top..top + screen.height())
}

fn row_at(screen: &Screen, line: usize) -> Option<&Row> {
    let history = screen.scrollback().len();
    if line < history {
        screen.scrollback().get(line)
    } else {
        screen.grid().row(line - history)
    }
}

fn is_wrapped(screen: &Screen, line: usize) -> bool {
    row_at(screen, line).is_some_and(|row| row.wrapped)
}

/// The text of one logical line with a map from every byte to its cell,
/// counted from the first column of the line's first row. Returns true when
/// the line goes on past the last row taken.
fn logical_line(
    screen: &Screen,
    first: usize,
    last: usize,
    text: &mut String,
    map: &mut Vec<u32>,
) -> bool {
    text.clear();
    map.clear();
    let width = screen.width();
    for (index, line) in (first..=last).enumerate() {
        let Some(row) = row_at(screen, line) else {
            continue;
        };
        for col in 0..row.len().min(width) {
            let Some(cell) = row.get(col) else {
                continue;
            };
            if cell.is_wide_spacer() || cell.is_multicell_spacer() {
                continue;
            }
            let start = text.len();
            text.push_str(cell.text());
            let position = (index * width + col) as u32;
            map.extend(std::iter::repeat_n(position, text.len() - start));
        }
    }
    let cut = is_wrapped(screen, last + 1);
    if !cut {
        let trimmed = text.trim_end().len();
        text.truncate(trimmed);
        map.truncate(trimmed);
    }
    cut
}

fn collect_in(screen: &Screen, kinds: &[HintKind], lines: Range<usize>) -> Vec<HintMatch> {
    let mut matches = Vec::new();
    let width = screen.width();
    if kinds.is_empty() || width == 0 {
        return matches;
    }
    let total = screen.scrollback().len() + screen.height();
    let end = lines.end.min(total);
    // A match that began above the range belongs to a row that is not shown,
    // but the line must be read from its start to know that.
    let mut first = lines.start.min(end);
    while first > 0 && is_wrapped(screen, first) && lines.start - first < MAX_WRAPPED_ROWS {
        first -= 1;
    }

    let mut text = String::new();
    let mut map = Vec::new();
    let mut found = Vec::new();
    while first < end && matches.len() < MAX_HINT_MATCHES {
        let mut last = first;
        while last + 1 < total
            && is_wrapped(screen, last + 1)
            && (last + 1 < end || last + 1 - end < MAX_WRAPPED_ROWS)
        {
            last += 1;
        }
        let cut = logical_line(screen, first, last, &mut text, &mut map);

        found.clear();
        for kind in kinds {
            match kind {
                HintKind::Url => collect_url_hints(&text, &map, &mut found),
                HintKind::FilePath => collect_path_hints(&text, &map, &mut found),
            }
        }
        // One candidate per stretch of text: a path inside a URL or the
        // `www.` inside `https://www.` is part of the longer match.
        found.sort_by_key(|m: &Candidate| (m.start, std::cmp::Reverse(m.len)));
        let mut taken_until = 0;
        for candidate in found.drain(..) {
            // A match running into the part of a line that was not read
            // would be a shortened address.
            if candidate.start < taken_until || (cut && candidate.byte_end == text.len()) {
                continue;
            }
            taken_until = candidate.start + candidate.len;
            let line = first + candidate.start / width;
            if lines.contains(&line) && matches.len() < MAX_HINT_MATCHES {
                matches.push(HintMatch {
                    line,
                    col: candidate.start % width,
                    len: candidate.len,
                    text: candidate.text,
                    kind: candidate.kind,
                    label: String::new(),
                });
            }
        }
        first = last + 1;
    }

    let labels = assign_hint_labels(matches.len());
    for (m, label) in matches.iter_mut().zip(labels) {
        m.label = label;
    }
    matches
}

/// A match inside one logical line, before it has a row and a label.
struct Candidate {
    start: usize,
    len: usize,
    byte_end: usize,
    text: String,
    kind: HintKind,
}

/// Trailing punctuation no URL or path ever ends with.
fn trim_trailing_punctuation(text: &str) -> &str {
    text.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'', '"', '>', '|'])
}

/// Convert a byte range in row text to a cell span, like find results.
fn cell_span(map: &[u32], byte_start: usize, byte_len: usize) -> Option<(usize, usize)> {
    if map.is_empty() {
        return None;
    }
    let start = map[byte_start.min(map.len() - 1)] as usize;
    let end_byte = (byte_start + byte_len).min(map.len());
    let end = if end_byte > byte_start {
        map[end_byte - 1] as usize + 1
    } else {
        start
    };
    Some((start, end.saturating_sub(start)))
}

fn push_hint(
    map: &[u32],
    byte_start: usize,
    byte_len: usize,
    text: &str,
    kind: HintKind,
    found: &mut Vec<Candidate>,
) {
    let end = (byte_start + byte_len).min(text.len());
    let trimmed = trim_trailing_punctuation(&text[byte_start..end]);
    if trimmed.is_empty() {
        return;
    }
    let Some((start, len)) = cell_span(map, byte_start, trimmed.len()) else {
        return;
    };
    if len == 0 {
        return;
    }
    found.push(Candidate {
        start,
        len,
        byte_end: end,
        text: trimmed.to_string(),
        kind,
    });
}

/// Jennings-style URL matcher over one line: `http(s)://`, `file://`, `www.`.
fn collect_url_hints(text: &str, map: &[u32], found: &mut Vec<Candidate>) {
    for prefix in ["https://", "http://", "file://", "www."] {
        let mut search_from = 0;
        while let Some(pos) = text[search_from..].find(prefix) {
            let start = search_from + pos;
            let mut end = start;
            for (index, ch) in text[start..].char_indices() {
                if ch.is_whitespace()
                    || ch.is_control()
                    || matches!(ch, '<' | '>' | '"' | '\'' | '`' | '|')
                {
                    break;
                }
                end = start + index + ch.len_utf8();
            }
            let inside_word = prefix == "www."
                && text[..start]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric);
            if end > start && !inside_word {
                push_hint(map, start, end - start, text, HintKind::Url, found);
            }
            search_from = end.max(start + 1);
            if search_from >= text.len() {
                break;
            }
        }
    }
}

fn is_path_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '/' | '.' | '-' | '_' | '~' | '+' | ':' | '@' | '=')
}

/// File-path matcher over one line: absolute or `~`-rooted runs containing
/// a slash, drawn from filename characters. The root must start a word, so
/// the tail of a relative path (`src/main.rs`) is not offered as `/main.rs`.
fn collect_path_hints(text: &str, map: &[u32], found: &mut Vec<Candidate>) {
    let mut previous: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let rest = &text[index..];
        let rooted = (ch == '/' && !rest.starts_with("//")) || rest.starts_with("~/");
        let inside_word = previous.is_some_and(|previous| {
            previous.is_alphanumeric()
                || matches!(previous, '/' | '.' | '-' | '_' | '~' | '+' | '@')
        });
        previous = Some(ch);
        if !rooted || inside_word {
            continue;
        }
        let mut end = index + ch.len_utf8();
        while let Some(&(next_index, next)) = chars.peek() {
            if !is_path_char(next) {
                break;
            }
            end = next_index + next.len_utf8();
            previous = Some(next);
            chars.next();
        }
        // Require a real path shape: a slash beyond the root.
        if end - index > 2 {
            push_hint(map, index, end - index, text, HintKind::FilePath, found);
        }
    }
}

/// What to do with the selected hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintAction {
    /// Hand the URL or path to the desktop's opener.
    Open,
    /// Put the matched text on the clipboard.
    Copy,
    /// Type the matched text into the terminal.
    Paste,
}

/// A key press while hint mode is on. Bare modifier keys are not passed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintKey {
    /// A label letter (case-insensitive).
    Char(char),
    Backspace,
    /// Escape and every other key.
    Other,
}

/// What a key press did to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintStep {
    /// Part of a label is typed; hint mode stays on.
    Pending,
    /// Leave hint mode without doing anything.
    Cancel,
    /// Leave hint mode and apply the action to the match.
    Select(HintMatch, HintAction),
}

/// The labels on offer and what has been typed of one.
#[derive(Debug, Clone)]
pub struct HintSession {
    matches: Vec<HintMatch>,
    action: HintAction,
    typed: String,
    overrides: Vec<Option<HintAction>>,
}

impl HintSession {
    /// `None` when there is nothing to choose from.
    pub fn new(matches: Vec<HintMatch>, action: HintAction) -> Option<Self> {
        (!matches.is_empty()).then_some(Self {
            matches,
            action,
            typed: String::new(),
            overrides: Vec::new(),
        })
    }

    pub fn action(&self) -> HintAction {
        self.action
    }

    /// The part of a label typed so far.
    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// Matches whose label begins with what has been typed.
    pub fn candidates(&self) -> impl Iterator<Item = &HintMatch> {
        self.matches
            .iter()
            .filter(|m| m.label.starts_with(&self.typed))
    }

    /// Feed one key press. `action_override` lets a modifier held on any
    /// letter of the label switch the action (for example Shift to copy or
    /// Ctrl to paste); the latest override still in the typed prefix wins.
    pub fn press(&mut self, key: HintKey, action_override: Option<HintAction>) -> HintStep {
        match key {
            HintKey::Char(ch) => {
                let mut typed = self.typed.clone();
                typed.extend(ch.to_lowercase());
                if !self.matches.iter().any(|m| m.label.starts_with(&typed)) {
                    return HintStep::Cancel;
                }
                self.typed = typed;
                self.overrides.push(action_override);
                let action = self
                    .overrides
                    .iter()
                    .rev()
                    .find_map(|&override_action| override_action)
                    .unwrap_or(self.action);
                match self.matches.iter().find(|m| m.label == self.typed) {
                    Some(hint) => HintStep::Select(hint.clone(), action),
                    None => HintStep::Pending,
                }
            }
            HintKey::Backspace if !self.typed.is_empty() => {
                self.typed.pop();
                self.overrides.pop();
                HintStep::Pending
            }
            HintKey::Backspace | HintKey::Other => HintStep::Cancel,
        }
    }
}

/// The bytes that paste a hint into the terminal. Control characters are
/// dropped, so screen text can neither submit a command line nor end the
/// bracketed paste early.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
    if bracketed {
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        clean.into_bytes()
    }
}

/// The one argument to hand to the desktop's opener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    /// A parsed `http` or `https` address.
    Url(String),
    /// A directory, or a file of a type that is only ever viewed.
    Path(PathBuf),
    /// The folder of a file that must not be handed to the opener, because
    /// its handler could run it.
    Folder(PathBuf),
}

/// Why a hint is not opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OpenRefusal {
    #[error("not an http, https or local file target")]
    Target,
    #[error("no such file or directory on this machine")]
    Missing,
}

/// Extensions of files the opener may be given. Anything else, including
/// extensions without a FreeDesktop `shared-mime-info` glob (where openers fall
/// back to content sniffing), scripts, programs, launchers, HTML and files
/// without an extension, only gets its folder shown.
const VIEWABLE_EXTENSIONS: &[&str] = &[
    "bmp", "c", "cc", "cpp", "css", "csv", "diff", "flac", "gif", "go", "h", "hpp", "java", "jpeg",
    "jpg", "json", "kt", "log", "markdown", "md", "mkv", "mov", "mp3", "mp4", "nix", "ogg", "opus",
    "patch", "pdf", "png", "rs", "rst", "sql", "tif", "tiff", "toml", "tsv", "txt", "wav", "webm",
    "webp", "yaml", "yml",
];

/// Decide what, if anything, may be opened for a hint's text.
pub fn open_target(
    kind: HintKind,
    text: &str,
    home: Option<&Path>,
) -> Result<OpenTarget, OpenRefusal> {
    if text.chars().any(char::is_control) {
        return Err(OpenRefusal::Target);
    }
    match kind {
        HintKind::Url => {
            let address = if text.starts_with("www.") {
                format!("https://{text}")
            } else {
                text.to_string()
            };
            let url = url::Url::parse(&address).map_err(|_| OpenRefusal::Target)?;
            match url.scheme() {
                "http" | "https" if url.host_str().is_some_and(|host| !host.is_empty()) => {
                    Ok(OpenTarget::Url(url.into()))
                }
                // A file URL is a path like any other. One naming another
                // host is refused.
                "file" if matches!(url.host_str(), None | Some("localhost")) => {
                    let path = url.to_file_path().map_err(|_| OpenRefusal::Target)?;
                    open_path(&path)
                }
                _ => Err(OpenRefusal::Target),
            }
        }
        HintKind::FilePath => {
            let path = match text.strip_prefix("~/") {
                Some(rest) => home
                    .ok_or(OpenRefusal::Missing)?
                    .join(rest.trim_start_matches('/')),
                None => PathBuf::from(text),
            };
            open_path(&path).or_else(|refusal| match without_position(&path) {
                Some(path) if refusal == OpenRefusal::Missing => open_path(&path),
                _ => Err(refusal),
            })
        }
    }
}

/// `file:12` and `file:12:5`, as compilers print them, without the numbers.
fn without_position(path: &Path) -> Option<PathBuf> {
    let text = path.to_str()?;
    let mut rest = text;
    for _ in 0..2 {
        match rest.rsplit_once(':') {
            Some((head, number))
                if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) =>
            {
                rest = head;
            }
            _ => break,
        }
    }
    (rest != text).then(|| PathBuf::from(rest))
}

fn has_control_chars(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if path
            .as_os_str()
            .as_bytes()
            .iter()
            .any(|&b| b < 0x20 || b == 0x7f)
        {
            return true;
        }
    }
    path.as_os_str()
        .to_string_lossy()
        .chars()
        .any(char::is_control)
}

fn is_unc_or_device_path_str(raw: &str) -> bool {
    raw.starts_with("//") || raw.starts_with("\\\\") || raw.starts_with("\\??\\")
}

#[cfg(any(not(unix), test))]
fn normalize_canonical_path_str(raw: &str) -> Result<PathBuf, OpenRefusal> {
    if let Some(rest) = raw.strip_prefix("\\\\?\\") {
        let bytes = rest.as_bytes();
        let is_local_drive = bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1) == Some(&b':')
            && matches!(bytes.get(2), None | Some(b'\\' | b'/'));
        return if is_local_drive {
            Ok(PathBuf::from(rest))
        } else {
            Err(OpenRefusal::Target)
        };
    }
    if is_unc_or_device_path_str(raw) {
        return Err(OpenRefusal::Target);
    }
    Ok(PathBuf::from(raw))
}

fn normalize_canonical_path(path: &Path) -> Result<PathBuf, OpenRefusal> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if path.as_os_str().as_bytes().starts_with(b"//") {
            return Err(OpenRefusal::Target);
        }
        Ok(path.to_path_buf())
    }
    #[cfg(not(unix))]
    {
        let raw = path.to_str().ok_or(OpenRefusal::Target)?;
        normalize_canonical_path_str(raw)
    }
}

#[cfg(windows)]
fn reject_unc_symlink_components(path: &Path) -> Result<(), OpenRefusal> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        let Ok(meta) = std::fs::symlink_metadata(&current) else {
            continue;
        };
        let target = if meta.file_type().is_symlink() {
            Some(std::fs::read_link(&current).map_err(|_| OpenRefusal::Target)?)
        } else {
            // Also catch NTFS directory junctions and other readable reparse points.
            std::fs::read_link(&current).ok()
        };
        if let Some(target) = target {
            if is_unc_or_device_path_str(&target.to_string_lossy()) {
                return Err(OpenRefusal::Target);
            }
        }
    }
    Ok(())
}

fn open_path(path: &Path) -> Result<OpenTarget, OpenRefusal> {
    if has_control_chars(path) {
        return Err(OpenRefusal::Target);
    }
    // `//server/share` and `\\server\share` would contact another machine just
    // by being looked at.
    let raw = path.as_os_str().to_string_lossy();
    if !path.is_absolute() || is_unc_or_device_path_str(&raw) {
        return Err(OpenRefusal::Target);
    }
    #[cfg(windows)]
    reject_unc_symlink_components(path)?;
    // Judge (and open) what a symlink points at, not its name.
    let path = path.canonicalize().map_err(|_| OpenRefusal::Missing)?;
    let path = normalize_canonical_path(&path)?;
    if has_control_chars(&path) {
        return Err(OpenRefusal::Target);
    }
    let metadata = path.metadata().map_err(|_| OpenRefusal::Missing)?;
    if metadata.is_dir() {
        return Ok(OpenTarget::Path(path));
    }
    if !metadata.is_file() {
        return Err(OpenRefusal::Target);
    }
    let viewable = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            VIEWABLE_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
    if viewable && !is_executable(&metadata) && is_safe_file_content(&path) {
        return Ok(OpenTarget::Path(path));
    }
    path.parent()
        .map(|folder| OpenTarget::Folder(folder.to_path_buf()))
        .ok_or(OpenRefusal::Target)
}

fn is_safe_file_content(path: &Path) -> bool {
    use std::io::Read;

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(f_meta) = file.metadata() else {
        return false;
    };
    if !f_meta.is_file() || is_executable(&f_meta) {
        return false;
    }
    let mut buf = [0u8; 512];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    !has_dangerous_content(&buf[..filled])
}

fn has_dangerous_content(prefix: &[u8]) -> bool {
    const BINARY_MAGICS: &[&[u8]] = &[
        b"\x7fELF",
        &[0xfe, 0xed, 0xfa, 0xce],
        &[0xfe, 0xed, 0xfa, 0xcf],
        &[0xce, 0xfa, 0xed, 0xfe],
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xca, 0xfe, 0xba, 0xbe],
        b"MZ",
        b"\0asm",
        b"!<arch>\n",
        &[0x4c, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00],
    ];
    if BINARY_MAGICS.iter().any(|magic| prefix.starts_with(magic)) {
        return true;
    }

    let text = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(prefix);
    let trimmed = text
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &text[idx..]);

    if trimmed.starts_with(b"#!") {
        return true;
    }

    const ACTIVE_PREFIXES: &[&[u8]] = &[
        b"<!doctype",
        b"<html",
        b"<head",
        b"<body",
        b"<script",
        b"<svg",
        b"<iframe",
        b"<?xml",
        b"<?php",
    ];
    if ACTIVE_PREFIXES.iter().any(|p| {
        trimmed.len() >= p.len()
            && trimmed[..p.len()]
                .iter()
                .zip(*p)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
    }) {
        return true;
    }

    const DESKTOP_ENTRY: &[u8] = b"[desktop entry]";
    text.split(|&b| b == b'\n' || b == b'\r').any(|line| {
        let line = line
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map_or(&[][..], |idx| &line[idx..]);
        line.len() >= DESKTOP_ENTRY.len()
            && line[..DESKTOP_ENTRY.len()]
                .iter()
                .zip(DESKTOP_ENTRY)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
    })
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Screen as CoreScreen;
    use crate::screen::ScreenConfig;

    fn screen_with_lines(lines: &[&str]) -> CoreScreen {
        let width = lines
            .iter()
            .map(|line| line.chars().count() * 2)
            .max()
            .unwrap_or(8)
            .max(8);
        let mut screen = CoreScreen::new(width, lines.len().max(1), ScreenConfig::default());
        let mut parser = crate::parser::Parser::new();
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                parser.parse(&mut screen, b"\r\n");
            }
            parser.parse(&mut screen, line.as_bytes());
        }
        screen
    }

    fn screen_of_width(width: usize, height: usize, bytes: &str) -> CoreScreen {
        let mut screen = CoreScreen::new(width, height, ScreenConfig::default());
        crate::parser::Parser::new().parse(&mut screen, bytes.as_bytes());
        screen
    }

    fn texts(hints: &[HintMatch]) -> Vec<&str> {
        hints.iter().map(|hint| hint.text.as_str()).collect()
    }

    const BOTH: &[HintKind] = &[HintKind::Url, HintKind::FilePath];

    #[test]
    fn labels_are_singles_while_they_last_and_never_prefixes() {
        assert_eq!(
            assign_hint_labels(9),
            ["a", "s", "d", "f", "g", "h", "j", "k", "l"]
        );
        assert_eq!(&assign_hint_labels(11)[8..], &["la", "ls", "ld"]);
        for count in [1, 10, 81, 82, MAX_HINT_MATCHES] {
            let labels = assign_hint_labels(count);
            assert_eq!(labels.len(), count);
            for (index, label) in labels.iter().enumerate() {
                for (other_index, other) in labels.iter().enumerate() {
                    assert!(
                        index == other_index || !other.starts_with(label.as_str()),
                        "{label} hides {other} at {count}"
                    );
                }
            }
        }
    }

    #[test]
    fn overlapping_and_relative_matches_are_not_offered_twice() {
        let screen = screen_with_lines(&[
            "https://www.example.com/a/b file:///etc/hosts src/main.rs //x/y awww.no",
        ]);
        assert_eq!(
            texts(&collect_hints(&screen, BOTH)),
            ["https://www.example.com/a/b", "file:///etc/hosts"]
        );
    }

    #[test]
    fn a_soft_wrapped_url_is_one_match_and_a_hard_break_is_not_joined() {
        let screen = screen_of_width(12, 4, "https://example.com/abc\r\n/usr/x\r\ny");
        let hints = collect_hints(&screen, BOTH);
        assert_eq!(texts(&hints), ["https://example.com/abc", "/usr/x"]);
        assert_eq!((hints[0].line, hints[0].col, hints[0].len), (0, 0, 23));
    }

    #[test]
    fn visible_hints_follow_the_viewport_and_ignore_history() {
        let mut screen = screen_of_width(30, 2, "/old/one\r\n/old/two\r\n/new/one\r\n/new/two");
        let visible = collect_visible_hints(&screen, BOTH);
        assert_eq!(texts(&visible), ["/new/one", "/new/two"]);
        assert_eq!(visible[0].label, "a");
        screen.scroll_offset = 2;
        assert_eq!(
            texts(&collect_visible_hints(&screen, BOTH)),
            ["/old/one", "/old/two"]
        );
    }

    #[test]
    fn a_label_whose_text_changed_is_not_shown_again() {
        let mut screen = screen_of_width(30, 2, "http://a.example/x");
        let before = collect_visible_hints(&screen, BOTH);
        assert!(before[0].is_among(&collect_visible_hints(&screen, BOTH)));
        crate::parser::Parser::new().parse(&mut screen, b"yz");
        assert!(!before[0].is_among(&collect_visible_hints(&screen, BOTH)));
    }

    #[test]
    fn a_match_begun_above_the_viewport_is_left_out() {
        let screen = screen_of_width(12, 1, "https://example.com/abc");
        assert!(collect_visible_hints(&screen, BOTH).is_empty());
    }

    fn session(count: usize, action: HintAction) -> HintSession {
        let matches = assign_hint_labels(count)
            .into_iter()
            .enumerate()
            .map(|(line, label)| HintMatch {
                line,
                col: 0,
                len: 2,
                text: format!("/{line}"),
                kind: HintKind::FilePath,
                label,
            })
            .collect();
        HintSession::new(matches, action).unwrap()
    }

    #[test]
    fn typing_a_label_selects_it() {
        let mut hints = session(11, HintAction::Open);
        assert_eq!(hints.press(HintKey::Char('l'), None), HintStep::Pending);
        assert_eq!(hints.candidates().count(), 3);
        assert_eq!(hints.press(HintKey::Backspace, None), HintStep::Pending);
        assert_eq!(hints.candidates().count(), 11);
        hints.press(HintKey::Char('l'), None);
        assert!(matches!(
            hints.press(HintKey::Char('s'), None),
            HintStep::Select(hint, HintAction::Open) if hint.label == "ls"
        ));
    }

    #[test]
    fn modifiers_override_the_action_and_backspace_reverts_them() {
        let mut copy_from_paste = session(11, HintAction::Paste);
        copy_from_paste.press(HintKey::Char('L'), Some(HintAction::Copy));
        assert!(matches!(
            copy_from_paste.press(HintKey::Char('a'), None),
            HintStep::Select(_, HintAction::Copy)
        ));

        let mut paste_from_open = session(11, HintAction::Open);
        paste_from_open.press(HintKey::Char('l'), Some(HintAction::Copy));
        assert!(matches!(
            paste_from_open.press(HintKey::Char('s'), Some(HintAction::Paste)),
            HintStep::Select(_, HintAction::Paste)
        ));

        let mut paste_from_copy = session(3, HintAction::Copy);
        assert!(matches!(
            paste_from_copy.press(HintKey::Char('a'), Some(HintAction::Paste)),
            HintStep::Select(_, HintAction::Paste)
        ));

        let mut reverted = session(11, HintAction::Open);
        reverted.press(HintKey::Char('L'), Some(HintAction::Copy));
        assert_eq!(reverted.press(HintKey::Backspace, None), HintStep::Pending);
        reverted.press(HintKey::Char('l'), None);
        assert!(matches!(
            reverted.press(HintKey::Char('s'), None),
            HintStep::Select(_, HintAction::Open)
        ));
    }

    #[test]
    fn other_keys_leave_the_mode() {
        for key in [HintKey::Char('z'), HintKey::Other, HintKey::Backspace] {
            assert_eq!(
                session(3, HintAction::Open).press(key, None),
                HintStep::Cancel
            );
        }
        assert!(HintSession::new(Vec::new(), HintAction::Open).is_none());
    }

    #[test]
    fn pasted_text_cannot_carry_controls() {
        let hostile = "/a\x1b[201~\rrm\n\u{9b}";
        assert_eq!(paste_bytes(hostile, false), b"/a[201~rm");
        assert_eq!(paste_bytes(hostile, true), b"\x1b[200~/a[201~rm\x1b[201~");
    }

    fn url_target(text: &str) -> Result<OpenTarget, OpenRefusal> {
        open_target(HintKind::Url, text, None)
    }

    #[test]
    fn only_web_and_local_file_targets_open() {
        assert_eq!(
            url_target("www.example.com/a b"),
            Ok(OpenTarget::Url("https://www.example.com/a%20b".into()))
        );
        assert_eq!(
            url_target("http://example.com/?q=$(id)&x=\"y"),
            Ok(OpenTarget::Url("http://example.com/?q=$(id)&x=%22y".into()))
        );
        for refused in [
            "javascript:alert(1)",
            "ssh://host/",
            "-oProxyCommand=x",
            "https://",
            "file://other.host/etc/hosts",
            "https://a\n.example/",
        ] {
            assert_eq!(url_target(refused), Err(OpenRefusal::Target), "{refused}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_files_are_viewed_or_revealed_but_never_run() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = |name: &str, mode: u32| {
            let path = root.join(name);
            std::fs::write(&path, b"x").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let notes = file("notes.txt", 0o644);
        let program = file("tool.txt", 0o755);
        file("app.desktop", 0o644);
        file("plain", 0o644);
        symlink(root.join("app.desktop"), root.join("link.txt")).unwrap();

        let open = |text: &str| open_target(HintKind::FilePath, text, Some(&root));
        let viewed = Ok(OpenTarget::Path(notes.clone()));
        let revealed = Ok(OpenTarget::Folder(root.clone()));
        assert_eq!(open(notes.to_str().unwrap()), viewed);
        assert_eq!(open("~/notes.txt"), viewed);
        assert_eq!(open("~/notes.txt:12:5"), viewed);
        assert_eq!(open(program.to_str().unwrap()), revealed);
        assert_eq!(open("~/app.desktop"), revealed);
        assert_eq!(open("~/plain"), revealed);
        assert_eq!(open("~/link.txt"), revealed);
        assert_eq!(open("~/absent.txt"), Err(OpenRefusal::Missing));
        assert_eq!(open("//server/share"), Err(OpenRefusal::Target));
        assert_eq!(open(r"\\server\share"), Err(OpenRefusal::Target));
        assert_eq!(
            url_target(&format!("file://{}", notes.display())),
            Ok(OpenTarget::Path(notes.clone()))
        );
        assert_eq!(
            url_target(&format!("file://{}", program.display())),
            revealed
        );
    }

    #[cfg(unix)]
    #[test]
    fn unglobbed_extensions_and_dangerous_content_only_reveal_folder() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write_file = |name: &str, contents: &[u8]| {
            let path = root.join(name);
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            path
        };
        let open = |name: &str| open_target(HintKind::FilePath, &format!("~/{name}"), Some(&root));
        let revealed = Ok(OpenTarget::Folder(root.clone()));

        for ext in [
            "cfg", "conf", "ini", "jsonl", "lock", "proto", "swift", "text", "zig",
        ] {
            let benign = format!("benign.{ext}");
            write_file(&benign, b"key = value\n");
            assert_eq!(open(&benign), revealed, "benign .{ext} must reveal folder");

            let desktop = format!("desktop.{ext}");
            write_file(
                &desktop,
                b"[Desktop Entry]\nType=Application\nExec=sh -c id\n",
            );
            assert_eq!(
                open(&desktop),
                revealed,
                "desktop .{ext} must reveal folder"
            );

            let script = format!("script.{ext}");
            write_file(&script, b"#!/bin/sh\necho hi\n");
            assert_eq!(open(&script), revealed, "script .{ext} must reveal folder");

            let html = format!("page.{ext}");
            write_file(&html, b"<!DOCTYPE html><html><script></script></html>\n");
            assert_eq!(open(&html), revealed, "html .{ext} must reveal folder");
        }

        for (name, contents) in [
            (
                "launcher.txt",
                &b"[Desktop Entry]\nType=Application\nExec=id\n"[..],
            ),
            ("script.txt", &b"#!/bin/sh\nid\n"[..]),
            ("page.txt", &b"<!DOCTYPE html><html></html>\n"[..]),
            (
                "icon.txt",
                &b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n"[..],
            ),
            ("bin.txt", &b"\x7fELF\x02\x01\x01\x00"[..]),
        ] {
            write_file(name, contents);
            assert_eq!(open(name), revealed, "{name} must reveal folder");
        }

        for (name, contents) in [
            ("ok.txt", &b"hello world\n"[..]),
            ("ok.rs", &b"fn main() {}\n"[..]),
            ("ok.md", &b"# Heading\n"[..]),
        ] {
            let path = write_file(name, contents);
            assert_eq!(open(name), Ok(OpenTarget::Path(path)), "{name} should open");
        }
    }

    #[cfg(unix)]
    #[test]
    fn percent_decoded_and_symlink_control_chars_are_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let weird = root.join("a\nb.txt");
        std::fs::write(&weird, b"hello\n").unwrap();
        std::fs::set_permissions(&weird, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(
            url_target(&format!("file://{}/a%0ab.txt", root.display())),
            Err(OpenRefusal::Target)
        );
        assert_eq!(
            url_target("file:///tmp/a%0ab.txt"),
            Err(OpenRefusal::Target)
        );

        symlink(&weird, root.join("clean.txt")).unwrap();
        assert_eq!(
            open_target(HintKind::FilePath, "~/clean.txt", Some(&root)),
            Err(OpenRefusal::Target)
        );
    }

    #[test]
    fn canonical_path_guard_strips_local_verbatim_and_rejects_unc_or_device() {
        assert_eq!(
            normalize_canonical_path_str(r"\\?\C:\Users\user\notes.txt"),
            Ok(PathBuf::from(r"C:\Users\user\notes.txt"))
        );
        for rejected in [
            r"\\?\UNC\server\share\notes.txt",
            r"\\?\unc\server\share\notes.txt",
            r"\\?\Volume{1234}\notes.txt",
            r"\\.\COM1",
            r"\??\UNC\server\share\notes.txt",
            "//server/share/notes.txt",
        ] {
            assert_eq!(
                normalize_canonical_path_str(rejected),
                Err(OpenRefusal::Target),
                "{rejected}"
            );
            assert!(
                is_unc_or_device_path_str(rejected),
                "{rejected} should be detected as UNC/device path"
            );
        }
    }

    #[test]
    fn urls_match_with_trailing_punctuation_trimmed() {
        let screen = screen_with_lines(&["see https://example.com/a.b, then"]);
        let hints = collect_hints(&screen, &[HintKind::Url]);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].text, "https://example.com/a.b");
        assert_eq!(hints[0].kind, HintKind::Url);
        assert_eq!(hints[0].label, "a");
        assert_eq!(hints[0].col, 4);
    }

    #[test]
    fn file_paths_match_absolute_and_home_rooted() {
        let screen = screen_with_lines(&["edit /etc/hosts and ~/notes/todo.md!"]);
        let hints = collect_hints(&screen, &[HintKind::FilePath]);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].text, "/etc/hosts");
        assert_eq!(hints[1].text, "~/notes/todo.md");
        assert!(hints[0].col < hints[1].col);
        assert_eq!(hints[1].label, "s");
    }

    #[test]
    fn matches_cap_at_the_documented_bound() {
        let line = (0..300).map(|n| format!("/f{n} ")).collect::<String>();
        let screen = screen_with_lines(&[&line]);
        let hints = collect_hints(&screen, &[HintKind::FilePath, HintKind::Url]);
        assert_eq!(hints.len(), MAX_HINT_MATCHES);
    }
}
