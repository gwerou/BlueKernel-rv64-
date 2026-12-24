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

//! `/bin/std-smoke`: the smallest program that proves `std` runs on this
//! kernel.
//!
//! Every other user program in this tree is `#![no_std]` and reaches the
//! kernel through raw `ecall`s. This one is an ordinary Rust binary linked
//! against the prebuilt `riscv64-vivo-blueos` standard library, so passing it
//! means the whole runtime between `_start` and `main` works: the CRT's
//! `__libc_start_main`, the auxiliary vector, `environ`, the allocator,
//! formatting, the process-wide locks std takes on first use, and the exit
//! path back through `lang_start`.
//!
//! It is deliberately unambitious about what it *computes* — the point is the
//! runtime, not the arithmetic — and it prints one line per thing that would
//! fail independently:
//!
//! * `std ok` — `println!` reached the console, so stdio and `write(2)` work;
//! * `std sum 30` — a `Vec`, an iterator and `u32` arithmetic, so the
//!   allocator works;
//! * `std join 1,4,9,16` — `String`, `format!` through `ToOwned`/`join`, so
//!   growable heap strings work.
//!
//! A Wayland client is a `std` program with sockets and `mmap` on top; this is
//! the floor it stands on.

// The program never names anything from `librs`: it only calls `std`, which
// reaches the C layer (`write`, `malloc`, `pthread_*`, `memcpy`, ...) through
// `extern "C"` declarations. Those definitions live in `librs`, so the crate
// has to be in the link even though nothing here names it — without this the
// C symbols would come from nowhere and the link would fail.
extern crate librs;

fn main() {
    println!("std ok");
    let squares: Vec<u32> = (1..=4).map(|n| n * n).collect();
    println!("std sum {}", squares.iter().sum::<u32>());
    let joined = squares
        .iter()
        .map(u32::to_string)
        .collect::<Vec<String>>()
        .join(",");
    println!("std join {}", joined);
}
