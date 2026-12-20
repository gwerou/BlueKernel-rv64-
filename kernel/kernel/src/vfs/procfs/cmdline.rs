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

//! `/proc/cmdline`: the firmware-provided kernel command line.

use crate::{boards::fdt_source, error::Error, vfs::procfs::ProcFileOps};
use alloc::vec::Vec;

pub(crate) struct KernelCmdline;

fn format_cmdline(cmdline: &str) -> Vec<u8> {
    let mut content = Vec::with_capacity(cmdline.len() + 1);
    content.extend_from_slice(cmdline.as_bytes());
    if !content.ends_with(b"\n") {
        content.push(b'\n');
    }
    content
}

impl ProcFileOps for KernelCmdline {
    fn get_content(&self) -> Result<Vec<u8>, Error> {
        let cmdline = fdt_source::get().map_or("", |desc| desc.bootargs());
        Ok(format_cmdline(cmdline))
    }

    fn set_content(&self, _content: Vec<u8>) -> Result<usize, Error> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn cmdline_is_newline_terminated() {
        assert_eq!(format_cmdline("console=ttyS0"), b"console=ttyS0\n");
        assert_eq!(format_cmdline(""), b"\n");
        assert_eq!(format_cmdline("a=1\n"), b"a=1\n");
    }
}
