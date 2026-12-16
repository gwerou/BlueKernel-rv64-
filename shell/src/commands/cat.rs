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

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Write},
};

pub fn command(args: &[&str]) -> Result<(), String> {
    if args.is_empty() {
        copy_stdin()?;
        return Ok(());
    }
    for filename in args {
        let file = File::open(filename)
            .map_err(|e| format!("unable to open file '{}': {}", filename, e))?;
        let reader = BufReader::new(file);
        for line in reader.lines() {
            println!(
                "{}",
                line.map_err(|e| format!("reading file failed: {}", e))?
            );
        }
    }
    Ok(())
}

/// Copy descriptor 0 to stdout without going through `std::io::stdin`'s
/// buffered reader, whose read-ahead would otherwise leak bytes across a
/// shell redirection into the next command.
fn copy_stdin() -> Result<(), String> {
    let mut buf = [0u8; 256];
    loop {
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            io::stdout()
                .write_all(&buf[..n as usize])
                .map_err(|e| format!("writing stdout failed: {}", e))?;
        } else if n == 0 {
            break;
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("reading stdin failed: {}", error));
        }
    }
    io::stdout()
        .flush()
        .map_err(|e| format!("writing stdout failed: {}", e))
}
