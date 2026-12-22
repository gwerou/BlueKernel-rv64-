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

//! `/proc/uefi`: which boot path was taken, and what firmware left behind.
//!
//! A system that can be started two ways — by a bootloader passing `a1`, or by
//! UEFI firmware handing over its memory map — only behaves predictably if user
//! space can tell which one happened. The number that matters most is the
//! usable memory the firmware reported: it is the only account of RAM that came
//! from the firmware itself rather than from the device tree.

use crate::{error::Error, vfs::procfs::ProcFileOps};
use alloc::vec::Vec;

pub(crate) struct UefiFile;

impl ProcFileOps for UefiFile {
    fn get_content(&self) -> Result<Vec<u8>, Error> {
        #[cfg(target_arch = "riscv64")]
        {
            Ok(crate::arch::riscv::uefi::summary().into_bytes())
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
