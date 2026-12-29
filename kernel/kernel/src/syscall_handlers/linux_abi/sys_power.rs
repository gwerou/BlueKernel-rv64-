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

//! `reboot(2)` under the Linux table: number 142, one command word.
//!
//! Linux's own constants are the words, so a program built for Linux asks for
//! the same three things here as it would there, and a word this kernel does
//! not know comes back `EINVAL` instead of ending the machine.

use crate::syscall_handlers::Context;
use core::ffi::c_long;
use libc::c_int;

pub fn do_reboot(command: c_int) -> c_long {
    crate::syscall_handlers::reboot::handle(command)
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, command, c_int);
    do_reboot(command) as usize
}
