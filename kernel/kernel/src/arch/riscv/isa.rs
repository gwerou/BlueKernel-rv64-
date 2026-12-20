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

//! What this hart actually implements, read from `misa`.
//!
//! RVA20/RVA22/RVA23 are statements about a *hart*, not about a kernel, so a
//! kernel that claims to target them has to be able to say which of those
//! extensions the machine it is running on really has. Until now nothing read
//! `misa`: the console could report DRAM size and MMIO windows but not whether
//! the CPU is even rv64gc, and `M`-only hardware was indistinguishable from a
//! full application-class core until something trapped.
//!
//! `misa` is readable in M-mode only, which is why this lives in the kernel
//! rather than in a shared library: an S-mode payload (the eventual
//! BRS-I/UEFI world) has to be told the same facts through the device tree.
//!
//! This module reports; it does not yet switch state on the answer. The two
//! consumers that will is `mstatus.FS` (needs F/D *and* an FP context switch)
//! and `Svpbmt` (needs PBMTE plus a page-table encoding change).

use core::fmt;

/// The single-letter extensions `misa` has a bit for.
///
/// Multi-letter extensions (`Zicsr`, `Zicntr`, `Sv39`, ...) are deliberately
/// absent: `misa` cannot report them, and guessing from single letters is how
/// kernels end up using instructions the hart does not have.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Extension {
    A,
    B,
    C,
    D,
    E,
    F,
    H,
    I,
    M,
    Q,
    S,
    U,
    V,
}

impl Extension {
    /// The bit this extension occupies in `misa`.
    const fn bit(self) -> usize {
        match self {
            Self::A => 1 << 0,
            Self::B => 1 << 1,
            Self::C => 1 << 2,
            Self::D => 1 << 3,
            Self::E => 1 << 4,
            Self::F => 1 << 5,
            Self::H => 1 << 7,
            Self::I => 1 << 8,
            Self::M => 1 << 12,
            Self::Q => 1 << 16,
            Self::S => 1 << 18,
            Self::U => 1 << 20,
            Self::V => 1 << 21,
        }
    }

    const fn letter(self) -> char {
        match self {
            Self::A => 'a',
            Self::B => 'b',
            Self::C => 'c',
            Self::D => 'd',
            Self::E => 'e',
            Self::F => 'f',
            Self::H => 'h',
            Self::I => 'i',
            Self::M => 'm',
            Self::Q => 'q',
            Self::S => 's',
            Self::U => 'u',
            Self::V => 'v',
        }
    }
}

/// Canonical extension order for an ISA string, restricted to what `misa`
/// can report. The spec's order is I, M, A, F, D, Q, L, C, B, J, T, P, V, N,
/// H, S, U; `L`, `J`, `T`, `P` and `N` have no `misa` bit.
const STRING_ORDER: [Extension; 11] = [
    Extension::I,
    Extension::M,
    Extension::A,
    Extension::F,
    Extension::D,
    Extension::Q,
    Extension::C,
    Extension::B,
    Extension::V,
    Extension::H,
    Extension::S,
];

impl fmt::Display for Extension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.letter())
    }
}

/// A snapshot of `misa`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Isa {
    bits: usize,
}

impl Isa {
    /// Read this hart's `misa`.
    pub fn read() -> Self {
        let bits: usize;
        // SAFETY: `misa` is a read-only CSR here and reading it has no effect
        // on any other hart or on memory.
        unsafe {
            core::arch::asm!("csrr {}, misa", out(reg) bits, options(nostack, nomem));
        }
        Self { bits }
    }

    pub const fn from_bits(bits: usize) -> Self {
        Self { bits }
    }

    pub const fn bits(self) -> usize {
        self.bits
    }

    pub const fn has(self, extension: Extension) -> bool {
        self.bits & extension.bit() != 0
    }

    /// `misa.MXL`: 1 = 32-bit, 2 = 64-bit, 3 = 128-bit.
    pub const fn mxl(self) -> usize {
        (self.bits >> (usize::BITS - 2)) & 0b11
    }

    /// Whether `misa` reports the 64-bit base, i.e. whether this is an rv64
    /// hart, independent of what the kernel was compiled for.
    pub const fn is_64_bit(self) -> bool {
        self.mxl() == 2
    }
}

impl fmt::Display for Isa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The width here is the hart's, not the target's: a 32-bit kernel
        // booted on 128-bit hardware should say so rather than lie.
        let prefix = match self.mxl() {
            1 => "rv32",
            3 => "rv128",
            _ => "rv64",
        };
        f.write_str(prefix)?;
        // `E` is exclusive with `I`; print whichever the hart reports.
        if self.has(Extension::E) {
            f.write_str("e")?;
            for extension in STRING_ORDER {
                if extension != Extension::I && self.has(extension) {
                    write!(f, "{extension}")?;
                }
            }
        } else {
            for extension in STRING_ORDER {
                if self.has(extension) {
                    write!(f, "{extension}")?;
                }
            }
        }
        if self.has(Extension::U) {
            f.write_str("u")?;
        }
        Ok(())
    }
}

/// Delegate `time`, `cycle` and `instret` reads to U-mode (`mcounteren`).
///
/// Zicntr is part of every RVA profile, and both Rust's `Instant` and glibc's
/// `clock_gettime` fall back to `rdtime` on RISC-V. With `mcounteren` cleared
/// those reads trap, so a user program pays a full trap per timestamp and any
/// calibration loop turns into a trap storm.
///
/// Setting a bit for a counter the hart does not implement is harmless: the
/// read stays an illegal instruction, exactly as it is today.
///
/// An S-mode kernel/payload needs the companion `scounteren` gate as well,
/// because U-mode reads traverse both `mcounteren` and `scounteren` when the
/// S extension is implemented. M-mode boot keeps its original sequence here;
/// `arch::riscv::smode::open_counters_to_supervisor` prepares both CSRs for
/// the future S-mode path.
///
/// # Safety
///
/// Writes a per-hart CSR. Call once per hart from early boot, before any
/// thread can execute in U-mode.
pub unsafe fn delegate_counters_to_user() {
    const MCOUNTEREN_CY: usize = 1 << 0;
    const MCOUNTEREN_TM: usize = 1 << 1;
    const MCOUNTEREN_IR: usize = 1 << 2;
    // SAFETY: `mcounteren` (0x306) is a per-hart M-mode CSR; the caller
    // guarantees no U-mode thread is running on this hart.
    unsafe {
        core::arch::asm!(
            "csrs mcounteren, {bits}",
            bits = in(reg) MCOUNTEREN_CY | MCOUNTEREN_TM | MCOUNTEREN_IR,
            options(nostack),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Extension, Isa};
    use alloc::string::ToString;
    use blueos_test_macro::test;

    /// `misa` as QEMU's default `rv64` CPU reports it: I M A F D C S U, MXL=2.
    fn rv64gc_bits() -> usize {
        (2usize << (usize::BITS - 2))
            | (1 << 8)   // I
            | (1 << 12)  // M
            | (1 << 0)   // A
            | (1 << 5)   // F
            | (1 << 3)   // D
            | (1 << 2)   // C
            | (1 << 18)  // S
            | (1 << 20) // U
    }

    #[test]
    fn reports_the_letters_the_bits_stand_for() {
        let isa = Isa::from_bits(rv64gc_bits());
        assert!(isa.has(Extension::I));
        assert!(isa.has(Extension::M));
        assert!(isa.has(Extension::A));
        assert!(isa.has(Extension::F));
        assert!(isa.has(Extension::D));
        assert!(isa.has(Extension::C));
        assert!(isa.has(Extension::S));
        assert!(isa.has(Extension::U));
        // The parts RVA23 adds on top are absent, which is the point of
        // reading rather than assuming.
        assert!(!isa.has(Extension::B));
        assert!(!isa.has(Extension::V));
        assert!(!isa.has(Extension::H));
        assert!(!isa.has(Extension::Q));
        assert!(!isa.has(Extension::E));
    }

    #[test]
    fn string_follows_the_canonical_extension_order() {
        let isa = Isa::from_bits(rv64gc_bits());
        let expected = if usize::BITS == 32 {
            "rv32imafdcsu"
        } else {
            "rv64imafdcsu"
        };
        assert_eq!(isa.to_string(), expected);
    }

    #[test]
    fn string_carries_the_optional_letters_in_the_right_slots() {
        // Same hart plus B and V: B goes after C, V after B.
        let isa = Isa::from_bits(rv64gc_bits() | (1 << 1) | (1 << 21));
        let expected = if usize::BITS == 32 {
            "rv32imafdcbvsu"
        } else {
            "rv64imafdcbvsu"
        };
        assert_eq!(isa.to_string(), expected);
    }

    #[test]
    fn base_less_hart_does_not_claim_a_base() {
        // Only M, no I and no E: a hart that cannot run this kernel at all.
        let isa = Isa::from_bits(rv64gc_bits() & !(1 << 8));
        assert!(!isa.has(Extension::I));
        assert_eq!(isa.to_string(), "rv64mafdcsu");
    }

    #[test]
    fn e_isa_prints_one_base_letter() {
        // E is exclusive with I; a hart that reports both is malformed, but the
        // string must still contain at most one base letter.
        let isa = Isa::from_bits((2usize << (usize::BITS - 2)) | (1 << 4));
        let expected = if usize::BITS == 32 { "rv32e" } else { "rv64e" };
        assert_eq!(isa.to_string(), expected);
    }

    #[test]
    fn mxl_decides_the_width_prefix() {
        let sixty_four = Isa::from_bits(2usize << (usize::BITS - 2));
        assert!(sixty_four.is_64_bit());
        assert_eq!(sixty_four.mxl(), 2);

        let thirty_two = Isa::from_bits(1usize << (usize::BITS - 2));
        assert!(!thirty_two.is_64_bit());
        assert!(thirty_two.to_string().starts_with("rv32"));
    }

    #[test]
    fn empty_misa_is_rv64_by_default() {
        // Some emulators zero MXL. We report the 64-bit prefix rather than a
        // naked "rv", and report no extensions at all.
        let isa = Isa::from_bits(0);
        assert_eq!(isa.to_string(), "rv64");
    }
}
