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

//! `/proc/isa`: what the hart says it implements, and what the kernel makes of it.
//!
//! User space has no way to execute `csrr misa` — the CSR is M-mode only — and
//! the multi-letter extensions are not even representable there. So the kernel
//! answers once here: the base string, the device tree's `riscv,isa`, the
//! multi-letter set it parsed, and the RVA profile verdicts with the exact
//! missing pieces. That turns "does this machine meet RVA23?" from a guess into
//! a file read, which is what a Linux-like system is supposed to offer.

use crate::{error::Error, vfs::procfs::ProcFileOps};
use alloc::vec::Vec;

pub(crate) struct IsaFile;

impl ProcFileOps for IsaFile {
    fn get_content(&self) -> Result<Vec<u8>, Error> {
        #[cfg(target_arch = "riscv64")]
        {
            Ok(crate::arch::riscv::isa::summary().into_bytes())
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            Ok(Vec::new())
        }
    }

    fn set_content(&self, _content: Vec<u8>) -> Result<usize, Error> {
        Ok(0)
    }
}
