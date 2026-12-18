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

#![no_std]

pub mod startup;

pub mod syscalls {
    //! BlueOS's syscall calling convention is compatible with Linux.
    // FIXME: We should really consider stable syscall nr.
    #[repr(usize)]
    #[derive(Copy, Clone)]
    pub enum NR {
        Nop,
        Echo,
        GetTid,
        GetSchedParam,
        SetSchedParam,
        CreateThread,
        ExitThread,
        Fork,
        AtomicWait,
        AtomicWake,
        AllocMem,
        FreeMem,
        Write,
        Close,
        Read,
        Open,
        Lseek,
        SchedYield,
        Fcntl,
        Mkdir,
        Rmdir,
        Stat,
        FStat,
        Statfs,
        FStatfs,
        Link,
        Unlink,
        Ftruncate,
        GetDents,
        Chdir,
        Getcwd,
        Mount,
        Umount,
        RtSigAction,
        SigAltStack,
        RtSigPending,
        RtSigProcmask,
        RtSigQueueInfo,
        RtSigSuspend,
        RtSigTimedWait,
        Socket,
        Bind,
        Connect,
        Listen,
        Accept,
        Send,
        Sendto,
        Recv,
        Recvfrom,
        Shutdown,
        Setsockopt,
        Getsockopt,
        Sendmsg,
        Recvmsg,
        GetAddrinfo,
        FreeAddrinfo,
        MqOpen,
        MqClose,
        MqUnlink,
        MqTimedSend,
        MqTimedReceive,
        MqGetSetAttr,
        Ioctl,
        ClockGetTime,
        ClockSetTime,
        ClockNanoSleep,
        TimerCreate,
        TimerDelete,
        TimerGetTime,
        TimerSetTime,
        TimerGetOverrun,
        Rename,
        // Standalone application main-thread exit: close admission and wait
        // for children, then report libc finalization and retire. Custom BlueOS
        // operations, not Linux exit/exit_group syscall numbers.
        ApplicationBeginExit,
        ApplicationFinishExit,
        ReallocMem,
        Execve,
        GetPid,
        GetPpid,
        Wait4,
        Dup2,
        // Map a device's physical pages into the caller (framebuffer today).
        // Appended, like every entry above: existing numbers must not shift.
        Mmap,
        // Fill a caller buffer from the kernel's entropy source.
        GetRandom,
        // Restore the trap frame saved by signal delivery (handler trampoline).
        RtSigReturn,
        LastNR,
    }
}

pub mod thread {
    #[cfg(all(debug, target_pointer_width = "32"))]
    pub const DEFAULT_STACK_SIZE: usize = 16384; // 16 kb
    #[cfg(all(release, target_pointer_width = "32"))]
    pub const DEFAULT_STACK_SIZE: usize = 12288; // 12 kb

    // 64-bit images run code with deep frames: a JS engine's interpreter
    // recurses through C, and a `std` thread formats on the stack. The stack
    // is a heap block with no guard page, so 12 KiB overflowed silently into
    // whatever the allocator placed next. 64 KiB release / 128 KiB debug is
    // the budget that leaves room for those frames.
    #[cfg(all(debug, target_pointer_width = "64"))]
    pub const DEFAULT_STACK_SIZE: usize = 128 * 1024;

    #[cfg(all(release, target_pointer_width = "64"))]
    pub const DEFAULT_STACK_SIZE: usize = 64 * 1024;
    #[cfg(target_pointer_width = "32")]
    pub const STACK_ALIGN: usize = 8;
    #[cfg(target_pointer_width = "64")]
    pub const STACK_ALIGN: usize = 16;

    #[repr(C)]
    pub struct SpawnArgs {
        pub spawn_hook: Option<extern "C" fn(tid: usize, spawn_args: *mut SpawnArgs)>,
        pub stack_start: *mut u8,
        pub stack_size: usize,
        pub entry: extern "C" fn(*mut core::ffi::c_void),
        pub arg: *mut core::ffi::c_void,
        pub cleanup: Option<extern "C" fn(*mut core::ffi::c_void)>,
    }
}
