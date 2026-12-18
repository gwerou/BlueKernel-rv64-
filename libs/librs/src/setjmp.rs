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

//! `setjmp`/`longjmp` for riscv64.
//!
//! The C world this runtime is meant to host — QuickJS today — cannot start
//! without them: the engine implements exceptions as a `setjmp` at the entry of
//! every interpreter frame and a `longjmp` when a JS exception is thrown. The
//! repository had no implementation at all, only a `#include` inside
//! `dtoa.c`.
//!
//! The buffer holds every callee-saved register the ABI promises to preserve:
//! `ra`, `sp`, `s0`–`s11` and `fs0`–`fs11`. That is the complete set a
//! `longjmp` has to restore for the caller to resume as if `setjmp` had just
//! returned; nothing caller-saved survives a call anyway.
//!
//! # Layout
//!
//! [`JmpBuf`] is a flat, pointer-free image written by the assembly below, so a
//! C `jmp_buf` (declared by the matching header) is byte-identical:
//!
//! | offset | field |
//! |--------|-------|
//! | 0      | `ra` |
//! | 8      | `sp` |
//! | 16     | `s0` … `s11` (12 words) |
//! | 112    | `fs0` … `fs11` (12 doubles) |
//!
//! # Semantics
//!
//! `setjmp` returns 0 on the direct call and `val` (never 0) when reached by a
//! `longjmp`, exactly as C requires. Jumping from a thread whose stack is gone
//! is undefined, as it is everywhere else.

#![cfg(target_arch = "riscv64")]

use core::mem::size_of;

/// Saved machine state, written by `setjmp` and consumed by `longjmp`.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct JmpBuf {
    pub ra: u64,
    pub sp: u64,
    /// `s0`–`s11`, in register order.
    pub callee_saved: [u64; 12],
    /// `fs0`–`fs11`, as raw bits.
    pub callee_saved_float: [u64; 12],
}

/// 26 eight-byte slots: `ra`, `sp`, twelve integer and twelve float registers.
const _: () = assert!(size_of::<JmpBuf>() == 26 * 8);
/// `s0` starts after `ra` and `sp`.
const _: () = assert!(core::mem::offset_of!(JmpBuf, callee_saved) == 16);
/// `fs0` starts after the twelve integer registers.
const _: () = assert!(core::mem::offset_of!(JmpBuf, callee_saved_float) == 112);

// The bodies are hand-written rather than built from `asm!` operands: reading a
// callee-saved register as an operand would make the compiler responsible for
// its value, which is precisely what this code must observe, not arrange.
core::arch::global_asm!(
    ".section .text.setjmp",
    ".globl setjmp",
    ".globl _setjmp",
    ".type setjmp,@function",
    "setjmp:",
    "_setjmp:",
    "sd ra, 0(a0)",
    "sd sp, 8(a0)",
    "sd s0, 16(a0)",
    "sd s1, 24(a0)",
    "sd s2, 32(a0)",
    "sd s3, 40(a0)",
    "sd s4, 48(a0)",
    "sd s5, 56(a0)",
    "sd s6, 64(a0)",
    "sd s7, 72(a0)",
    "sd s8, 80(a0)",
    "sd s9, 88(a0)",
    "sd s10, 96(a0)",
    "sd s11, 104(a0)",
    "fsd fs0, 112(a0)",
    "fsd fs1, 120(a0)",
    "fsd fs2, 128(a0)",
    "fsd fs3, 136(a0)",
    "fsd fs4, 144(a0)",
    "fsd fs5, 152(a0)",
    "fsd fs6, 160(a0)",
    "fsd fs7, 168(a0)",
    "fsd fs8, 176(a0)",
    "fsd fs9, 184(a0)",
    "fsd fs10, 192(a0)",
    "fsd fs11, 200(a0)",
    "li a0, 0",
    "ret",
    ".size setjmp, . - setjmp",
    ".section .text.longjmp",
    ".globl longjmp",
    ".globl _longjmp",
    ".type longjmp,@function",
    "longjmp:",
    "_longjmp:",
    "ld ra, 0(a0)",
    "ld sp, 8(a0)",
    "ld s0, 16(a0)",
    "ld s1, 24(a0)",
    "ld s2, 32(a0)",
    "ld s3, 40(a0)",
    "ld s4, 48(a0)",
    "ld s5, 56(a0)",
    "ld s6, 64(a0)",
    "ld s7, 72(a0)",
    "ld s8, 80(a0)",
    "ld s9, 88(a0)",
    "ld s10, 96(a0)",
    "ld s11, 104(a0)",
    "fld fs0, 112(a0)",
    "fld fs1, 120(a0)",
    "fld fs2, 128(a0)",
    "fld fs3, 136(a0)",
    "fld fs4, 144(a0)",
    "fld fs5, 152(a0)",
    "fld fs6, 160(a0)",
    "fld fs7, 168(a0)",
    "fld fs8, 176(a0)",
    "fld fs9, 184(a0)",
    "fld fs10, 192(a0)",
    "fld fs11, 200(a0)",
    // C says `longjmp(env, 0)` makes `setjmp` return 1, because 0 would be
    // indistinguishable from the direct return.
    "mv a0, a1",
    "bnez a0, 2f",
    "li a0, 1",
    "2:",
    "ret",
    ".size longjmp, . - longjmp",
);
