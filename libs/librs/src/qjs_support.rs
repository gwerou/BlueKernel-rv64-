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

// QuickJS front-end support syscalls.
//
// The QuickJS shell is linked as a plain C `app_entry` executable against the
// toolchain's newlib (libc.a) plus the librs newlib-adapter staticlib — there
// is no Rust `std`. newlib's libc.a already supplies some POSIX wrappers built
// on the underscore stubs in `syscalls.rs`, and quickjs-libc.c/qjs.c
// additionally need the symbols below. They are split into:
//   (a) routed to the kernel via bk_syscall! where an NR exists, and
//   (b) ENOSYS/unsupported stubs for features the kernel does not have
//       (process creation, dynamic loading, env mutation, termios, poll).
// The stubs let quickjs-libc.c link unconditionally; the live check/eval path
// never calls them.

use blueos_header::syscalls::NR::{
    ApplicationBeginExit, ApplicationFinishExit, Chdir, ClockGetTime, ClockNanoSleep, ExitThread,
    Fcntl, GetDents, Getcwd, Ioctl, Link, Mkdir, Rmdir, SchedYield, Stat, Unlink,
};
use blueos_scal::bk_syscall;
use libc::{
    c_char, c_int, c_void, clockid_t, mode_t, nfds_t, off_t, size_t, ssize_t, timespec, ENOSYS,
};

// The kernel-routed underscore stubs (_open/_read/_write/_close/...) and the
// CLOCK_* kernel clock-id constants live in syscalls.rs (the generic newlib
// adapter). This front-end file builds the QuickJS POSIX surface on top of
// them; both modules are compiled into the same newlib.rs crate root.
use crate::syscalls::{
    _close, _fstat, _getpid, _kill, _lseek, _open, _read, _write, fail, syscall_c_int, syscall_ret,
    KERNEL_CLOCK_MONOTONIC, KERNEL_CLOCK_REALTIME,
};

// -- routed to the kernel --------------------------------------------------
//
// The underscore syscall bodies below route to the kernel via bk_syscall!.
// _open/_read/_write/_close/_lseek/_fstat/_getpid/_kill are defined in
// syscalls.rs (the generic adapter) and imported above; the rest are
// QuickJS-specific and defined here.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _chdir(path: *const c_char) -> c_int {
    let ret = bk_syscall!(Chdir, path) as isize;
    unsafe { syscall_c_int(ret) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _stat(path: *const c_char, st: *mut c_void) -> c_int {
    let ret = bk_syscall!(Stat, path, st as *mut c_char) as isize;
    unsafe { syscall_c_int(ret) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _mkdir(path: *const c_char, mode: mode_t) -> c_int {
    let ret = bk_syscall!(Mkdir, path, mode) as isize;
    unsafe { syscall_c_int(ret) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _rmdir(path: *const c_char) -> c_int {
    let ret = bk_syscall!(Rmdir, path) as isize;
    unsafe { syscall_c_int(ret) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _unlink(path: *const c_char) -> c_int {
    let ret = bk_syscall!(Unlink, path) as isize;
    unsafe { syscall_c_int(ret) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _getcwd(buf: *mut c_char, size: size_t) -> *mut c_char {
    let rc = bk_syscall!(Getcwd, buf, size) as isize;
    if rc < 0 {
        let _ = unsafe { syscall_c_int(rc) };
        return core::ptr::null_mut();
    }
    buf
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _fcntl(fd: c_int, cmd: c_int, arg: c_int) -> c_int {
    let ret = bk_syscall!(Fcntl, fd, cmd, arg as usize) as isize;
    unsafe { syscall_c_int(ret) }
}

// newlib's close() wrapper calls _close; quickjs-libc's js_free_message_pipe
// calls the non-underscore close() directly.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn close(fd: c_int) -> c_int {
    unsafe { _close(fd) }
}

// newlib's exit() calls _exit() after running atexit handlers. Standalone
// loader applications coordinate shutdown with the application group; shell
// fork/exec children have no group and retire their thread so wait4 reaps them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _exit(code: c_int) -> ! {
    let began = bk_syscall!(ApplicationBeginExit, code) as isize;
    if began == 0 {
        bk_syscall!(ApplicationFinishExit);
    }
    bk_syscall!(ExitThread, code);
    loop {
        bk_syscall!(SchedYield);
    }
}

// quickjs.c's js__hrtime_ns (cutils.h) and quickjs-libc.c call clock_gettime
// directly. Route it to the kernel clock syscall.
// Clock-id translation: newlib's <time.h> numbers clocks as
// CLOCK_REALTIME=1 / CLOCK_PROCESS_CPUTIME_ID=2 / CLOCK_THREAD_CPUTIME_ID=3 /
// CLOCK_MONOTONIC=4, while the BlueOS kernel uses 0/2/3/1 respectively
// (posix_timers.rs). quickjs passes the newlib ids from its C headers; map
// them explicitly and reject unknown ids instead of silently treating them
// as monotonic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_gettime(clock_id: clockid_t, tp: *mut timespec) -> c_int {
    if tp.is_null() {
        return unsafe { fail(libc::EFAULT) };
    }
    const NEWLIB_CLOCK_REALTIME: clockid_t = 1;
    const NEWLIB_CLOCK_MONOTONIC: clockid_t = 4;
    const NEWLIB_CLOCK_PROCESS_CPUTIME_ID: clockid_t = 2;
    const NEWLIB_CLOCK_THREAD_CPUTIME_ID: clockid_t = 3;
    let kernel_id = match clock_id {
        NEWLIB_CLOCK_REALTIME => KERNEL_CLOCK_REALTIME,
        NEWLIB_CLOCK_MONOTONIC => KERNEL_CLOCK_MONOTONIC,
        NEWLIB_CLOCK_PROCESS_CPUTIME_ID => 2,
        NEWLIB_CLOCK_THREAD_CPUTIME_ID => 3,
        _ => return unsafe { fail(libc::EINVAL) },
    };
    let ret = bk_syscall!(ClockGetTime, kernel_id, tp) as isize;
    unsafe { syscall_c_int(ret) }
}

// -- terminal settings -------------------------------------------------------

/// The kernel's `struct termios`, as it crosses the ioctl boundary.
///
/// newlib's struct spells the same four flag words at the same offsets and then
/// differs after them (`c_line` sits where the kernel has its first control
/// character). Only the flag words are shared, so this side always keeps the
/// tail in kernel layout and copies just the head out to newlib.
#[repr(C)]
#[derive(Clone, Copy)]
struct KernelTermios {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    cc: [u8; 12],
    ispeed: u32,
    ospeed: u32,
}

/// Read the terminal settings into `termios_p`.
const TCGETS: usize = 0x5401;
/// Apply the terminal settings from `termios_p`.
const TCSETS: usize = 0x5402;

/// Offset of `c_line` in newlib's struct: the four flag words come first.
const NEWLIB_CC_OFFSET: usize = 16;
/// newlib pads its `c_cc` array to 16 entries.
const NEWLIB_CC_BYTES: usize = 17;

unsafe fn get_kernel_termios(fd: c_int) -> Result<KernelTermios, c_int> {
    let mut settings = KernelTermios {
        iflag: 0,
        oflag: 0,
        cflag: 0,
        lflag: 0,
        cc: [0; 12],
        ispeed: 0,
        ospeed: 0,
    };
    let ret = bk_syscall!(Ioctl, fd, TCGETS, &mut settings as *mut KernelTermios) as isize;
    if ret < 0 {
        return Err(unsafe { fail((-ret) as c_int) });
    }
    if ret != 0 {
        return Err(unsafe { fail(libc::EIO) });
    }
    Ok(settings)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcgetattr(fd: c_int, termios_p: *mut c_void) -> c_int {
    if termios_p.is_null() {
        return unsafe { fail(libc::EFAULT) };
    }
    let settings = match unsafe { get_kernel_termios(fd) } {
        Ok(settings) => settings,
        Err(code) => return code,
    };
    let out = termios_p as *mut u8;
    unsafe {
        core::ptr::write_unaligned(out as *mut u32, settings.iflag);
        core::ptr::write_unaligned(out.add(4) as *mut u32, settings.oflag);
        core::ptr::write_unaligned(out.add(8) as *mut u32, settings.cflag);
        core::ptr::write_unaligned(out.add(12) as *mut u32, settings.lflag);
        // newlib's `c_line` plus `c_cc`: nothing portable to report, and a
        // stale value would only confuse a caller that reads it back.
        core::ptr::write_bytes(out.add(NEWLIB_CC_OFFSET), 0, NEWLIB_CC_BYTES);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcsetattr(fd: c_int, _action: c_int, termios_p: *const c_void) -> c_int {
    if termios_p.is_null() {
        return unsafe { fail(libc::EINVAL) };
    }
    // Start from what the terminal has now so the control characters and speeds
    // the caller cannot express survive the update.
    let mut settings = match unsafe { get_kernel_termios(fd) } {
        Ok(settings) => settings,
        Err(code) => return code,
    };
    let inp = termios_p as *const u8;
    unsafe {
        settings.iflag = core::ptr::read_unaligned(inp as *const u32);
        settings.oflag = core::ptr::read_unaligned(inp.add(4) as *const u32);
        settings.cflag = core::ptr::read_unaligned(inp.add(8) as *const u32);
        settings.lflag = core::ptr::read_unaligned(inp.add(12) as *const u32);
    }
    let ret = bk_syscall!(Ioctl, fd, TCSETS, &settings as *const KernelTermios) as isize;
    if ret < 0 {
        return unsafe { fail((-ret) as c_int) };
    }
    if ret != 0 {
        return unsafe { fail(libc::EIO) };
    }
    0
}

// newlib struct pollfd { int fd; short events; short revents; } has the same
// 8-byte layout as blueos_header::PollFd. Route to the kernel's Poll syscall
// through the shared marshaller in poll.rs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn poll(fds: *mut c_void, nfds: nfds_t, timeout: c_int) -> c_int {
    match unsafe { crate::poll::poll_raw(fds, nfds, timeout) } {
        Ok(n) => n,
        Err(errno) => unsafe { fail(errno) },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn select(
    _nfds: c_int,
    _readfds: *mut c_void,
    _writefds: *mut c_void,
    _exceptfds: *mut c_void,
    _timeout: *mut c_void,
) -> c_int {
    unsafe { fail(ENOSYS) }
}

// Process creation / management: the kernel is a single-process embedded RTOS,
// so these can never succeed. quickjs-libc's os.exec/system references them
// unconditionally, so they must resolve at link time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fork() -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn execvp(_file: *const c_char, _argv: *const *const c_char) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn execvpe(
    _file: *const c_char,
    _argv: *const *const c_char,
    _envp: *const *const c_char,
) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn waitpid(_pid: c_int, _status: *mut c_int, _options: c_int) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn system(_command: *const c_char) -> c_int {
    unsafe { fail(ENOSYS) }
}

// Dynamic loading: no dlopen on a statically-linked embedded image. quickjs-libc
// only uses these for native modules, which we never load.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlopen(_filename: *const c_char, _flags: c_int) -> *mut c_void {
    unsafe { fail(ENOSYS) };
    core::ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(_handle: *mut c_void, _symbol: *const c_char) -> *mut c_void {
    core::ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlclose(_handle: *mut c_void) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlerror() -> *const c_char {
    b"dynamic loading not supported\0".as_ptr() as *const c_char
}

// Environment mutation: there is no environ store in the kernel; getenv (from
// libc.a) already returns NULL for everything, so set/unset are no-ops.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn setenv(
    _name: *const c_char,
    _value: *const c_char,
    _overwrite: c_int,
) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unsetenv(_name: *const c_char) -> c_int {
    0
}

// File-descriptor duplication / pipes: no per-process fd table to alias into.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup(_oldfd: c_int) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup2(_oldfd: c_int, _newfd: c_int) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pipe(_pipefd: *mut c_int) -> c_int {
    unsafe { fail(ENOSYS) }
}

// ---------------------------------------------------------------------------
// App-facing POSIX surface
//
// The QuickJS app links the *full* quickjs-libc.c (std/os/worker modules),
// which references the whole POSIX syscall surface even though the live path
// only touches the console (read/write/poll/termios) and the clock. The
// toolchain's newlib libc.a is bare for this target — it does NOT provide the
// non-underscore POSIX wrappers (open/read/stat/mkdir/...) — so every one of
// these must resolve here. They split into:
//   (a) thin wrappers over the kernel-routed underscore stubs, and
//   (b) ENOSYS stubs for kernel-unsupported features (popen, symlink, uid/gid,
//       getrusage, execve). These live in code the app never executes
//       (os.exec, os.symlink, Worker, ...); they only need to link.
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, mode: c_int) -> c_int {
    unsafe { _open(path as *const u8, flags, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn read(fd: c_int, buf: *mut c_void, len: size_t) -> ssize_t {
    unsafe { _read(fd, buf, len) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, buf: *const c_void, len: size_t) -> ssize_t {
    unsafe { _write(fd, buf, len) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lseek(fd: c_int, offset: off_t, whence: c_int) -> off_t {
    unsafe { _lseek(fd, offset, whence) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fstat(fd: c_int, st: *mut c_void) -> c_int {
    unsafe { _fstat(fd, st) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn stat(path: *const c_char, st: *mut c_void) -> c_int {
    unsafe { _stat(path, st) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn lstat(path: *const c_char, st: *mut c_void) -> c_int {
    // No symlink support; lstat is stat for our purposes.
    unsafe { _stat(path, st) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn chdir(path: *const c_char) -> c_int {
    unsafe { _chdir(path) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkdir(path: *const c_char, mode: mode_t) -> c_int {
    unsafe { _mkdir(path, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpid() -> c_int {
    _getpid()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kill(pid: c_int, sig: c_int) -> c_int {
    unsafe { _kill(pid, sig) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getdents(fd: c_int, buf: *mut c_char, size: size_t) -> ssize_t {
    let ret = bk_syscall!(GetDents, fd, buf as *mut c_void, size) as isize;
    (unsafe { syscall_ret(ret) }) as ssize_t
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _link(oldpath: *const c_char, newpath: *const c_char) -> c_int {
    let ret = bk_syscall!(Link, oldpath, newpath) as isize;
    unsafe { syscall_c_int(ret) }
}

// Strong nanosleep for the QuickJS app.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nanosleep(rqtp: *const timespec, rmtp: *mut timespec) -> c_int {
    if rqtp.is_null() {
        return unsafe { fail(libc::EFAULT) };
    }
    let ret = bk_syscall!(
        ClockNanoSleep,
        KERNEL_CLOCK_MONOTONIC,
        0 as c_int,
        rqtp,
        rmtp
    ) as isize;
    unsafe { syscall_c_int(ret) }
}

// -- ENOSYS stubs for kernel-unsupported features (dead code in the app) -----

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ioctl(_fd: c_int, _request: usize, _arg: *mut c_void) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn execve(
    _path: *const c_char,
    _argv: *const *const c_char,
    _envp: *const *const c_char,
) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn popen(_command: *const c_char, _mode: *const c_char) -> *mut c_void {
    unsafe { fail(ENOSYS) };
    core::ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pclose(_stream: *mut c_void) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn realpath(_path: *const c_char, _resolved: *mut c_char) -> *mut c_char {
    unsafe { fail(ENOSYS) };
    core::ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn readlink(
    _path: *const c_char,
    _buf: *mut c_char,
    _bufsize: size_t,
) -> ssize_t {
    (unsafe { fail(ENOSYS) }) as ssize_t
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn symlink(_target: *const c_char, _linkpath: *const c_char) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn utimes(_path: *const c_char, _times: *const c_void) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getrusage(_who: c_int, _usage: *mut c_void) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _times(_buf: *mut c_void) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setuid(_uid: c_int) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setgid(_gid: c_int) -> c_int {
    unsafe { fail(ENOSYS) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setgroups(_ngroups: c_int, _gidset: *const c_int) -> c_int {
    unsafe { fail(ENOSYS) }
}

// quickjs-libc's js_std_urlGet / worker code queries the page size.
#[unsafe(no_mangle)]
pub extern "C" fn sysconf(name: c_int) -> i64 {
    const SC_PAGESIZE: c_int = 30;
    const SC_NPROCESSORS_ONLN: c_int = 84;
    match name {
        SC_PAGESIZE => 4096,
        SC_NPROCESSORS_ONLN => 1,
        _ => -1,
    }
}

// ---------------------------------------------------------------------------
// 64-bit software atomic builtins (__atomic_*_8)
//
// thumbv8m.main (Cortex-M33/M55) has no native 64-bit atomic instructions, so
// GCC lowers 64-bit `__atomic_*` operations in the QuickJS engine's C sources
// (`js_atomics_op`, `js_atomics_store`, ... via quickjs-c-atomics.h) into these
// compiler-rt libcalls. libgcc.a does not provide the 8-byte variants for this
// ABI, so we implement them here.
//
// Each operation is serialized by masking local interrupts for the duration of
// the 8-byte load/modify/store, giving the required atomicity on this
// single-core target. This matches how the kernel guards its own shared state
// (blueos::arch::disable_local_irq_save / enable_local_irq_restore, the BASEPRI
// irqsave pair).
// ---------------------------------------------------------------------------

/// Run `f` with local interrupts masked, returning its result.
#[inline(always)]
fn with_irq_masked<R>(f: impl FnOnce() -> R) -> R {
    let saved = blueos::arch::disable_local_irq_save();
    let r = f();
    // SAFETY: f is a private scalar operation with no callbacks or scheduling.
    unsafe { blueos::arch::enable_local_irq_restore(saved) };
    r
}

/// Atomic 8-byte load. `ptr` must be valid for an 8-byte read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_load_8(ptr: *const u64, _order: c_int) -> u64 {
    with_irq_masked(|| unsafe { core::ptr::read_volatile(ptr) })
}

/// Atomic 8-byte store. `ptr` must be valid for an 8-byte write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_store_8(ptr: *mut u64, val: u64, _order: c_int) {
    with_irq_masked(|| unsafe { core::ptr::write_volatile(ptr, val) })
}

/// Atomic 8-byte exchange; returns the previous value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_exchange_8(ptr: *mut u64, val: u64, _order: c_int) -> u64 {
    with_irq_masked(|| unsafe {
        let old = core::ptr::read_volatile(ptr);
        core::ptr::write_volatile(ptr, val);
        old
    })
}

/// Atomic 8-byte compare-and-exchange. On success stores `desired` into `*ptr`
/// and returns 1; on failure stores the current value into `*expected` and
/// returns 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_compare_exchange_8(
    ptr: *mut u64,
    expected: *mut u64,
    desired: u64,
    _weak: c_int,
    _success_order: c_int,
    _failure_order: c_int,
) -> u8 {
    with_irq_masked(|| unsafe {
        let old = core::ptr::read_volatile(ptr);
        if old == core::ptr::read_volatile(expected) {
            core::ptr::write_volatile(ptr, desired);
            1
        } else {
            core::ptr::write_volatile(expected, old);
            0
        }
    })
}

macro_rules! atomic_fetch_op_8 {
    ($name:ident, $op:tt) => {
        /// Atomic 8-byte fetch-and-op; returns the previous value.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(ptr: *mut u64, val: u64, _order: c_int) -> u64 {
            with_irq_masked(|| unsafe {
                let old = core::ptr::read_volatile(ptr);
                core::ptr::write_volatile(ptr, old $op val);
                old
            })
        }
    };
}

atomic_fetch_op_8!(__atomic_fetch_add_8, +);
atomic_fetch_op_8!(__atomic_fetch_sub_8, -);
atomic_fetch_op_8!(__atomic_fetch_and_8, &);
atomic_fetch_op_8!(__atomic_fetch_or_8, |);
atomic_fetch_op_8!(__atomic_fetch_xor_8, ^);
