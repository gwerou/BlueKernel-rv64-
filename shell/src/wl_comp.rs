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

//! `/bin/wl-comp`: a compositor process, with a client in another process.
//!
//! `/bin/wl-fb` proved the scanout path with both ends in one thread. A window
//! is not that: the process that owns the display and the process that draws
//! are different, the client may exit or die, and the compositor has to keep
//! serving. This is that split — the parent maps `/dev/fb0` and serves, the
//! child connects and draws two frames — which is the shape `/bin/fb-paint`
//! needs to become a client.
//!
//! The two ends share nothing but the socket and the pool descriptor: the
//! child's pixels arrive through a mapping of a `memfd` it allocated itself
//! after the fork, so a compositor that still held the parent's copy of the
//! child's address space would draw nothing.
//!
//! The client exits after its last commit, so the compositor's accept loop has
//! to see end-of-file rather than a protocol goodbye, and it has to reap the
//! child afterwards. `wl comp client exit 0` is that.

use core::arch::asm;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;

use blueos_header::syscalls::NR::{Execve, ExitThread, Fork, Wait4};
use librs::syscall::{Sys, Syscall};
use libwl::comp::{Canvas, Compositor};
use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::wire::MAX_MESSAGE;

/// The one client this binary serves: ids on the wire are per connection,
/// and the compositor keeps a number beside them so two clients cannot clash.
const CLIENT: u32 = 1;

// Nothing here names `librs` beyond the syscall wrapper: the C layer `std`
// calls lives there, so the crate has to be in the link either way.
extern crate librs;

const PATH: &str = "/tmp/wayland-0";

const SIDE: i32 = 64;
const PLACE_X: i32 = 5;
const PLACE_Y: i32 = 3;

/// A ceiling on frames served, so a client that never stops committing cannot
/// hold the check open. The test client sends two; an application is free to
/// send as many as it likes up to this.
const MAX_FRAMES: usize = 64;

/// The compositor needs the panel's address and the client needs the pool's,
/// and they are no longer the same address space: this one maps `/dev/fb0`.
const PAGE: usize = 4096;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

unsafe extern "C" {
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// The kernel's own entry point: `fork`, `exit` and `wait4` are not C symbols
/// in this userland (`fork`/`waitpid` there are `ENOSYS` stubs kept only so a
/// QuickJS app links), so the three process calls go straight to `ecall`.
unsafe fn raw_syscall3(number: usize, a0: usize, a1: usize, a2: usize) -> usize {
    let ret;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a7") number,
            options(nostack, preserves_flags)
        );
    }
    ret
}

unsafe fn raw_syscall4(number: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> usize {
    let ret;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a7") number,
            options(nostack, preserves_flags)
        );
    }
    ret
}

/// `ioctl` through `Sys`: the C symbol of that name is an `ENOSYS` stub here.
fn ioctl(fd: i32, request: u64, arg: *mut core::ffi::c_void) -> i32 {
    match unsafe { Sys::ioctl(fd, request, arg) } {
        Ok(ret) => ret,
        Err(_) => -1,
    }
}

#[repr(C)]
struct FlushRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn flush_rect(fd: i32, x: i32, y: i32, width: i32, height: i32) {
    let mut rect = FlushRect {
        x: x as u32,
        y: y as u32,
        width: width as u32,
        height: height as u32,
    };
    let ret = ioctl(
        fd,
        libc::BKFBIO_FLUSH_RECT as u64,
        &mut rect as *mut FlushRect as *mut core::ffi::c_void,
    );
    assert_eq!(ret, 0, "BKFBIO_FLUSH_RECT");
}

struct FbCanvas {
    base: *mut u32,
    width: u32,
    height: u32,
    stride: u32,
}

impl Canvas for FbCanvas {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn put(&mut self, x: u32, y: u32, pixel: u32) {
        let at = (y * self.stride + x) as usize;
        unsafe { core::ptr::write_volatile(self.base.add(at), pixel) };
    }

    fn get(&self, x: u32, y: u32) -> u32 {
        let at = (y * self.stride + x) as usize;
        unsafe { core::ptr::read_volatile(self.base.add(at)) }
    }
}

fn main() {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fb0")
        .expect("open /dev/fb0");
    let fd = file.as_raw_fd();
    let mut var: libc::fb_var_screeninfo = unsafe { core::mem::zeroed() };
    let mut fix: libc::fb_fix_screeninfo = unsafe { core::mem::zeroed() };
    assert_eq!(
        ioctl(
            fd,
            libc::FBIOGET_VSCREENINFO as u64,
            &mut var as *mut libc::fb_var_screeninfo as *mut core::ffi::c_void,
        ),
        0,
        "FBIOGET_VSCREENINFO"
    );
    assert_eq!(
        ioctl(
            fd,
            libc::FBIOGET_FSCREENINFO as u64,
            &mut fix as *mut libc::fb_fix_screeninfo as *mut core::ffi::c_void,
        ),
        0,
        "FBIOGET_FSCREENINFO"
    );
    let width = var.xres;
    let height = var.yres;
    assert_eq!(var.bits_per_pixel, 32, "32bpp scanout");
    let stride = fix.line_length / 4;
    println!(
        "wl comp geometry {}x{} {}bpp {} stride",
        width, height, var.bits_per_pixel, stride
    );

    let map_len = (fix.smem_len as usize).div_ceil(PAGE) * PAGE;
    let base = unsafe {
        mmap(
            core::ptr::null_mut(),
            map_len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(base as isize, -1, "mmap /dev/fb0");
    let base = base as *mut u32;

    // The console keeps what this program draws over.
    let mut saved = [0u32; (SIDE * SIDE) as usize];
    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let at = ((y + PLACE_Y as u32) * stride + x + PLACE_X as u32) as usize;
            saved[(y * SIDE as u32 + x) as usize] =
                unsafe { core::ptr::read_volatile(base.add(at)) };
        }
    }

    let _ = std::fs::remove_file(PATH);
    let listener = UnixListener::bind(PATH).expect("bind");
    println!("wl comp listening {PATH}");

    // The program the child becomes, and the arguments it is handed verbatim,
    // so a caller can start `/bin/fb-paint --wayland` without this server
    // knowing what either of those means.
    let args: Vec<String> = client_command();
    let program = args.first().cloned().unwrap_or_default();
    let arg_bytes: Vec<Vec<u8>> = args
        .iter()
        .map(|arg| {
            let mut bytes = arg.clone().into_bytes();
            bytes.push(0);
            bytes
        })
        .collect();
    let mut argv_ptrs: Vec<*const u8> = arg_bytes.iter().map(|bytes| bytes.as_ptr()).collect();
    argv_ptrs.push(core::ptr::null());
    let envp: [*const u8; 1] = [core::ptr::null()];

    // SAFETY: the child gets a private copy of this address space; it only
    // touches its own mapping and the socket, and retires without unwinding.
    let pid = unsafe { raw_syscall3(Fork as usize, 0, 0, 0) } as isize;
    assert!(pid >= 0, "fork");
    if pid == 0 {
        // Replace the child image outright: from here on the client is the
        // program named on the command line, which has no compositor, no
        // `/dev/fb0` and no way to reach the panel except by asking.
        // `execve` returns only on failure, and a failure is reported rather
        // than retried.
        println!("wl comp client exec {}", program);
        let failed = unsafe {
            raw_syscall3(
                Execve as usize,
                program.as_ptr() as usize,
                argv_ptrs.as_ptr() as usize,
                envp.as_ptr() as usize,
            )
        } as isize;
        println!("wl comp client exec failed {}", -failed);
        // `exit_group` would take the compositor down with it: the two are one
        // image until `execve`, and this one retires by itself.
        unsafe { raw_syscall3(ExitThread as usize, 127, 0, 0) };
        unreachable!();
    }

    let (stream, _) = listener.accept().expect("accept");
    println!("wl comp accepted");
    // The display description a client can ask for through `wl_output`: the
    // panel's own mode, announced here so the log shows what it serves.
    println!("wl comp described {}x{}", width, height);
    let canvas = FbCanvas {
        base,
        width,
        height,
        stride,
    };
    let mut comp = Compositor::new(canvas);
    let mut server = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();
    let mut served = 0;
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    // Bytes of a message the last read only half delivered. A stream has no
    // message boundaries, so they wait here for the rest, and so does the
    // descriptor that belongs to them.
    let mut keep = 0usize;
    let mut carry = [0i32; conn::MAX_RECEIVE_FDS];
    let mut carry_count = 0usize;
    // Serve until the client is gone. How many frames a client commits is the
    // client's business; the ceiling only exists so a client that never stops
    // cannot hold the check open forever.
    while served < MAX_FRAMES {
        let Some((len, fd_count)) = server.receive(&mut buf[keep..], &mut fds) else {
            // The client is gone. Whatever it committed is already on the
            // panel, which is what a window manager has to cope with anyway.
            break;
        };
        if len == 0 {
            break;
        }
        let total = keep + len;
        let whole = libwl::wire::complete(&buf[..total]);
        if whole == 0 {
            // Not one whole message yet: the rest is still on its way, and so
            // is the descriptor that came with the front of it.
            if fd_count > 0 {
                carry[..fd_count].copy_from_slice(&fds[..fd_count]);
                carry_count = fd_count;
            }
            keep = total;
            if keep == buf.len() {
                println!("wl comp stalled {keep}");
                break;
            }
            continue;
        }
        let kept = keep;
        keep = total - whole;
        // A descriptor belongs to the message it starts. If this read began
        // inside a message, the descriptor came with that message and waits
        // with the rest of its bytes; a read that starts a message hands its
        // own descriptors straight on.
        let carried = carry_count;
        if kept != 0 {
            if fd_count > 0 {
                carry[..fd_count].copy_from_slice(&fds[..fd_count]);
                carry_count = fd_count;
            }
        } else {
            // Every message in the buffer starts here, so whatever waited with
            // the bytes belongs to the message at the front.
            carry_count = 0;
        }
        let batch_fds: &[i32] = if kept != 0 {
            &carry[..carry_count]
        } else if fd_count > 0 {
            &fds[..fd_count]
        } else if carried > 0 {
            &carry[..carried]
        } else {
            &[]
        };
        // One message per dispatch, and one message per read as far as the
        // peers are concerned: the descriptors belong to the message they
        // start, and handing one array to a batch would leave every later
        // message in it with descriptors that are not its own.
        let mut end = kept;
        let mut size = 0usize;
        if let Some(header) = libwl::wire::Header::parse(&buf[kept..whole]) {
            let candidate = header.size as usize;
            if candidate >= libwl::wire::HEADER_LEN && kept + candidate <= whole {
                size = candidate;
                end = kept + candidate;
            }
        }
        if size == 0 {
            keep = total;
            if keep == buf.len() {
                println!("wl comp stalled {keep}");
                break;
            }
            continue;
        }
        let fds_n = batch_fds.len();
        let mut handler = |(conn, comp): &mut (&mut Connection, &mut Compositor<FbCanvas>),
                           objects: &mut Objects,
                           event: Event| {
            let object = event.object;
            let opcode = event.opcode;
            let known = event.known;
            if comp.handle(CLIENT, conn, objects, event).is_err() {
                // Name the request instead of panicking on `()`: a rejection
                // here is the only trace of *which* message was refused.
                println!("wl comp reject {object} {opcode} known={known} fds={fds_n}");
                return;
            }
            // A commit is answered as it arrives, not once the batch is done:
            // a client that sends both frames back to back puts them in one
            // read, and a compositor that only looked afterwards would show
            // the last frame twice and never prove it served the first.
            while served < comp.commits {
                served += 1;
                // A window may cover the whole panel: the flush is the canvas,
                // not the test client's corner of it.
                flush_rect(fd, 0, 0, width as i32, height as i32);
                println!(
                    "wl comp frame {} pixel {} {}",
                    served,
                    comp.canvas().get(PLACE_X as u32, PLACE_Y as u32),
                    comp.canvas().get(
                        PLACE_X as u32 + SIDE as u32 - 1,
                        PLACE_Y as u32 + SIDE as u32 - 1
                    )
                );
            }
        };
        conn::dispatch(
            &mut (&mut server, &mut comp),
            &mut objects,
            Direction::Requests,
            &buf[kept..end],
            batch_fds,
            &mut handler,
        )
        .expect("dispatch");
        keep = total - end;
        if keep > 0 {
            buf.copy_within(end..total, 0);
        }
    }

    println!("wl comp eof served {}", served);
    let mut status: core::ffi::c_int = 0;
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    let waited = unsafe {
        raw_syscall4(
            Wait4 as usize,
            pid as usize,
            (&mut status as *mut core::ffi::c_int) as usize,
            0,
            0,
        )
    } as isize;
    assert!(waited > 0, "wait4");
    println!("wl comp client exit {}", (status >> 8) & 0xff);

    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let at = ((y + PLACE_Y as u32) * stride + x + PLACE_X as u32) as usize;
            let pixel = saved[(y * SIDE as u32 + x) as usize];
            unsafe { core::ptr::write_volatile(base.add(at), pixel) };
        }
    }
    flush_rect(fd, PLACE_X, PLACE_Y, SIDE, SIDE);
    println!("wl comp restored");
    println!("wl comp done");
}

/// The command line the child is given: `/bin/fb-paint --wayland --smoke`, or
/// whatever the caller asked for.
///
/// It comes from a file rather than `argv` because the shell hands a program
/// its arguments through `execve`, and the standard library on this target
/// does not yet surface them: `std::env::args()` is empty in a child started
/// that way, which is the same gap that forces the comment in `librs`'s
/// `__librs_start_main`. Reading the request from a path the caller can write
/// keeps the compositor ignorant of what the command means while staying on
/// interfaces this platform already serves.
const CLIENT_FILE: &str = "/wl-comp.client";

/// The file sits at the image root because that is the one place this platform
/// has been shown to create files from a shell redirect (`/h` in the shell
/// checks); a redirect into `/tmp` reports nothing and leaves nothing behind.
///
/// First word is the program, the rest are its arguments; no file means the
/// test client.
fn client_command() -> Vec<String> {
    use std::io::Read;
    let mut text = String::new();
    match std::fs::File::open(CLIENT_FILE) {
        Ok(mut file) => match file.read_to_string(&mut text) {
            Ok(len) => println!("wl comp client file {CLIENT_FILE} {len} bytes"),
            Err(error) => println!("wl comp client file unreadable: {error}"),
        },
        Err(error) => println!("wl comp client file absent: {error}"),
    }
    let mut command: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    if command.is_empty() {
        command.push("/bin/wl-client".to_string());
    }
    command
}
