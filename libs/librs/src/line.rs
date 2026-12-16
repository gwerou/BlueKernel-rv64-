// Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//       http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Line editing for a terminal in raw mode.
//!
//! With `ICANON` and `ECHO` off the terminal hands the reader one byte at a
//! time and echoes nothing, so everything a canonical line discipline used to
//! do — collecting a line, erasing a character, walking a history list — has to
//! happen here. This module is that state machine and nothing else: it takes
//! bytes in, says what the caller should do, and can render the line as escape
//! sequences. It touches no descriptor, no allocator and no clock, which is
//! what makes it testable in the kernel's own unit tests and reusable by both
//! the shell and a freestanding payload.
//!
//! The caller owns the prompt and the terminal: write the prompt, feed every
//! byte read back to [`Editor::feed`], and on [`Event::Redraw`] write whatever
//! [`Editor::render`] produces. A redraw is a carriage return, an erase to end
//! of line, the line itself and a cursor reposition — no full-screen clear, so
//! the screen does not flicker and the scrollback survives.
//!
//! Input is expected to be ASCII or UTF-8: the editor counts bytes as columns,
//! so a multi-byte character is echoed verbatim but its cursor arithmetic is
//! per byte. That is the same trade a serial console with no `wcwidth` makes,
//! and every key a shell needs is ASCII.

/// Longest line the editor holds, in bytes.
pub const MAX_LINE: usize = 128;
/// How many submitted lines the up and down arrows can reach.
pub const MAX_HISTORY: usize = 8;

/// What the caller should do after handing the editor one byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    /// Nothing changed: keep reading.
    Idle,
    /// The line or the cursor moved: write [`Editor::render`].
    Redraw,
    /// `Enter` (or `Ctrl-J`): the line is complete, read [`Editor::line`].
    Submit,
    /// `Tab`: completion is the caller's business, the buffer is unchanged.
    Tab,
    /// `Ctrl-C`: the line was abandoned.
    Interrupt,
    /// `Ctrl-D` on an empty line: the terminal reached end of input.
    Eof,
}

/// A sink for terminal bytes.
///
/// [`core::fmt::Write`] writes `char`s, which would re-encode the bytes the
/// user typed; a terminal wants the bytes themselves, so the editor takes this
/// instead. Returning `None` reports a write error and stops the render.
pub trait ByteSink {
    /// Append `bytes`, returning how many were consumed.
    fn write_bytes(&mut self, bytes: &[u8]) -> Option<usize>;
}

impl ByteSink for &mut [u8] {
    fn write_bytes(&mut self, bytes: &[u8]) -> Option<usize> {
        if bytes.len() > self.len() {
            return None;
        }
        let (head, tail) = core::mem::take(self).split_at_mut(bytes.len());
        head.copy_from_slice(bytes);
        *self = tail;
        Some(bytes.len())
    }
}

/// Where the escape-sequence decoder is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    /// Ordinary input.
    Ground,
    /// Saw `ESC`: the next byte picks the sequence family.
    Escape,
    /// Saw `ESC [`: collecting numeric parameters until a final byte.
    Csi,
}

/// The keys the decoder recognises beyond a printable character.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Key {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    /// A sequence that parsed but means nothing here.
    Unknown,
}

/// A raw-mode line editor over fixed buffers.
pub struct Editor {
    line: [u8; MAX_LINE],
    len: usize,
    cursor: usize,
    history: [[u8; MAX_LINE]; MAX_HISTORY],
    history_len: [usize; MAX_HISTORY],
    /// Where the next submitted line lands.
    history_next: usize,
    /// Valid entries, saturating at [`MAX_HISTORY`].
    history_count: usize,
    /// Position while walking history; `None` while editing a fresh line.
    browsing: Option<usize>,
    /// The line that was being edited when history walking started.
    pending: [u8; MAX_LINE],
    pending_len: usize,
    state: State,
    /// Numeric parameter of the pending CSI sequence.
    param: u16,
    /// Whether a parameter was seen, so `ESC [ ~` and `ESC [ 3 ~` differ.
    has_param: bool,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    /// An empty editor with no history.
    pub const fn new() -> Self {
        Self {
            line: [0; MAX_LINE],
            len: 0,
            cursor: 0,
            history: [[0; MAX_LINE]; MAX_HISTORY],
            history_len: [0; MAX_HISTORY],
            history_next: 0,
            history_count: 0,
            browsing: None,
            pending: [0; MAX_LINE],
            pending_len: 0,
            state: State::Ground,
            param: 0,
            has_param: false,
        }
    }

    /// The line as it stands, without a terminator.
    pub fn line(&self) -> &[u8] {
        &self.line[..self.len]
    }

    /// Byte offset of the cursor inside [`Editor::line`].
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Number of lines kept in the history ring.
    pub fn history_count(&self) -> usize {
        self.history_count
    }

    /// History entry `index` in chronological order (0 is the oldest).
    pub fn history_line(&self, index: usize) -> Option<&[u8]> {
        if index >= self.history_count {
            return None;
        }
        Some(self.history_entry(self.history_count - 1 - index))
    }

    /// Add `line` to the history ring without editing the current line.
    ///
    /// Used to restore a previously saved history; consecutive duplicates
    /// are skipped just like [`Editor::remember`] does for submissions.
    pub fn push_history(&mut self, line: &[u8]) {
        if line.is_empty() || line.len() > MAX_LINE {
            return;
        }
        if self.history_count > 0 && self.history_entry(0) == line {
            return;
        }
        let slot = self.history_next;
        self.history[slot][..line.len()].copy_from_slice(line);
        self.history_len[slot] = line.len();
        self.history_next = (slot + 1) % MAX_HISTORY;
        if self.history_count < MAX_HISTORY {
            self.history_count += 1;
        }
    }

    /// Forget the current line and any history walk.
    ///
    /// Call this after consuming a submitted line, or after `Ctrl-C`, so the
    /// next [`Editor::feed`] starts clean. History is kept.
    pub fn reset(&mut self) {
        self.len = 0;
        self.cursor = 0;
        self.browsing = None;
        self.pending_len = 0;
        self.state = State::Ground;
        self.param = 0;
        self.has_param = false;
    }

    /// Feed one byte from the terminal and say what the caller should do.
    pub fn feed(&mut self, byte: u8) -> Event {
        match self.state {
            State::Ground => self.feed_ground(byte),
            State::Escape => {
                self.state = State::Ground;
                match byte {
                    // `ESC [` starts a CSI sequence; `ESC O` is the SS3 form
                    // some terminals send for the arrows and Home/End.
                    b'[' | b'O' => {
                        self.state = State::Csi;
                        self.param = 0;
                        self.has_param = false;
                        Event::Idle
                    }
                    // `ESC ESC` or a stray `ESC x` cancels silently.
                    _ => Event::Idle,
                }
            }
            State::Csi => self.feed_csi(byte),
        }
    }

    /// Write the line as a cursor-addressed redraw.
    ///
    /// The sequence is `\r`, erase-to-end-of-line, the text, then a move-left
    /// of however many columns lie between the cursor and the end. Sending it
    /// only when the display actually changed is what keeps a serial console
    /// from flickering.
    pub fn render(&self, sink: &mut impl ByteSink) -> bool {
        // `\r` homes the column; `ESC [ K` erases whatever the previous,
        // longer line left behind.
        if sink.write_bytes(b"\r\x1b[K").is_none() {
            return false;
        }
        if sink.write_bytes(self.line()).is_none() {
            return false;
        }
        let back = self.len - self.cursor;
        if back == 0 {
            return true;
        }
        let mut seq = [0u8; 8];
        seq[0] = 0x1b;
        seq[1] = b'[';
        let mut used = 2;
        used += decimal(&mut seq[used..], back as u16);
        seq[used] = b'D';
        sink.write_bytes(&seq[..used + 1]).is_some()
    }

    /// Map a change flag to the event the caller should act on.
    fn changed(changed: bool) -> Event {
        if changed {
            Event::Redraw
        } else {
            Event::Idle
        }
    }

    fn feed_ground(&mut self, byte: u8) -> Event {
        match byte {
            0x1b => {
                self.state = State::Escape;
                Event::Idle
            }
            b'\r' | b'\n' => {
                self.remember();
                Event::Submit
            }
            0x7f | 0x08 => Self::changed(self.backspace()),
            b'\t' => Event::Tab,
            0x03 => {
                self.reset();
                Event::Interrupt
            }
            0x04 => {
                // `Ctrl-D` on an empty line ends input, the way a canonical
                // terminal reports end of file.
                if self.len == 0 {
                    Event::Eof
                } else {
                    Self::changed(self.delete_at_cursor())
                }
            }
            0x01 => Self::changed(self.set_cursor(0)),
            0x05 => Self::changed(self.set_cursor(self.len)),
            0x02 => Self::changed(self.move_left()),
            0x06 => Self::changed(self.move_right()),
            0x0b => {
                // `Ctrl-K`: drop everything from the cursor to the end.
                let changed = self.cursor < self.len;
                self.len = self.cursor;
                Self::changed(changed)
            }
            0x15 => {
                // `Ctrl-U`: drop the whole line.
                let changed = self.len != 0;
                self.len = 0;
                self.cursor = 0;
                Self::changed(changed)
            }
            0x17 => Self::changed(self.kill_word()),
            0x20..=0x7e => Self::changed(self.insert(byte)),
            0x80..=0xff => Self::changed(self.insert(byte)),
            _ => Event::Idle,
        }
    }

    fn feed_csi(&mut self, byte: u8) -> Event {
        match byte {
            b'0'..=b'9' => {
                self.param = self
                    .param
                    .saturating_mul(10)
                    .saturating_add((byte - b'0') as u16);
                self.has_param = true;
                Event::Idle
            }
            b';' => {
                // Multi-parameter sequences (`ESC [ 1 ; 5 C` and friends) only
                // matter here for their final byte, so the last number wins.
                self.has_param = true;
                Event::Idle
            }
            0x40..=0x7e => {
                self.state = State::Ground;
                let key = match byte {
                    b'A' => Key::Up,
                    b'B' => Key::Down,
                    b'C' => Key::Right,
                    b'D' => Key::Left,
                    b'H' => Key::Home,
                    b'F' => Key::End,
                    b'~' => self.tilde_key(),
                    _ => Key::Unknown,
                };
                self.apply(key)
            }
            // A malformed sequence loses its meaning; drop back to the ground
            // state rather than swallowing the rest of the line.
            _ => {
                self.state = State::Ground;
                Event::Idle
            }
        }
    }

    /// The `ESC [ <n> ~` family, whose number says which key it is.
    fn tilde_key(&self) -> Key {
        if !self.has_param {
            return Key::Unknown;
        }
        match self.param {
            1 | 7 => Key::Home,
            4 | 8 => Key::End,
            3 => Key::Delete,
            _ => Key::Unknown,
        }
    }

    fn apply(&mut self, key: Key) -> Event {
        match key {
            Key::Left => Self::changed(self.move_left()),
            Key::Right => Self::changed(self.move_right()),
            Key::Home => Self::changed(self.set_cursor(0)),
            Key::End => Self::changed(self.set_cursor(self.len)),
            Key::Delete => Self::changed(self.delete_at_cursor()),
            Key::Up => Self::changed(self.history_up()),
            Key::Down => Self::changed(self.history_down()),
            Key::Unknown => Event::Idle,
        }
    }

    fn insert(&mut self, byte: u8) -> bool {
        if self.len == MAX_LINE {
            return false;
        }
        self.line
            .copy_within(self.cursor..self.len, self.cursor + 1);
        self.line[self.cursor] = byte;
        self.cursor += 1;
        self.len += 1;
        true
    }

    fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.line
            .copy_within(self.cursor..self.len, self.cursor - 1);
        self.cursor -= 1;
        self.len -= 1;
        true
    }

    fn delete_at_cursor(&mut self) -> bool {
        if self.cursor == self.len {
            return false;
        }
        self.line
            .copy_within(self.cursor + 1..self.len, self.cursor);
        self.len -= 1;
        true
    }

    fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        true
    }

    fn move_right(&mut self) -> bool {
        if self.cursor == self.len {
            return false;
        }
        self.cursor += 1;
        true
    }

    fn set_cursor(&mut self, at: usize) -> bool {
        if self.cursor == at {
            return false;
        }
        self.cursor = at;
        true
    }

    /// Delete the word before the cursor, spaces included.
    fn kill_word(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let mut start = self.cursor;
        while start > 0 && self.line[start - 1] == b' ' {
            start -= 1;
        }
        while start > 0 && self.line[start - 1] != b' ' {
            start -= 1;
        }
        self.line.copy_within(self.cursor..self.len, start);
        self.len -= self.cursor - start;
        self.cursor = start;
        true
    }

    fn remember(&mut self) {
        if self.len == 0 {
            return;
        }
        if self.history_count > 0 && self.history_entry(0) == self.line() {
            return;
        }
        let slot = self.history_next;
        let len = self.len;
        self.history[slot][..len].copy_from_slice(&self.line[..len]);
        self.history_len[slot] = len;
        self.history_next = (slot + 1) % MAX_HISTORY;
        if self.history_count < MAX_HISTORY {
            self.history_count += 1;
        }
    }

    /// History entry `index`, counting backwards from the newest.
    fn history_entry(&self, index: usize) -> &[u8] {
        let slot = (self.history_next + MAX_HISTORY - 1 - index) % MAX_HISTORY;
        &self.history[slot][..self.history_len[slot]]
    }

    fn history_up(&mut self) -> bool {
        let next = match self.browsing {
            None => 0,
            Some(index) => index + 1,
        };
        if next >= self.history_count {
            return false;
        }
        if self.browsing.is_none() {
            let len = self.len;
            self.pending[..len].copy_from_slice(&self.line[..len]);
            self.pending_len = self.len;
        }
        self.browsing = Some(next);
        self.restore(self.history_slot(next));
        true
    }

    fn history_down(&mut self) -> bool {
        let index = match self.browsing {
            None => return false,
            Some(index) => index,
        };
        if index == 0 {
            self.browsing = None;
            let len = self.pending_len;
            self.pending_len = 0;
            self.line[..len].copy_from_slice(&self.pending[..len]);
            self.len = len;
            self.cursor = len;
            return true;
        }
        self.browsing = Some(index - 1);
        self.restore(self.history_slot(index - 1));
        true
    }

    /// Ring position of history entry `index`, counting back from the newest.
    fn history_slot(&self, index: usize) -> usize {
        (self.history_next + MAX_HISTORY - 1 - index) % MAX_HISTORY
    }

    fn restore(&mut self, slot: usize) {
        let len = self.history_len[slot];
        self.line[..len].copy_from_slice(&self.history[slot][..len]);
        self.len = len;
        self.cursor = len;
    }
}

/// Write `value` in decimal into `out`, returning the digit count.
fn decimal(out: &mut [u8], mut value: u16) -> usize {
    let mut digits = [0u8; 5];
    let mut count = 0;
    if value == 0 {
        out[0] = b'0';
        return 1;
    }
    while value > 0 {
        digits[count] = b'0' + (value % 10) as u8;
        value /= 10;
        count += 1;
    }
    for (index, digit) in digits[..count].iter().rev().enumerate() {
        out[index] = *digit;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    // The crate is `no_std` and its test runner collects `#[test_case]`
    // functions (see `librs_test_runner`). The builtin `#[test]` would make
    // rustc link libtest, whose `std` collides with `rsrt`'s `panic_impl`.
    use blueos_test_macro::test;

    /// A sink over a fixed buffer, so a test can compare whole sequences.
    struct Capture {
        len: usize,
        buf: [u8; 512],
    }

    impl Capture {
        fn new() -> Self {
            Self {
                len: 0,
                buf: [0; 512],
            }
        }

        fn text(&self) -> &[u8] {
            &self.buf[..self.len]
        }
    }

    impl ByteSink for Capture {
        fn write_bytes(&mut self, bytes: &[u8]) -> Option<usize> {
            let end = self.len + bytes.len();
            if end > self.buf.len() {
                return None;
            }
            self.buf[self.len..end].copy_from_slice(bytes);
            self.len = end;
            Some(bytes.len())
        }
    }

    fn type_bytes(editor: &mut Editor, bytes: &[u8]) {
        for byte in bytes {
            assert_ne!(editor.feed(*byte), Event::Submit);
        }
    }

    fn press(editor: &mut Editor, sequence: &[u8]) -> Event {
        let mut event = Event::Idle;
        for byte in sequence {
            event = editor.feed(*byte);
        }
        event
    }

    #[test]
    fn printable_bytes_build_a_line() {
        let mut editor = Editor::new();
        assert_eq!(editor.feed(b'l'), Event::Redraw);
        assert_eq!(editor.feed(b's'), Event::Redraw);
        assert_eq!(editor.line(), b"ls");
        assert_eq!(editor.cursor(), 2);
        assert_eq!(editor.feed(b'\r'), Event::Submit);
        assert_eq!(editor.line(), b"ls");
    }

    #[test]
    fn backspace_erases_before_the_cursor() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"lab");
        assert_eq!(editor.feed(0x7f), Event::Redraw);
        assert_eq!(editor.line(), b"la");
        // An empty line has nothing to erase, and the caller must not redraw.
        let mut empty = Editor::new();
        assert_eq!(empty.feed(0x7f), Event::Idle);
    }

    #[test]
    fn arrows_move_and_text_inserts_at_the_cursor() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"ac");
        // `ESC [ D` is Left: the cursor sits between `a` and `c`.
        assert_eq!(press(&mut editor, b"\x1b[D"), Event::Redraw);
        assert_eq!(editor.cursor(), 1);
        assert_eq!(editor.feed(b'b'), Event::Redraw);
        assert_eq!(editor.line(), b"abc");
        assert_eq!(editor.cursor(), 2);
        // At the start Left is a no-op, so nothing is redrawn.
        assert_eq!(press(&mut editor, b"\x1b[H"), Event::Redraw);
        assert_eq!(press(&mut editor, b"\x1b[D"), Event::Idle);
    }

    #[test]
    fn delete_key_removes_the_character_under_the_cursor() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"abc");
        press(&mut editor, b"\x1b[D");
        press(&mut editor, b"\x1b[D");
        assert_eq!(editor.cursor(), 1);
        assert_eq!(press(&mut editor, b"\x1b[3~"), Event::Redraw);
        assert_eq!(editor.line(), b"ac");
        assert_eq!(editor.cursor(), 1);
        // `ESC [ 1 ~` is the other spelling of Home.
        assert_eq!(press(&mut editor, b"\x1b[1~"), Event::Redraw);
        assert_eq!(editor.cursor(), 0);
    }

    #[test]
    fn home_end_and_control_keys_edit_the_line() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"one two");
        // `Ctrl-W` deletes the word before the cursor.
        assert_eq!(editor.feed(0x17), Event::Redraw);
        assert_eq!(editor.line(), b"one ");
        // `Ctrl-U` clears what is left.
        assert_eq!(editor.feed(0x15), Event::Redraw);
        assert_eq!(editor.line(), b"");
        type_bytes(&mut editor, b"keep this");
        press(&mut editor, b"\x1b[H");
        // `Ctrl-K` from the start drops the whole line.
        assert_eq!(editor.feed(0x0b), Event::Redraw);
        assert_eq!(editor.line(), b"");
        // `Ctrl-E` returns to the end on a line that has content.
        type_bytes(&mut editor, b"tail");
        editor.feed(0x01);
        assert_eq!(editor.cursor(), 0);
        assert_eq!(editor.feed(0x05), Event::Redraw);
        assert_eq!(editor.cursor(), 4);
    }

    #[test]
    fn history_walks_back_and_forth() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"first");
        assert_eq!(editor.feed(b'\r'), Event::Submit);
        editor.reset();
        type_bytes(&mut editor, b"second");
        assert_eq!(editor.feed(b'\r'), Event::Submit);
        editor.reset();

        // Newest first.
        assert_eq!(press(&mut editor, b"\x1b[A"), Event::Redraw);
        assert_eq!(editor.line(), b"second");
        press(&mut editor, b"\x1b[A");
        assert_eq!(editor.line(), b"first");
        // Past the oldest entry there is nothing to show.
        assert_eq!(press(&mut editor, b"\x1b[A"), Event::Idle);
        assert_eq!(editor.line(), b"first");

        press(&mut editor, b"\x1b[B");
        assert_eq!(editor.line(), b"second");
        assert_eq!(press(&mut editor, b"\x1b[B"), Event::Redraw);
        // Back at the bottom the line being edited returns.
        assert_eq!(editor.line(), b"");
        assert_eq!(editor.cursor(), 0);
    }

    #[test]
    fn history_keeps_the_line_under_construction() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"old");
        editor.feed(b'\r');
        editor.reset();
        type_bytes(&mut editor, b"half");
        press(&mut editor, b"\x1b[A");
        assert_eq!(editor.line(), b"old");
        press(&mut editor, b"\x1b[B");
        assert_eq!(editor.line(), b"half");
    }

    #[test]
    fn repeated_lines_are_remembered_once() {
        let mut editor = Editor::new();
        for _ in 0..3 {
            type_bytes(&mut editor, b"same");
            editor.feed(b'\r');
            editor.reset();
        }
        press(&mut editor, b"\x1b[A");
        assert_eq!(editor.line(), b"same");
        assert_eq!(press(&mut editor, b"\x1b[A"), Event::Idle);
    }

    #[test]
    fn ctrl_c_abandons_the_line_and_ctrl_d_ends_input() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"oops");
        assert_eq!(editor.feed(0x03), Event::Interrupt);
        assert_eq!(editor.line(), b"");
        assert_eq!(editor.feed(0x04), Event::Eof);
        type_bytes(&mut editor, b"xy");
        // At the end of a non-empty line there is nothing under the cursor.
        assert_eq!(editor.feed(0x04), Event::Idle);
        // One step left, `Ctrl-D` deletes the character it lands on.
        press(&mut editor, b"\x1b[D");
        assert_eq!(editor.feed(0x04), Event::Redraw);
        assert_eq!(editor.line(), b"x");
        assert_eq!(editor.cursor(), 1);
    }

    #[test]
    fn tab_is_reported_without_touching_the_line() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"ec");
        assert_eq!(editor.feed(b'\t'), Event::Tab);
        assert_eq!(editor.line(), b"ec");
    }

    #[test]
    fn render_erases_then_repositions_the_cursor() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"hi");
        let mut capture = Capture::new();
        assert!(editor.render(&mut capture));
        assert_eq!(capture.text(), b"\r\x1b[Khi");

        press(&mut editor, b"\x1b[D");
        let mut capture = Capture::new();
        assert!(editor.render(&mut capture));
        assert_eq!(capture.text(), b"\r\x1b[Khi\x1b[1D");

        let mut editor = Editor::new();
        type_bytes(&mut editor, b"abcde");
        press(&mut editor, b"\x1b[H");
        let mut capture = Capture::new();
        assert!(editor.render(&mut capture));
        assert_eq!(capture.text(), b"\r\x1b[Kabcde\x1b[5D");
    }

    #[test]
    fn render_reports_a_short_sink() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"toolong");
        let mut short = [0u8; 4];
        let mut sink: &mut [u8] = &mut short;
        assert!(!editor.render(&mut sink));
    }

    #[test]
    fn a_garbage_escape_sequence_inserts_nothing() {
        let mut editor = Editor::new();
        type_bytes(&mut editor, b"ok");
        assert_eq!(press(&mut editor, b"\x1b[9z"), Event::Idle);
        assert_eq!(editor.line(), b"ok");
        // And the decoder goes back to accepting text.
        assert_eq!(editor.feed(b'!'), Event::Redraw);
        assert_eq!(editor.line(), b"ok!");
    }

    #[test]
    fn a_full_line_refuses_more_input() {
        let mut editor = Editor::new();
        for _ in 0..MAX_LINE {
            assert_eq!(editor.feed(b'a'), Event::Redraw);
        }
        assert_eq!(editor.feed(b'b'), Event::Idle);
        assert_eq!(editor.line().len(), MAX_LINE);
    }

    #[test]
    fn decimal_writes_shortest_form() {
        let mut out = [0u8; 8];
        assert_eq!(decimal(&mut out, 0), 1);
        assert_eq!(&out[..1], b"0");
        assert_eq!(decimal(&mut out, 7), 1);
        assert_eq!(&out[..1], b"7");
        assert_eq!(decimal(&mut out, 128), 3);
        assert_eq!(&out[..3], b"128");
    }
}
