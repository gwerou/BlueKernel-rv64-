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

//! `/proc/uptime`: seconds since the clock started, with two decimal places.

use crate::{error::Error, time, vfs::procfs::ProcFileOps};
use alloc::{format, string::String, vec::Vec};

pub(crate) struct Uptime;

fn format_uptime(seconds: u64, millis: u32) -> String {
    let centiseconds = millis / 10;
    format!("{seconds}.{centiseconds:02} {seconds}.{centiseconds:02}\n")
}

impl ProcFileOps for Uptime {
    fn get_content(&self) -> Result<Vec<u8>, Error> {
        let now = time::now();
        Ok(format_uptime(now.as_secs(), now.subsec_millis()).into_bytes())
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
    fn uptime_has_two_decimal_places() {
        assert_eq!(format_uptime(0, 0), "0.00 0.00\n");
        assert_eq!(format_uptime(12, 345), "12.34 12.34\n");
        assert_eq!(format_uptime(999, 999), "999.99 999.99\n");
    }
}
