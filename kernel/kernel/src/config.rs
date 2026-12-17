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

// FIXME: We should use kconfig to generate this file.
use crate::types::ThreadPriority;

pub const MAX_THREAD_PRIORITY: ThreadPriority = (ThreadPriority::BITS - 1) as ThreadPriority;
pub const TASKLET_PRIORITY: ThreadPriority = MAX_THREAD_PRIORITY - 1;
pub const TASKLET_STACK_SIZE: usize = 512;

// We must ensure the stack is big enough to contain context and
// to perform computing in the schedule loop.
#[cfg(all(debug_assertions, target_pointer_width = "32"))]
pub const SYSTEM_THREAD_STACK_SIZE: usize = 8 << 10;
#[cfg(all(not(debug_assertions), target_pointer_width = "32"))]
pub const SYSTEM_THREAD_STACK_SIZE: usize = 4 << 10;

#[cfg(all(debug_assertions, target_pointer_width = "32"))]
pub const DEFAULT_STACK_SIZE: usize = 8 << 10;
#[cfg(all(not(debug_assertions), target_pointer_width = "32"))]
pub const DEFAULT_STACK_SIZE: usize = 4 << 10;

#[cfg(all(debug_assertions, target_pointer_width = "64"))]
pub const SYSTEM_THREAD_STACK_SIZE: usize = 32 << 10;
// Release builds use the same generous system-thread stack as debug builds.
// The system-thread stack is an inline array in SystemThreadStorage, placed
// immediately after ArcInner<Thread>; a 4 KiB stack overflows during teardown
// (now deeper with signal state) and scribbles on the neighbouring Thread's
// refcount, surfacing as "TinyArc::clone on already-dropped value".
#[cfg(all(not(debug_assertions), target_pointer_width = "64"))]
pub const SYSTEM_THREAD_STACK_SIZE: usize = 32 << 10;

#[cfg(all(debug_assertions, target_pointer_width = "64"))]
pub const DEFAULT_STACK_SIZE: usize = 16 << 10;
#[cfg(all(not(debug_assertions), target_pointer_width = "64"))]
pub const DEFAULT_STACK_SIZE: usize = 16 << 10;

/// Stack size for the deferred-cleanup worker thread.
///
/// The worker runs `Group`/application teardown, which drops the application
/// owner and with it an address space: a recursive page-table walk plus one
/// frame release per mapping. That does not fit in `SYSTEM_THREAD_STACK_SIZE`,
/// which is only one page in optimised builds (4 KiB vs 32 KiB in debug), so
/// the teardown happily ran off the end of its stack and corrupted whatever
/// followed it — Thread objects, buddy metadata, intrusive-heap nodes.
pub const DEFERRED_CLEANUP_STACK_SIZE: usize = 32 << 10;

pub const SOFT_TIMER_THREAD_PRIORITY: ThreadPriority = 0;
