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

//! `reboot(2)` — end the system.
//!
//! The argument is a command word, not a boolean: `RESTART`, `HALT` and
//! `POWER_OFF` are three different things a person asks for, and a caller that
//! passes anything else is told `EINVAL` rather than having the machine taken
//! away on a guess. That refusal is also what makes the call checkable: an
//! unknown word comes back as an error and the machine is still there.

use crate::syscall_handlers::Context;
use blueos_header::reboot::{HALT, POWER_OFF, RESTART};
use core::ffi::c_long;
use libc::c_int;

pub fn handle(command: c_int) -> c_long {
    let action = match command {
        RESTART => crate::power::Action::Restart,
        POWER_OFF => crate::power::Action::PowerOff,
        HALT => crate::power::Action::Halt,
        _ => return -(libc::EINVAL as c_long),
    };
    log::info!("reboot: {}", action.name());
    // `reset` does not return, so nothing below this line runs.
    crate::power::reset(action)
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, command, c_int);
    handle(command) as usize
}
