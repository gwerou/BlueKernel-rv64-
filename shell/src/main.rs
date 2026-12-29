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

extern crate libc;
extern crate librs;
// The kernel-app build links the BlueOS runtime through `rsrt`; a standalone
// user-mode ELF gets the same services from its statically linked `librs` copy.
#[cfg(not(shell_elf_user))]
extern crate rsrt;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::fd::IntoRawFd,
};
// The user-mode ELF runs on its main thread; see `main`.
#[cfg(not(shell_elf_user))]
use std::thread;

mod commands;
#[cfg(shell_elf_user)]
mod external;
use commands::COMMANDS;
use librs::{
    line::{ByteSink, Editor, Event},
    tty,
};

#[cfg(not(enable_vfs))]
compile_error!("Shell app requires vfs to run. Please enable vfs in Kconfig.");

fn main() {
    // `CreateThread` is not available to a user-mode ELF yet: the spawn
    // arguments carry hooks the kernel calls as function pointers, which a
    // user image cannot hand out. Run the shell on the main thread instead;
    // `execve` sizes the initial user stack for it.
    #[cfg(shell_elf_user)]
    run();
    #[cfg(not(shell_elf_user))]
    thread::Builder::new()
        .name("shell".to_string())
        .stack_size(65536)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap();
}

fn run() {
    // Take the console before the greeting goes out: a reader that starts
    // typing as soon as it sees the banner must already be talking to a raw,
    // unechoed line rather than the canonical one.
    let _raw = RawMode::enter(0);
    println!("Hello, shell!");
    // The framebuffer console *is* the boot screen. Starting it here, as a
    // child, means the panel shows the interactive console from the first
    // frame instead of a prompt nobody can see, while this process keeps the
    // serial tty and its prompt. `ESC` inside the console ends only that
    // child, so the prompt is still there afterwards.
    #[cfg(shell_elf_user)]
    start_fb_console();
    shell_loop();
}

/// Hand the panel to `/bin/wl-desk` when the kernel brought a display up.
///
/// The child owns `/dev/fb0` and the evdev nodes for as long as it runs; the
/// shell does not wait for it, so a headless boot (or a failed start) degrades
/// to exactly the serial console this would otherwise be.
///
/// A panel means a desktop, because that is what a machine with a screen is
/// for. The framebuffer test console `/bin/fb-paint` is still there for a boot
/// that asks for it: the command line token `fbpaint` (or `fb-paint`) keeps
/// the old console, which is what the checks that drive it pass.
#[cfg(shell_elf_user)]
fn start_fb_console() {
    // `open` takes a C string, and a Rust string literal is *not* NUL
    // terminated: the byte after `"/dev/fb0"` is whatever the compiler put
    // next (here `0x01`), so the kernel saw `/dev/fb0\x01\x01...` and failed
    // with `ENOENT`. That silently disabled the automatic start at boot while
    // typing `/bin/fb-paint` by hand still worked. Spell the terminator out.
    const PANEL: &[u8] = b"/dev/fb0\0";
    const CONSOLE: &str = "/bin/fb-paint";
    // Probe with the same `open` the console itself begins with. The boot path
    // deliberately does not `stat` anything: a headless machine is the common
    // case, and one syscall is all this check needs.
    // SAFETY: `PANEL` is NUL-terminated and outlives the call.
    let panel = unsafe { libc::open(PANEL.as_ptr().cast(), libc::O_RDONLY) };
    if panel < 0 {
        return;
    }
    // SAFETY: `panel` is a descriptor this function just opened and owns.
    unsafe { libc::close(panel) };
    // Whole words, not substrings: `console=ttyS0` is an ordinary boot argument
    // and must not be read as a request for the framebuffer console.
    let console = std::fs::read_to_string("/proc/cmdline")
        .map(|line| {
            line.split_whitespace()
                .any(|word| word == "fbpaint" || word == "fb-paint")
        })
        .unwrap_or(false);
    if console {
        println!("fb-paint: framebuffer console starting, ESC exits");
        let argv = [String::from("fb-paint")];
        if let Err(error) = external::spawn(CONSOLE, &argv) {
            println!("fb-paint: {}", error);
        }
        return;
    }
    println!("wl-desk: desktop starting");
    let argv = [String::from("wl-desk")];
    if let Err(error) = external::spawn("/bin/wl-desk", &argv) {
        println!("wl-desk: {}", error);
    }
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

/// Where the shell keeps its command history between boots. The FAT volume
/// is persistent on the generic `riscv64` profile; boards without one fall
/// back to the current directory.
fn history_path() -> &'static str {
    if fs::metadata("/fat")
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
    {
        "/fat/shell_history.txt"
    } else {
        ".shell_history"
    }
}

fn load_history(editor: &mut Editor) {
    let Ok(contents) = fs::read_to_string(history_path()) else {
        return;
    };
    for line in contents.lines() {
        editor.push_history(line.as_bytes());
    }
}

fn record_history(line: &str) {
    if line.is_empty() {
        return;
    }
    let path = history_path();
    if let Ok(contents) = fs::read_to_string(path)
        && contents.lines().last() == Some(line)
    {
        return;
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{}", line);
    }
}

fn shell_loop() {
    let mut editor = Editor::new();
    load_history(&mut editor);
    let mut console = Console;
    'session: loop {
        let _ = console.write_bytes(b"> ");
        let mut byte = [0u8; 1];
        loop {
            let n = unsafe { libc::read(0, byte.as_mut_ptr().cast::<libc::c_void>(), byte.len()) };
            if n == 0 {
                break 'session;
            }
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break 'session;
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
                    record_history(&line);
                    if !run_line(&line) {
                        break 'session;
                    }
                    break;
                }
            }
        }
    }
}

/// A word or an operator produced by [`tokenize`].
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Semicolon,
    Pipe,
    RedirectIn,
    RedirectOut,
    RedirectAppend,
}

/// Run one command line; returns `false` when it asked the shell to exit.
fn run_line(line: &str) -> bool {
    let tokens = match tokenize(line) {
        Ok(tokens) => tokens,
        Err(error) => {
            println!("Error: {}", error);
            return true;
        }
    };
    for command in tokens.split(|token| matches!(token, Token::Semicolon)) {
        if command.is_empty() {
            continue;
        }
        if !run_command(command) {
            return false;
        }
    }
    true
}

/// Run one command (possibly a pipeline) with its redirections applied to
/// this thread's fds.
fn run_command(tokens: &[Token]) -> bool {
    let stages: Vec<&[Token]> = tokens.split(|token| matches!(token, Token::Pipe)).collect();
    if stages.iter().any(|stage| stage.is_empty()) {
        println!("Error: missing command in pipeline");
        return true;
    }
    if stages.len() == 1 {
        return run_stage(stages[0], None, None);
    }

    let mut temp_files = TempFiles { paths: Vec::new() };
    let last = stages.len() - 1;
    let mut input_path: Option<String> = None;
    for (index, stage) in stages.iter().enumerate() {
        let output_path = if index < last {
            let path = format!(".bk_shell_pipe_{}", index);
            if let Err(error) = File::create(&path) {
                println!("Error: cannot create pipeline buffer '{}': {}", path, error);
                return true;
            }
            temp_files.paths.push(path.clone());
            Some(path)
        } else {
            None
        };
        if !run_stage(stage, input_path.as_deref(), output_path.as_deref()) {
            return false;
        }
        input_path = output_path;
    }
    true
}

/// Temporary files backing the stages of a synchronous pipeline.
struct TempFiles {
    paths: Vec<String>,
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
    }
}

/// Run one pipeline stage, wiring its stdin/stdout to the previous/next stage
/// unless the stage itself has an explicit `<`/`>`/`>>` for that descriptor.
fn run_stage(tokens: &[Token], pipe_in: Option<&str>, pipe_out: Option<&str>) -> bool {
    let (words, _redirections) = match apply_redirections(tokens, pipe_in, pipe_out) {
        Ok(result) => result,
        Err(error) => {
            println!("Error: {}", error);
            return true;
        }
    };
    let Some((cmd, args)) = words.split_first() else {
        return true;
    };
    if cmd.as_str() == "exit" {
        return false;
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match COMMANDS.get(cmd.as_str()) {
        Some(info) => {
            if let Err(e) = (info.handler)(&args) {
                println!("Error: {}", e);
            }
        }
        None => run_external_or_report(cmd, &args),
    }
    true
}

/// Handle a word that is not a builtin: run it as an external program when
/// the shell is a user-mode ELF (the kernel-app build cannot `fork`), and
/// otherwise report it as unknown.
fn run_external_or_report(cmd: &str, args: &[&str]) {
    #[cfg(shell_elf_user)]
    {
        let Some(path) = external::resolve(cmd) else {
            println!("Unknown command: {}", cmd);
            return;
        };
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(cmd.to_string());
        argv.extend(args.iter().map(|arg| (*arg).to_string()));
        match external::run(&path, &argv) {
            Ok(0) => {}
            Ok(status) => println!("[exit status {}]", status),
            Err(error) => println!("Error: {}", error),
        }
    }
    #[cfg(not(shell_elf_user))]
    {
        let _ = args;
        println!("Unknown command: {}", cmd);
    }
}

/// Fds redirected for one command, restored in reverse order on drop.
struct Redirections {
    saved: Vec<(i32, i32)>,
}

impl Redirections {
    fn new() -> Self {
        Self { saved: Vec::new() }
    }
}

impl Drop for Redirections {
    fn drop(&mut self) {
        for (target, backup) in self.saved.drain(..).rev() {
            librs::unistd::dup2(backup, target);
            librs::unistd::close(backup);
        }
    }
}

/// Collect the words of one pipeline stage and apply its `<`, `>` and `>>`
/// operators plus any pipeline wiring.
///
/// Each target is opened and installed with `dup2`; the descriptor it replaced
/// is kept in [`Redirections`] so the prompt regains the console when the
/// stage returns, even on an error path.
fn apply_redirections(
    tokens: &[Token],
    pipe_in: Option<&str>,
    pipe_out: Option<&str>,
) -> Result<(Vec<String>, Redirections), String> {
    let mut words = Vec::new();
    let mut redirections = Redirections::new();
    let mut has_stdin = false;
    let mut has_stdout = false;
    let mut iter = tokens.iter();
    while let Some(token) = iter.next() {
        match token {
            Token::Word(word) => words.push(word.clone()),
            Token::Semicolon | Token::Pipe => {}
            Token::RedirectIn | Token::RedirectOut | Token::RedirectAppend => {
                let Some(Token::Word(path)) = iter.next() else {
                    return Err("missing file after redirection".to_string());
                };
                let target = if matches!(token, Token::RedirectIn) {
                    0
                } else {
                    1
                };
                let mut options = OpenOptions::new();
                match token {
                    Token::RedirectIn => {
                        has_stdin = true;
                        options.read(true);
                    }
                    Token::RedirectOut => {
                        has_stdout = true;
                        options.write(true).create(true).truncate(true);
                    }
                    _ => {
                        has_stdout = true;
                        options.write(true).create(true).append(true);
                    }
                }
                install_redirection(&mut redirections, &mut options, target, path)?;
            }
        }
    }
    if !has_stdin && let Some(path) = pipe_in {
        let mut options = OpenOptions::new();
        options.read(true);
        install_redirection(&mut redirections, &mut options, 0, path)?;
    }
    if !has_stdout && let Some(path) = pipe_out {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        install_redirection(&mut redirections, &mut options, 1, path)?;
    }
    Ok((words, redirections))
}

fn install_redirection(
    redirections: &mut Redirections,
    options: &mut OpenOptions,
    target: i32,
    path: &str,
) -> Result<(), String> {
    let file = options
        .open(path)
        .map_err(|e| format!("cannot open '{}': {}", path, e))?;
    let fd = file.into_raw_fd();
    let backup = librs::unistd::dup(target);
    if backup < 0 {
        librs::unistd::close(fd);
        return Err(format!("cannot save descriptor {}: {}", target, backup));
    }
    if librs::unistd::dup2(fd, target) < 0 {
        librs::unistd::close(backup);
        librs::unistd::close(fd);
        return Err(format!(
            "cannot redirect descriptor {} to '{}'",
            target, path
        ));
    }
    librs::unistd::close(fd);
    redirections.saved.push((target, backup));
    Ok(())
}

/// Split a command line into words and operators.
///
/// Whitespace separates words. Single quotes keep every character literal,
/// double quotes allow `\"`, `\\`, `\$` and ``\` `` escapes, and a backslash
/// outside quotes makes the next character literal. Outside quotes `;` splits
/// commands, `|` separates pipeline stages, `<`/`>`/`>>` redirect, and a `#`
/// at the start of a word starts a comment that runs to the end of the line.
fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let push_word = |tokens: &mut Vec<Token>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            tokens.push(Token::Word(core::mem::take(word)));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    word.push(c);
                }
            }
            Some(_) => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    match chars.next() {
                        Some(next @ ('"' | '\\' | '$' | '`')) => word.push(next),
                        Some(next) => {
                            word.push('\\');
                            word.push(next);
                        }
                        None => return Err("unterminated escape after '\\'".to_string()),
                    }
                } else {
                    word.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                '\\' => match chars.next() {
                    Some(next) => {
                        word.push(next);
                        in_word = true;
                    }
                    None => return Err("unterminated escape after '\\'".to_string()),
                },
                '#' if !in_word => break,
                ';' => {
                    push_word(&mut tokens, &mut word, &mut in_word);
                    tokens.push(Token::Semicolon);
                }
                '|' => {
                    push_word(&mut tokens, &mut word, &mut in_word);
                    tokens.push(Token::Pipe);
                }
                '<' => {
                    push_word(&mut tokens, &mut word, &mut in_word);
                    tokens.push(Token::RedirectIn);
                }
                '>' => {
                    push_word(&mut tokens, &mut word, &mut in_word);
                    if chars.peek() == Some(&'>') {
                        chars.next();
                        tokens.push(Token::RedirectAppend);
                    } else {
                        tokens.push(Token::RedirectOut);
                    }
                }
                c if c.is_whitespace() => {
                    push_word(&mut tokens, &mut word, &mut in_word);
                }
                _ => {
                    word.push(c);
                    in_word = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".to_string());
    }
    push_word(&mut tokens, &mut word, &mut in_word);
    Ok(tokens)
}

/// Complete the word before the cursor and redraw.
///
/// The first word of a command is completed against the command table; a
/// later word is completed against directory entries, so `cat /fat/la<Tab>`
/// turns into `cat /fat/launch.elf `. A single file match gets a trailing
/// space, a single directory match a trailing `/`, and several matches only
/// their shared prefix.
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
    let before = &editor.line()[..start];
    let command_position = match before.iter().rev().find(|&&b| b != b' ' && b != b'\t') {
        None => true,
        Some(&byte) => byte == b';',
    };
    let word_len = word.len();
    let insertion = if command_position {
        complete_command(word)
    } else {
        match core::str::from_utf8(word) {
            Ok(word) => complete_path(word),
            Err(_) => None,
        }
    };
    let Some((candidate, suffix)) = insertion else {
        return;
    };
    for &byte in &candidate.as_bytes()[word_len..] {
        editor.feed(byte);
    }
    for &byte in suffix.as_bytes() {
        editor.feed(byte);
    }
    editor.render(console);
}

/// The longest common prefix of every command whose name starts with `word`,
/// plus a trailing space when exactly one command matched.
fn complete_command(word: &[u8]) -> Option<(String, String)> {
    let mut shared: Option<&str> = None;
    let mut matches = 0usize;
    for (name, _) in COMMANDS.entries() {
        let name: &str = name;
        if !name.as_bytes().starts_with(word) {
            continue;
        }
        matches += 1;
        shared = match shared {
            None => Some(name),
            Some(prefix) => Some(common_prefix(prefix, name)),
        };
    }
    let candidate = shared?;
    let suffix = if matches == 1 {
        " ".to_string()
    } else {
        String::new()
    };
    Some((candidate.to_string(), suffix))
}

/// Complete a path word against the entries of its parent directory.
///
/// Returns the full replacement for the word and a trailing separator when
/// exactly one entry matched: `/` for a directory, a space for a file.
fn complete_path(word: &str) -> Option<(String, String)> {
    let (dir_part, base) = match word.rfind('/') {
        Some(slash) => (&word[..=slash], &word[slash + 1..]),
        None => ("", word),
    };
    let dir = if dir_part.is_empty() { "." } else { dir_part };
    let show_hidden = base.starts_with('.');
    let mut shared: Option<String> = None;
    let mut matches = 0usize;
    let mut only_is_dir = false;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !name.starts_with(base) {
            continue;
        }
        matches += 1;
        only_is_dir = entry.path().is_dir();
        shared = Some(match shared {
            None => name.into_owned(),
            Some(prefix) => common_prefix(&prefix, &name).to_string(),
        });
    }
    let candidate = shared?;
    let suffix = if matches == 1 && only_is_dir {
        "/".to_string()
    } else if matches == 1 {
        " ".to_string()
    } else {
        String::new()
    };
    Some((format!("{}{}", dir_part, candidate), suffix))
}

/// The longest common prefix of `a` and `b`.
fn common_prefix<'a>(a: &'a str, b: &str) -> &'a str {
    let common = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    &a[..common]
}
