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

//! `/proc/cpuinfo`: one stanza per logical CPU, in the layout `lscpu`, `nproc`
//! and every `grep -c ^processor /proc/cpuinfo` already know how to read.
//!
//! What a portable program needs from this file is which CPUs exist and how
//! they are numbered, so the numbering printed here is the kernel's own logical
//! CPU index — the one the scheduler and `sched_setaffinity` use — not the raw
//! hart id. The physical id is printed next to it because on a board with
//! sparse hart ids the two differ, and a reader who assumes they match is how
//! affinity masks end up addressing the wrong hart.
//!
//! `misa` is M-mode only and can only be read on the hart executing the read,
//! so the ISA stanza describes this CPU and the file says so rather than
//! pretending to have sampled all of them.

use crate::{error::Error, vfs::procfs::ProcFileOps};
use alloc::vec::Vec;

pub(crate) struct CpuInfoFile;

impl ProcFileOps for CpuInfoFile {
    fn get_content(&self) -> Result<Vec<u8>, Error> {
        Ok(render().into_bytes())
    }

    /// `/proc/cpuinfo` describes hardware, so a write is refused rather than
    /// accepted and ignored: a program that writes here has misunderstood the
    /// file, and telling it so is cheaper than letting it believe it worked.
    fn set_content(&self, _content: Vec<u8>) -> Result<usize, Error> {
        Err(crate::error::code::EPERM)
    }
}

#[cfg(target_arch = "riscv64")]
fn render() -> alloc::string::String {
    use crate::arch::riscv::isa::{self, Isa};

    let isa_string = alloc::format!("{}", Isa::read());
    let dtb_isa =
        isa::dtb_isa_string().unwrap_or_else(|| alloc::string::String::from("unavailable"));
    let multi = isa::dtb_multi_set();
    let profile = isa::profile_brief(Isa::read(), multi);
    let harts = crate::arch::riscv::cpu_count();

    let mut out = alloc::string::String::new();
    for cpu in 0..harts.max(1) {
        out.push_str(&alloc::format!("processor\t: {cpu}\n"));
        out.push_str(&alloc::format!(
            "hart\t\t: {}\n",
            crate::arch::riscv::hart_id_for_cpu(cpu)
        ));
        out.push_str(&alloc::format!("isa\t\t: {isa_string}\n"));
        out.push_str(&alloc::format!("dtb-isa\t\t: {dtb_isa}\n"));
        out.push_str(&alloc::format!("uarch\t\t: {profile}\n"));
        out.push_str("mmu\t\t: sv39\n");
        out.push_str("mmu-type\t: riscv,sv39\n");
        out.push('\n');
    }
    out
}

#[cfg(not(target_arch = "riscv64"))]
fn render() -> alloc::string::String {
    alloc::string::String::from("processor\t: 0\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's test image runs its own harness, so `#[test]` has to be
    // this attribute: the builtin one pulls libtest and std into a
    // `#![no_std]` crate and collides with its `panic_handler`.
    use blueos_test_macro::test;

    /// The shape `nproc` and `lscpu` rely on: a `processor` line per CPU, and
    /// stanzas separated by a blank line so a parser can split on it.
    #[test]
    fn every_stanza_has_a_processor_line() {
        let text = render();
        let stanzas: Vec<&str> = text.split("\n\n").filter(|s| !s.is_empty()).collect();
        assert!(!stanzas.is_empty());
        for (index, stanza) in stanzas.iter().enumerate() {
            let first = stanza.lines().next().unwrap();
            assert!(
                first.starts_with(&alloc::format!("processor\t: {index}")),
                "stanza {index} starts with {first:?}"
            );
        }
    }
}
