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

//! `/bin/wl-sysmon`: the task manager, a client in its own process.
//!
//! A task manager is the first program that cannot be faked: its numbers come
//! from the kernel, not from a pattern, and a frame that draws them is evidence
//! the client half has read the same `/proc` the shell reads. Memory comes from
//! `/proc/meminfo`, uptime from `/proc/uptime`, and the rows from one
//! `/proc/<tid>/status` per thread, the same files `ps` prints.
//!
//! Where those pixels land is still the desktop's decision: this program binds
//! the globals it needs, fills a pool of its own, and commits one frame.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::wire::Value;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

/// The socket a desktop listens on.
const PATH: &str = "/tmp/wayland-desktop";

/// The window: room for a header, the memory strip and a short table.
const WIDTH: i32 = 520;
const HEIGHT: i32 = 360;
const STRIDE: i32 = WIDTH * 4;
const POOL_SIZE: i32 = STRIDE * HEIGHT;
const PAGE: usize = 4096;
const POOL_MAP: usize = (POOL_SIZE as usize).div_ceil(PAGE) * PAGE;

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

const BODY: u32 = 0x0016_1c26;
const HEAD: u32 = 0x002c_3642;
const EDGE: u32 = 0x0048_5a6c;
const LABEL: u32 = 0x008a_9cb0;
const TEXT: u32 = 0x00d8_e2f0;
const TRACK: u32 = 0x0022_2c3a;
const FILLED: u32 = 0x0048_90d8;
const WARN: u32 = 0x00d0_7a48;
const ROW: u32 = 0x0020_2836;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// One pixel, clipped to the window.
unsafe fn put(map: *mut u8, x: i32, y: i32, colour: u32) {
    if x < 0 || y < 0 || x >= WIDTH || y >= HEIGHT {
        return;
    }
    let at = (y * STRIDE + x * 4) as usize;
    unsafe { core::ptr::write_volatile(map.add(at) as *mut u32, colour) };
}

/// A rectangle of one colour.
unsafe fn rect(map: *mut u8, x: i32, y: i32, w: i32, h: i32, colour: u32) {
    for row in y..y + h {
        for column in x..x + w {
            unsafe { put(map, column, row, colour) };
        }
    }
}

/// A glyph run at `scale`, five columns per character and one blank between.
unsafe fn text(map: *mut u8, x: i32, y: i32, scale: i32, colour: u32, text: &str) {
    let mut cursor = x;
    for &byte in text.as_bytes() {
        let columns = fbui::glyph(byte);
        for (index, &bits) in columns.iter().enumerate() {
            for row in 0..7u32 {
                if bits & (1u8 << row) != 0 {
                    unsafe {
                        rect(
                            map,
                            cursor + index as i32 * scale,
                            y + row as i32 * scale,
                            scale,
                            scale,
                            colour,
                        )
                    };
                }
            }
        }
        cursor += 6 * scale;
    }
}

/// What `/proc/meminfo` says, in kilobytes.
#[derive(Default, Clone, Copy)]
struct Memory {
    total: u64,
    used: u64,
    available: u64,
}

/// One thread's row, collected from its status file.
struct Row {
    tid: u32,
    state: String,
    priority: String,
    name: String,
}

/// The number after `key` in a `/proc` file, if the file has that line.
fn number_after(content: &str, key: &str) -> Option<u64> {
    content
        .lines()
        .find_map(|line| line.split_once(':').filter(|&(name, _)| name.trim() == key))
        .and_then(|(_, value)| value.split_whitespace().next())
        .and_then(|word| word.parse::<u64>().ok())
}

fn read_memory() -> Memory {
    let content = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    Memory {
        total: number_after(&content, "MemTotal").unwrap_or(0),
        used: number_after(&content, "MemUsed").unwrap_or(0),
        available: number_after(&content, "MemAvailable").unwrap_or(0),
    }
}

fn read_uptime() -> u64 {
    let content = std::fs::read_to_string("/proc/uptime").unwrap_or_default();
    content
        .split_whitespace()
        .next()
        .and_then(|seconds| seconds.split('.').next())
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Every thread the kernel lists, in id order, the same rows `ps` prints.
fn read_rows() -> Vec<Row> {
    let mut rows = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return rows;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(tid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut row = Row {
            tid,
            state: String::new(),
            priority: String::new(),
            name: String::new(),
        };
        for line in status.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key.trim() {
                "Name" => row.name = value.trim().to_string(),
                "State" => {
                    row.state = value
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_string()
                }
                "Priority" => row.priority = value.trim().to_string(),
                _ => {}
            }
        }
        rows.push(row);
    }
    rows.sort_by_key(|row| row.tid);
    rows
}

/// Draw the frame: header, memory strip, and one line per thread.
fn fill(map: *mut u8, memory: Memory, uptime: u64, rows: &[Row]) {
    unsafe {
        rect(map, 0, 0, WIDTH, HEIGHT, BODY);
        rect(map, 0, 0, WIDTH, 22, HEAD);
        rect(map, 0, 22, WIDTH, 1, EDGE);
        text(map, 10, 7, 1, TEXT, "TASK MANAGER");
        text(
            map,
            WIDTH - 10 - fbui::text_width("BLUEOS", 1),
            7,
            1,
            LABEL,
            "BLUEOS",
        );

        // The memory strip: the share of memory in use, then the numbers in
        // megabytes, which is the unit a person reads.
        text(map, 12, 36, 1, LABEL, "MEM");
        let (bx, by, bw, bh) = (64, 32, WIDTH - 64 - 16, 16);
        rect(map, bx, by, bw, bh, TRACK);
        let used = if memory.total == 0 {
            0
        } else {
            (bw as u64 * memory.used / memory.total).min(bw as u64) as i32
        };
        rect(map, bx, by, used, bh, FILLED);
        rect(map, bx, by, used, 1, EDGE);
        let percent = if memory.total == 0 {
            0
        } else {
            (memory.used * 100 / memory.total) as i32
        };
        let megabytes = |kilobytes: u64| kilobytes / 1024;
        text(
            map,
            bx,
            by + bh + 4,
            1,
            TEXT,
            &format!(
                "{} / {} MB  {}%  FREE {} MB",
                megabytes(memory.used),
                megabytes(memory.total),
                percent,
                megabytes(memory.available)
            ),
        );

        // Uptime and how much the table below covers.
        let summary = format!("UP {}S   THREADS {}", uptime, rows.len());
        text(map, 12, 76, 1, LABEL, &summary);
        rect(map, 12, 90, WIDTH - 24, 1, EDGE);

        // The table: four columns, one row per thread, as many as fit.
        let (tid_x, state_x, priority_x, name_x) = (12, 76, 176, 236);
        text(map, tid_x, 96, 1, LABEL, "TID");
        text(map, state_x, 96, 1, LABEL, "STATE");
        text(map, priority_x, 96, 1, LABEL, "PRIO");
        text(map, name_x, 96, 1, LABEL, "NAME");
        let first = 112;
        let step = 20;
        let capacity = ((HEIGHT - 18 - first) / step).max(0) as usize;
        for (index, row) in rows.iter().take(capacity).enumerate() {
            let y = first + index as i32 * step;
            if index % 2 == 0 {
                rect(map, 8, y - 4, WIDTH - 16, step, ROW);
            }
            text(map, tid_x, y, 1, TEXT, &row.tid.to_string());
            let state = if row.state.is_empty() {
                "-".to_string()
            } else {
                row.state.clone()
            };
            text(map, state_x, y, 1, WARN, &state);
            text(map, priority_x, y, 1, TEXT, &row.priority);
            text(map, name_x, y, 1, TEXT, &row.name);
        }
        if rows.len() > capacity {
            let more = format!("+{} MORE", rows.len() - capacity);
            text(
                map,
                WIDTH - 12 - fbui::text_width(&more, 1),
                96,
                1,
                WARN,
                &more,
            );
        }

        // The footer names what this frame is, so a still picture is not read
        // as a live gauge.
        let footer = format!("SNAPSHOT  {} ROWS  {}x{}", rows.len(), WIDTH, HEIGHT);
        text(map, 12, HEIGHT - 14, 1, LABEL, &footer);
    }
}

/// What the registry advertised: the globals this program binds, by name.
#[derive(Default)]
struct Globals {
    compositor: Option<u32>,
    shm: Option<u32>,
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
    let memory = read_memory();
    let uptime = read_uptime();
    let rows = read_rows();
    println!(
        "sysmon mem {} {} {}",
        memory.total, memory.used, memory.available
    );
    println!("sysmon uptime {uptime}");
    println!("sysmon threads {}", rows.len());

    let stream = match UnixStream::connect(PATH) {
        Ok(stream) => stream,
        Err(_) => {
            println!("sysmon no compositor");
            return;
        }
    };
    let mut client = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();
    let mut globals = Globals::default();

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

    let mut framer = conn::Framer::new();
    let mut reads = 0;
    while (globals.compositor.is_none() || globals.shm.is_none()) && reads < 16 {
        if pump(&mut client, &mut framer, &mut objects, &mut globals) == 0 {
            break;
        }
        reads += 1;
    }
    let (Some(compositor_global), Some(shm_global)) = (globals.compositor, globals.shm) else {
        println!("sysmon no globals");
        return;
    };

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
    let pool = unsafe { memfd_create(b"wl-sysmon\0".as_ptr(), 0) };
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
    fill(mapping, memory, uptime, &rows);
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

    println!("sysmon surface {surface}");
    println!("sysmon frame {WIDTH}x{HEIGHT}");
    println!("sysmon committed");
}
