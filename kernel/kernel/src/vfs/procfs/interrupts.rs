// Copyright (c) 2025 vivo Mobile Communication Co., Ltd.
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

use crate::{error::Error, irq, vfs::procfs::ProcFileOps};
use alloc::{string::String, vec::Vec};
use core::fmt::Write;

/// `/proc/interrupts`: which lines have a handler, and how often each ran.
///
/// One line per registration rather than a column per CPU, because a shared
/// line already has more than one row; the count is the number of times the
/// handler ran, which is the number a driver bug shows up in.
pub(crate) struct Interrupts;

impl ProcFileOps for Interrupts {
    fn get_content(&self) -> Result<Vec<u8>, Error> {
        let rows = irq::snapshot();
        let mut out = String::with_capacity(32 + rows.len() * 32);
        writeln!(out, "{:>4} {:>10}  name", "irq", "count").unwrap();
        for (irq, name, count) in rows {
            writeln!(out, "{irq:>4} {count:>10}  {name}").unwrap();
        }
        Ok(out.into_bytes())
    }

    fn set_content(&self, _content: Vec<u8>) -> Result<usize, Error> {
        Ok(0)
    }
}
