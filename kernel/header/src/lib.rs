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
        // Wait for readiness on a set of file descriptors (`poll(2)`).
        Poll,
        // Report a `sysconf(3)` tunable; `name` uses the POSIX `_SC_*` number.
        Sysconf,
        // Fill a `struct rlimit` for `getrlimit(2)`.
        GetRlimit,
        // Apply a `struct rlimit` for `setrlimit(2)`.
        SetRlimit,
        // Send a signal to a process (`kill(2)`).
        Kill,
        // Change the access permissions of mapped pages (`mprotect(2)`).
        Mprotect,
        // Release a mapped range and its backing pages (`munmap(2)`).
        Munmap,
        // Positional read/write (`pread(2)` / `pwrite(2)`): act at an explicit
        // offset without moving the shared file offset.
        Pread,
        Pwrite,
        // Create an anonymous pipe (`pipe2(2)`): fills `fds` with the read
        // and write descriptors.
        Pipe2,
        // Create a symbolic link (`symlink(2)`): `target` becomes the content
        // of the entry at `linkpath`.
        Symlink,
        // Read a symbolic link's target (`readlink(2)`) without following it.
        Readlink,
        // A connected `AF_UNIX` pair. Appended with the rest: the Wayland
        // connection a client and a compositor exchange requests over is this
        // shape, and nothing below the socket layer had a peer descriptor.
        SocketPair,
        // A shared anonymous memory object: the pool a Wayland client draws
        // into and hands over, mapped by both sides with `MAP_SHARED`.
        MemfdCreate,
        // A counter a descriptor stands for (`eventfd(2)`): an event loop
        // waiting in `poll(2)` has no other way to be woken from outside the
        // descriptors it is already watching.
        EventFd,
        // End the running system (`reboot(2)`): the argument is one of the
        // commands in [`reboot`], so a caller that asks for a name the kernel
        // does not know is told so instead of losing the machine.
        Reboot,
        LastNR,
    }

    /// Native-to-Linux syscall number translation, for the user-space runtime.
    ///
    /// When the kernel is built with `syscall_mode="linux_abi"` its table is keyed
    /// by Linux numbers, so a program that was written against BlueOS's native
    /// numbers (`blueos_scal`'s `bk_syscall!`) has to be translated before the
    /// trap. Only numbers whose *argument list, return value and struct layouts*
    /// are identical on both tables are listed here; calls whose shape differs
    /// (`open` vs `openat`, `poll` vs `ppoll`, `dup2` vs `dup3`, `stdio`
    /// `getrlimit` vs `prlimit64`, the socket calls that lack a destination) are
    /// deliberately absent: a caller that needs them has to be rewritten against
    /// the Linux shape, not renumbered. [`number`] answers [`UNMAPPED`] for those,
    /// which the kernel dispatches as `ENOSYS` — an honest "not on this table"
    /// rather than a call into some unrelated handler.
    ///
    /// The constants are the asm-generic numbering riscv64 and aarch64 share;
    /// the kernel's linux_abi tests compare every entry against the generated
    /// `linux_syscalls::LinuxSysno` so a typo cannot survive CI.
    pub mod linux {
        use super::NR;

        /// The number handed to a kernel that has no Linux equivalent for a call.
        ///
        /// It is larger than any number the kernel's table compares against — the
        /// Linux table tops out at the few hundred — so dispatch falls through to
        /// its `ENOSYS` arm. It must not be `usize::MAX`: that is the kernel's
        /// private `NR_SWITCH` word, which a user-mode trap is refused for with
        /// `EPERM` before dispatch ever sees it.
        pub const UNMAPPED: usize = 4096;

        /// The Linux syscall number equivalent to the native number `native`, or
        /// [`UNMAPPED`] when the two tables do not agree on the call's shape.
        pub const fn number(native: usize) -> usize {
            match native {
                // Identity and scheduling.
                x if x == NR::GetTid as usize => 178,  // gettid
                x if x == NR::GetPid as usize => 172,  // getpid
                x if x == NR::GetPpid as usize => 173, // getppid
                x if x == NR::Kill as usize => 129,    // kill
                x if x == NR::ExitThread as usize => 93, // exit (the thread)
                x if x == NR::SchedYield as usize => 124, // sched_yield
                // Signals. The native table passes a `sigset_t` inline; the
                // Linux calls carry an explicit `sigsetsize` argument instead.
                // librs supplies it at the call sites under `linux_abi`.
                x if x == NR::SigAltStack as usize => 132, // sigaltstack
                x if x == NR::RtSigSuspend as usize => 133, // rt_sigsuspend
                x if x == NR::RtSigAction as usize => 134, // rt_sigaction
                x if x == NR::RtSigProcmask as usize => 135, // rt_sigprocmask
                x if x == NR::RtSigPending as usize => 136, // rt_sigpending
                x if x == NR::Wait4 as usize => 260,       // wait4
                x if x == NR::Execve as usize => 221,      // execve
                // Descriptors and files. Both tables use the same argument order
                // and the same returned `-errno`, and the rv64 ABI's structs are
                // the Linux ones.
                x if x == NR::Read as usize => 63,      // read
                x if x == NR::Write as usize => 64,     // write
                x if x == NR::Close as usize => 57,     // close
                x if x == NR::Lseek as usize => 62,     // lseek
                x if x == NR::Fcntl as usize => 25,     // fcntl
                x if x == NR::Ioctl as usize => 29,     // ioctl
                x if x == NR::FStat as usize => 80,     // fstat
                x if x == NR::Statfs as usize => 43,    // statfs
                x if x == NR::FStatfs as usize => 44,   // fstatfs
                x if x == NR::Ftruncate as usize => 46, // ftruncate
                x if x == NR::Pread as usize => 67,     // pread64
                x if x == NR::Pwrite as usize => 68,    // pwrite64
                x if x == NR::Pipe2 as usize => 59,     // pipe2
                x if x == NR::Chdir as usize => 49,     // chdir
                x if x == NR::Getcwd as usize => 17,    // getcwd
                x if x == NR::Mount as usize => 40,     // mount
                // Sockets. Both tables take the same arguments; `send`/`recv`
                // are absent because Linux spells them as `sendto`/`recvfrom`
                // with a null address, and `socketpair` is absent because the
                // native call puts `fds` first while Linux puts it last.
                x if x == NR::Socket as usize => 198,  // socket
                x if x == NR::Bind as usize => 200,    // bind
                x if x == NR::Listen as usize => 201,  // listen
                x if x == NR::Accept as usize => 202,  // accept
                x if x == NR::Connect as usize => 203, // connect
                x if x == NR::Sendto as usize => 206,  // sendto
                x if x == NR::Recvfrom as usize => 207, // recvfrom
                x if x == NR::Shutdown as usize => 210, // shutdown
                x if x == NR::Setsockopt as usize => 208, // setsockopt
                x if x == NR::Getsockopt as usize => 209, // getsockopt
                x if x == NR::Sendmsg as usize => 211, // sendmsg
                x if x == NR::Recvmsg as usize => 212, // recvmsg
                // Memory and event notification.
                x if x == NR::MemfdCreate as usize => 279, // memfd_create
                x if x == NR::EventFd as usize => 19,      // eventfd2
                x if x == NR::Mmap as usize => 222,        // mmap
                x if x == NR::Munmap as usize => 215,      // munmap
                x if x == NR::Mprotect as usize => 226,    // mprotect
                // Time, randomness and system control.
                x if x == NR::ClockGetTime as usize => 113, // clock_gettime
                x if x == NR::ClockSetTime as usize => 112, // clock_settime
                x if x == NR::ClockNanoSleep as usize => 115, // clock_nanosleep
                x if x == NR::GetRandom as usize => 278,    // getrandom
                x if x == NR::Reboot as usize => 142,       // reboot
                _ => UNMAPPED,
            }
        }
    }
}

/// `reboot(2)` commands, in Linux's numbers: a program built for Linux sends
/// these exact words, so the kernel cannot invent its own.
pub mod reboot {
    /// Restart the machine.
    pub const RESTART: i32 = 0x0123_4567;
    /// Stop the system without cutting power.
    pub const HALT: i32 = 0xcdef_0123u32 as i32;
    /// Cut power.
    pub const POWER_OFF: i32 = 0x4321_fedc;
}

/// `struct pollfd` shared by the native poll syscall and user libraries.
#[repr(C)]
#[derive(Copy, Clone, Default, Debug, Eq, PartialEq)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

/// `sysconf(3)` name numbers, shared by the kernel handler and user libraries
/// so both sides agree without duplicating a table.
pub mod sysconf {
    pub const ARG_MAX: i32 = 0;
    pub const CHILD_MAX: i32 = 1;
    pub const CLK_TCK: i32 = 2;
    pub const NGROUPS_MAX: i32 = 3;
    pub const OPEN_MAX: i32 = 4;
    pub const STREAM_MAX: i32 = 5;
    pub const TZNAME_MAX: i32 = 6;
    pub const VERSION: i32 = 29;
    pub const PAGESIZE: i32 = 30;
    pub const RE_DUP_MAX: i32 = 44;
    pub const GETGR_R_SIZE_MAX: i32 = 69;
    pub const GETPW_R_SIZE_MAX: i32 = 70;
    pub const LOGIN_NAME_MAX: i32 = 71;
    pub const TTY_NAME_MAX: i32 = 72;
    pub const NPROCESSORS_CONF: i32 = 83;
    pub const NPROCESSORS_ONLN: i32 = 84;
    pub const PHYS_PAGES: i32 = 85;
    pub const AVPHYS_PAGES: i32 = 86;
    pub const SYMLOOP_MAX: i32 = 173;
    pub const HOST_NAME_MAX: i32 = 180;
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
        /// User-mode only: address of a user-side trampoline that runs the
        /// callbacks (`spawn_hook`, `entry`, `cleanup`) in U-mode. Kernel
        /// threads ignore this field; a U-mode caller must supply it because
        /// the kernel cannot execute user function pointers in M-mode.
        ///
        /// ABI: `trampoline(a0, a1, a2, a3)`; `a3 == 0` starts a thread with
        /// `a0 = &UserThreadStart` stored on the new user stack, while
        /// `a3 == 1` asks for the exit path `cleanup(a1)` (skipped when
        /// `a0 == 0`) followed by `ExitThread(a2)`.
        pub trampoline: Option<extern "C" fn(usize, usize, usize, usize)>,
    }

    /// Kernel-prepared startup descriptor for a U-mode thread. The kernel
    /// copies this onto the new thread's user stack and passes its address in
    /// `a0` to [`SpawnArgs::trampoline`].
    #[repr(C)]
    pub struct UserThreadStart {
        pub args: SpawnArgs,
        pub tid: usize,
    }
}
