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
//
// This code is based on relibc (original license follows):
// https://github.com/redox-os/relibc/blob/master/LICENSE
// standard MIT license

use super::errno::ERRNO;
use blueos_header::syscalls::NR::{
    Kill, RtSigAction, RtSigPending, RtSigProcmask, RtSigQueueInfo, RtSigSuspend, RtSigTimedWait,
    SigAltStack,
};
use blueos_scal::bk_syscall;
use core::{mem, ptr};
use libc::{c_int, c_ulong, c_void, pid_t, sigset_t, sigval, size_t, timespec};
pub mod consts;
pub use consts::*;

type SigSet = u64;

pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;
pub(crate) const SIG_ERR: isize = -1;
pub(crate) const SIG_HOLD: isize = 2;

// use linux constants now
pub const SA_RESTART: usize = 0x1000_0000;

#[repr(C)]
#[derive(Clone)]
#[allow(non_camel_case_types)]
pub struct sigaltstack {
    pub ss_sp: *mut c_void,
    pub ss_flags: c_int,
    pub ss_size: size_t,
}

/// copy from libc
#[repr(align(8))]
#[allow(non_camel_case_types)]
pub struct siginfo_t {
    pub si_signo: c_int,
    pub si_errno: c_int,
    pub si_code: c_int,
    _pad: [c_int; 29],
    _align: [usize; 0],
}

#[allow(non_camel_case_types)]
#[repr(C)]
pub struct sigaction {
    pub sa_handler: Option<extern "C" fn(c_int)>,
    pub sa_flags: c_ulong,
    pub sa_restorer: Option<unsafe extern "C" fn()>,
    pub sa_mask: sigset_t,
}

fn syscall_result(ret: isize) -> c_int {
    let ret = ret as c_int;
    if ret < 0 {
        ERRNO.set(-ret);
        -1
    } else {
        ret
    }
}

// On the Linux ABI the kernel recognises `rt_sigreturn` by its Linux number
// (139, asm-generic), which is not the native enum's value.
#[cfg(all(target_arch = "riscv64", syscall_mode = "linux_abi"))]
const SIGRETURN_NR: isize = 139;
#[cfg(all(target_arch = "riscv64", not(syscall_mode = "linux_abi")))]
const SIGRETURN_NR: isize = blueos_header::syscalls::NR::RtSigReturn as isize;

#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
unsafe extern "C" fn __sigreturn_trampoline() {
    unsafe {
        core::arch::naked_asm!(
            "li a7, {nr}",
            "ecall",
            "1:",
            "j 1b",
            nr = const SIGRETURN_NR,
        )
    }
}

/// `rt_sigaction`, with the extra `sigsetsize` argument the Linux ABI carries.
fn rt_sigaction_call(sig: c_int, act: *const c_void, oact: *mut c_void) -> isize {
    #[cfg(syscall_mode = "linux_abi")]
    {
        return bk_syscall!(RtSigAction, sig, act, oact, 8usize) as isize;
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        bk_syscall!(RtSigAction, sig, act, oact) as isize
    }
}

fn rt_sigprocmask_call(how: c_int, set: *const sigset_t, oset: *mut sigset_t) -> isize {
    #[cfg(syscall_mode = "linux_abi")]
    {
        return bk_syscall!(RtSigProcmask, how, set, oset, 8usize) as isize;
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        bk_syscall!(RtSigProcmask, how, set, oset) as isize
    }
}

fn rt_sigpending_call(set: *mut sigset_t) -> isize {
    #[cfg(syscall_mode = "linux_abi")]
    {
        return bk_syscall!(RtSigPending, set, 8usize) as isize;
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        bk_syscall!(RtSigPending, set) as isize
    }
}

fn rt_sigsuspend_call(set: *const sigset_t) -> isize {
    #[cfg(syscall_mode = "linux_abi")]
    {
        return bk_syscall!(RtSigSuspend, set, 8usize) as isize;
    }
    #[cfg(not(syscall_mode = "linux_abi"))]
    {
        bk_syscall!(RtSigSuspend, set) as isize
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kill(pid: pid_t, sig: c_int) -> c_int {
    syscall_result(bk_syscall!(Kill, pid, sig) as isize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigaction(
    sig: c_int,
    act: *const sigaction,
    oact: *mut sigaction,
) -> c_int {
    syscall_result(rt_sigaction_call(
        sig,
        act as *const c_void,
        oact as *mut c_void,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigaddset(set: *mut sigset_t, signo: c_int) -> c_int {
    if signo <= 0 || signo as usize > NSIG.max(SIGRTMAX) {
        ERRNO.set(libc::EINVAL);
        return -1;
    }

    if let Some(set) = unsafe { (set as *mut SigSet).as_mut() } {
        *set |= 1 << (signo as usize - 1);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigaltstack(ss: *const sigaltstack, old_ss: *mut sigaltstack) -> c_int {
    syscall_result(bk_syscall!(SigAltStack, ss as *const c_void, old_ss as *mut c_void) as isize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigdelset(set: *mut sigset_t, signo: c_int) -> c_int {
    if signo <= 0 || signo as usize > NSIG.max(SIGRTMAX) {
        ERRNO.set(libc::EINVAL);
        return -1;
    }

    if let Some(set) = unsafe { (set as *mut SigSet).as_mut() } {
        *set &= !(1 << (signo as usize - 1));
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigemptyset(set: *mut sigset_t) -> c_int {
    if let Some(set) = unsafe { (set as *mut SigSet).as_mut() } {
        *set = 0;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigfillset(set: *mut sigset_t) -> c_int {
    if let Some(set) = unsafe { (set as *mut SigSet).as_mut() } {
        *set = (1 << NSIG) - 1;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigismember(set: *const sigset_t, signo: c_int) -> c_int {
    if signo <= 0 || signo as usize > NSIG {
        ERRNO.set(libc::EINVAL);
        return -1;
    }

    if let Some(set) = unsafe { (set as *mut SigSet).as_mut() }
        && *set & (1 << (signo as usize - 1)) != 0
    {
        return 1;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn signal(
    sig: c_int,
    func: Option<extern "C" fn(c_int)>,
) -> Option<extern "C" fn(c_int)> {
    #[cfg(target_arch = "riscv64")]
    let restorer = Some(__sigreturn_trampoline as unsafe extern "C" fn());
    #[cfg(not(target_arch = "riscv64"))]
    let restorer = None;
    let sa = sigaction {
        sa_handler: func,
        sa_restorer: restorer,
        sa_flags: SA_RESTART as _,
        sa_mask: sigset_t::default(),
    };
    let mut old_sa = mem::MaybeUninit::uninit();
    if unsafe { sigaction(sig, &sa, old_sa.as_mut_ptr()) } < 0 {
        return unsafe { mem::transmute::<isize, Option<extern "C" fn(i32)>>(SIG_ERR) };
    }
    unsafe { old_sa.assume_init() }.sa_handler
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigpending(set: *mut sigset_t) -> c_int {
    syscall_result(rt_sigpending_call(set))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigprocmask(
    how: c_int,
    set: *const sigset_t,
    oset: *mut sigset_t,
) -> c_int {
    // only process posix standard signals
    syscall_result(rt_sigprocmask_call(how, set, oset))
}

#[unsafe(no_mangle)]
pub extern "C" fn sigqueue(pid: pid_t, sig: c_int, val: sigval) -> c_int {
    // `rt_sigqueueinfo` takes a pointer to a full `siginfo_t`, not the bare
    // sigval pointer. Fill the SI_QUEUE prefix (si_code = SI_QUEUE) and put
    // the caller's value in the union's sigval slot at offset 24; the kernel
    // validates si_signo/si_code and stamps si_pid/si_uid on the way in.
    let mut info: siginfo_t = unsafe { mem::zeroed() };
    info.si_signo = sig;
    info.si_errno = 0;
    info.si_code = -1; // SI_QUEUE
    unsafe {
        let value_slot = (&mut info as *mut siginfo_t)
            .cast::<u8>()
            .add(24)
            .cast::<usize>();
        ptr::write_unaligned(value_slot, val.sival_ptr as usize);
    }
    syscall_result(bk_syscall!(
        RtSigQueueInfo,
        pid,
        sig,
        &info as *const siginfo_t as *const c_void
    ) as isize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigsuspend(sigmask: *const sigset_t) -> c_int {
    syscall_result(rt_sigsuspend_call(sigmask))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigtimedwait(
    set: *const sigset_t,
    sig: *mut siginfo_t,
    tp: *const timespec,
) -> c_int {
    syscall_result(bk_syscall!(RtSigTimedWait, set, sig as *mut c_void, tp) as isize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigwait(set: *const sigset_t, sig: *mut c_int) -> c_int {
    let mut pinfo = mem::MaybeUninit::<siginfo_t>::uninit();
    if unsafe { sigtimedwait(set, pinfo.as_mut_ptr(), ptr::null_mut()) } < 0 {
        return -1;
    }
    let info = unsafe { pinfo.assume_init() };
    unsafe { (*sig) = info.si_signo };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigwaitinfo(set: *const sigset_t, sig: *mut siginfo_t) -> c_int {
    unsafe { sigtimedwait(set, sig, core::ptr::null()) }
}
