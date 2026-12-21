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

//! Per-process resource limits (`getrlimit`/`setrlimit`).
//!
//! The table is indexed by the POSIX `RLIMIT_*` resource number, which BlueOS
//! takes from Linux. A process starts with the kernel's fixed defaults and may
//! only tighten them: the hard limit is a ceiling that `setrlimit` cannot
//! raise, exactly as POSIX requires for an unprivileged caller.

use libc::{c_int, rlim_t, RLIMIT_AS, RLIMIT_CORE, RLIMIT_NOFILE, RLIMIT_STACK, RLIM_INFINITY};

/// Highest `RLIMIT_*` number the table covers (`RLIMIT_RTTIME`).
const NR_RESOURCES: usize = 16;

/// Default `RLIMIT_STACK`: the stack every user thread is created with.
const DEFAULT_STACK_LIMIT: rlim_t = blueos_header::thread::DEFAULT_STACK_SIZE as rlim_t;

/// Default `RLIMIT_NOFILE`: the size of a process's descriptor table.
#[cfg(enable_vfs)]
const DEFAULT_NOFILE_LIMIT: rlim_t = crate::vfs::fd_manager::MAX_FD as rlim_t;
#[cfg(not(enable_vfs))]
const DEFAULT_NOFILE_LIMIT: rlim_t = 0;

/// Soft and hard limit for every resource a process tracks.
#[derive(Clone, Copy)]
pub struct ProcessLimits {
    /// `(soft, hard)` per `RLIMIT_*` number; `hard` is never below `soft`.
    entries: [(rlim_t, rlim_t); NR_RESOURCES],
}

impl Default for ProcessLimits {
    fn default() -> Self {
        // Unlimited everywhere the kernel has no fixed budget: `RLIMIT_AS`,
        // `RLIMIT_DATA` and friends default to infinite on Linux too.
        let mut entries = [(RLIM_INFINITY, RLIM_INFINITY); NR_RESOURCES];
        entries[RLIMIT_STACK as usize] = (DEFAULT_STACK_LIMIT, DEFAULT_STACK_LIMIT);
        entries[RLIMIT_CORE as usize] = (0, 0);
        entries[RLIMIT_NOFILE as usize] = (DEFAULT_NOFILE_LIMIT, DEFAULT_NOFILE_LIMIT);
        entries[RLIMIT_AS as usize] = (RLIM_INFINITY, RLIM_INFINITY);
        Self { entries }
    }
}

impl ProcessLimits {
    /// Current `(soft, hard)` for `resource`, or `None` if the number is out of
    /// range (POSIX reports `EINVAL` for that).
    pub fn get(&self, resource: c_int) -> Option<(rlim_t, rlim_t)> {
        if resource < 0 {
            return None;
        }
        self.entries.get(resource as usize).copied()
    }

    /// Current soft limit, used by the enforcement points (`open`, `dup`).
    pub fn soft(&self, resource: c_int) -> rlim_t {
        self.get(resource).map(|(soft, _)| soft).unwrap_or(0)
    }

    /// Apply a new `(soft, hard)` pair.
    ///
    /// POSIX rules: the soft limit may not exceed the hard limit, and neither
    /// value may exceed the current hard limit when lowering is all a
    /// process is allowed to do. Raising the hard limit needs privilege, which
    /// this kernel does not model, so it is refused with `EPERM`.
    pub fn set(&mut self, resource: c_int, soft: rlim_t, hard: rlim_t) -> Result<(), c_int> {
        let Some((_, current_hard)) = self.get(resource) else {
            return Err(libc::EINVAL);
        };
        if soft > hard {
            return Err(libc::EINVAL);
        }
        if hard > current_hard {
            return Err(libc::EPERM);
        }
        self.entries[resource as usize] = (soft, hard);
        Ok(())
    }
}
