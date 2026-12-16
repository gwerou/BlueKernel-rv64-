// Copyright (c) 2025 vivo Mobile Communication Co., Ltd.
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

extern crate librs;
extern crate rsrt;
use std::{
    io::{self, Read, Write},
    thread,
};

mod commands;
use commands::COMMANDS;
use librs::{
    line::{ByteSink, Editor, Event},
    tty,
};

#[cfg(not(enable_vfs))]
compile_error!("Shell app requires vfs to run. Please enable vfs in Kconfig.");

fn main() {
    thread::Builder::new()
        .name("shell".to_string())
        .stack_size(65536)
        .spawn(move || {
            // Take the console before the greeting goes out: a reader that
            // starts typing as soon as it sees the banner must already be
            // talking to a raw, unechoed line rather than the canonical one.
            let _raw = RawMode::enter(0);
            println!("Hello, shell!");
            shell_loop();
        })
        .unwrap()
        .join()
        .unwrap();
}

/// The console as a byte sink: escape sequences go out exactly as written.
///
/// `std`'s stdout is line buffered and a redraw carries no newline, so every
/// write is flushed to reach the terminal now rather than at the next line.
struct Console;

impl ByteSink for Console {
    fn write_bytes(&mut self, bytes: &[u8]) -> Option<usize> {
        let mut out = io::stdout();
        out.write_all(bytes).ok()?;
        out.flush().ok()?;
        Some(bytes.len())
    }
}

/// The console in raw mode for as long as this guard lives.
///
/// Raw means `ICANON` and `ECHO` off: the tty hands over each byte the moment
/// it arrives and stays quiet, so the editor in `librs::line` owns both the
/// echoing and the line discipline. Dropping the guard puts the terminal back
/// the way it was found, including on an early return.
struct RawMode {
    fd: i32,
    saved: tty::Termios,
}

impl RawMode {
    /// Switch `fd` to raw mode, keeping the settings to restore.
    ///
    /// `None` when the descriptor has no line settings to begin with; the
    /// caller keeps going and the editor sees whatever the tty gives it.
    fn enter(fd: i32) -> Option<Self> {
        let saved = tty::get(fd).ok()?;
        let mut raw = saved;
        raw.lflag &= !(tty::ICANON | tty::ECHO);
        tty::set(fd, &raw).ok()?;
        Some(Self { fd, saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = tty::set(self.fd, &self.saved);
    }
}

fn shell_loop() {
    let mut editor = Editor::new();
    let mut console = Console;
    let mut stdin = io::stdin();
    'session: loop {
        let _ = console.write_bytes(b"> ");
        let mut byte = [0u8; 1];
        loop {
            match stdin.read(&mut byte) {
                Ok(0) => break 'session,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break 'session,
            }
            match editor.feed(byte[0]) {
                Event::Idle => {}
                Event::Redraw => {
                    editor.render(&mut console);
                }
                Event::Tab => complete(&mut editor, &mut console),
                Event::Interrupt => {
                    let _ = console.write_bytes(b"^C\r\n");
                    editor.reset();
                    break;
                }
                Event::Eof => {
                    let _ = console.write_bytes(b"\r\n");
                    break 'session;
                }
                Event::Submit => {
                    let _ = console.write_bytes(b"\r\n");
                    let line = String::from_utf8_lossy(editor.line()).into_owned();
                    editor.reset();
                    if !run_line(&line) {
                        break 'session;
                    }
                    break;
                }
            }
        }
    }
}

/// Run one command line; returns `false` when it asked the shell to exit.
fn run_line(line: &str) -> bool {
    let input = line.trim();
    if input == "exit" {
        return false;
    }
    if input.is_empty() {
        return true;
    }

    let parts: Vec<&str> = input.split_whitespace().collect();
    let cmd = parts[0];
    let args = &parts[1..];
    match COMMANDS.get(cmd) {
        Some(info) => {
            if let Err(e) = (info.handler)(args) {
                println!("Error: {}", e);
            }
        }
        None => println!("Unknown command: {}", cmd),
    }
    true
}

/// Extend the word before the cursor to the longest prefix every command
/// name starting with it shares, and redraw.
///
/// The bytes go back through [`Editor::feed`] as if they had been typed, so
/// completion uses the same insert path as the keyboard.
fn complete(editor: &mut Editor, console: &mut Console) {
    let cursor = editor.cursor();
    let start = editor.line()[..cursor]
        .iter()
        .rposition(|&b| b == b' ')
        .map_or(0, |space| space + 1);
    let word = &editor.line()[start..cursor];

    let mut shared: Option<&str> = None;
    for (name, _) in COMMANDS.entries() {
        let name: &str = name;
        if !name.as_bytes().starts_with(word) {
            continue;
        }
        shared = match shared {
            None => Some(name),
            Some(prefix) => Some(common_prefix(prefix, name)),
        };
    }

    let word_len = word.len();
    let Some(candidate) = shared else { return };
    for &byte in &candidate.as_bytes()[word_len..] {
        editor.feed(byte);
    }
    editor.render(console);
}

/// The longest common prefix of `a` and `b`.
fn common_prefix<'a>(a: &'a str, b: &str) -> &'a str {
    let common = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    &a[..common]
}
