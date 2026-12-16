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

use std::{fs, path::Path};

pub fn command(args: &[&str]) -> Result<(), String> {
    if args.len() != 2 {
        return Err("Usage: mv <source> <destination>".to_string());
    }

    let source = Path::new(args[0]);
    let destination = Path::new(args[1]);
    if !source.exists() {
        return Err(format!("'{}' does not exist", args[0]));
    }
    let target = if destination.is_dir() {
        let Some(name) = source.file_name() else {
            return Err(format!("Cannot move '{}'", args[0]));
        };
        destination.join(name)
    } else {
        destination.to_path_buf()
    };
    fs::rename(source, &target)
        .map_err(|e| format!("Cannot move '{}' to '{}': {}", args[0], target.display(), e))
}
