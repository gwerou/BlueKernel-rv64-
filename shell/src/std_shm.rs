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

//! `/bin/std-shm`: one shared memory object, two mappings, one set of bytes.
//!
//! A `wl_shm` pool is a `memfd` the client draws into and the compositor reads
//! from; both sides map the same object with `MAP_SHARED`. The property that
//! makes that work is not "the mapping succeeded" but "a store through one
//! mapping is visible through the other", so this program maps the object
//! twice and checks exactly that:
//!
//! * `std shm map ok <a> <b>` — one `memfd_create` + `ftruncate` produced two
//!   independent `MAP_SHARED` mappings;
//! * `std shm shared 0x...` — a value written through the first mapping reads
//!   back through the second, so the leaves really point at one run of frames;
//! * `std shm zero 1` — the object starts zeroed, which is what a client
//!   assumes about a fresh pool;
//! `read(2)`/`write(2)` on the descriptor are not exercised here: filling a
//! user buffer still goes through the syscall's raw pointer, and the general
//! staging every descriptor benefits from is a separate change. Pixels travel
//! through the mapping, which is the path this test is about.

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

const POOL: usize = 8192;
const PATTERN: u32 = 0x5a17_c0de;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

fn main() {
    // --- create, size -------------------------------------------------------
    let name = b"std-shm\0";
    let fd = unsafe { memfd_create(name.as_ptr(), 0) };
    println!("std shm fd {}", fd);
    assert!(fd >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(fd, POOL as i64) }, 0, "ftruncate");
    println!("std shm sized {}", POOL);

    // --- two shared mappings of the same object -----------------------------
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_SHARED: i32 = 1;
    let a = unsafe {
        mmap(
            core::ptr::null_mut(),
            POOL,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(a as isize, -1, "mmap a");
    let b = unsafe {
        mmap(
            core::ptr::null_mut(),
            POOL,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(b as isize, -1, "mmap b");
    println!("std shm map ok {:p} {:p}", a, b);

    // --- a fresh object is zeroed ------------------------------------------
    let zeroed = unsafe { core::ptr::read_volatile(b as *const u32) } == 0
        && unsafe { core::ptr::read_volatile(b.add(POOL - 4) as *const u32) } == 0;
    println!("std shm zero {}", zeroed as u32);

    // --- a store through one mapping shows through the other ----------------
    // `write_volatile` keeps the store in the program: the point of the test is
    // the memory, not the compiler.
    unsafe {
        core::ptr::write_volatile(a as *mut u32, PATTERN);
        core::ptr::write_volatile(a.add(4096) as *mut u32, !PATTERN);
    }
    let first = unsafe { core::ptr::read_volatile(b as *const u32) };
    let second = unsafe { core::ptr::read_volatile(b.add(4096) as *const u32) };
    assert_eq!(first, PATTERN, "shared a->b");
    assert_eq!(second, !PATTERN, "shared a->b second page");
    println!("std shm shared {:#x}", first);

    println!("std shm done");
}
