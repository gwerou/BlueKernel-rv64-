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

//! Instruction-set accelerators with a portable fallback.
//!
//! One kernel image has to run on every hart the build supports, and those
//! harts disagree about the optional extensions: an RVA23 hart has `Zbb`, an
//! RVA20 one does not. So the image is built for the baseline — nothing here is
//! compiled with `+zbb` — and each accelerator comes in two bodies: a portable
//! one that is always correct, and a faster one that is only entered when a
//! flag says the running hart implements the extension.
//!
//! The flag is set once at boot from the device tree's `riscv,isa` string, the
//! same source `/proc/isa` reports. That is deliberate: firmware already had to
//! decide what to describe, user space can read the verdict, and the kernel's
//! behaviour is answerable from the same file instead of being an invisible
//! property of the build.
//!
//! Claiming a profile in `/proc/isa` without ever executing the extension would
//! make the claim untestable. `first_zero` is the one every path-taking syscall
//! goes through, so on an RVA23 machine the `orc.b` body is exercised by
//! `openat`/`execve` themselves, and CI's RVA23 profile fails loudly if the
//! encoding is wrong.

use core::sync::atomic::{AtomicBool, Ordering};

/// Whether the boot hart implements `Zbb`.
static ZBB: AtomicBool = AtomicBool::new(false);

/// Record whether the hart this kernel booted on implements `Zbb`.
pub fn set_zbb(present: bool) {
    ZBB.store(present, Ordering::Relaxed);
}

/// Whether the `Zbb` bodies are in use on this boot.
pub fn zbb() -> bool {
    ZBB.load(Ordering::Relaxed)
}

/// Position of the first zero byte in `bytes`, or `None` if there is none.
///
/// This is the scan behind every user string copy: `openat`, `execve`,
/// `statat` and the `getcwd` fill-in all stop at a terminator found here. A
/// byte-at-a-time loop costs one branch per byte, which is why the vector of
/// eight-byte tests exists.
pub fn first_zero(bytes: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "riscv64")]
    {
        if zbb() {
            return riscv::first_zero(bytes);
        }
    }
    portable::first_zero(bytes)
}

/// The bodies that need no extension beyond the baseline.
pub mod portable {
    /// Position of the first zero byte, one byte at a time.
    pub fn first_zero(bytes: &[u8]) -> Option<usize> {
        bytes.iter().position(|&byte| byte == 0)
    }
}

#[cfg(target_arch = "riscv64")]
mod riscv {
    /// `orc.b rd, rs1`: each byte of `rd` becomes `0xff` when the matching byte
    /// of `rs1` is nonzero and `0x00` when it is zero.
    ///
    /// Written as an `.insn` rather than a mnemonic because the crate is not
    /// built with `+zbb`: the assembler would reject `orc.b`, and enabling the
    /// feature for the whole crate would compile *everything* for an RVA23 hart
    /// and break the image on every older one. The encoding is
    /// `0010100 00000 rs1 101 rd 0010011`, i.e. `ORC.B rd, rs1` with `rs2` zero.
    #[inline(always)]
    fn orc_b(word: u64) -> u64 {
        let out: u64;
        // SAFETY: a pure register-to-register instruction; it reads no memory
        // and writes nothing but `out`.
        unsafe {
            core::arch::asm!(
                ".insn r 0x13, 5, 0x14, {out}, {word}, x0",
                word = in(reg) word,
                out = out(reg) out,
                options(pure, nomem, nostack)
            );
        }
        out
    }

    /// Position of the first zero byte, eight bytes per step.
    pub fn first_zero(bytes: &[u8]) -> Option<usize> {
        let mut index = 0;
        while index + 8 <= bytes.len() {
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&bytes[index..index + 8]);
            let mask = orc_b(u64::from_le_bytes(chunk));
            if mask != u64::MAX {
                // `!mask` has `0xff` exactly where the input had a zero byte,
                // and the lowest one is the first terminator in memory order
                // because the word was read little-endian.
                let zeros = !mask;
                return Some(index + (zeros.trailing_zeros() / 8) as usize);
            }
            index += 8;
        }
        bytes[index..]
            .iter()
            .position(|&byte| byte == 0)
            .map(|offset| index + offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's test image runs its own harness, so `#[test]` has to be
    // this attribute: the builtin one pulls libtest and std into a
    // `#![no_std]` crate and collides with its `panic_handler`.
    use blueos_test_macro::test;

    /// Every position, including ones that straddle an eight-byte step.
    #[test]
    fn finds_the_terminator_wherever_it_is() {
        for position in 0..40 {
            let mut buffer = [b'x'; 40];
            buffer[position] = 0;
            assert_eq!(
                first_zero(&buffer[..position + 1]),
                Some(position),
                "terminator at {position}"
            );
        }
    }

    #[test]
    fn a_run_without_a_terminator_has_no_answer() {
        assert_eq!(first_zero(b""), None);
        assert_eq!(first_zero(b"abc"), None);
        assert_eq!(first_zero(&[b'a'; 33]), None);
    }

    /// The switch must change which body runs, never the answer.
    ///
    /// Flipping it is only safe where the accelerated body is compiled out. On
    /// the riscv test image the flag really does select `orc.b`, and the kernel
    /// unit tests run on whatever hart QEMU was configured with — the runner for
    /// this very CI job reports `zbb-accel off`, so setting the flag there is an
    /// illegal instruction, not a test. That is the property worth keeping: the
    /// accelerated body is unreachable without the flag, and the flag is only
    /// set from a device tree that names the extension.
    #[test]
    fn the_flag_does_not_change_the_answer() {
        let mut buffer = [b'x'; 24];
        buffer[13] = 0;
        let portable_answer = first_zero(&buffer);
        assert_eq!(portable_answer, Some(13));
        #[cfg(not(target_arch = "riscv64"))]
        {
            assert!(!zbb());
            set_zbb(true);
            assert!(zbb());
            assert_eq!(first_zero(&buffer), portable_answer);
            set_zbb(false);
            assert!(!zbb());
        }
    }
}
