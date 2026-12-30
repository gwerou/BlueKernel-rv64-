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

use super::Syscall;
use crate::{
    c_str::CStr,
    errno::{Errno, Result},
    mqueue::mq_attr,
};
use blueos_header::syscalls::NR::{
    Accept, Bind, Chdir, ClockGetTime, ClockNanoSleep, ClockSetTime, Close, Connect, Dup2, EventFd,
    FStat, FStatfs, Fcntl, FreeAddrinfo, Ftruncate, GetAddrinfo, GetDents, GetPid, GetPpid, Getcwd,
    Getsockopt, Ioctl, Link, Listen, Lseek, MemfdCreate, Mkdir, Mmap, MqClose, MqGetSetAttr,
    MqOpen, MqTimedReceive, MqTimedSend, MqUnlink, Munmap, Open, Pipe2, Pread, Pwrite, Read,
    Readlink, Recv, Recvfrom, Recvmsg, Rename, Rmdir, RtSigProcmask, RtSigSuspend, SchedYield,
    Send, Sendmsg, Sendto, Setsockopt, Shutdown, Socket, SocketPair, Statfs, Symlink, Unlink,
    Write,
};
use blueos_scal::bk_syscall;

// The Linux-ABI table has no `open`, `mkdir`, `unlink`, `poll`, `dup2` or
// `getrlimit`; those calls exist only in the `*at`/`ppoll`/`dup3`/`prlimit64`
// shapes. When librs is built for `linux_abi`, the methods that reach one of
// those numbers issue the Linux call directly; the rest of the trait methods
// go through `bk_syscall!`'s native-number translation.
#[cfg(syscall_mode = "linux_abi")]
use blueos_scal::LinuxSysno;
#[cfg(syscall_mode = "linux_abi")]
const AT_FDCWD: c_int = -100;
#[cfg(syscall_mode = "linux_abi")]
const AT_REMOVEDIR: c_int = 0x200;
use libc::{
    c_char, c_int, c_uint, c_ulong, c_void, clockid_t, dev_t, mode_t, msghdr, off_t, size_t,
    sockaddr, socklen_t, ssize_t, statvfs, timespec, utsname,
};

// convert value returned by syscall to user Result.
const ERRNO_MAX: usize = 4095;
pub fn to_result(result: usize) -> Result<usize> {
    if result > ERRNO_MAX.wrapping_neg() {
        Err(Errno(result.wrapping_neg() as _))
    } else {
        Ok(result)
    }
}
pub struct Sys;

impl Syscall for Sys {
    unsafe fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fildes: c_int,
        off: off_t,
    ) -> Result<*mut c_void> {
        // The kernel answers `-errno` (or `MAP_FAILED`) for a refused mapping,
        // so `to_result` is what keeps a failure from looking like a pointer.
        // Anonymous mappings reserve address space; a descriptor argument maps
        // that device's own physical pages, which is how `/dev/fb0` is drawn.
        let ret = bk_syscall!(Mmap, addr, len, prot, flags, fildes, off) as usize;
        if ret == usize::MAX {
            // `MAP_FAILED`: the kernel could not place the range.
            return Err(Errno(libc::ENOMEM));
        }
        to_result(ret).map(|p| p as *mut c_void)
    }

    unsafe fn munmap(addr: *mut c_void, len: usize) -> Result<()> {
        // The kernel clears the leaves and returns anonymous frames to buddy;
        // a device mapping only loses its leaves. Refusals come back as
        // `-errno`.
        to_result(bk_syscall!(Munmap, addr as usize, len) as usize).map(|_| ())
    }

    unsafe fn clock_gettime(clk_id: clockid_t, tp: *mut timespec) -> Result<()> {
        let Some(kernel_id) = crate::time::to_kernel_clock(clk_id) else {
            return Err(Errno(libc::EINVAL));
        };
        to_result(bk_syscall!(ClockGetTime, kernel_id, tp) as usize).map(|_| ())
    }
    fn write(fildes: c_int, buf: &[u8]) -> Result<usize> {
        to_result(bk_syscall!(Write, fildes, buf.as_ptr(), buf.len()) as usize)
    }
    fn getpid() -> Result<c_int> {
        to_result(bk_syscall!(GetPid) as usize).map(|pid| pid as c_int)
    }
    fn getppid() -> Result<c_int> {
        to_result(bk_syscall!(GetPpid) as usize).map(|pid| pid as c_int)
    }
    unsafe fn clock_getres(clk_id: clockid_t, tp: *mut timespec) -> Result<()> {
        if crate::time::to_kernel_clock(clk_id).is_none() {
            return Err(Errno(libc::EINVAL));
        }
        if !tp.is_null() {
            // Matches the C entry point in time/mod.rs; the kernel reports
            // nanosecond-resolution timestamps even though scheduling ticks are
            // coarser.
            unsafe {
                *tp = timespec {
                    tv_sec: 0,
                    tv_nsec: 1,
                }
            };
        }
        Ok(())
    }
    unsafe fn clock_settime(clk_id: clockid_t, tp: *const timespec) -> Result<()> {
        let Some(kernel_id) = crate::time::to_kernel_clock(clk_id) else {
            return Err(Errno(libc::EINVAL));
        };
        to_result(bk_syscall!(ClockSetTime, kernel_id, tp) as usize).map(|_| ())
    }
    unsafe fn nanosleep(rqtp: *const timespec, rmtp: *mut timespec) -> Result<()> {
        if rqtp.is_null() {
            return Err(Errno(libc::EFAULT));
        }
        // nanosleep is clock_nanosleep(CLOCK_MONOTONIC, 0, ...).
        unsafe { Self::clock_nanosleep(crate::time::CLOCK_MONOTONIC, 0, rqtp, rmtp) }
    }
    unsafe fn clock_nanosleep(
        clk_id: clockid_t,
        flags: c_int,
        rqtp: *const timespec,
        rmtp: *mut timespec,
    ) -> Result<()> {
        let Some(kernel_id) = crate::time::to_kernel_clock(clk_id) else {
            return Err(Errno(libc::EINVAL));
        };
        to_result(bk_syscall!(ClockNanoSleep, kernel_id, flags, rqtp, rmtp) as usize).map(|_| ())
    }
    fn read(fildes: c_int, buf: &mut [u8]) -> Result<usize> {
        to_result(bk_syscall!(Read, fildes, buf.as_mut_ptr() as *mut c_void, buf.len()) as usize)
    }
    fn access(_path: CStr, _mode: c_int) -> Result<()> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Faccessat as usize,
                    AT_FDCWD,
                    _path.as_ptr(),
                    _mode,
                    0 as c_int
                )
            } as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            // The kernel has no access(2) syscall. Probe the same capability open(2)
            // would use and close the probe fd immediately; X_OK degrades to an
            // existence check because the VFS does not expose execute checks here.
            // newlib's libc bindings do not expose the access mode constants.
            const F_OK: c_int = 0;
            const X_OK: c_int = 1;
            const W_OK: c_int = 2;
            const R_OK: c_int = 4;
            const ACCESS_MASK: c_int = F_OK | R_OK | W_OK | X_OK;
            if _mode & !ACCESS_MASK != 0 {
                return Err(Errno(libc::EINVAL));
            }
            let write_only = _mode & W_OK != 0 && _mode & R_OK == 0;
            let flags = if write_only {
                libc::O_WRONLY
            } else {
                libc::O_RDONLY
            };
            let fd = bk_syscall!(Open, _path.as_ptr(), flags, 0 as mode_t) as c_int;
            if fd < 0 {
                return Err(Errno(-fd));
            }
            let _ = bk_syscall!(Close, fd);
            Ok(())
        }
    }
    fn chdir(_path: CStr) -> Result<usize> {
        // blueos is not valid for this syscall now
        to_result(bk_syscall!(Chdir, _path.as_ptr()) as usize)
    }
    fn getcwd(buf: *mut c_char, size: size_t) -> Result<()> {
        to_result(bk_syscall!(Getcwd, buf, size) as usize).map(|_| ())
    }
    fn chmod(_path: CStr, _mode: mode_t) -> Result<()> {
        Err(Errno(libc::ENOSYS))
    }
    fn fcntl(fildes: c_int, cmd: c_int, arg: usize) -> Result<c_int> {
        to_result(bk_syscall!(Fcntl, fildes, cmd, arg) as usize).map(|e| e as c_int)
    }
    fn getdents(fildes: c_int, buf: &mut [u8]) -> Result<usize> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(bk_syscall!(
                LinuxSysno::Getdents64 as usize,
                fildes,
                buf.as_mut_ptr() as *mut c_void,
                buf.len()
            ) as usize);
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            to_result(
                bk_syscall!(GetDents, fildes, buf.as_mut_ptr() as *mut c_void, buf.len()) as usize,
            )
        }
    }
    fn fchmod(_fildes: c_int, _mode: mode_t) -> Result<()> {
        Err(Errno(libc::ENOSYS))
    }
    fn fdatasync(_fildes: c_int) -> Result<()> {
        // blueos is not valid for this syscall now
        Ok(())
    }
    unsafe fn fstat(_fildes: c_int, _buf: *mut c_char) -> Result<()> {
        // blueos is not valid for this syscall now
        to_result(bk_syscall!(FStat, _fildes, _buf) as usize).map(|_| ())
    }
    unsafe fn fstatvfs(_fildes: c_int, _buf: *mut statvfs) -> Result<()> {
        if _buf.is_null() {
            return Err(Errno(libc::EFAULT));
        }
        // Mirror of kernel `vfs::syscalls::Statfs`. The kernel returns statfs
        // layout; libc's statvfs has a different field order and no f_type/
        // f_spare, so translate instead of exposing raw bytes.
        #[repr(C)]
        struct KernelStatfs {
            f_type: c_ulong,
            f_bsize: c_ulong,
            f_blocks: libc::fsblkcnt_t,
            f_bfree: libc::fsblkcnt_t,
            f_bavail: libc::fsblkcnt_t,
            f_files: libc::fsfilcnt_t,
            f_ffree: libc::fsfilcnt_t,
            f_fsid: u64,
            f_namelen: c_ulong,
            f_frsize: c_ulong,
            f_flags: c_ulong,
            f_spare: [c_ulong; 4],
        }
        let mut kfs = core::mem::MaybeUninit::<KernelStatfs>::zeroed();
        let ret = bk_syscall!(FStatfs, _fildes, kfs.as_mut_ptr().cast::<c_char>()) as c_int;
        if ret < 0 {
            return Err(Errno(-ret));
        }
        let kfs = unsafe { kfs.assume_init() };
        unsafe {
            *_buf = statvfs {
                f_bsize: kfs.f_bsize,
                f_frsize: kfs.f_frsize,
                f_blocks: kfs.f_blocks,
                f_bfree: kfs.f_bfree,
                f_bavail: kfs.f_bavail,
                f_files: kfs.f_files,
                f_ffree: kfs.f_ffree,
                f_favail: kfs.f_ffree,
                f_fsid: kfs.f_fsid as c_ulong,
                f_flag: kfs.f_flags,
                f_namemax: kfs.f_namelen,
            };
        }
        Ok(())
    }
    fn link(path1: CStr, path2: CStr) -> Result<()> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Linkat as usize,
                    AT_FDCWD,
                    path1.as_ptr(),
                    AT_FDCWD,
                    path2.as_ptr(),
                    0 as c_int
                )
            } as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            // blueos is not valid for this syscall now
            to_result(bk_syscall!(Link, path1.as_ptr(), path2.as_ptr()) as usize).map(|_| ())
        }
    }
    fn fsync(_fildes: c_int) -> Result<()> {
        // blueos is not valid for this syscall now
        Ok(())
    }
    fn ftruncate(_fildes: c_int, _length: off_t) -> Result<()> {
        to_result(bk_syscall!(Ftruncate, _fildes, _length) as usize).map(|_| ())
    }
    fn dup(fildes: c_int) -> Result<c_int> {
        to_result(bk_syscall!(Fcntl, fildes, libc::F_DUPFD as c_int, 0usize) as usize)
            .map(|fd| fd as c_int)
    }
    fn dup2(oldfd: c_int, newfd: c_int) -> Result<c_int> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            // `dup3` refuses `oldfd == newfd` with `EINVAL`; `dup2` is defined
            // to return `newfd` unchanged in that case.
            if oldfd == newfd {
                return if oldfd < 0 {
                    Err(Errno(libc::EBADF))
                } else {
                    Ok(newfd)
                };
            }
            return to_result(
                bk_syscall!(LinuxSysno::Dup3 as usize, oldfd, newfd, 0 as c_int) as usize,
            )
            .map(|fd| fd as c_int);
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            to_result(bk_syscall!(Dup2, oldfd, newfd) as usize).map(|fd| fd as c_int)
        }
    }
    unsafe fn uname(_utsname: *mut utsname) -> Result<()> {
        if _utsname.is_null() {
            return Err(Errno(libc::EFAULT));
        }
        let machine: &[u8] = if cfg!(target_arch = "riscv64") {
            b"riscv64"
        } else if cfg!(target_arch = "riscv32") {
            b"riscv32"
        } else if cfg!(target_arch = "aarch64") {
            b"aarch64"
        } else if cfg!(target_arch = "arm") {
            b"arm"
        } else {
            b"unknown"
        };
        let base = _utsname as *mut u8;
        unsafe {
            core::ptr::write_bytes(base, 0, core::mem::size_of::<utsname>());
        }
        let fields: [(usize, &[u8]); 6] = [
            (core::mem::offset_of!(utsname, sysname), b"BlueOS"),
            (core::mem::offset_of!(utsname, nodename), b"blueos"),
            (core::mem::offset_of!(utsname, release), b"1.0"),
            (core::mem::offset_of!(utsname, version), b"BlueKernel"),
            (core::mem::offset_of!(utsname, machine), machine),
            (core::mem::offset_of!(utsname, domainname), b""),
        ];
        for (offset, value) in fields {
            if !value.is_empty() {
                unsafe {
                    core::ptr::copy_nonoverlapping(value.as_ptr(), base.add(offset), value.len());
                }
            }
        }
        Ok(())
    }
    fn open(path: CStr, oflag: c_int, mode: mode_t) -> c_int {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return bk_syscall!(
                LinuxSysno::Openat as usize,
                AT_FDCWD,
                path.as_ptr(),
                oflag,
                mode
            ) as c_int;
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            bk_syscall!(Open, path.as_ptr(), oflag, mode) as c_int
        }
    }

    fn close(fildes: c_int) -> Result<()> {
        to_result(bk_syscall!(Close, fildes) as usize).map(|_| ())
    }
    unsafe fn statfs(_path: CStr, _buf: *mut c_char) -> Result<()> {
        // blueos is not valid for this syscall now
        to_result(bk_syscall!(Statfs, _path.as_ptr(), _buf) as usize).map(|_| ())
    }
    fn mkdir(_path: CStr, _mode: mode_t) -> Result<()> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Mkdirat as usize,
                    AT_FDCWD,
                    _path.as_ptr(),
                    _mode
                )
            } as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            // blueos is not valid for this syscall now
            to_result(bk_syscall!(Mkdir, _path.as_ptr(), _mode) as usize).map(|_| ())
        }
    }
    fn mkfifo(_path: CStr, _mode: mode_t) -> Result<()> {
        Err(Errno(libc::ENOSYS))
    }
    fn rmdir(path: CStr) -> Result<()> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Unlinkat as usize,
                    AT_FDCWD,
                    path.as_ptr(),
                    AT_REMOVEDIR
                )
            } as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            // blueos is not valid for this syscall now
            to_result(bk_syscall!(Rmdir, path.as_ptr()) as usize).map(|_| ())
        }
    }
    fn mknod(_path: CStr, _mode: mode_t, _dev: dev_t) -> Result<()> {
        Err(Errno(libc::ENOSYS))
    }
    fn mknodat(_dir_fildes: c_int, _path: CStr, _mode: mode_t, _dev: dev_t) -> Result<()> {
        Err(Errno(libc::ENOSYS))
    }
    fn pause() -> Result<()> {
        // pause() == sigsuspend(current mask). The kernel's RtSigSuspend
        // returns -EINTR once a handler runs; a terminating default signal
        // never comes back here.
        // Keep an 8-byte mask slot even if libc's sigset_t typedef differs in
        // width, because the kernel's native handler casts the pointer to u64.
        let mut mask: u64 = 0;
        to_result(bk_syscall!(
            RtSigProcmask,
            0 as c_int,
            core::ptr::null::<libc::sigset_t>(),
            (&mut mask as *mut u64).cast::<libc::sigset_t>()
        ) as usize)?;
        unsafe {
            to_result(
                bk_syscall!(RtSigSuspend, (&mask as *const u64).cast::<libc::sigset_t>()) as usize,
            )
            .map(|_| ())
        }
    }
    fn nice(_inc: c_int) -> Result<c_int> {
        Err(Errno(libc::ENOSYS))
    }
    fn readlink(path: CStr, buf: &mut [u8]) -> Result<usize> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Readlinkat as usize,
                    AT_FDCWD,
                    path.as_ptr(),
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len()
                )
            } as usize);
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            to_result(bk_syscall!(
                Readlink,
                path.as_ptr(),
                buf.as_mut_ptr() as *mut c_void,
                buf.len()
            ) as usize)
        }
    }
    fn lseek(fildes: c_int, offset: off_t, whence: c_int) -> off_t {
        // blueos is not valid for this syscall now
        bk_syscall!(Lseek, fildes, offset as usize, whence) as off_t
    }
    fn rename(oldpath: CStr, newpath: CStr) -> Result<()> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Renameat2 as usize,
                    AT_FDCWD,
                    oldpath.as_ptr(),
                    AT_FDCWD,
                    newpath.as_ptr(),
                    0 as c_uint
                )
            } as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            to_result(bk_syscall!(Rename, oldpath.as_ptr(), newpath.as_ptr()) as usize).map(|_| ())
        }
    }
    fn unlink(_path: CStr) -> Result<()> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Unlinkat as usize,
                    AT_FDCWD,
                    _path.as_ptr(),
                    0 as c_int
                )
            } as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            // blueos is not valid for this syscall now
            to_result(bk_syscall!(Unlink, _path.as_ptr()) as usize).map(|_| ())
        }
    }
    fn symlink(path1: CStr, path2: CStr) -> Result<()> {
        #[cfg(syscall_mode = "linux_abi")]
        {
            return to_result(unsafe {
                bk_syscall!(
                    LinuxSysno::Symlinkat as usize,
                    path1.as_ptr(),
                    AT_FDCWD,
                    path2.as_ptr()
                )
            } as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            to_result(bk_syscall!(Symlink, path1.as_ptr(), path2.as_ptr()) as usize).map(|_| ())
        }
    }
    fn sync() -> Result<()> {
        // blueos is not valid for this syscall now
        Ok(())
    }
    fn umask(mask: mode_t) -> mode_t {
        // The Linux table implements `umask` against the process's `FsEnv`;
        // the native table never had it, so there the call is a no-op.
        #[cfg(syscall_mode = "linux_abi")]
        {
            return bk_syscall!(LinuxSysno::Umask as usize, mask) as mode_t;
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            mask
        }
    }
    unsafe fn mq_open(
        _name: *const c_char,
        _oflag: c_int,
        _mode: mode_t,
        _attr: *const mq_attr,
    ) -> Result<c_int> {
        to_result(bk_syscall!(MqOpen, _name, _oflag, _mode, _attr as *const c_void) as usize)
            .map(|fd| fd as c_int)
    }
    unsafe fn mq_getsetattr(_mqdes: c_int, _new: *mut mq_attr, _old: *mut mq_attr) -> Result<()> {
        to_result(bk_syscall!(
            MqGetSetAttr,
            _mqdes,
            _new as *const c_void,
            _old as *mut c_void
        ) as usize)
        .map(|_| ())
    }
    unsafe fn mq_unlink(_name: *const c_char) -> Result<()> {
        to_result(bk_syscall!(MqUnlink, _name) as usize).map(|_| ())
    }
    fn mq_close(_mqdes: c_int) -> Result<()> {
        to_result(bk_syscall!(MqClose, _mqdes) as usize).map(|_| ())
    }
    unsafe fn mq_timedsend(
        _mqdes: c_int,
        _msg_ptr: *const c_char,
        _msg_len: size_t,
        _msg_prio: c_uint,
        _timeout: *const timespec,
    ) -> Result<c_int> {
        to_result(
            bk_syscall!(MqTimedSend, _mqdes, _msg_ptr, _msg_len, _msg_prio, _timeout) as usize,
        )
        .map(|r| r as c_int)
    }
    unsafe fn mq_timedreceive(
        _mqdes: c_int,
        _msg_ptr: *mut c_char,
        _msg_len: size_t,
        _msg_prio: *mut c_uint,
        _timeout: *const timespec,
    ) -> Result<ssize_t> {
        to_result(bk_syscall!(
            MqTimedReceive,
            _mqdes,
            _msg_ptr,
            _msg_len,
            _msg_prio,
            _timeout
        ) as usize)
        .map(|r| r as ssize_t)
    }
    fn sched_yield() -> Result<()> {
        to_result(bk_syscall!(SchedYield) as usize).map(|_| ())
    }
    unsafe fn sched_rr_get_interval(_pid: c_int, _interval: *mut timespec) -> Result<()> {
        Err(Errno(libc::ENOSYS))
    }
    fn sched_get_priority_min(_policy: c_int) -> c_int {
        // Kernel priority space is 0..=config::MAX_THREAD_PRIORITY (31 with
        // ThreadPriority = u32); lower values are higher priority, matching
        // pthread_setschedparam's existing pass-through contract.
        0
    }
    fn sched_get_priority_max(_policy: c_int) -> c_int {
        31
    }
    fn pipe2(fds: &mut [c_int], flags: c_int) -> Result<()> {
        if fds.len() < 2 {
            return Err(Errno(libc::EINVAL));
        }
        to_result(bk_syscall!(Pipe2, fds.as_mut_ptr(), flags) as usize).map(|_| ())
    }
    fn socketpair(fds: &mut [c_int], domain: c_int, type_: c_int, protocol: c_int) -> Result<()> {
        if fds.len() < 2 {
            return Err(Errno(libc::EINVAL));
        }
        #[cfg(syscall_mode = "linux_abi")]
        {
            // Linux `socketpair(domain, type, protocol, fds)` puts the output
            // array last; the native call puts it first.
            return to_result(bk_syscall!(
                LinuxSysno::Socketpair as usize,
                domain,
                type_,
                protocol,
                fds.as_mut_ptr()
            ) as usize)
            .map(|_| ());
        }
        #[cfg(not(syscall_mode = "linux_abi"))]
        {
            to_result(bk_syscall!(SocketPair, fds.as_mut_ptr(), domain, type_, protocol) as usize)
                .map(|_| ())
        }
    }
    unsafe fn memfd_create(name: *const c_char, flags: c_int) -> Result<c_int> {
        to_result(bk_syscall!(MemfdCreate, name, flags) as usize).map(|fd| fd as c_int)
    }
    fn eventfd(init: c_uint, flags: c_int) -> Result<c_int> {
        to_result(bk_syscall!(EventFd, init, flags) as usize).map(|fd| fd as c_int)
    }
    fn pread(fildes: c_int, buf: &mut [u8], off: off_t) -> Result<usize> {
        to_result(bk_syscall!(
            Pread,
            fildes,
            buf.as_mut_ptr() as *mut c_void,
            buf.len(),
            off
        ) as usize)
    }
    fn pwrite(fildes: c_int, buf: &[u8], off: off_t) -> Result<usize> {
        to_result(bk_syscall!(
            Pwrite,
            fildes,
            buf.as_ptr() as *const c_void,
            buf.len(),
            off
        ) as usize)
    }

    unsafe fn socket(domain: c_int, type_: c_int, protocol: c_int) -> Result<c_int> {
        to_result(bk_syscall!(Socket, domain, type_, protocol) as usize).map(|fd| fd as c_int)
    }

    unsafe fn bind(socket: c_int, address: *const sockaddr, address_len: socklen_t) -> Result<()> {
        to_result(bk_syscall!(Bind, socket, address, address_len) as usize).map(|_| ())
    }

    unsafe fn connect(
        socket: c_int,
        address: *const sockaddr,
        address_len: socklen_t,
    ) -> Result<()> {
        to_result(bk_syscall!(Connect, socket, address, address_len) as usize).map(|_| ())
    }

    fn listen(socket: c_int, backlog: c_int) -> Result<()> {
        to_result(unsafe { bk_syscall!(Listen, socket, backlog) } as usize).map(|_| ())
    }

    unsafe fn accept(
        socket: c_int,
        address: *mut sockaddr,
        address_len: *mut socklen_t,
    ) -> Result<c_int> {
        to_result(bk_syscall!(Accept, socket, address, address_len) as usize).map(|fd| fd as c_int)
    }

    fn send(socket: c_int, buffer: &[u8], flags: c_int) -> Result<usize> {
        to_result(bk_syscall!(
            Send,
            socket,
            buffer.as_ptr() as *const core::ffi::c_void,
            buffer.len(),
            flags
        ) as usize)
    }

    unsafe fn sendto(
        socket: c_int,
        buffer: &[u8],
        flags: c_int,
        dest_addr: *const sockaddr,
        dest_len: socklen_t,
    ) -> Result<usize> {
        to_result(bk_syscall!(
            Sendto,
            socket,
            buffer.as_ptr() as *const core::ffi::c_void,
            buffer.len(),
            flags,
            dest_addr,
            dest_len
        ) as usize)
    }

    fn recv(socket: c_int, buffer: &mut [u8], flags: c_int) -> Result<usize> {
        to_result(bk_syscall!(
            Recv,
            socket,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            buffer.len(),
            flags
        ) as usize)
    }

    unsafe fn recvfrom(
        socket: c_int,
        buffer: &mut [u8],
        flags: c_int,
        src_addr: *mut sockaddr,
        src_len: *mut socklen_t,
    ) -> Result<usize> {
        to_result(bk_syscall!(
            Recvfrom,
            socket,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            buffer.len(),
            flags,
            src_addr,
            src_len
        ) as usize)
    }

    fn shutdown(socket: c_int, how: c_int) -> Result<()> {
        to_result(unsafe { bk_syscall!(Shutdown, socket, how) } as usize).map(|_| ())
    }

    unsafe fn setsockopt(
        socket: c_int,
        level: c_int,
        option_name: c_int,
        option_value: *const c_void,
        option_len: socklen_t,
    ) -> Result<()> {
        to_result(bk_syscall!(
            Setsockopt,
            socket,
            level,
            option_name,
            option_value as *const core::ffi::c_void,
            option_len
        ) as usize)
        .map(|_| ())
    }

    unsafe fn getsockopt(
        socket: c_int,
        level: c_int,
        option_name: c_int,
        option_value: *mut c_void,
        option_len: *mut socklen_t,
    ) -> Result<()> {
        to_result(bk_syscall!(
            Getsockopt,
            socket,
            level,
            option_name,
            option_value as *mut core::ffi::c_void,
            option_len
        ) as usize)
        .map(|_| ())
    }

    unsafe fn sendmsg(socket: c_int, message: *const msghdr, flags: c_int) -> Result<usize> {
        to_result(bk_syscall!(Sendmsg, socket, message, flags) as usize)
    }

    unsafe fn recvmsg(socket: c_int, message: *mut msghdr, flags: c_int) -> Result<usize> {
        to_result(bk_syscall!(Recvmsg, socket, message, flags) as usize)
    }

    unsafe fn getaddrinfo(
        node: *const c_char,
        service: *const c_char,
        hints: *const libc::addrinfo,
        res: *mut *mut libc::addrinfo,
    ) -> Result<c_int> {
        Ok(bk_syscall!(GetAddrinfo, node, service, hints, res) as c_int)
    }

    unsafe fn freeaddrinfo(res: *mut libc::addrinfo) -> Result<()> {
        bk_syscall!(FreeAddrinfo, res);
        Ok(())
    }

    unsafe fn ioctl(fd: c_int, request: c_ulong, arg: *mut c_void) -> Result<c_int> {
        to_result(bk_syscall!(Ioctl, fd, request, arg as *mut core::ffi::c_void) as usize)
            .map(|r| r as c_int)
    }
}
