use anstyle_parse::Params;
use std::convert::TryFrom;
use std::iter;

pub struct AnsiElementIterator<'a> {
    // The input string
    s: &'a str,

    // The state machine (initialized lazily when a non-fast-path ANSI sequence is encountered)
    machine: Option<anstyle_parse::Parser>,

    // True when `machine` is known to be in State::Ground (or not yet created).
    in_ground: bool,

    // Whether to parse SGR parameters into `ansi_term::Style`.
    parse_styles: bool,

    // Becomes non-None when the parser finishes parsing an ANSI sequence.
    // This is never Element::Text.
    element: Option<Element>,

    // Byte offset of the end of `element`.
    element_end: usize,

    // Number of text bytes seen since the last element was emitted.
    text_length: usize,

    // Byte offset of start of current element.
    start: usize,

    // Byte offset of most rightward byte processed so far
    pos: usize,
}

#[derive(Default)]
struct Performer {
    // Becomes non-None when the parser finishes parsing an ANSI sequence.
    // This is never Element::Text.
    element: Option<Element>,

    // Number of text bytes seen since the last element was emitted.
    text_length: usize,

    // Whether the parser is currently inside an ANSI escape sequence.
    in_escape: bool,

    // Whether the callback guarantees the parser is in State::Ground afterward (for byte != 0x1b).
    returned_to_ground: bool,

    // Whether to parse SGR parameters into `ansi_term::Style`.
    parse_styles: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Element {
    Sgr(ansi_term::Style, usize, usize),
    Csi(usize, usize),
    Esc(usize, usize),
    Osc(usize, usize),
    Text(usize, usize),
}

impl Element {
    fn set_range(&mut self, start: usize, end: usize) {
        let (from, to) = match self {
            Element::Sgr(_, from, to) => (from, to),
            Element::Csi(from, to) => (from, to),
            Element::Esc(from, to) => (from, to),
            Element::Osc(from, to) => (from, to),
            Element::Text(from, to) => (from, to),
        };

        *from = start;
        *to = end;
    }
}

impl<'a> AnsiElementIterator<'a> {
    pub fn new(s: &'a str) -> Self {
        Self::with_style_parsing(s, true)
    }

    pub(crate) fn new_without_styles(s: &'a str) -> Self {
        Self::with_style_parsing(s, false)
    }

    fn with_style_parsing(s: &'a str, parse_styles: bool) -> Self {
        Self {
            s,
            machine: None,
            in_ground: true,
            parse_styles,
            element: None,
            element_end: 0,
            text_length: 0,
            start: 0,
            pos: 0,
        }
    }

    /// Fast-scan a standard CSI sequence (`\x1b[` + `[0-9:;]*` + `[@-~]`) starting at `self.pos`
    /// when `self.in_ground` is true.
    /// Falls back to `anstyle_parse::Parser` on any other byte, subparameter when style parsing
    /// is enabled, or unterminated sequence.
    #[inline]
    fn try_fast_csi(&mut self, bytes: &[u8]) -> bool {
        let mut j = self.pos + 1;
        if bytes.get(j) != Some(&b'[') {
            return false;
        }
        j += 1;
        if !self.parse_styles {
            let mut seps = 0usize;
            while let Some(&b) = bytes.get(j) {
                if (0x30..=0x3b).contains(&b) {
                    if b == b';' || b == b':' {
                        seps += 1;
                    }
                    j += 1;
                } else if (0x40..=0x7e).contains(&b) {
                    self.pos = j + 1;
                    self.element_end = self.pos;
                    // anstyle_parse::Params holds at most 32 parameters/subparameters;
                    // >= 32 separators sets `ignore = true` on CsiDispatch -> Element::Csi.
                    self.element = if b == b'm' && seps < 32 {
                        Some(Element::Sgr(ansi_term::Style::default(), 0, 0))
                    } else {
                        Some(Element::Csi(0, 0))
                    };
                    return true;
                } else {
                    return false;
                }
            }
            return false;
        }

        let mut params = [0u16; 32];
        let mut len = 0usize;
        let mut param = 0u16;
        let mut ignoring = false;
        while let Some(&b) = bytes.get(j) {
            if b.is_ascii_digit() {
                if !ignoring {
                    param = param.saturating_mul(10).saturating_add(u16::from(b - b'0'));
                }
                j += 1;
            } else if b == b';' {
                if len == 32 {
                    ignoring = true;
                } else {
                    params[len] = param;
                    len += 1;
                    param = 0;
                }
                j += 1;
            } else if (0x40..=0x7e).contains(&b) {
                self.pos = j + 1;
                self.element_end = self.pos;
                if len == 32 {
                    ignoring = true;
                } else {
                    params[len] = param;
                    len += 1;
                }
                self.element = if b == b'm' && !ignoring {
                    let style = ansi_term_style_from_sgr_parameters(
                        &mut params[..len].iter().map(std::slice::from_ref),
                    );
                    Some(Element::Sgr(style, 0, 0))
                } else {
                    Some(Element::Csi(0, 0))
                };
                return true;
            } else {
                // Subparameter ':', intermediate, private marker, C0 control, or non-ASCII:
                // fall back to anstyle_parse::Parser.
                return false;
            }
        }
        false
    }

    fn advance_vte(&mut self, byte: u8) {
        let mut performer = Performer {
            in_escape: self.start + self.text_length < self.pos,
            parse_styles: self.parse_styles,
            ..Performer::default()
        };
        let machine = self.machine.get_or_insert_with(
            anstyle_parse::Parser::<anstyle_parse::DefaultCharAccumulator>::new,
        );
        machine.advance(&mut performer, byte);
        self.element = performer.element;
        self.pos += 1;
        self.in_ground =
            byte != 0x1b && (performer.returned_to_ground || (self.in_ground && byte < 0x80));

        if self.element.is_some() {
            // The C1 control byte 0x9c ends some sequences, but in UTF-8 it can also be part of a
            // character. Do not end the element inside that character.
            let bytes = self.s.as_bytes();
            while matches!(bytes.get(self.pos), Some(0x80..=0xbf)) {
                self.pos += 1;
            }
            self.element_end = self.pos;
        } else if performer.text_length > 0 {
            // The parser drops some malformed sequences, e.g. "\x1b[1<m", without calling the
            // performer. Then there are unaccounted bytes before this text: they are the sequence.
            let text_start = self.pos - performer.text_length;
            if self.start + self.text_length < text_start {
                self.element = Some(Element::Esc(0, 0));
                self.element_end = text_start;
                return;
            }
        }
        self.text_length += performer.text_length;
    }
}

impl Iterator for AnsiElementIterator<'_> {
    type Item = Element;

    fn next(&mut self) -> Option<Element> {
        let bytes = self.s.as_bytes();
        // If the last element emitted was text, then there may be a non-text element waiting
        // to be emitted. In that case we do not consume a new byte.
        while self.element.is_none() && self.pos < bytes.len() {
            if self.in_ground
                && self.start + self.text_length == self.pos
                && self.s.is_char_boundary(self.pos)
            {
                if let Some(offset) = self.s[self.pos..].find('\x1b') {
                    self.text_length += offset;
                    self.pos += offset;
                } else {
                    self.text_length += bytes.len() - self.pos;
                    self.pos = bytes.len();
                    break;
                }
                if self.try_fast_csi(bytes) {
                    break;
                }
            }
            let b = bytes[self.pos];
            self.advance_vte(b);
        }

        if let Some(mut element) = self.element.take() {
            // There is a non-text element waiting to be emitted, but it may have preceding
            // text, which must be emitted first.
            if self.text_length > 0 {
                let start = self.start;
                self.start += self.text_length;
                self.text_length = 0;
                self.element = Some(element);
                return Some(Element::Text(start, self.start));
            }

            element.set_range(self.start, self.element_end);
            self.start = self.element_end;
            // Text that was parsed before it was clear that the element had ended.
            self.text_length = self.pos - self.element_end;

            return Some(element);
        }

        if self.text_length > 0 {
            self.text_length = 0;
            return Some(Element::Text(self.start, self.pos));
        }

        None
    }
}

// Based on https://github.com/alacritty/vte/blob/v0.9.0/examples/parselog.rs
impl anstyle_parse::Perform for Performer {
    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, byte: u8) {
        self.returned_to_ground = true;
        if ignore || intermediates.len() > 1 {
            self.element = Some(Element::Csi(0, 0));
            return;
        }

        let is_sgr = byte == b'm' && intermediates.is_empty();
        let element = if is_sgr {
            if params.is_empty() {
                // Attr::Reset
                // Probably doesn't need to be handled: https://github.com/dandavison/delta/pull/431#discussion_r536883568
                Some(Element::Csi(0, 0))
            } else {
                let style = if self.parse_styles {
                    ansi_term_style_from_sgr_parameters(&mut params.iter())
                } else {
                    ansi_term::Style::default()
                };
                Some(Element::Sgr(style, 0, 0))
            }
        } else {
            Some(Element::Csi(0, 0))
        };

        self.element = element;
    }

    fn print(&mut self, c: char) {
        self.returned_to_ground = true;
        self.text_length += c.len_utf8();
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, 0x18 | 0x1a) {
            self.returned_to_ground = true;
        }
        if self.in_escape {
            // CAN (0x18) and SUB (0x1a) cancel an in-progress escape sequence and return to
            // Ground. Emit the cancelled sequence so subsequent text starts at `pos`.
            // Other C0 control bytes stay inside the escape sequence and must not be counted
            // as preceding text.
            if matches!(byte, 0x18 | 0x1a) {
                self.element = Some(Element::Esc(0, 0));
            }
        } else if byte < 128 {
            // E.g. '\n'
            self.text_length += 1;
        }
    }

    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _byte: u8) {}

    fn put(&mut self, _byte: u8) {}

    fn unhook(&mut self) {
        self.returned_to_ground = true;
        self.element = Some(Element::Esc(0, 0));
    }

    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {
        self.returned_to_ground = true;
        self.element = Some(Element::Osc(0, 0));
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {
        self.returned_to_ground = true;
        self.element = Some(Element::Esc(0, 0));
    }
}

// Based on https://github.com/alacritty/alacritty/blob/9e71002e40d5487c6fa2571a3a3c4f5c8f679334/alacritty_terminal/src/ansi.rs#L1175
fn ansi_term_style_from_sgr_parameters<'a>(
    params: &mut impl Iterator<Item = &'a [u16]>,
) -> ansi_term::Style {
    let mut style = ansi_term::Style::new();
    while let Some(param) = params.next() {
        match param {
            // [0] => Some(Attr::Reset),
            [1] => style.is_bold = true,
            [2] => style.is_dimmed = true,
            [3] => style.is_italic = true,
            [4, ..] => style.is_underline = true,
            [5] => style.is_blink = true, // blink slow
            [6] => style.is_blink = true, // blink fast
            [7] => style.is_reverse = true,
            [8] => style.is_hidden = true,
            [9] => style.is_strikethrough = true,
            // [21] => Some(Attr::CancelBold),
            // [22] => Some(Attr::CancelBoldDim),
            // [23] => Some(Attr::CancelItalic),
            // [24] => Some(Attr::CancelUnderline),
            // [25] => Some(Attr::CancelBlink),
            // [27] => Some(Attr::CancelReverse),
            // [28] => Some(Attr::CancelHidden),
            // [29] => Some(Attr::CancelStrike),
            [30] => style.foreground = Some(ansi_term::Color::Black),
            [31] => style.foreground = Some(ansi_term::Color::Red),
            [32] => style.foreground = Some(ansi_term::Color::Green),
            [33] => style.foreground = Some(ansi_term::Color::Yellow),
            [34] => style.foreground = Some(ansi_term::Color::Blue),
            [35] => style.foreground = Some(ansi_term::Color::Purple),
            [36] => style.foreground = Some(ansi_term::Color::Cyan),
            [37] => style.foreground = Some(ansi_term::Color::White),
            [38] => {
                let mut iter = params.map(|param| param[0]);
                if let Some(color) = parse_sgr_color(&mut iter) {
                    style.foreground = Some(color);
                }
            }
            [38, params @ ..] => {
                let rgb_start = if params.len() > 4 { 2 } else { 1 };
                let rgb_iter = params[rgb_start..].iter().copied();
                let mut iter = iter::once(params[0]).chain(rgb_iter);

                if let Some(color) = parse_sgr_color(&mut iter) {
                    style.foreground = Some(color);
                }
            }
            // [39] => Some(Attr::Foreground(Color::Named(NamedColor::Foreground))),
            [40] => style.background = Some(ansi_term::Color::Black),
            [41] => style.background = Some(ansi_term::Color::Red),
            [42] => style.background = Some(ansi_term::Color::Green),
            [43] => style.background = Some(ansi_term::Color::Yellow),
            [44] => style.background = Some(ansi_term::Color::Blue),
            [45] => style.background = Some(ansi_term::Color::Purple),
            [46] => style.background = Some(ansi_term::Color::Cyan),
            [47] => style.background = Some(ansi_term::Color::White),
            [48] => {
                let mut iter = params.map(|param| param[0]);
                if let Some(color) = parse_sgr_color(&mut iter) {
                    style.background = Some(color);
                }
            }
            [48, params @ ..] => {
                let rgb_start = if params.len() > 4 { 2 } else { 1 };
                let rgb_iter = params[rgb_start..].iter().copied();
                let mut iter = iter::once(params[0]).chain(rgb_iter);
                if let Some(color) = parse_sgr_color(&mut iter) {
                    style.background = Some(color);
                }
            }
            // [49] => Some(Attr::Background(Color::Named(NamedColor::Background))),
            // "bright" colors. ansi_term doesn't offer a way to emit them as, e.g., 90m; instead
            // that would be 38;5;8.
            [90] => style.foreground = Some(ansi_term::Color::Fixed(8)),
            [91] => style.foreground = Some(ansi_term::Color::Fixed(9)),
            [92] => style.foreground = Some(ansi_term::Color::Fixed(10)),
            [93] => style.foreground = Some(ansi_term::Color::Fixed(11)),
            [94] => style.foreground = Some(ansi_term::Color::Fixed(12)),
            [95] => style.foreground = Some(ansi_term::Color::Fixed(13)),
            [96] => style.foreground = Some(ansi_term::Color::Fixed(14)),
            [97] => style.foreground = Some(ansi_term::Color::Fixed(15)),
            [100] => style.background = Some(ansi_term::Color::Fixed(8)),
            [101] => style.background = Some(ansi_term::Color::Fixed(9)),
            [102] => style.background = Some(ansi_term::Color::Fixed(10)),
            [103] => style.background = Some(ansi_term::Color::Fixed(11)),
            [104] => style.background = Some(ansi_term::Color::Fixed(12)),
            [105] => style.background = Some(ansi_term::Color::Fixed(13)),
            [106] => style.background = Some(ansi_term::Color::Fixed(14)),
            [107] => style.background = Some(ansi_term::Color::Fixed(15)),
            _ => {}
        };
    }
    style
}

// Based on https://github.com/alacritty/alacritty/blob/57c4ac9145a20fb1ae9a21102503458d3da06c7b/alacritty_terminal/src/ansi.rs#L1258
fn parse_sgr_color(params: &mut dyn Iterator<Item = u16>) -> Option<ansi_term::Color> {
    match params.next() {
        Some(2) => {
            let r = u8::try_from(params.next()?).ok()?;
            let g = u8::try_from(params.next()?).ok()?;
            let b = u8::try_from(params.next()?).ok()?;
            Some(ansi_term::Color::RGB(r, g, b))
        }
        Some(5) => Some(ansi_term::Color::Fixed(u8::try_from(params.next()?).ok()?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {

    use super::{AnsiElementIterator, Element};
    use crate::style;

    #[test]
    fn test_iterator_parse_git_style_strings() {
        for (git_style_string, git_output) in &*style::tests::GIT_STYLE_STRING_EXAMPLES {
            let mut it = AnsiElementIterator::new(git_output);

            if *git_style_string == "normal" {
                // This one has a different pattern
                assert!(
                    matches!(it.next().unwrap(), Element::Sgr(s, _, _) if s == ansi_term::Style::default())
                );
                assert!(
                    matches!(it.next().unwrap(), Element::Text(i, j) if &git_output[i..j] == "text")
                );
                assert!(
                    matches!(it.next().unwrap(), Element::Sgr(s, _, _) if s == ansi_term::Style::default())
                );
                continue;
            }

            // First element should be a style
            let element = it.next().unwrap();
            match element {
                Element::Sgr(style, _, _) => assert!(style::ansi_term_style_equality(
                    style,
                    style::Style::from_git_str(git_style_string).ansi_term_style
                )),
                _ => unreachable!(),
            }

            // Second element should be text: "+"
            assert!(matches!(
                it.next().unwrap(),
                Element::Text(i, j) if &git_output[i..j] == "+"));

            // Third element is the reset style
            assert!(matches!(
                it.next().unwrap(),
                Element::Sgr(s, _, _) if s == ansi_term::Style::default()));

            // Fourth element should be a style
            let element = it.next().unwrap();
            match element {
                Element::Sgr(style, _, _) => assert!(style::ansi_term_style_equality(
                    style,
                    style::Style::from_git_str(git_style_string).ansi_term_style
                )),
                _ => unreachable!(),
            }

            // Fifth element should be text: "text"
            assert!(matches!(
                it.next().unwrap(),
                Element::Text(i, j) if &git_output[i..j] == "text"));

            // Sixth element is the reset style
            assert!(matches!(
                it.next().unwrap(),
                Element::Sgr(s, _, _) if s == ansi_term::Style::default()));

            assert!(matches!(
                it.next().unwrap(),
                Element::Text(i, j) if &git_output[i..j] == "\n"));

            assert!(it.next().is_none());
        }
    }

    #[test]
    fn test_iterator_1() {
        let minus_line = "\x1b[31m0123\x1b[m\n";
        let actual_elements: Vec<Element> = AnsiElementIterator::new(minus_line).collect();
        assert_eq!(
            actual_elements,
            vec![
                Element::Sgr(
                    ansi_term::Style {
                        foreground: Some(ansi_term::Color::Red),
                        ..ansi_term::Style::default()
                    },
                    0,
                    5
                ),
                Element::Text(5, 9),
                Element::Sgr(ansi_term::Style::default(), 9, 12),
                Element::Text(12, 13),
            ]
        );
        assert_eq!("0123", &minus_line[5..9]);
        assert_eq!("\n", &minus_line[12..13]);
    }

    #[test]
    fn test_iterator_2() {
        let minus_line = "\x1b[31m0123\x1b[m456\n";
        let actual_elements: Vec<Element> = AnsiElementIterator::new(minus_line).collect();
        assert_eq!(
            actual_elements,
            vec![
                Element::Sgr(
                    ansi_term::Style {
                        foreground: Some(ansi_term::Color::Red),
                        ..ansi_term::Style::default()
                    },
                    0,
                    5
                ),
                Element::Text(5, 9),
                Element::Sgr(ansi_term::Style::default(), 9, 12),
                Element::Text(12, 16),
            ]
        );
        assert_eq!("0123", &minus_line[5..9]);
        assert_eq!("456\n", &minus_line[12..16]);
    }

    #[test]
    fn test_iterator_styled_non_ascii() {
        let s = "\x1b[31mバー\x1b[0m";
        let actual_elements: Vec<Element> = AnsiElementIterator::new(s).collect();
        assert_eq!(
            actual_elements,
            vec![
                Element::Sgr(
                    ansi_term::Style {
                        foreground: Some(ansi_term::Color::Red),
                        ..ansi_term::Style::default()
                    },
                    0,
                    5
                ),
                Element::Text(5, 11),
                Element::Sgr(ansi_term::Style::default(), 11, 15),
            ]
        );
        assert_eq!("バー", &s[5..11]);
    }

    #[test]
    fn test_iterator_erase_in_line() {
        let s = "\x1b[0Kあ.\x1b[m";
        let actual_elements: Vec<Element> = AnsiElementIterator::new(s).collect();
        assert_eq!(
            actual_elements,
            vec![
                Element::Csi(0, 4),
                Element::Text(4, 8),
                Element::Sgr(ansi_term::Style::default(), 8, 11),
            ]
        );
        assert_eq!("あ.", &s[4..8]);
    }

    #[test]
    fn test_iterator_erase_in_line_without_n() {
        let s = "\x1b[Kあ.\x1b[m";
        let actual_elements: Vec<Element> = AnsiElementIterator::new(s).collect();
        assert_eq!(
            actual_elements,
            vec![
                Element::Csi(0, 3),
                Element::Text(3, 7),
                Element::Sgr(ansi_term::Style::default(), 7, 10),
            ]
        );
        assert_eq!("あ.", &s[3..7]);
    }

    #[test]
    fn test_iterator_osc_hyperlinks_styled_non_ascii() {
        let s = "\x1b[38;5;4m\x1b]8;;file:///Users/dan/src/delta/src/ansi/mod.rs\x1b\\src/ansi/modバー.rs\x1b]8;;\x1b\\\x1b[0m\n";
        assert_eq!(&s[0..9], "\x1b[38;5;4m");
        assert_eq!(
            &s[9..58],
            "\x1b]8;;file:///Users/dan/src/delta/src/ansi/mod.rs\x1b"
        );
        assert_eq!(&s[58..59], "\\");
        assert_eq!(&s[59..80], "src/ansi/modバー.rs");
        assert_eq!(&s[80..86], "\x1b]8;;\x1b");
        assert_eq!(&s[86..87], "\\");
        assert_eq!(&s[87..91], "\x1b[0m");
        assert_eq!(&s[91..92], "\n");
        let actual_elements: Vec<Element> = AnsiElementIterator::new(s).collect();
        assert_eq!(
            actual_elements,
            vec![
                Element::Sgr(
                    ansi_term::Style {
                        foreground: Some(ansi_term::Color::Fixed(4)),
                        ..ansi_term::Style::default()
                    },
                    0,
                    9
                ),
                Element::Osc(9, 58),
                Element::Esc(58, 59),
                Element::Text(59, 80),
                Element::Osc(80, 86),
                Element::Esc(86, 87),
                Element::Sgr(ansi_term::Style::default(), 87, 91),
                Element::Text(91, 92),
            ]
        );
    }

    #[test]
    fn test_iterator_control_bytes_inside_escape_sequence() {
        use crate::ansi::strip_ansi_codes;

        assert_eq!(strip_ansi_codes("\x1b\u{fffd}\x00\x00N"), "");
        assert_eq!(strip_ansi_codes("a\x1b\u{fffd}\x00\x00Nb"), "ab");
        assert_eq!(strip_ansi_codes("a\x1b[\x18b"), "ab");
        assert_eq!(strip_ansi_codes("a\x1b\u{fffd}\x1ab\x1b[0mc"), "abc");
        assert_eq!(strip_ansi_codes("a\x1b[\u{fffd}!!mb\x1b[0mc"), "abc");
        assert_eq!(
            strip_ansi_codes("a\x1b\u{fffd}\x00\x00"),
            "a\x1b\u{fffd}\x00\x00"
        );
    }

    #[test]
    fn test_iterator_malformed_escape_sequence_before_multibyte_character() {
        use crate::ansi::strip_ansi_codes;

        // The parser drops these sequences without reporting them.
        assert_eq!(
            strip_ansi_codes("a\x1b[1<m\u{fffd}b\x1b[0mc"),
            "a\u{fffd}bc"
        );
        assert_eq!(strip_ansi_codes("\x1b[ 1m\u{fffd}\x1b[31mb"), "\u{fffd}b");
        // "✓" is e2 9c 93, and 9c ends a device control string.
        assert_eq!(strip_ansi_codes("a\x1bPq✓b\x1b[0mc"), "abc");
        assert_eq!(strip_ansi_codes("a\x1bX✓é\x1b[0mc"), "aéc");
        // From a gzip-compressed file that git shows as text.
        assert_eq!(strip_ansi_codes("\x1bX\u{b72d}\u{fffd}\x1bS"), "\u{fffd}");
    }

    #[test]
    fn test_iterator_fast_paths_match_vte_reference() {
        use anstyle_parse::{DefaultCharAccumulator, Parser};

        // Pure byte-by-byte VTE reference matching the original AnsiElementIterator.
        fn reference_elements(s: &str) -> Vec<Element> {
            let mut bytes = s.bytes();
            let mut machine = Parser::<DefaultCharAccumulator>::new();
            let mut element: Option<Element> = None;
            let mut element_end = 0usize;
            let mut text_length = 0usize;
            let mut start = 0usize;
            let mut pos = 0usize;
            let mut out = Vec::new();
            loop {
                while element.is_none() {
                    match bytes.next() {
                        Some(b) => {
                            let mut performer = super::Performer {
                                in_escape: start + text_length < pos,
                                parse_styles: true,
                                ..super::Performer::default()
                            };
                            machine.advance(&mut performer, b);
                            element = performer.element;
                            pos += 1;

                            if element.is_some() {
                                while matches!(bytes.clone().next(), Some(0x80..=0xbf)) {
                                    bytes.next();
                                    pos += 1;
                                }
                                element_end = pos;
                            } else if performer.text_length > 0 {
                                let text_start = pos - performer.text_length;
                                if start + text_length < text_start {
                                    element = Some(Element::Esc(0, 0));
                                    element_end = text_start;
                                    continue;
                                }
                            }
                            text_length += performer.text_length;
                        }
                        None => break,
                    }
                }
                if let Some(mut el) = element.take() {
                    if text_length > 0 {
                        let s0 = start;
                        start += text_length;
                        text_length = 0;
                        element = Some(el);
                        out.push(Element::Text(s0, start));
                        continue;
                    }
                    el.set_range(start, element_end);
                    start = element_end;
                    text_length = pos - element_end;
                    out.push(el);
                    continue;
                }
                if text_length > 0 {
                    text_length = 0;
                    out.push(Element::Text(start, pos));
                    continue;
                }
                break;
            }
            out
        }

        let sgr_32_params = format!("a\x1b[{}mb", ";".repeat(31));
        let sgr_32_red = format!("a\x1b[{}31mb", ";".repeat(31));
        let sgr_33_params = format!("a\x1b[{}mb", ";".repeat(32));
        let sgr_34_params = format!("a\x1b[{}mb", ";".repeat(33));
        let sgr_32_colons = format!("a\x1b[{}mb", ":".repeat(31));
        let sgr_33_colons = format!("a\x1b[{}mb", ":".repeat(32));
        let long_plain = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let cases: Vec<&str> = vec![
            "",
            long_plain,
            "plain\x7fdel\x00nul\x18can\x1asub\n",
            "バー日本語テキスト",
            "\x1b[m",
            "\x1b[0m",
            "\x1b[;31mred\x1b[31;m",
            "\x1b[99999moverflow\x1b[0m",
            "\x1b[38;2;248;248;242;48;2;40;42;54mtruecolor\x1b[0m",
            "\x1b[38;5;196;1;3;4;7;9mstyled\x1b[0m",
            "\x1b[4:3mundercurl\x1b[38:2::10:20:30mcolon\x1b[0m",
            "\x1b[0K\x1b[K\x1b[@\x1b[~after",
            "\x1b[?25lprivate\x1b[ 1mintermediate\x1b[0m",
            "\x1b[31\x00mc0_in_csi\x1b[31\x18cancelled",
            "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\tail",
            "\x1b]0;window title\x07after_bel",
            "\x1bPqdata\x1b\\after_dcs_st",
            "\x1bPqdata\x18after_dcs_can",
            "prefix\x1b[31",
            "a\x1b[1<mバー\x1b[0mc",
            "a\x1b[1<m\u{fffd}b\x1b[0mc",
            "\x1b[ 1m\u{fffd}\x1b[31mb",
            "a\x1bPq✓b\x1b[0mc",
            "a\x1bX✓é\x1b[0mc",
            "\x1bX\u{b72d}\u{fffd}\x1bS",
            "a\x1b[1<m\nb\x1b[0mc",
            "a\x1b[1<m\x1b[0mb",
            "a\x1bPq\u{1c000}b\x1b[0mc",
            "a\x1bX\u{1c000}b\x1b[0mc",
            "a\x1b[1<m",
            "a\x1b\u{fffd}\x00\x00Nb",
            &sgr_32_params,
            &sgr_32_red,
            &sgr_33_params,
            &sgr_34_params,
            &sgr_32_colons,
            &sgr_33_colons,
        ];

        for s in cases {
            let expected = reference_elements(s);
            let actual: Vec<Element> = AnsiElementIterator::new(s).collect();
            assert_eq!(actual, expected, "AnsiElementIterator::new({s:?})");

            let no_style: Vec<Element> = AnsiElementIterator::new_without_styles(s).collect();
            let erase_style = |el: Element| match el {
                Element::Sgr(_, a, b) => Element::Sgr(ansi_term::Style::default(), a, b),
                other => other,
            };
            let expected_no_style: Vec<Element> = expected.into_iter().map(erase_style).collect();
            assert_eq!(
                no_style, expected_no_style,
                "AnsiElementIterator::new_without_styles({s:?})"
            );
        }
    }
}
