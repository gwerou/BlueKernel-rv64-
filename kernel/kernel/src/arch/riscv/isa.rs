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

/// A multi-letter extension this kernel can name.
///
/// The list is deliberately short: every entry here is one the kernel either
/// uses, or has to reason about when deciding which application profile the
/// hart implements. An unknown name in a device tree is not an error — the
/// string may describe a newer hart than this kernel — it is simply not
/// remembered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Multi {
    Zicsr,
    Zifencei,
    Zicntr,
    Zihpm,
    Zba,
    Zbb,
    Zbs,
    Zicond,
    Zfh,
    Zfhmin,
    Zvbb,
    Zvbc,
    Zvkb,
    Zvknhb,
    Sstc,
    Svpbmt,
    Svinval,
    Svade,
    Svvptc,
}

impl Multi {
    const fn slot(self) -> u32 {
        match self {
            Self::Zicsr => 0,
            Self::Zifencei => 1,
            Self::Zicntr => 2,
            Self::Zihpm => 3,
            Self::Zba => 4,
            Self::Zbb => 5,
            Self::Zbs => 6,
            Self::Zicond => 7,
            Self::Zfh => 8,
            Self::Zfhmin => 9,
            Self::Zvbb => 10,
            Self::Zvbc => 11,
            Self::Zvkb => 12,
            Self::Zvknhb => 13,
            Self::Sstc => 14,
            Self::Svpbmt => 15,
            Self::Svinval => 16,
            Self::Svade => 17,
            Self::Svvptc => 18,
        }
    }

    const fn bit(self) -> u32 {
        1 << self.slot()
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Zicsr => "zicsr",
            Self::Zifencei => "zifencei",
            Self::Zicntr => "zicntr",
            Self::Zihpm => "zihpm",
            Self::Zba => "zba",
            Self::Zbb => "zbb",
            Self::Zbs => "zbs",
            Self::Zicond => "zicond",
            Self::Zfh => "zfh",
            Self::Zfhmin => "zfhmin",
            Self::Zvbb => "zvbb",
            Self::Zvbc => "zvbc",
            Self::Zvkb => "zvkb",
            Self::Zvknhb => "zvknhb",
            Self::Sstc => "sstc",
            Self::Svpbmt => "svpbmt",
            Self::Svinval => "svinval",
            Self::Svade => "svade",
            Self::Svvptc => "svvptc",
        }
    }
}

/// The multi-letter extensions a `riscv,isa` string named.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MultiSet {
    bits: u32,
}

impl MultiSet {
    pub const fn empty() -> Self {
        Self { bits: 0 }
    }

    pub const fn contains(self, extension: Multi) -> bool {
        self.bits & extension.bit() != 0
    }

    pub const fn bits(self) -> u32 {
        self.bits
    }

    /// Parse the multi-letter part of a `riscv,isa` string.
    ///
    /// The format is `rv64imafdc_zicsr1p0_zbb1p0`: a base with its single
    /// letters, then one `_`-separated token per multi-letter extension, each
    /// optionally carrying a version (`zba1p0`). Version suffixes are dropped —
    /// the kernel cares whether the extension is there, and a newer revision of
    /// `zba` is still `zba` — and names are matched case-insensitively because
    /// device trees are written by hand.
    pub fn parse_isa_string(raw: &str) -> Self {
        let mut set = Self::empty();
        for token in raw.split('_').skip(1) {
            let name = strip_version(token);
            for extension in ALL_MULTI {
                if name.eq_ignore_ascii_case(extension.name()) {
                    set.bits |= extension.bit();
                }
            }
        }
        set
    }

    /// The names in the set, space separated, in the spec's canonical order.
    pub fn names(self) -> alloc::string::String {
        let mut out = alloc::string::String::new();
        for extension in ALL_MULTI {
            if self.contains(extension) {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(extension.name());
            }
        }
        out
    }
}

/// Every multi-letter extension the kernel can name, in canonical order.
const ALL_MULTI: [Multi; 19] = [
    Multi::Zicsr,
    Multi::Zifencei,
    Multi::Zicntr,
    Multi::Zihpm,
    Multi::Zba,
    Multi::Zbb,
    Multi::Zbs,
    Multi::Zicond,
    Multi::Zfh,
    Multi::Zfhmin,
    Multi::Zvbb,
    Multi::Zvbc,
    Multi::Zvkb,
    Multi::Zvknhb,
    Multi::Sstc,
    Multi::Svpbmt,
    Multi::Svinval,
    Multi::Svade,
    Multi::Svvptc,
];

/// `zba1p0` → `zba`, `zicsr` → `zicsr`.
fn strip_version(token: &str) -> &str {
    let end = token
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(token.len());
    &token[..end]
}

/// An application-class profile from the RVA series.
///
/// The verdict is stated over what a hart can actually attest: `misa` reports
/// single letters, and the device tree's `riscv,isa` reports the multi-letter
/// ones. `Zicsr`, `Zifencei` and `Zicntr` are deliberately **not** required for
/// the verdict even though the profiles mandate them: they were split out of
/// the base `I` after the fact, so a hart that executes `csrr` happily may
/// still report only `rv64imafdc`. The kernel states that assumption (it runs
/// `csrr` at boot) instead of pretending to verify it.
///
/// The RVA23 verdict is therefore about the parts a kernel can observe and care
/// about: the vector unit, the bit-manipulation baseline, and conditional
/// moves.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Profile {
    Rva20,
    Rva22,
    Rva23,
}

impl Profile {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rva20 => "rva20u64",
            Self::Rva22 => "rva22u64",
            Self::Rva23 => "rva23u64",
        }
    }

    /// Single-letter extensions the profile requires of the hart.
    const fn singles(self) -> &'static [Extension] {
        match self {
            Self::Rva20 | Self::Rva22 => &[
                Extension::I,
                Extension::M,
                Extension::A,
                Extension::F,
                Extension::D,
                Extension::C,
            ],
            Self::Rva23 => &[
                Extension::I,
                Extension::M,
                Extension::A,
                Extension::F,
                Extension::D,
                Extension::C,
                Extension::V,
            ],
        }
    }

    /// Multi-letter extensions the profile requires.
    const fn multis(self) -> &'static [Multi] {
        match self {
            Self::Rva20 => &[],
            Self::Rva22 => &[
                Multi::Zba,
                Multi::Zbb,
                Multi::Zbs,
                Multi::Zicond,
                Multi::Zfh,
            ],
            Self::Rva23 => &[
                Multi::Zba,
                Multi::Zbb,
                Multi::Zbs,
                Multi::Zicond,
                Multi::Zfh,
                Multi::Zvbb,
                Multi::Zvbc,
                Multi::Zvkb,
                Multi::Zvknhb,
            ],
        }
    }

    pub fn satisfied_by(self, isa: Isa, multi: MultiSet) -> bool {
        if !isa.is_64_bit() {
            return false;
        }
        if !self.singles().iter().all(|e| isa.has(*e)) {
            return false;
        }
        self.multis().iter().all(|e| multi.contains(*e))
    }

    /// What a hart is missing for this profile, as a printable list.
    ///
    /// Empty means the profile is met; the same walk answers both "is it met"
    /// and "what would it take", so the report can never disagree with the
    /// verdict.
    pub fn missing_for(self, isa: Isa, multi: MultiSet) -> alloc::string::String {
        let mut out = alloc::string::String::new();
        let mut letters = alloc::string::String::new();
        if !isa.is_64_bit() {
            // A 32-bit hart fails every U64 profile on width alone.
            out.push_str("rv64");
        }
        for extension in self.singles() {
            if !isa.has(*extension) {
                letters.push(extension.letter());
            }
        }
        // Letters read as one word (`imafdc`), the way the ISA is written;
        // multi-letter names are separate words because they carry `_`.
        if !letters.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&letters);
        }
        for extension in self.multis() {
            if !multi.contains(*extension) {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(extension.name());
            }
        }
        out
    }
}

/// The highest profile this hart implements, or `None`.
pub fn highest_profile(isa: Isa, multi: MultiSet) -> Option<Profile> {
    [Profile::Rva23, Profile::Rva22, Profile::Rva20]
        .into_iter()
        .find(|p| p.satisfied_by(isa, multi))
}

/// Longest `riscv,isa` string kept for reporting.
const ISA_STRING_MAX: usize = 128;

/// The multi-letter view recorded once the device tree is readable.
static DTB_ISA: crate::sync::spinlock::SpinLock<DtbIsa> =
    crate::sync::spinlock::SpinLock::new(DtbIsa::empty());

/// A `riscv,isa` string, stored as bytes so the report needs no allocation at
/// the point of reading and no lock held while formatting.
#[derive(Copy, Clone)]
struct DtbIsa {
    bytes: [u8; ISA_STRING_MAX],
    len: usize,
}

impl DtbIsa {
    const fn empty() -> Self {
        Self {
            bytes: [0; ISA_STRING_MAX],
            len: 0,
        }
    }

    fn as_str(&self) -> Option<&str> {
        if self.len == 0 {
            return None;
        }
        core::str::from_utf8(&self.bytes[..self.len]).ok()
    }
}

/// Record the hart's `riscv,isa` string from the device tree.
///
/// `misa` cannot report multi-letter extensions, and the device tree is the
/// only place a booted hart describes them. Reading it once at boot means the
/// rest of the kernel — and `/proc/isa` — can ask a question that costs nothing.
///
/// Returns whether a string was found.
pub fn record_dtb_isa() -> bool {
    let addr = crate::arch::riscv::boot_dtb_addr();
    if addr.is_null() {
        return false;
    }
    // SAFETY: `a1` came from firmware and the tree stays valid for the kernel's
    // lifetime; nothing here writes to it.
    let Ok(fdt) = (unsafe { flat_device_tree::Fdt::from_ptr(addr) }) else {
        return false;
    };
    let Some(raw) = fdt
        .cpus()
        .find_map(|cpu| cpu.property("riscv,isa").and_then(|p| p.as_str()))
    else {
        return false;
    };
    let bytes = raw.as_bytes();
    let len = bytes.len().min(ISA_STRING_MAX);
    let mut guard = DTB_ISA.irqsave_lock();
    guard.bytes[..len].copy_from_slice(&bytes[..len]);
    guard.len = len;
    true
}

/// The recorded `riscv,isa` string, if the device tree had one.
pub fn dtb_isa_string() -> Option<alloc::string::String> {
    DTB_ISA
        .irqsave_lock()
        .as_str()
        .map(alloc::string::ToString::to_string)
}

/// The multi-letter set the recorded string names.
pub fn dtb_multi_set() -> MultiSet {
    match dtb_isa_string() {
        Some(raw) => MultiSet::parse_isa_string(&raw),
        None => MultiSet::empty(),
    }
}

/// Hand the extensions this hart really has to the accelerator layer.
///
/// The device tree is the only source that can name multi-letter extensions, so
/// it is also the only honest source for "may I execute `orc.b` here?". Trusting
/// it is the same bet Linux makes with `hwprobe`: firmware that lies about `Zbb`
/// gets an illegal instruction, not a silent wrong answer.
///
/// Returns whether the accelerated bodies are now in use.
pub fn enable_accel() -> bool {
    let present = dtb_multi_set().contains(Multi::Zbb);
    crate::accel::set_zbb(present);
    present
}

/// A one-line profile verdict for the boot log: `rva20u64=yes rva22u64=no ...`.
pub fn profile_brief(isa: Isa, multi: MultiSet) -> alloc::string::String {
    let mut out = alloc::string::String::new();
    for profile in [Profile::Rva20, Profile::Rva22, Profile::Rva23] {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(profile.name());
        out.push('=');
        out.push_str(if profile.satisfied_by(isa, multi) {
            "yes"
        } else {
            "no"
        });
    }
    out
}

/// What `/proc/isa` says: the hart, the tree's opinion, and the verdicts.
///
/// The two sources are printed side by side because they can disagree, and the
/// disagreement is the interesting part: `misa` is the hardware's own answer,
/// while `riscv,isa` is what firmware chose to describe.
pub fn summary() -> alloc::string::String {
    let isa = Isa::read();
    let multi = dtb_multi_set();
    let mut out = alloc::string::String::new();
    out.push_str(&alloc::format!("isa: {}\n", isa));
    match dtb_isa_string() {
        Some(raw) => out.push_str(&alloc::format!("dtb-isa: {raw}\n")),
        None => out.push_str("dtb-isa: unavailable\n"),
    }
    let names = multi.names();
    out.push_str(&alloc::format!(
        "multi: {}\n",
        if names.is_empty() {
            "none"
        } else {
            names.as_str()
        }
    ));
    // Which body the hot paths actually run. A profile verdict that is never
    // acted on is a claim nobody can check, so say what is in use.
    out.push_str(&alloc::format!(
        "accel: zbb={}\n",
        if crate::accel::zbb() { "on" } else { "off" }
    ));
    for profile in [Profile::Rva20, Profile::Rva22, Profile::Rva23] {
        let missing = profile.missing_for(isa, multi);
        if missing.is_empty() {
            out.push_str(&alloc::format!("{}: yes\n", profile.name()));
        } else {
            out.push_str(&alloc::format!(
                "{}: no (missing: {})\n",
                profile.name(),
                missing
            ));
        }
    }
    out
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
/// S extension is implemented. This function opens only the M-mode gate;
/// `arch::riscv::user::bootstrap` opens the second one through
/// `arch::riscv::smode::open_counters_to_supervisor` whenever `misa.S` says
/// the hart has it, so a U-mode `rdtime` on QEMU `virt` does not trap.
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
    use super::{highest_profile, profile_brief, Extension, Isa, Multi, MultiSet, Profile};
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
    fn multi_letters_are_parsed_from_the_tree_string() {
        let set =
            MultiSet::parse_isa_string("rv64imafdc_zicsr_zifencei_zba1p0_zbb1p0_zbs_zicond_zfh");
        assert!(set.contains(Multi::Zicsr));
        assert!(set.contains(Multi::Zifencei));
        // `zba1p0` is still `zba`; the revision does not change the name.
        assert!(set.contains(Multi::Zba));
        assert!(set.contains(Multi::Zicond));
        assert!(set.contains(Multi::Zfh));
        assert!(!set.contains(Multi::Zvknhb));
        assert!(!set.contains(Multi::Zihpm));
    }

    #[test]
    fn multi_letters_are_matched_case_insensitively_and_unknown_names_ignored() {
        // Device trees are hand-written; a newer hart may name extensions this
        // kernel has never heard of, and that must not poison the parse.
        let set = MultiSet::parse_isa_string("rv64imafdc_ZBA_Zbb_zfuturething_zvbb");
        assert!(set.contains(Multi::Zba));
        assert!(set.contains(Multi::Zbb));
        assert!(set.contains(Multi::Zvbb));
        assert_eq!(set.names(), "zba zbb zvbb");
    }

    #[test]
    fn a_bare_base_string_has_no_multi_letters() {
        // The common QEMU case: no `_` at all, so no multi-letter part exists.
        assert_eq!(
            MultiSet::parse_isa_string("rv64imafdcsu"),
            MultiSet::empty()
        );
        assert_eq!(MultiSet::parse_isa_string(""), MultiSet::empty());
    }

    #[test]
    fn rva20_needs_only_the_base_letters() {
        let isa = Isa::from_bits(rv64gc_bits());
        assert!(Profile::Rva20.satisfied_by(isa, MultiSet::empty()));
        assert_eq!(
            highest_profile(isa, MultiSet::empty()),
            Some(Profile::Rva20)
        );
        // Without F/D it is not an application-class hart at all.
        let no_fp = Isa::from_bits(rv64gc_bits() & !((1 << 5) | (1 << 3)));
        assert!(!Profile::Rva20.satisfied_by(no_fp, MultiSet::empty()));
    }

    #[test]
    fn rva22_needs_the_bit_manipulation_baseline() {
        let isa = Isa::from_bits(rv64gc_bits());
        let partial = MultiSet::parse_isa_string("rv64imafdc_zba_zbb_zbs_zfh");
        assert!(!Profile::Rva22.satisfied_by(isa, partial));
        assert_eq!(
            Profile::Rva22.missing_for(isa, partial),
            "zicond",
            "the report must name exactly what is absent"
        );

        let full = MultiSet::parse_isa_string("rv64imafdc_zba_zbb_zbs_zicond_zfh");
        assert!(Profile::Rva22.satisfied_by(isa, full));
        assert_eq!(highest_profile(isa, full), Some(Profile::Rva22));
    }

    #[test]
    fn rva23_needs_the_vector_unit_and_vector_crypto() {
        let isa = Isa::from_bits(rv64gc_bits() | (1 << 21)); // + V
        let scalar_only = MultiSet::parse_isa_string("rv64imafdcv_zba_zbb_zbs_zicond_zfh");
        assert!(!Profile::Rva23.satisfied_by(isa, scalar_only));
        assert_eq!(
            Profile::Rva23.missing_for(isa, scalar_only),
            "zvbb zvbc zvkb zvknhb"
        );

        let full =
            MultiSet::parse_isa_string("rv64imafdcv_zba_zbb_zbs_zicond_zfh_zvbb_zvbc_zvkb_zvknhb");
        assert!(Profile::Rva23.satisfied_by(isa, full));
        assert_eq!(highest_profile(isa, full), Some(Profile::Rva23));
        // A hart that meets RVA23 also meets the profiles below it.
        assert!(Profile::Rva22.satisfied_by(isa, full));
        assert!(Profile::Rva20.satisfied_by(isa, full));
    }

    #[test]
    fn a_32_bit_hart_never_meets_a_u64_profile() {
        let isa = Isa::from_bits(1usize << (usize::BITS - 2));
        assert_eq!(highest_profile(isa, MultiSet::empty()), None);
        assert_eq!(
            Profile::Rva20.missing_for(isa, MultiSet::empty()),
            "rv64 imafdc"
        );
    }

    #[test]
    fn brief_says_all_three_verdicts() {
        let isa = Isa::from_bits(rv64gc_bits());
        assert_eq!(
            profile_brief(isa, MultiSet::empty()),
            "rva20u64=yes rva22u64=no rva23u64=no"
        );
    }

    #[test]
    fn empty_misa_is_rv64_by_default() {
        // Some emulators zero MXL. We report the 64-bit prefix rather than a
        // naked "rv", and report no extensions at all.
        let isa = Isa::from_bits(0);
        assert_eq!(isa.to_string(), "rv64");
    }
}
