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

//! `/proc/version`: the kernel identity user space shows in status UIs.

use crate::{error::Error, vfs::procfs::ProcFileOps};
use alloc::{format, string::String, vec::Vec};

pub(crate) struct Version;

fn arch_name() -> &'static str {
    if cfg!(target_arch = "riscv64") {
        "riscv64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "riscv32") {
        "riscv32"
    } else if cfg!(target_arch = "arm") {
        "arm"
    } else {
        "unknown"
    }
}

fn build_kind() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn format_version(version: &str, arch: &str, build: &str) -> String {
    format!("{version} ({arch}, {build}) #1\n")
}

impl ProcFileOps for Version {
    fn get_content(&self) -> Result<Vec<u8>, Error> {
        Ok(format_version(crate::KERNEL_VERSION, arch_name(), build_kind()).into_bytes())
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
    fn version_has_kernel_arch_and_build() {
        assert_eq!(
            format_version("BlueKernel 1.2.3", "riscv64", "release"),
            "BlueKernel 1.2.3 (riscv64, release) #1\n"
        );
    }
}
