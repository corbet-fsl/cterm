//! Bounded pre-VTE interception and decoding for OSC 52 clipboard sequences.
//!
//! Intercepts `OSC 52 ; Pc ; Pd ST` (and BEL/C1 ST) before VTE's fixed OSC
//! buffer can silently truncate payloads larger than ~6 KB.

use base64::alphabet::STANDARD as BASE64_ALPHABET;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, Engine as _};

use crate::screen::{ClipboardOperation, ClipboardSelection, Screen};

/// Maximum raw OSC 52 payload bytes buffered after `ESC ] 52 ;` (4 MiB).
///
/// Sequences exceeding this bound are discarded instead of dispatching
/// truncated clipboard contents.
pub(crate) const MAX_OSC52_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

const PREFIX: &[u8] = b"\x1b]52;";

const OSC52_BASE64_DECODER: GeneralPurpose = GeneralPurpose::new(
    &BASE64_ALPHABET,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ForwardBytes {
    buf: [u8; 5],
    len: u8,
}

impl ForwardBytes {
    fn one(byte: u8) -> Self {
        Self {
            buf: [byte, 0, 0, 0, 0],
            len: 1,
        }
    }

    fn two(first: u8, second: u8) -> Self {
        Self {
            buf: [first, second, 0, 0, 0],
            len: 2,
        }
    }

    fn from_prefix(matched: usize, trailing: Option<u8>) -> Self {
        let mut buf = [0u8; 5];
        buf[..matched].copy_from_slice(&PREFIX[..matched]);
        let mut len = matched;
        if let Some(byte) = trailing {
            buf[len] = byte;
            len += 1;
        }
        Self {
            buf,
            len: len as u8,
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InterceptorResult {
    Forward(ForwardBytes),
    Swallow,
    Captured(Vec<u8>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    Prefix(usize),
    Capturing,
    CapturingEscape,
}

#[derive(Debug, Default)]
pub(crate) struct Osc52Interceptor {
    state: State,
    buffer: Vec<u8>,
    overflowed: bool,
}

impl Osc52Interceptor {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn advance(&mut self, byte: u8) -> InterceptorResult {
        match self.state {
            State::Ground => {
                if byte == 0x1b {
                    self.state = State::Escape;
                    InterceptorResult::Swallow
                } else {
                    InterceptorResult::Forward(ForwardBytes::one(byte))
                }
            }
            State::Escape => match byte {
                b']' => {
                    self.state = State::Prefix(2);
                    InterceptorResult::Swallow
                }
                0x1b => {
                    self.state = State::Escape;
                    InterceptorResult::Forward(ForwardBytes::one(0x1b))
                }
                _ => {
                    self.state = State::Ground;
                    InterceptorResult::Forward(ForwardBytes::two(0x1b, byte))
                }
            },
            State::Prefix(matched) => {
                if byte == PREFIX[matched] {
                    if matched + 1 == PREFIX.len() {
                        self.state = State::Capturing;
                        self.buffer.clear();
                        self.overflowed = false;
                        // Emit CAN so VTE leaves any unterminated OSC/DCS/APC
                        // string back to Ground instead of swallowing output
                        // that follows this intercepted OSC 52 sequence.
                        InterceptorResult::Forward(ForwardBytes::one(0x18))
                    } else {
                        self.state = State::Prefix(matched + 1);
                        InterceptorResult::Swallow
                    }
                } else if byte == 0x1b {
                    self.state = State::Escape;
                    InterceptorResult::Forward(ForwardBytes::from_prefix(matched, None))
                } else {
                    self.state = State::Ground;
                    InterceptorResult::Forward(ForwardBytes::from_prefix(matched, Some(byte)))
                }
            }
            State::Capturing => match byte {
                0x07 | 0x9c => self.finish_capture(),
                0x18 | 0x1a => {
                    self.reset_capture();
                    InterceptorResult::Forward(ForwardBytes::one(byte))
                }
                0x1b => {
                    self.state = State::CapturingEscape;
                    InterceptorResult::Swallow
                }
                _ => {
                    if !self.overflowed {
                        if self.buffer.len() >= MAX_OSC52_PAYLOAD_BYTES {
                            self.buffer = Vec::new();
                            self.overflowed = true;
                        } else {
                            self.buffer.push(byte);
                        }
                    }
                    InterceptorResult::Swallow
                }
            },
            State::CapturingEscape => match byte {
                b'\\' => self.finish_capture(),
                b']' => {
                    self.reset_capture();
                    self.state = State::Prefix(2);
                    InterceptorResult::Swallow
                }
                0x1b => {
                    self.reset_capture();
                    self.state = State::Escape;
                    InterceptorResult::Forward(ForwardBytes::one(0x1b))
                }
                0x18 | 0x1a => {
                    self.reset_capture();
                    InterceptorResult::Forward(ForwardBytes::one(byte))
                }
                _ => {
                    self.reset_capture();
                    InterceptorResult::Forward(ForwardBytes::two(0x1b, byte))
                }
            },
        }
    }

    fn reset_capture(&mut self) {
        self.state = State::Ground;
        self.buffer = Vec::new();
        self.overflowed = false;
    }

    fn finish_capture(&mut self) -> InterceptorResult {
        let overflowed = self.overflowed;
        self.state = State::Ground;
        self.overflowed = false;
        if overflowed {
            self.buffer = Vec::new();
            log::warn!(
                "Dropping oversized OSC 52 clipboard payload (exceeds {MAX_OSC52_PAYLOAD_BYTES} bytes)"
            );
            InterceptorResult::Swallow
        } else {
            InterceptorResult::Captured(std::mem::take(&mut self.buffer))
        }
    }
}

/// Apply a captured OSC 52 payload (the bytes after `ESC ] 52 ;` up to the terminator).
pub(crate) fn apply_osc52_raw(screen: &mut Screen, raw: &[u8]) {
    let Some(sep) = raw.iter().position(|&b| b == b';') else {
        return;
    };
    let selection_bytes = &raw[..sep];
    let data_bytes = raw[sep + 1..].split(|&b| b == b';').next().unwrap_or(&[]);
    apply_osc52(screen, selection_bytes, data_bytes);
}

/// Apply parsed OSC 52 selection and data parameters to the screen clipboard queue.
pub(crate) fn apply_osc52(screen: &mut Screen, selection_bytes: &[u8], data_bytes: &[u8]) {
    let selection_str = std::str::from_utf8(selection_bytes).unwrap_or("c");
    let Ok(data_str) = std::str::from_utf8(data_bytes) else {
        log::warn!("Failed to decode OSC 52 payload: invalid UTF-8");
        return;
    };

    // Parse selection - default to clipboard
    let selection = if selection_str.contains('p') {
        ClipboardSelection::Primary
    } else if selection_str.contains('s') {
        ClipboardSelection::Select
    } else {
        ClipboardSelection::Clipboard
    };

    if data_str == "?" {
        log::debug!("Clipboard query for {:?}", selection);
        screen.queue_clipboard_op(ClipboardOperation::Query { selection });
    } else if data_str.is_empty() {
        log::debug!("Clipboard clear for {:?}", selection);
        screen.queue_clipboard_op(ClipboardOperation::Set {
            selection,
            data: Vec::new(),
        });
    } else {
        match OSC52_BASE64_DECODER.decode(data_str) {
            Ok(decoded) => {
                log::debug!("Clipboard set {:?}: {} bytes", selection, decoded.len());
                screen.queue_clipboard_op(ClipboardOperation::Set {
                    selection,
                    data: decoded,
                });
            }
            Err(e) => {
                log::warn!("Failed to decode OSC 52 base64 data: {}", e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::ScreenConfig;

    #[derive(Debug, Default, PartialEq, Eq)]
    struct RunResult {
        forwarded: Vec<u8>,
        captured: Vec<Vec<u8>>,
    }

    fn run(input: &[u8], chunk_size: usize) -> RunResult {
        let mut interceptor = Osc52Interceptor::new();
        let mut result = RunResult::default();
        for chunk in input.chunks(chunk_size) {
            for &byte in chunk {
                match interceptor.advance(byte) {
                    InterceptorResult::Forward(bytes) => {
                        result.forwarded.extend_from_slice(bytes.as_slice());
                    }
                    InterceptorResult::Swallow => {}
                    InterceptorResult::Captured(raw) => result.captured.push(raw),
                }
            }
        }
        result
    }

    #[test]
    fn split_invariance_and_passthrough() {
        let large_b64 = base64::engine::general_purpose::STANDARD.encode(vec![b'x'; 16 * 1024]);
        let mut corpus = Vec::new();
        corpus.extend_from_slice(b"before\x1b[31m\x1b]0;title\x07\x1b]5522;x\x1b\\\x1b]520;y\x07");
        corpus.extend_from_slice(b"\x1b]52;c;");
        corpus.extend_from_slice(large_b64.as_bytes());
        corpus.extend_from_slice(b"\x1b\\\x1b]52;c;ab\x1b[0m\x1b]52;p;YQ\x18after");

        let whole = run(&corpus, corpus.len());
        for chunk_size in [1, 2, 3, 7, corpus.len()] {
            assert_eq!(run(&corpus, chunk_size), whole, "chunk size {chunk_size}");
        }

        assert_eq!(
            whole.forwarded,
            b"before\x1b[31m\x1b]0;title\x07\x1b]5522;x\x1b\\\x1b]520;y\x07\x18\x18\x1b[0m\x18\x18after"
        );
        let mut expected_capture = b"c;".to_vec();
        expected_capture.extend_from_slice(large_b64.as_bytes());
        assert_eq!(whole.captured, vec![expected_capture]);
    }

    #[test]
    fn overflow_drops_payload_and_recovers() {
        let mut input = b"\x1b]52;c;".to_vec();
        input.extend(std::iter::repeat_n(b'A', MAX_OSC52_PAYLOAD_BYTES + 16));
        input.extend_from_slice(b"\x1b\\OK");

        let result = run(&input, 4096);
        assert!(result.captured.is_empty());
        assert_eq!(result.forwarded, b"\x18OK");
    }

    #[test]
    fn apply_osc52_handles_unpadded_clear_query_and_invalid_utf8() {
        let mut screen = Screen::new(10, 2, ScreenConfig::default());

        apply_osc52_raw(&mut screen, b"c;YQ");
        apply_osc52_raw(&mut screen, b"c;");
        apply_osc52_raw(&mut screen, b"p;");
        apply_osc52_raw(&mut screen, b"c;?");
        apply_osc52_raw(&mut screen, b"c;\xff");

        let ops = screen.take_clipboard_ops();
        assert_eq!(ops.len(), 4);
        assert!(matches!(
            &ops[0],
            ClipboardOperation::Set {
                selection: ClipboardSelection::Clipboard,
                data,
            } if data == b"a"
        ));
        assert!(matches!(
            &ops[1],
            ClipboardOperation::Set {
                selection: ClipboardSelection::Clipboard,
                data,
            } if data.is_empty()
        ));
        assert!(matches!(
            &ops[2],
            ClipboardOperation::Set {
                selection: ClipboardSelection::Primary,
                data,
            } if data.is_empty()
        ));
        assert!(matches!(
            &ops[3],
            ClipboardOperation::Query {
                selection: ClipboardSelection::Clipboard,
            }
        ));
    }
}
