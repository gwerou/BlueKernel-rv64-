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

//! Kernel tuning constants.
//!
//! Stack sizes come from Kconfig (`CONFIG_*_STACK_SIZE`) so each board/profile
//! can tune or trim them through `menuconfig`/`defconfig` instead of relying on
//! hard-coded architecture and pointer-width branches.
use crate::types::ThreadPriority;

/// Highest numeric (lowest-priority) scheduler slot.
///
/// Kconfig describes the number of priority levels (32 or 256), while the
/// scheduler indexes queues from 0 (highest priority), so the last valid index
/// is one less than the configured level count.
pub const MAX_THREAD_PRIORITY: ThreadPriority =
    (blueos_kconfig::CONFIG_THREAD_PRIORITY_MAX as ThreadPriority) - 1;

/// Map Kconfig's 1-based priority level onto the scheduler's 0-based index.
/// Kconfig accepts values up to `THREAD_PRIORITY_MAX`, while the highest valid
/// scheduler slot is one less, so clamp old/boundary defconfigs safely.
const fn priority_index(configured: u32) -> ThreadPriority {
    if configured > MAX_THREAD_PRIORITY {
        MAX_THREAD_PRIORITY
    } else {
        configured
    }
}

/// Default priority for the main application/user thread.
pub const MAIN_THREAD_PRIORITY: ThreadPriority =
    priority_index(blueos_kconfig::CONFIG_MAIN_THREAD_PRIORITY as u32);
/// Priority for the async kernel output/poller thread.
pub const ASYNC_OUTPUT_THREAD_PRIORITY: ThreadPriority =
    priority_index(blueos_kconfig::CONFIG_ASYNC_OUTPUT_THREAD_PRIORITY as u32);

pub const TASKLET_PRIORITY: ThreadPriority = MAX_THREAD_PRIORITY - 1;
pub const TASKLET_STACK_SIZE: usize = blueos_kconfig::CONFIG_TASKLET_STACK_SIZE as usize;

/// Stack carried inline by kernel system threads (`CONFIG_SYSTEM_THREAD_STACK_SIZE`).
///
/// Must be big enough to hold a saved context and run the scheduler loop;
/// 64-bit builds also need room for teardown paths (see Kconfig help).
pub const SYSTEM_THREAD_STACK_SIZE: usize =
    blueos_kconfig::CONFIG_SYSTEM_THREAD_STACK_SIZE as usize;

/// Default stack size for dynamically created kernel threads.
pub const DEFAULT_STACK_SIZE: usize = blueos_kconfig::CONFIG_DEFAULT_THREAD_STACK_SIZE as usize;

/// Stack size for the deferred-cleanup worker thread.
///
/// The worker drops application address spaces: a recursive page-table walk
/// plus one frame release per mapping, which does not fit in a minimal
/// system-thread stack on optimised 64-bit builds.
pub const DEFERRED_CLEANUP_STACK_SIZE: usize =
    blueos_kconfig::CONFIG_DEFERRED_CLEANUP_STACK_SIZE as usize;

pub const SOFT_TIMER_THREAD_PRIORITY: ThreadPriority =
    blueos_kconfig::CONFIG_SOFT_TIMER_THREAD_PRIORITY as ThreadPriority;

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn priority_kconfig_values_stay_in_scheduler_range() {
        let priorities = [
            MAIN_THREAD_PRIORITY,
            ASYNC_OUTPUT_THREAD_PRIORITY,
            SOFT_TIMER_THREAD_PRIORITY,
            TASKLET_PRIORITY,
        ];
        for priority in priorities {
            assert!(priority <= MAX_THREAD_PRIORITY);
        }
    }
}
