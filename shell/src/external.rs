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

//! Running external programs stored on the VFS (e.g. `/bin/echo`).
//!
//! There is no `PATH` environment yet, so a command with a `/` is used as-is
//! and a bare name is looked up in [`PATH_DIRS`]. Execution is the ordinary
//! `fork` → `execve` → `wait4` sequence: the child inherits the shell's
//! descriptor table (so `<`, `>` and pipeline wiring carry over) and the
//! parent blocks until the child retires.

use blueos_header::syscalls::NR::{Execve, ExitThread, Fork, Wait4};
use blueos_scal::bk_syscall;
use core::ffi::{c_char, c_int};
use std::fs;

/// Directories searched for a command name that contains no `/`.
const PATH_DIRS: &[&str] = &["/bin"];

/// Exit status used when the child's `execve` fails.
const EXEC_FAILED_STATUS: c_int = 127;

fn is_program(path: &str) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

/// Resolve a command word to the VFS path of an external program.
///
/// A word containing `/` names the file directly; a bare word is tried under
/// each of [`PATH_DIRS`] in order. Returns `None` when nothing matches, so the
/// caller can report an unknown command.
pub fn resolve(cmd: &str) -> Option<String> {
    if cmd.contains('/') {
        return is_program(cmd).then(|| cmd.to_string());
    }
    PATH_DIRS
        .iter()
        .map(|dir| format!("{}/{}", dir, cmd))
        .find(|path| is_program(path))
}

/// The child's report of a failed `execve`, written to fd 2 before the child
/// exits with [`EXEC_FAILED_STATUS`].
fn report_exec_failure(path: &str, errno: isize) -> ! {
    let message = format!("shell: cannot execute '{}': error {}\n", path, errno);
    let bytes = message.as_bytes();
    // Raw write: this path only runs between fork and exit, so it must not
    // touch buffered stdio.
    let _ = librs::unistd::write(2, bytes.as_ptr(), bytes.len());
    unsafe {
        let _ = bk_syscall!(ExitThread, EXEC_FAILED_STATUS as usize);
    }
    unreachable!()
}

/// Start `path` as a child process and return its pid without waiting.
///
/// `argv` includes the command name at index 0. This is the half of [`run`]
/// that a caller needs when the child owns a device for the rest of the
/// session — the framebuffer console is started this way so the shell keeps
/// its prompt while the child paints the panel.
pub fn spawn(path: &str, argv: &[String]) -> Result<isize, String> {
    let mut path_bytes = Vec::with_capacity(path.len() + 1);
    path_bytes.extend_from_slice(path.as_bytes());
    path_bytes.push(0);

    let mut arg_storage: Vec<Vec<u8>> = Vec::with_capacity(argv.len());
    for arg in argv {
        let mut bytes = Vec::with_capacity(arg.len() + 1);
        bytes.extend_from_slice(arg.as_bytes());
        bytes.push(0);
        arg_storage.push(bytes);
    }
    let mut arg_ptrs: Vec<*const c_char> = arg_storage
        .iter()
        .map(|bytes| bytes.as_ptr().cast::<c_char>())
        .collect();
    arg_ptrs.push(core::ptr::null());
    let envp: [*const c_char; 1] = [core::ptr::null()];

    // SAFETY: every argument is a valid NUL-terminated string that outlives
    // the syscall in this address space; the child gets a private copy.
    let pid = unsafe { bk_syscall!(Fork) } as isize;
    if pid < 0 {
        return Err(format!("fork failed: error {}", -pid));
    }
    if pid == 0 {
        // Child: replace this image with the program. `execve` only returns
        // on failure, in which case the child reports it and retires; the
        // parent's `wait4` then reaps the zombie.
        let result = unsafe {
            bk_syscall!(
                Execve,
                path_bytes.as_ptr(),
                arg_ptrs.as_ptr(),
                envp.as_ptr()
            )
        } as isize;
        report_exec_failure(path, -result);
    }

    Ok(pid)
}

/// Run `path` as a child process and wait for it to finish.
///
/// Returns the child's exit status (the `wait4` status word shifted down), or
/// an error message for a failed `fork` or `wait4`.
pub fn run(path: &str, argv: &[String]) -> Result<c_int, String> {
    let pid = spawn(path, argv)?;
    // Touch the status slot after fork so the stack page holding it is made
    // private (copy-on-write) before the kernel writes the status through
    // `copy_to_user`.
    let mut status: c_int = 0;
    unsafe {
        core::ptr::write_volatile(&mut status, 0);
    }
    let waited = unsafe {
        bk_syscall!(
            Wait4,
            pid as usize,
            (&mut status as *mut c_int) as usize,
            0usize,
            0usize
        )
    } as isize;
    if waited < 0 {
        return Err(format!("wait4 failed: error {}", -waited));
    }
    Ok((status >> 8) & 0xff)
}
