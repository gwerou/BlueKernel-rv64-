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

//! `/bin/wl-term`: a client, in its own process, drawing a terminal for a
//! compositor it does not own.
//!
//! Every client so far played both ends: the program that listened and the
//! program that drew were the same process, which proves the wire and proves
//! nothing about a desktop hosting another program. This one only has the
//! client half — it connects to `/tmp/wayland-desktop`, discovers the two
//! globals it needs, writes a pattern into a pool of its own and commits a
//! buffer. Where those pixels land is the desktop's decision.
//!
//! The pattern is a terminal: a dark body, a header strip, a bright prompt
//! line and the grey bars of text under it. A window that shows the wrong
//! offset or the wrong stride is visible rather than plausible.
//!
//! It stays running after the first frame, because a terminal is a program a
//! person types into: it asks the seat for a keyboard, turns each key code the
//! desktop forwards into a character on its prompt line, and commits the frame
//! again. Nothing here draws on the scanout — the desktop decides where these
//! pixels land, which is why a second frame shows up in the same window.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use core::arch::asm;

use fbui::glyph;
use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::wire::{Value, MAX_MESSAGE};

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

/// The socket a desktop listens on.
const PATH: &str = "/tmp/wayland-desktop";

/// The window's frame, and the pool it is cut out of.
const WIDTH: i32 = 420;
const HEIGHT: i32 = 260;
const STRIDE: i32 = WIDTH * 4;
const POOL_SIZE: i32 = STRIDE * HEIGHT;
/// The mapping is a whole number of pages: this kernel's `mmap` refuses a
/// length that ends mid-page rather than rounding it up.
const PAGE: usize = 4096;
const POOL_MAP: usize = (POOL_SIZE as usize).div_ceil(PAGE) * PAGE;

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// What the registry advertised: the globals this program binds, by name.
#[derive(Default)]
struct Globals {
    compositor: Option<u32>,
    shm: Option<u32>,
    seat: Option<u32>,
}

/// How many keys one read can bring. A person presses one at a time; this is
/// room for a held key repeating.
const KEYS_PER_READ: usize = 4;

/// Keys this terminal acts on rather than printing, as the panel numbers them.
const KEY_BACKSPACE: u32 = 14;
const KEY_ENTER: u32 = 28;
const KEY_SPACE: u32 = 57;

/// The panel's codes for the letters `a` to `z`, in order.
const LETTERS: [u32; 26] = [
    30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45,
    21, 44,
];

/// The panel's codes for the digits `1` to `0`, in order.
const DIGITS: [u32; 10] = [2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// What a person has typed: one line, which is all this prompt holds.
#[derive(Default)]
struct Line {
    bytes: [u8; 24],
    len: usize,
}

impl Line {
    fn push(&mut self, byte: u8) {
        if self.len < self.bytes.len() {
            self.bytes[self.len] = byte;
            self.len += 1;
        }
    }

    fn backspace(&mut self) {
        if self.len > 0 {
            self.len -= 1;
        }
    }

    /// The character a key stands for, if it stands for one.
    fn character(&self, code: u32) -> Option<char> {
        if let Some(index) = LETTERS.iter().position(|&letter| letter == code) {
            return Some((b'a' + index as u8) as char);
        }
        if let Some(index) = DIGITS.iter().position(|&digit| digit == code) {
            return Some(if index == 9 {
                '0'
            } else {
                (b'1' + index as u8) as char
            });
        }
        if code == KEY_SPACE {
            return Some(' ');
        }
        None
    }

    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

/// Keys that arrived in one read, kept out of the handler's borrow.
#[derive(Default)]
struct Pressed {
    codes: [u32; KEYS_PER_READ],
    len: usize,
    /// Where the pointer last was inside this window, in whole pixels: the
    /// desktop sends `wl_fixed`, and the window is 320x200 of them.
    at: Option<(i32, i32)>,
    /// A button the desktop forwarded this round, or zero when there was none.
    button: u32,
}

/// `CLOCK_MONOTONIC`, the clock a wait is measured on.
const CLOCK_MONOTONIC: usize = 1;

/// `NR::ClockNanoSleep`.
const NR_CLOCK_NANO_SLEEP: usize = 65;

/// The interval a sleep asks for: seconds and nanoseconds, in the layout the
/// kernel reads.
#[repr(C)]
struct Timespec {
    seconds: i64,
    nanos: i64,
}

/// `ClockNanoSleep`, so a client with nothing to read waits rather than spins.
fn sleep_ms(milliseconds: i64) {
    let mut request = Timespec {
        seconds: milliseconds / 1000,
        nanos: (milliseconds % 1000) * 1_000_000,
    };
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") CLOCK_MONOTONIC => _,
            in("a1") 0usize,
            in("a2") &mut request as *mut Timespec as usize,
            in("a7") NR_CLOCK_NANO_SLEEP,
            options(nostack)
        );
    }
}

/// Store one pixel of the terminal's own frame.
fn put_pixel(mapping: *mut u8, x: i32, y: i32, pixel: u32) {
    if x < 0 || y < 0 || x >= WIDTH || y >= HEIGHT {
        return;
    }
    let at = (y * STRIDE + x * 4) as usize;
    unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
}

/// Write `text` at `x`,`y` in the five-row glyphs the frame's font is made of.
fn draw_text(mapping: *mut u8, x: i32, y: i32, pixel: u32, text: &str) {
    let mut at = x;
    for byte in text.bytes() {
        for (column, bits) in glyph(byte).iter().enumerate() {
            for row in 0..5 {
                if bits & (1 << row) != 0 {
                    put_pixel(mapping, at + column as i32, y + row, pixel);
                }
            }
        }
        at += 6;
    }
}

/// Fill the pool: a dark margin, a diagonal, and a crosshair.
fn fill(mapping: *mut u8, line: &Line, mark: Option<(i32, i32)>) {
    // A terminal is text on a dark ground, so the pattern is rectangles at the
    // rows text would occupy rather than a diagonal.
    for y in 0..HEIGHT as u32 {
        for x in 0..WIDTH as u32 {
            let strip = y < 22;
            let prompt = (28..34).contains(&y) && x > 14 && x < 20;
            let blank = x < 10 || x + 10 >= WIDTH as u32;
            // Line rows: every 26 pixels starts a bar of "text", each bar a
            // different length so the frame does not read as a grid.
            let row = y.saturating_sub(44) / 26;
            let line = y >= 44 && y % 26 < 12 && !blank;
            let length = WIDTH as u32 - 60 - (row % 3) * 40;
            let text = line && x > 18 && x < 18 + length;
            let pixel = if strip {
                0x001c_2634
            } else if prompt {
                0x0070_d070
            } else if text {
                0x00a8_b8c8
            } else {
                0x000e_1218
            };
            let at = (y * STRIDE as u32 + x * 4) as usize;
            unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
        }
    }
    // The typed line sits on the prompt row, to the right of the green bar: a
    // terminal with a cursor but no characters would be a picture of one.
    draw_text(mapping, 26, 28, 0x00d8_e8f4, line.text());
    // Where the pointer is inside this window: a cross rather than an arrow,
    // because the frame is 320x200 of its own pixels and an arrow that small
    // is a dot. It is drawn here, in the client's own frame, so a pointer that
    // reached the program is visible without the desktop's help.
    if let Some((x, y)) = mark {
        for step in -4i32..=4 {
            put_pixel(mapping, x + step, y, 0x00f0_c060);
            put_pixel(mapping, x, y + step, 0x00f0_c060);
        }
    }
}

/// Read what has arrived and dispatch every whole message it holds, recording
/// the globals the registry offers.
fn pump(
    conn: &Connection,
    framer: &mut conn::Framer,
    objects: &mut Objects,
    globals: &mut Globals,
) -> usize {
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (read, fd_count) = framer.fill(conn, &mut fds).expect("receive");
    let mut handler = |globals: &mut Globals, _objects: &mut Objects, event: Event| {
        let (Some(interface), 0) = (event.interface, event.opcode) else {
            return;
        };
        if interface.name != "wl_registry" {
            return;
        }
        // `global` carries (name, interface, version).
        let name = match event.values.get(0) {
            Some(Value::Uint(v)) => v,
            _ => return,
        };
        let interface = match event.values.get(1) {
            Some(Value::Str(Some(text))) => text,
            _ => return,
        };
        if interface == "wl_compositor" {
            globals.compositor = Some(name);
        } else if interface == "wl_shm" {
            globals.shm = Some(name);
        } else if interface == "wl_seat" {
            globals.seat = Some(name);
        }
    };
    while let Some(size) = framer.message().map(<[u8]>::len) {
        let message = framer.message().expect("message");
        conn::dispatch(
            globals,
            objects,
            Direction::Events,
            message,
            &fds[..fd_count],
            &mut handler,
        )
        .expect("dispatch");
        framer.advance(size);
    }
    read
}

fn main() {
    let stream = match UnixStream::connect(PATH) {
        Ok(stream) => stream,
        Err(_) => {
            println!("wl term no compositor");
            return;
        }
    };
    let mut client = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();
    let mut globals = Globals::default();

    // 1. Ask what this compositor offers, and read the answer.
    let registry = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: registry,
            interface: &proto::WL_REGISTRY,
        })
        .expect("registry");
    client
        .request(conn::DISPLAY_ID, 1, |w| w.object(registry))
        .expect("get_registry");
    client.flush().expect("flush registry");
    // One read may hold only part of the answer, so wait for both globals
    // rather than assuming a single read brought them.
    let mut framer = conn::Framer::new();
    let mut read = 0;
    let mut reads = 0;
    while (globals.compositor.is_none() || globals.shm.is_none() || globals.seat.is_none())
        && reads < 16
    {
        let got = pump(&mut client, &mut framer, &mut objects, &mut globals);
        if got == 0 {
            break;
        }
        read += got;
        reads += 1;
    }
    println!("wl term registry read {read} in {reads}");

    let (Some(compositor_global), Some(shm_global)) = (globals.compositor, globals.shm) else {
        println!("wl term no globals");
        return;
    };

    // 2. Bind both, at the versions the compositor named.
    let mut compositor = 0;
    let mut shm = 0;
    for (global, interface) in [(compositor_global, "wl_compositor"), (shm_global, "wl_shm")] {
        let id = objects.allocate().expect("id");
        client
            .request(registry, 0, |w| {
                w.uint(global)?;
                w.string(Some(interface))?;
                w.uint(1)?;
                w.object(id)
            })
            .expect("bind");
        objects
            .insert(conn::Object {
                id,
                interface: proto::lookup(interface).expect("interface"),
            })
            .expect("bind object");
        if interface == "wl_compositor" {
            compositor = id;
        } else {
            shm = id;
        }
    }
    client.flush().expect("flush binds");

    // A seat, so the desktop knows where to send keys: the keyboard object is
    // what it addresses them to, and creating one is the client's way of saying
    // it is ready to receive.
    let mut keyboard = 0u32;
    let mut pointer = 0u32;
    if let Some(global) = globals.seat {
        let seat = objects.allocate().expect("id");
        client
            .request(registry, 0, |w| {
                w.uint(global)?;
                w.string(Some("wl_seat"))?;
                w.uint(9)?;
                w.object(seat)
            })
            .expect("bind seat");
        objects
            .insert(conn::Object {
                id: seat,
                interface: proto::lookup("wl_seat").expect("seat interface"),
            })
            .expect("seat object");
        let id = objects.allocate().expect("id");
        client
            .request(seat, 1, |w| w.object(id))
            .expect("get_keyboard");
        objects
            .insert(conn::Object {
                id,
                interface: &proto::WL_KEYBOARD,
            })
            .expect("keyboard object");
        keyboard = id;
        // A pointer, so the desktop also knows where the clicks inside this
        // window go.
        let id = objects.allocate().expect("id");
        client
            .request(seat, 0, |w| w.object(id))
            .expect("get_pointer");
        objects
            .insert(conn::Object {
                id,
                interface: &proto::WL_POINTER,
            })
            .expect("pointer object");
        pointer = id;
        client.flush().expect("flush seat");
        println!("wl term seat {seat} keyboard {keyboard} pointer {pointer}");
    }

    // 3. A surface, a pool, a buffer, and one commit.
    let surface = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: surface,
            interface: &proto::WL_SURFACE,
        })
        .expect("surface");
    client
        .request(compositor, 0, |w| w.object(surface))
        .expect("create_surface");

    let pool_object = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: pool_object,
            interface: &proto::WL_SHM_POOL,
        })
        .expect("pool");
    let pool = unsafe { memfd_create(b"wl-term\0".as_ptr(), 0) };
    assert!(pool >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(pool, POOL_MAP as i64) }, 0, "ftruncate");
    let mapping = unsafe {
        mmap(
            core::ptr::null_mut(),
            POOL_MAP,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            pool,
            0,
        )
    };
    assert_ne!(mapping as isize, -1, "mmap pool");
    fill(mapping, &Line::default(), None);
    client
        .request(shm, 0, |w| {
            w.object(pool_object)?;
            w.fd(pool)?;
            w.int(POOL_MAP as i32)
        })
        .expect("create_pool");

    let buffer = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: buffer,
            interface: &proto::WL_BUFFER,
        })
        .expect("buffer");
    client
        .request(pool_object, 0, |w| {
            w.object(buffer)?;
            w.int(0)?;
            w.int(WIDTH)?;
            w.int(HEIGHT)?;
            w.int(STRIDE)?;
            w.uint(libwl::comp::FORMAT_XRGB8888)
        })
        .expect("create_buffer");
    client
        .request(surface, 1, |w| {
            w.object(buffer)?;
            w.int(0)?;
            w.int(0)
        })
        .expect("attach");
    client.request(surface, 6, |_w| Some(())).expect("commit");
    client.flush().expect("flush commit");

    println!("wl term surface {surface}");
    println!("wl term pool {POOL_MAP}");
    println!("wl term buffer {WIDTH}x{HEIGHT}");
    println!("wl term committed");

    if keyboard == 0 {
        // Without a keyboard this program has nothing to do but show its frame:
        // a desktop that advertised no seat is one that cannot be typed into.
        println!("wl term no keyboard");
        return;
    }

    // 4. Stay running: every key the desktop forwards becomes a character, and
    // every character is a new frame in the same window. The desktop reads the
    // commit and replaces what that window shows, which is why nothing here
    // needs to know where the window is.
    let mut line = Line::default();
    let mut mark = None;
    let mut frames = 0u32;
    loop {
        let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
        let Some((read, fd_count)) = framer.fill_flags(&client, &mut fds, libwl::fd::DONTWAIT)
        else {
            // Nothing has arrived: a terminal with no input is idle, not busy.
            sleep_ms(10);
            continue;
        };
        if read == 0 {
            println!("wl term closed");
            return;
        }
        let mut pressed = Pressed::default();
        while let Some(size) = framer.message().map(<[u8]>::len) {
            let mut handler = |pressed: &mut Pressed, _objects: &mut Objects, event: Event| {
                let Some(name) = event.interface.map(|interface| interface.name) else {
                    return;
                };
                if name == "wl_pointer" {
                    // `enter` is ("uoff", serial/surface/x/y) and `motion` is
                    // ("uff", time/x/y): both end in the pair this needs.
                    let (x, y) = match event.opcode {
                        0 => (event.values.get(2), event.values.get(3)),
                        2 => (event.values.get(1), event.values.get(2)),
                        // `button`: serial, time, button, state.
                        3 => {
                            if let Some(Value::Uint(button)) = event.values.get(2) {
                                pressed.button = button;
                            }
                            return;
                        }
                        _ => return,
                    };
                    if let (Some(Value::Fixed(x)), Some(Value::Fixed(y))) = (x, y) {
                        pressed.at = Some((x >> 8, y >> 8));
                    }
                    return;
                }
                if name != "wl_keyboard" {
                    return;
                }
                // `key`: serial, time, key, state. Only the press is news here;
                // the release would redraw the same line.
                if event.opcode != 3 {
                    return;
                }
                let (Some(Value::Uint(code)), Some(Value::Uint(state))) =
                    (event.values.get(2), event.values.get(3))
                else {
                    return;
                };
                if state == 1 && pressed.len < KEYS_PER_READ {
                    pressed.codes[pressed.len] = code;
                    pressed.len += 1;
                }
            };
            let message = framer.message().expect("message");
            conn::dispatch(
                &mut pressed,
                &mut objects,
                Direction::Events,
                message,
                &fds[..fd_count],
                &mut handler,
            )
            .expect("dispatch");
            framer.advance(size);
        }
        let changed = pressed.len > 0 || pressed.at.is_some() || pressed.button != 0;
        if let Some((x, y)) = pressed.at {
            mark = Some((x, y));
            println!("term pointer {x} {y}");
        }
        if pressed.button != 0 {
            println!("term click {}", pressed.button);
        }
        for index in 0..pressed.len {
            let code = pressed.codes[index];
            println!("term key {code}");
            if code == KEY_BACKSPACE {
                line.backspace();
            } else if code == KEY_ENTER {
                // One line, held after `Enter` the way a prompt that has not
                // run a command yet holds it.
            } else if let Some(character) = line.character(code) {
                line.push(character as u8);
            }
        }
        if changed {
            fill(mapping, &line, mark);
            client
                .request(surface, 1, |w| {
                    w.object(buffer)?;
                    w.int(0)?;
                    w.int(0)
                })
                .expect("attach");
            client.request(surface, 6, |_w| Some(())).expect("commit");
            client.flush().expect("flush frame");
            frames += 1;
            println!("term line {} frame {frames}", line.text());
        }
    }
}
