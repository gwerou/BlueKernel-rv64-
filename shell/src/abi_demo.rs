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

//! `/bin/abi-demo`: user-mode proof for the BlueOS native signal + POSIX
//! timer syscalls. Exercises pending masks, `sigaction` layout + restorer +
//! `rt_sigreturn`, `sigaltstack`, `sigsuspend`, `sigtimedwait`, an armed timer
//! whose expiry is delivered as a signal, and periodic overrun accounting.

#![no_std]
#![no_main]

use blueos_header::syscalls::NR;
use core::{
    arch::asm,
    panic::PanicInfo,
    sync::atomic::{AtomicUsize, Ordering},
};

const MONOTONIC: usize = 1;
const SIG_BLOCK: usize = 0;
const SIG_SETMASK: usize = 2;
const SS_ONSTACK: i32 = 1;
const SS_DISABLE: i32 = 2;
const SIG_IGN: usize = 1;
const SIGCHLD: i32 = 17;
const SIGUSR1: i32 = 10;
const SIGUSR2: i32 = 12;
const SIGALRM: i32 = 14;

const EPERM: isize = 1;
const ESRCH: isize = 3;
const EINTR: isize = 4;
const EAGAIN: isize = 11;
const EINVAL: isize = 22;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    exit(1);
}

unsafe fn raw_syscall(number: usize, a0: usize, a1: usize, a2: usize) -> usize {
    let ret;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a7") number,
            options(nostack, preserves_flags)
        );
    }
    ret
}

unsafe fn raw_syscall6(
    number: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> usize {
    let ret;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a5") a5,
            in("a7") number,
            options(nostack, preserves_flags)
        );
    }
    ret
}

fn write_all(fd: usize, buf: &[u8]) {
    let _ = unsafe { raw_syscall(NR::Write as usize, fd, buf.as_ptr() as usize, buf.len()) };
}

fn exit(code: usize) -> ! {
    unsafe { raw_syscall(NR::ExitThread as usize, code, 0, 0) };
    loop {}
}

fn write_hex(mut value: usize) {
    let mut buf = [0u8; 18];
    buf[0] = b'0';
    buf[1] = b'x';
    for i in (2..18).rev() {
        let digit = (value & 0xf) as u8;
        buf[i] = if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        };
        value >>= 4;
    }
    write_all(1, &buf);
}

fn fail(msg: &[u8]) -> ! {
    write_all(1, b"abi-demo: FAIL ");
    write_all(1, msg);
    write_all(1, b"\n");
    exit(1)
}

fn fail_code(msg: &[u8], code: isize) -> ! {
    write_all(1, b"abi-demo: FAIL ");
    write_all(1, msg);
    write_all(1, b" code=");
    write_hex(code as usize);
    write_all(1, b"\n");
    exit(1)
}

fn bit(signo: i32) -> u64 {
    1u64 << (signo as u32 - 1)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TimeSpec {
    sec: i64,
    nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ITimerSpec {
    interval: TimeSpec,
    value: TimeSpec,
}

#[repr(C)]
struct SigEvent {
    value: usize,
    signo: i32,
    notify: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SigAction {
    handler: usize,
    flags: usize,
    restorer: usize,
    mask: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SigAltStack {
    sp: usize,
    flags: i32,
    _pad: i32,
    size: usize,
}

#[repr(C, align(8))]
struct SigInfo {
    signo: i32,
    err: i32,
    code: i32,
    _pad0: i32,
    pid: i32,
    uid: i32,
    _rest: [u8; 104],
}

#[repr(align(16))]
struct AlignedStack([u8; 8192]);
static mut ALT_STACK: AlignedStack = AlignedStack([0; 8192]);

static USR1_HITS: AtomicUsize = AtomicUsize::new(0);
static CHLD_HITS: AtomicUsize = AtomicUsize::new(0);
static CHLD_SIGNO: AtomicUsize = AtomicUsize::new(0);
static USR2_HITS: AtomicUsize = AtomicUsize::new(0);
static ALRM_HITS: AtomicUsize = AtomicUsize::new(0);
static ALT_SP: AtomicUsize = AtomicUsize::new(0);
static ALT_ONSTACK: AtomicUsize = AtomicUsize::new(0);
static ALT_SET_RET: AtomicUsize = AtomicUsize::new(0);

/// Spin until `counter` reaches `want`, handing the kernel a return-to-user path
/// on every iteration.
///
/// Delivery is asynchronous: the handler runs on the first trap return after
/// the notification is queued. When the thread was parked inside a blocking
/// syscall, that return is the *next* syscall rather than the one that woke it,
/// so reading the counter straight after `wait4` races the injection. `GetPid`
/// is the cheapest syscall that cannot fail — in particular it never reports
/// `EINTR`, unlike `clock_nanosleep`, which the pending signal does interrupt.
fn wait_for_hits(counter: &AtomicUsize, want: usize) -> bool {
    for _ in 0..10_000 {
        if counter.load(Ordering::SeqCst) >= want {
            return true;
        }
        unsafe { raw_syscall(NR::GetPid as usize, 0, 0, 0) };
    }
    counter.load(Ordering::SeqCst) >= want
}

extern "C" fn chld_handler(sig: i32) {
    CHLD_SIGNO.store(sig as usize, Ordering::SeqCst);
    CHLD_HITS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn usr1_handler(sig: i32) {
    if sig == SIGUSR1 {
        USR1_HITS.fetch_add(1, Ordering::SeqCst);
    }
}

extern "C" fn usr2_handler(sig: i32) {
    if sig == SIGUSR2 {
        let sp: usize;
        unsafe { asm!("mv {}, sp", out(reg) sp) };
        ALT_SP.store(sp, Ordering::SeqCst);
        let mut cur = SigAltStack {
            sp: 0,
            flags: 0,
            _pad: 0,
            size: 0,
        };
        let q = unsafe {
            raw_syscall(
                NR::SigAltStack as usize,
                0,
                &mut cur as *mut SigAltStack as usize,
                0,
            )
        } as isize;
        if q == 0 && cur.flags & SS_ONSTACK != 0 {
            ALT_ONSTACK.store(1, Ordering::SeqCst);
        }
        let disable = SigAltStack {
            sp: 0,
            flags: SS_DISABLE,
            _pad: 0,
            size: 0,
        };
        let r = unsafe {
            raw_syscall(
                NR::SigAltStack as usize,
                &disable as *const SigAltStack as usize,
                0,
                0,
            )
        } as isize;
        ALT_SET_RET.store(r as usize, Ordering::SeqCst);
        USR2_HITS.fetch_add(1, Ordering::SeqCst);
    }
}

extern "C" fn alrm_handler(sig: i32) {
    if sig == SIGALRM {
        ALRM_HITS.fetch_add(1, Ordering::SeqCst);
    }
}

#[unsafe(naked)]
unsafe extern "C" fn sigreturn_trampoline() {
    unsafe {
        core::arch::naked_asm!(
            "li a7, {nr}",
            "ecall",
            "1:",
            "j 1b",
            nr = const NR::RtSigReturn as isize,
        )
    }
}

fn restorer() -> usize {
    sigreturn_trampoline as *const () as usize
}

fn getpid() -> usize {
    unsafe { raw_syscall(NR::GetPid as usize, 0, 0, 0) }
}

fn sleep_ms(ms: i64) {
    let req = TimeSpec {
        sec: ms / 1000,
        nsec: (ms % 1000) * 1_000_000,
    };
    let ret = unsafe {
        raw_syscall6(
            NR::ClockNanoSleep as usize,
            MONOTONIC,
            0,
            &req as *const TimeSpec as usize,
            0,
            0,
            0,
        )
    } as isize;
    if ret != 0 {
        fail(b"clock_nanosleep");
    }
}

fn sigprocmask_how(how: usize, set: Option<u64>, old: Option<&mut u64>) -> isize {
    // Keep the copied mask alive through the syscall; taking the address of the
    // `Some(mask)` binding inside the match arm is a dangling pointer.
    let set_val = set.unwrap_or(0);
    let set_ptr = if set.is_some() {
        &set_val as *const u64 as usize
    } else {
        0
    };
    let old_ptr = match old {
        Some(slot) => slot as *mut u64 as usize,
        None => 0,
    };
    unsafe { raw_syscall6(NR::RtSigProcmask as usize, how, set_ptr, old_ptr, 0, 0, 0) as isize }
}

fn sigpending() -> u64 {
    let mut set: u64 = 0;
    let ret = unsafe {
        raw_syscall(
            NR::RtSigPending as usize,
            &mut set as *mut u64 as usize,
            0,
            0,
        )
    } as isize;
    if ret != 0 {
        fail(b"sigpending");
    }
    set
}

fn sigaction_install(signo: i32, act: &SigAction, old: Option<&mut SigAction>) -> isize {
    let old_ptr = match old {
        Some(slot) => slot as *mut SigAction as usize,
        None => 0,
    };
    unsafe {
        raw_syscall(
            NR::RtSigAction as usize,
            signo as usize,
            act as *const SigAction as usize,
            old_ptr,
        ) as isize
    }
}

fn kill_syscall(pid: i32, sig: i32) -> isize {
    unsafe { raw_syscall(NR::Kill as usize, pid as isize as usize, sig as usize, 0) as isize }
}

fn queue_signal(pid: usize, signo: i32) -> isize {
    let mut info = SigInfo {
        signo,
        err: 0,
        code: -1, // SI_QUEUE
        _pad0: 0,
        pid: 0,
        uid: 0,
        _rest: [0; 104],
    };
    unsafe {
        raw_syscall(
            NR::RtSigQueueInfo as usize,
            pid,
            signo as usize,
            &mut info as *mut SigInfo as usize,
        ) as isize
    }
}

fn sigsuspend(set: u64) -> isize {
    unsafe { raw_syscall(NR::RtSigSuspend as usize, &set as *const u64 as usize, 0, 0) as isize }
}

fn sigtimedwait(set: u64, info: Option<&mut SigInfo>, timeout: Option<&TimeSpec>) -> isize {
    let info_ptr = match info {
        Some(slot) => slot as *mut SigInfo as usize,
        None => 0,
    };
    let ts_ptr = match timeout {
        Some(ts) => ts as *const TimeSpec as usize,
        None => 0,
    };
    unsafe {
        raw_syscall6(
            NR::RtSigTimedWait as usize,
            &set as *const u64 as usize,
            info_ptr,
            ts_ptr,
            0,
            0,
            0,
        ) as isize
    }
}

fn timer_create(clock: usize, ev: &SigEvent) -> i32 {
    let mut id: i32 = 0;
    let ret = unsafe {
        raw_syscall(
            NR::TimerCreate as usize,
            clock,
            ev as *const SigEvent as usize,
            &mut id as *mut i32 as usize,
        ) as isize
    };
    if ret != 0 || id <= 0 {
        fail(b"timer_create");
    }
    id
}

fn timer_settime(id: i32, value: &ITimerSpec, old: Option<&mut ITimerSpec>) -> isize {
    let old_ptr = match old {
        Some(slot) => slot as *mut ITimerSpec as usize,
        None => 0,
    };
    unsafe {
        raw_syscall6(
            NR::TimerSetTime as usize,
            id as usize,
            0,
            value as *const ITimerSpec as usize,
            old_ptr,
            0,
            0,
        ) as isize
    }
}

fn timer_gettime(id: i32, out: &mut ITimerSpec) -> isize {
    unsafe {
        raw_syscall(
            NR::TimerGetTime as usize,
            id as usize,
            out as *mut ITimerSpec as usize,
            0,
        ) as isize
    }
}

fn timer_getoverrun(id: i32) -> isize {
    unsafe { raw_syscall(NR::TimerGetOverrun as usize, id as usize, 0, 0) as isize }
}

fn timer_delete(id: i32) -> isize {
    unsafe { raw_syscall(NR::TimerDelete as usize, id as usize, 0, 0) as isize }
}

#[path = "mem_shims.rs"]
mod mem_shims;

core::arch::global_asm!(
    ".section .text._start",
    ".globl _start",
    "_start:",
    "call abi_demo_main",
    "1:",
    "j 1b",
);

fn ts_ns(ts: &TimeSpec) -> i64 {
    ts.sec * 1_000_000_000 + ts.nsec
}

fn test_timer_pending_and_handler(pid: usize) {
    if sigprocmask_how(SIG_SETMASK, Some(bit(SIGALRM)), None) != 0 {
        fail(b"block alrm");
    }
    let mut blocked_mask: u64 = 0;
    if sigprocmask_how(SIG_BLOCK, None, Some(&mut blocked_mask)) != 0
        || blocked_mask & bit(SIGALRM) == 0
    {
        fail(b"block alrm mask");
    }
    let ev = SigEvent {
        value: 0,
        signo: SIGALRM,
        notify: 0,
    };
    let id = timer_create(MONOTONIC, &ev);
    let arm = ITimerSpec {
        interval: TimeSpec { sec: 0, nsec: 0 },
        value: TimeSpec {
            sec: 0,
            nsec: 30_000_000,
        },
    };
    if timer_settime(id, &arm, None) != 0 {
        fail(b"timer_settime arm");
    }
    let mut cur = ITimerSpec {
        interval: TimeSpec { sec: 0, nsec: 0 },
        value: TimeSpec { sec: 0, nsec: 0 },
    };
    if timer_gettime(id, &mut cur) != 0 {
        fail(b"timer_gettime armed");
    }
    let remaining = ts_ns(&cur.value);
    if ts_ns(&cur.interval) != 0 || remaining <= 0 || remaining > 30_000_000 {
        fail(b"timer_gettime values");
    }
    sleep_ms(100);
    if sigpending() & bit(SIGALRM) == 0 {
        fail(b"timer pending bit");
    }
    if timer_gettime(id, &mut cur) != 0 || ts_ns(&cur.value) != 0 {
        fail(b"timer_gettime after expiry");
    }
    if timer_delete(id) != 0 {
        fail(b"timer_delete");
    }
    write_all(1, b"abi-demo: timer pending ok\n");

    let act = SigAction {
        handler: alrm_handler as *const () as usize,
        flags: 0,
        restorer: restorer(),
        mask: 0,
    };
    if sigaction_install(SIGALRM, &act, None) != 0 {
        fail(b"install alrm handler");
    }
    if ALRM_HITS.load(Ordering::SeqCst) != 0 {
        fail(b"alrm hit early");
    }
    let ret = sigsuspend(0);
    if ret != -EINTR || ALRM_HITS.load(Ordering::SeqCst) != 1 {
        fail(b"timer delivered handler");
    }
    let mut after_mask: u64 = 0;
    if sigprocmask_how(SIG_BLOCK, None, Some(&mut after_mask)) != 0
        || after_mask & bit(SIGALRM) == 0
    {
        fail(b"timer handler restored mask");
    }
    // Back to default and unblocked for the later periodic test.
    let dfl = SigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let _ = sigaction_install(SIGALRM, &dfl, None);
    if sigprocmask_how(SIG_SETMASK, Some(0), None) != 0 {
        fail(b"unblock alrm");
    }
    let _ = pid;
    write_all(1, b"abi-demo: timer signal handler ok\n");
}

fn test_altstack_and_layout(pid: usize) {
    let mut old = SigAltStack {
        sp: 0,
        flags: 0,
        _pad: 0,
        size: 0,
    };
    let ret = unsafe {
        raw_syscall(
            NR::SigAltStack as usize,
            0,
            &mut old as *mut SigAltStack as usize,
            0,
        )
    } as isize;
    if ret != 0 || old.flags != SS_DISABLE || old.size != 0 {
        fail(b"initial altstack state");
    }
    let base = unsafe { core::ptr::addr_of_mut!(ALT_STACK) as *mut u8 as usize };
    let want = SigAltStack {
        sp: base,
        flags: 0,
        _pad: 0,
        size: 8192,
    };
    let ret = unsafe {
        raw_syscall(
            NR::SigAltStack as usize,
            &want as *const SigAltStack as usize,
            &mut old as *mut SigAltStack as usize,
            0,
        )
    } as isize;
    if ret != 0 || old.flags != SS_DISABLE {
        fail(b"enable altstack");
    }
    let mut cur = SigAltStack {
        sp: 0,
        flags: 0,
        _pad: 0,
        size: 0,
    };
    let ret = unsafe {
        raw_syscall(
            NR::SigAltStack as usize,
            0,
            &mut cur as *mut SigAltStack as usize,
            0,
        )
    } as isize;
    if ret != 0 || cur.sp != base || cur.size != 8192 || cur.flags != 0 {
        fail(b"altstack query");
    }
    write_all(1, b"abi-demo: altstack ok\n");

    let act = SigAction {
        handler: usr2_handler as *const () as usize,
        flags: 0,
        restorer: restorer(),
        mask: 0,
    };
    let mut old_act = SigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    if sigaction_install(SIGUSR2, &act, Some(&mut old_act)) != 0 || old_act.handler != 0 {
        fail(b"install usr2 handler");
    }
    let mut q = SigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    if sigaction_install(SIGUSR2, &act, Some(&mut q)) != 0
        || q.handler != act.handler
        || q.restorer != act.restorer
        || q.flags != 0
        || q.mask != 0
    {
        fail(b"sigaction layout");
    }
    let ign = SigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let mut ign_old = SigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let mut ign_cur = SigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    if sigaction_install(SIGUSR1, &ign, Some(&mut ign_old)) != 0
        || ign_old.handler != 0
        || sigaction_install(SIGUSR1, &ign, Some(&mut ign_cur)) != 0
        || ign_cur.handler != SIG_IGN
    {
        fail(b"sig_ign roundtrip");
    }
    let dfl_usr1 = SigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    if sigaction_install(SIGUSR1, &dfl_usr1, None) != 0 {
        fail(b"restore sig_usr1");
    }
    write_all(1, b"abi-demo: sigaction layout ok\n");

    if sigprocmask_how(SIG_SETMASK, Some(bit(SIGUSR2)), None) != 0 {
        fail(b"block usr2");
    }
    if queue_signal(pid, SIGUSR2) != 0 {
        fail(b"queue usr2");
    }
    if sigpending() & bit(SIGUSR2) == 0 {
        fail(b"usr2 pending bit");
    }
    let ret = sigsuspend(0);
    let sp = ALT_SP.load(Ordering::SeqCst);
    if ret != -EINTR || USR2_HITS.load(Ordering::SeqCst) != 1 || sp < base || sp >= base + 8192 {
        fail(b"altstack signal delivery");
    }
    if ALT_ONSTACK.load(Ordering::SeqCst) != 1
        || ALT_SET_RET.load(Ordering::SeqCst) as isize != -EPERM
    {
        fail(b"altstack onstack reporting");
    }
    let mut after_mask: u64 = 0;
    if sigprocmask_how(SIG_BLOCK, None, Some(&mut after_mask)) != 0
        || after_mask & bit(SIGUSR2) == 0
    {
        fail(b"usr2 mask restore");
    }
    if sigprocmask_how(SIG_SETMASK, Some(0), None) != 0 {
        fail(b"unblock usr2");
    }
    write_all(1, b"abi-demo: altstack signal ok\n");

    let mut after_alt = SigAltStack {
        sp: 0,
        flags: SS_DISABLE,
        _pad: 0,
        size: 0,
    };
    let ret = unsafe {
        raw_syscall(
            NR::SigAltStack as usize,
            0,
            &mut after_alt as *mut SigAltStack as usize,
            0,
        )
    } as isize;
    if ret != 0 || after_alt.sp != base || after_alt.size != 8192 || after_alt.flags != 0 {
        fail(b"altstack onstack cleared");
    }
    let disable = SigAltStack {
        sp: 0,
        flags: SS_DISABLE,
        _pad: 0,
        size: 0,
    };
    let mut old_disable = SigAltStack {
        sp: 0,
        flags: 0,
        _pad: 0,
        size: 0,
    };
    let ret = unsafe {
        raw_syscall(
            NR::SigAltStack as usize,
            &disable as *const SigAltStack as usize,
            &mut old_disable as *mut SigAltStack as usize,
            0,
        )
    } as isize;
    if ret != 0 || old_disable.sp != base || old_disable.size != 8192 {
        fail(b"disable altstack");
    }
}

fn test_sigtimedwait(pid: usize) {
    let set_mask = bit(SIGUSR1);
    if sigprocmask_how(SIG_SETMASK, Some(set_mask), None) != 0 {
        fail(b"block usr1");
    }
    if queue_signal(pid, SIGUSR1) != 0 {
        fail(b"queue usr1");
    }
    if sigpending() & set_mask == 0 {
        fail(b"usr1 pending bit");
    }
    let mut info = SigInfo {
        signo: 0,
        err: 0,
        code: -1,
        _pad0: -1,
        pid: 0,
        uid: -1,
        _rest: [0xFF; 104],
    };
    let zero = TimeSpec { sec: 0, nsec: 0 };
    let ret = sigtimedwait(set_mask, Some(&mut info), Some(&zero));
    if ret != SIGUSR1 as isize
        || info.signo != SIGUSR1
        || info.err != 0
        || info.code != -1
        || info.pid != pid as i32
        || info.uid != 0
        || sigpending() & set_mask != 0
    {
        fail(b"sigtimedwait consume");
    }
    write_all(1, b"abi-demo: sigtimedwait ok\n");

    let short = TimeSpec {
        sec: 0,
        nsec: 20_000_000,
    };
    let ret = sigtimedwait(set_mask, None, Some(&short));
    if ret != -EAGAIN {
        fail(b"sigtimedwait timeout");
    }
    write_all(1, b"abi-demo: sigtimedwait timeout ok\n");

    if sigprocmask_how(SIG_SETMASK, Some(0), None) != 0 {
        fail(b"unblock usr1");
    }
}

fn test_kill(pid: usize) {
    // Self-targeted kill with SIGUSR1: blocked so the signal only becomes
    // pending and can be consumed by sigtimedwait.
    if sigprocmask_how(SIG_SETMASK, Some(bit(SIGUSR1)), None) != 0 {
        fail(b"kill block usr1");
    }
    if kill_syscall(pid as i32, SIGUSR1) != 0 {
        fail(b"kill self usr1");
    }
    if sigpending() & bit(SIGUSR1) == 0 {
        fail(b"kill usr1 pending");
    }
    let zero = TimeSpec { sec: 0, nsec: 0 };
    let ret = sigtimedwait(bit(SIGUSR1), None, Some(&zero));
    if ret != SIGUSR1 as isize || sigpending() & bit(SIGUSR1) != 0 {
        fail(b"kill usr1 consume");
    }
    if sigprocmask_how(SIG_SETMASK, Some(0), None) != 0 {
        fail(b"kill unblock usr1");
    }

    // Signal 0 only probes existence.
    if kill_syscall(pid as i32, 0) != 0 {
        fail(b"kill self probe");
    }
    if kill_syscall(0x7fff_0000, 0) != -ESRCH {
        fail(b"kill missing pid esrch");
    }
    if kill_syscall(pid as i32, 65) != -EINVAL || kill_syscall(pid as i32, -1) != -EINVAL {
        fail(b"kill invalid signal einval");
    }
    if pid != 1 && kill_syscall(1, 0) != -EPERM {
        fail(b"kill root eperm");
    }
    write_all(1, b"abi-demo: kill ok\n");
}

fn test_periodic_overrun() {
    if sigprocmask_how(SIG_SETMASK, Some(bit(SIGALRM)), None) != 0 {
        fail(b"block alrm overrun");
    }
    let ev = SigEvent {
        value: 0,
        signo: SIGALRM,
        notify: 0,
    };
    let id = timer_create(MONOTONIC, &ev);
    let arm = ITimerSpec {
        interval: TimeSpec {
            sec: 0,
            nsec: 20_000_000,
        },
        value: TimeSpec {
            sec: 0,
            nsec: 20_000_000,
        },
    };
    if timer_settime(id, &arm, None) != 0 {
        fail(b"arm periodic");
    }
    sleep_ms(120);
    let over = timer_getoverrun(id);
    if over <= 0 {
        fail(b"overrun count");
    }
    let mut cur = ITimerSpec {
        interval: TimeSpec { sec: 0, nsec: 0 },
        value: TimeSpec { sec: 0, nsec: 0 },
    };
    if timer_gettime(id, &mut cur) != 0
        || ts_ns(&cur.interval) != 20_000_000
        || ts_ns(&cur.value) <= 0
    {
        fail(b"periodic gettime");
    }
    if timer_delete(id) != 0 {
        fail(b"delete periodic");
    }
    // Consume the pending ALRM while it is still blocked: SIG_DFL is now a
    // real fatal default action, so unblocking a pending fatal signal would
    // terminate this process.
    let zero = TimeSpec { sec: 0, nsec: 0 };
    if sigtimedwait(bit(SIGALRM), None, Some(&zero)) != SIGALRM as isize {
        fail(b"drop pending alrm");
    }
    let dfl = SigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let _ = sigaction_install(SIGALRM, &dfl, None);
    if sigprocmask_how(SIG_SETMASK, Some(0), None) != 0 {
        fail(b"unblock alrm overrun");
    }
    write_all(1, b"abi-demo: overrun ok\n");
}

const O_RDWR: usize = 2;
const O_CREAT: usize = 512;

#[repr(C)]
struct MqAttr {
    // RV64 BlueOS uses the LP64 C ABI: `long` is 64-bit, so the kernel's
    // `mq_attr` mirrors POSIX with 8-byte fields (64 bytes total).
    mq_flags: i64,
    mq_maxmsg: i64,
    mq_msgsize: i64,
    mq_curmsgs: i64,
    pad: [i64; 4],
}

fn test_mqueue_staging() {
    let name = b"/abi_mq\0";
    let attr = MqAttr {
        mq_flags: 0,
        mq_maxmsg: 4,
        mq_msgsize: 32,
        mq_curmsgs: 0,
        pad: [0; 4],
    };
    let mq = unsafe {
        raw_syscall6(
            NR::MqOpen as usize,
            name.as_ptr() as usize,
            O_CREAT | O_RDWR,
            0o600,
            &attr as *const MqAttr as usize,
            0,
            0,
        ) as isize
    };
    if mq < 0 {
        fail_code(b"mq open", mq);
    }
    let mq = mq as usize;
    let msg = b"hello";
    let sent = unsafe {
        raw_syscall6(
            NR::MqTimedSend as usize,
            mq,
            msg.as_ptr() as usize,
            msg.len(),
            1,
            0,
            0,
        ) as isize
    };
    if sent != 0 {
        fail_code(b"mq send", sent);
    }
    let mut buf = [0u8; 5];
    let mut prio: u32 = 0;
    let got = unsafe {
        raw_syscall6(
            NR::MqTimedReceive as usize,
            mq,
            buf.as_mut_ptr() as usize,
            buf.len(),
            &mut prio as *mut u32 as usize,
            0,
            0,
        ) as isize
    };
    if got != 5 || &buf != msg {
        fail_code(b"mq receive", got);
    }
    let mut old = MqAttr {
        mq_flags: 0,
        mq_maxmsg: 0,
        mq_msgsize: 0,
        mq_curmsgs: 0,
        pad: [0; 4],
    };
    let attr_ret = unsafe {
        raw_syscall(
            NR::MqGetSetAttr as usize,
            mq,
            0,
            &mut old as *mut MqAttr as usize,
        ) as isize
    };
    if attr_ret != 0 || old.mq_maxmsg != 4 || old.mq_msgsize != 32 {
        fail_code(b"mq getattr", attr_ret);
    }
    if unsafe { raw_syscall(NR::MqClose as usize, mq, 0, 0) as isize } != 0 {
        fail(b"mq close");
    }
    if unsafe { raw_syscall(NR::MqUnlink as usize, name.as_ptr() as usize, 0, 0) as isize } != 0 {
        fail(b"mq unlink");
    }
    write_all(1, b"abi-demo: mqueue ok\n");
}

/// `struct rlimit` as this toolchain's C ABI defines it: on RV64 LP64
/// `rlim_t` is 64-bit `unsigned long`, so the struct is two 64-bit words.
#[repr(C)]
struct Rlimit {
    rlim_cur: u64,
    rlim_max: u64,
}

/// `sysconf(3)` name numbers (`_SC_*`).
const SC_OPEN_MAX: usize = 4;
const SC_VERSION: usize = 29;
const SC_PAGESIZE: usize = 30;
const SC_NPROCESSORS_ONLN: usize = 84;
const SC_PHYS_PAGES: usize = 85;

/// `RLIMIT_NOFILE` from the shared Linux numbering.
const RLIMIT_NOFILE: usize = 7;

fn sysconf(name: usize) -> isize {
    unsafe { raw_syscall(NR::Sysconf as usize, name, 0, 0) as isize }
}

fn getrlimit(resource: usize, out: &mut Rlimit) -> isize {
    unsafe {
        raw_syscall(
            NR::GetRlimit as usize,
            resource,
            out as *mut Rlimit as usize,
            0,
        ) as isize
    }
}

fn setrlimit(resource: usize, value: &Rlimit) -> isize {
    unsafe {
        raw_syscall(
            NR::SetRlimit as usize,
            resource,
            value as *const Rlimit as usize,
            0,
        ) as isize
    }
}

/// `sysconf` and the `rlimit` pair must answer with the kernel's real values,
/// and `setrlimit` must follow the POSIX rules (soft <= hard, no raising the
/// hard limit without privilege).
fn test_limits_and_sysconf() {
    if sysconf(SC_PAGESIZE) != 4096 {
        fail(b"sysconf pagesize");
    }
    if sysconf(SC_VERSION) != 200809 {
        fail(b"sysconf version");
    }
    if sysconf(SC_NPROCESSORS_ONLN) < 1 {
        fail(b"sysconf ncpu");
    }
    if sysconf(SC_PHYS_PAGES) < 1 {
        fail(b"sysconf phys pages");
    }
    let open_max = sysconf(SC_OPEN_MAX);
    if open_max != 1024 {
        fail(b"sysconf open max");
    }
    write_all(1, b"abi-demo: sysconf ok\n");

    let mut rl = Rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if getrlimit(RLIMIT_NOFILE, &mut rl) != 0 {
        fail(b"getrlimit nofile");
    }
    if rl.rlim_cur != open_max as u64 || rl.rlim_max != open_max as u64 {
        fail(b"getrlimit nofile value");
    }
    if getrlimit(99, &mut rl) != -22 {
        fail(b"getrlimit bad resource");
    }
    // Tightening within the hard limit succeeds and is reported back.
    let lowered = Rlimit {
        rlim_cur: 64,
        rlim_max: open_max as u64,
    };
    if setrlimit(RLIMIT_NOFILE, &lowered) != 0 {
        fail(b"setrlimit lower");
    }
    if getrlimit(RLIMIT_NOFILE, &mut rl) != 0 || rl.rlim_cur != 64 {
        fail(b"setrlimit lower value");
    }
    // Raising the hard limit needs privilege this kernel does not model.
    let raised = Rlimit {
        rlim_cur: 64,
        rlim_max: open_max as u64 + 1,
    };
    if setrlimit(RLIMIT_NOFILE, &raised) != -1 {
        fail(b"setrlimit raise");
    }
    // A soft limit above the hard limit is invalid.
    let inverted = Rlimit {
        rlim_cur: 128,
        rlim_max: 64,
    };
    if setrlimit(RLIMIT_NOFILE, &inverted) != -22 {
        fail(b"setrlimit inverted");
    }
    write_all(1, b"abi-demo: limits ok\n");
}

fn mmap_syscall(
    addr: usize,
    len: usize,
    prot: usize,
    flags: usize,
    fd: isize,
    off: usize,
) -> isize {
    unsafe { raw_syscall6(NR::Mmap as usize, addr, len, prot, flags, fd as usize, off) as isize }
}

fn mprotect_syscall(addr: usize, len: usize, prot: usize) -> isize {
    unsafe { raw_syscall(NR::Mprotect as usize, addr, len, prot) as isize }
}

fn munmap_syscall(addr: usize, len: usize) -> isize {
    unsafe { raw_syscall(NR::Munmap as usize, addr, len, 0) as isize }
}

/// `mprotect(2)`: an anonymous mapping keeps its contents and backing frames
/// across permission changes, write access can be dropped and restored on a
/// sub-range, and malformed requests come back with the documented errno.
fn test_mprotect() {
    const PAGE: usize = 4096;
    let len = 4 * PAGE;
    const PROT_READ: usize = 1;
    const PROT_WRITE: usize = 2;
    const PROT_RW: usize = PROT_READ | PROT_WRITE;
    // mmap(NULL, len, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)
    let base = mmap_syscall(0, len, PROT_RW, 0x22, -1, 0);
    if base <= 0 || (base as usize) & (PAGE - 1) != 0 {
        fail(b"mprotect mmap");
    }
    let base = base as usize;
    let pattern = |i: usize| 0x5a5a_0000_0000_0000u64 | i as u64;
    // Fault every page in so mprotect has live leaves to rewrite.
    for i in 0..len / 8 {
        unsafe { (base as *mut u64).add(i).write_volatile(pattern(i)) };
    }
    // Drop write access on the middle two pages; contents must survive.
    if mprotect_syscall(base + PAGE, 2 * PAGE, PROT_READ) != 0 {
        fail(b"mprotect read-only");
    }
    for i in PAGE / 8..3 * PAGE / 8 {
        if unsafe { (base as *const u64).add(i).read_volatile() } != pattern(i) {
            fail(b"mprotect ro contents");
        }
    }
    // Restore write access and store again.
    if mprotect_syscall(base + PAGE, 2 * PAGE, PROT_RW) != 0 {
        fail(b"mprotect read-write");
    }
    let probe = (base + PAGE + 8) as *mut u64;
    unsafe { probe.write_volatile(0xdead_beef) };
    if unsafe { probe.read_volatile() } != 0xdead_beef {
        fail(b"mprotect rw store");
    }
    // A single-page sub-range can be narrowed on its own.
    if mprotect_syscall(base + 3 * PAGE, PAGE, PROT_READ) != 0 {
        fail(b"mprotect tail ro");
    }
    let untouched = 3 * PAGE / 8 + 2;
    if unsafe { (base as *const u64).add(untouched).read_volatile() } != pattern(untouched) {
        fail(b"mprotect tail contents");
    }
    if mprotect_syscall(base + 3 * PAGE, PAGE, PROT_RW) != 0 {
        fail(b"mprotect tail rw");
    }
    unsafe { (base as *mut u64).add(untouched).write_volatile(7) };
    // PROT_NONE retracts the leaves without losing the frames: it is
    // accepted, idempotent, and a later PROT_READ|PROT_WRITE restores the same
    // contents.
    if mprotect_syscall(base + PAGE, 2 * PAGE, 0) != 0 {
        fail(b"mprotect prot none");
    }
    if mprotect_syscall(base + PAGE, 2 * PAGE, 0) != 0 {
        fail(b"mprotect prot none again");
    }
    if mprotect_syscall(base + PAGE, 2 * PAGE, PROT_RW) != 0 {
        fail(b"mprotect prot none restore");
    }
    for i in PAGE / 8..3 * PAGE / 8 {
        let expected = if i == PAGE / 8 + 1 {
            0xdead_beef
        } else {
            pattern(i)
        };
        if unsafe { (base as *const u64).add(i).read_volatile() } != expected {
            fail(b"mprotect prot none contents");
        }
    }
    // An anonymous reservation made with PROT_NONE has no access until an
    // mprotect grants one; the granted pages fault in zeroed.
    let reserved = mmap_syscall(0, PAGE, 0, 0x22, -1, 0);
    if reserved <= 0 || (reserved as usize) & (PAGE - 1) != 0 {
        fail(b"mmap prot none");
    }
    let reserved = reserved as usize;
    if mprotect_syscall(reserved, PAGE, PROT_RW) != 0 {
        fail(b"mmap prot none mprotect");
    }
    let word = reserved as *mut u64;
    unsafe { word.write_volatile(0x1234) };
    if unsafe { word.read_volatile() } != 0x1234 {
        fail(b"mmap prot none contents");
    }
    if munmap_syscall(reserved, PAGE) != 0 {
        fail(b"mmap prot none munmap");
    }
    // Errors: unaligned address/length are EINVAL; a range no VMA covers is
    // ENOMEM.
    if mprotect_syscall(base + 1, PAGE, PROT_READ) != -22 {
        fail(b"mprotect unaligned addr einval");
    }
    if mprotect_syscall(base, PAGE + 1, PROT_READ) != -22 {
        fail(b"mprotect unaligned len einval");
    }
    // `mmap` hands out the lowest hole starting at one page, so the page
    // right past this mapping is free address space no VMA covers.
    if mprotect_syscall(base + len, PAGE, PROT_READ) != -12 {
        fail(b"mprotect unmapped enomem");
    }
    write_all(1, b"abi-demo: mprotect ok\n");
}

/// `munmap(2)`: dropping the middle of a mapping really removes those VMAs
/// (a later `mprotect` finds no mapping there), the neighbouring pages keep
/// their contents, the freed hole is handed out again by the next `mmap` as
/// fresh zeroed memory, and bad arguments come back as `EINVAL`.
fn test_munmap() {
    const PAGE: usize = 4096;
    let len = 4 * PAGE;
    const PROT_RW: usize = 3;
    let base = mmap_syscall(0, len, PROT_RW, 0x22, -1, 0);
    if base <= 0 || (base as usize) & (PAGE - 1) != 0 {
        fail(b"munmap mmap");
    }
    let base = base as usize;
    for i in 0..len / 8 {
        unsafe { (base as *mut u64).add(i).write_volatile(i as u64 + 1) };
    }
    if munmap_syscall(base + PAGE, 2 * PAGE) != 0 {
        fail(b"munmap middle");
    }
    // The hole has no VMA any more, so mprotect over it reports ENOMEM.
    if mprotect_syscall(base + PAGE, 2 * PAGE, 1) != -12 {
        fail(b"munmap hole enomem");
    }
    // The pages on either side survived with their contents.
    if mprotect_syscall(base, PAGE, 1) != 0 || mprotect_syscall(base, PAGE, PROT_RW) != 0 {
        fail(b"munmap neighbour mprotect");
    }
    let first = unsafe { (base as *const u64).read_volatile() };
    let last_index = 3 * PAGE / 8;
    let last = unsafe { (base as *const u64).add(last_index).read_volatile() };
    if first != 1 || last != last_index as u64 + 1 {
        fail(b"munmap neighbour contents");
    }
    // The lowest hole is reused by the next mmap, and its frames read zero.
    let again = mmap_syscall(0, 2 * PAGE, PROT_RW, 0x22, -1, 0);
    if again != (base + PAGE) as isize {
        fail(b"munmap hole reuse");
    }
    if unsafe { (again as *const u64).read_volatile() } != 0 {
        fail(b"munmap fresh zero");
    }
    if munmap_syscall(again as usize, 2 * PAGE) != 0 {
        fail(b"munmap reused");
    }
    // Errors: a zero length or an unaligned address/length is EINVAL.
    if munmap_syscall(base, 0) != -22 {
        fail(b"munmap zero einval");
    }
    if munmap_syscall(base + 1, PAGE) != -22 {
        fail(b"munmap unaligned addr einval");
    }
    if munmap_syscall(base, PAGE + 1) != -22 {
        fail(b"munmap unaligned len einval");
    }
    // The rest goes away too; unmapping an empty range is a no-op success.
    if munmap_syscall(base, len) != 0 || munmap_syscall(base, len) != 0 {
        fail(b"munmap rest");
    }
    write_all(1, b"abi-demo: munmap ok\n");
}

fn wait4_syscall(pid: isize, status: *mut i32, options: usize) -> isize {
    (unsafe {
        raw_syscall6(
            NR::Wait4 as usize,
            pid as usize,
            status as usize,
            options,
            0,
            0,
            0,
        )
    }) as isize
}

/// `SIGCHLD` notification: delivered once per child exit to a parent that
/// asked for it, and never to one that did not.
///
/// The default disposition of `SIGCHLD` is "ignore", so the kernel must not
/// queue anything for a parent with no handler — a stale pending bit would turn
/// an unrelated blocking `wait4` into `-EINTR`. Once a handler is installed, the
/// notification rides the same queue as `kill`, so it both interrupts a parked
/// `wait4` and wakes `sigsuspend` before the parent ever reaps.
fn test_sigchld() {
    let mut status: i32 = 0;

    // (1) Default disposition: the exit is silent.
    let quiet = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if quiet < 0 {
        fail(b"sigchld fork quiet child");
    }
    if quiet == 0 {
        exit(5);
    }
    if wait4_syscall(quiet, &mut status, 0) != quiet || status != 5 << 8 {
        fail(b"sigchld quiet reap");
    }

    // (2) With a handler the parent is notified. The notification is queued at
    // the zombie transition, which can happen either before this `wait4` starts
    // (handler already ran) or while it is parked (it comes back -EINTR), so
    // retry until the reap itself succeeds — exactly what a libc loop does.
    CHLD_HITS.store(0, Ordering::SeqCst);
    CHLD_SIGNO.store(0, Ordering::SeqCst);
    let act = SigAction {
        handler: chld_handler as *const () as usize,
        flags: 0,
        restorer: restorer(),
        mask: 0,
    };
    if sigaction_install(SIGCHLD, &act, None) != 0
        || sigprocmask_how(SIG_SETMASK, Some(0), None) != 0
    {
        fail(b"sigchld install handler");
    }
    let child = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if child < 0 {
        fail(b"sigchld fork child");
    }
    if child == 0 {
        exit(6);
    }
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    let mut waited = wait4_syscall(child, &mut status, 0);
    while waited == -EINTR {
        waited = wait4_syscall(child, &mut status, 0);
    }
    if waited != child {
        fail_code(b"sigchld reap pid", waited);
    }
    if status != 6 << 8 {
        fail_code(b"sigchld reap status", status as isize);
    }
    if !wait_for_hits(&CHLD_HITS, 1) {
        fail(b"sigchld not delivered");
    }
    if CHLD_HITS.load(Ordering::SeqCst) != 1 {
        fail_code(
            b"sigchld duplicate delivery",
            CHLD_HITS.load(Ordering::SeqCst) as isize,
        );
    }
    if CHLD_SIGNO.load(Ordering::SeqCst) != SIGCHLD as usize {
        fail_code(
            b"sigchld wrong signo",
            CHLD_SIGNO.load(Ordering::SeqCst) as isize,
        );
    }

    // (3) The notification wakes a parent parked in sigsuspend, before any
    // wait4 call: this is the "wait for any child" idiom.
    CHLD_HITS.store(0, Ordering::SeqCst);
    let parked = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if parked < 0 {
        fail(b"sigchld fork parked child");
    }
    if parked == 0 {
        sleep_ms(50);
        exit(8);
    }
    let r = sigsuspend(0);
    if r != -EINTR {
        fail_code(b"sigchld sigsuspend return", r);
    }
    if !wait_for_hits(&CHLD_HITS, 1) {
        fail(b"sigchld lost while parked");
    }
    if wait4_syscall(parked, &mut status, 0) != parked {
        fail(b"sigchld reap parked pid");
    }
    if status != 8 << 8 {
        fail_code(b"sigchld reap parked status", status as isize);
    }

    // (4) SIG_IGN means "do not tell me": no hit, no pending bit, no wake.
    CHLD_HITS.store(0, Ordering::SeqCst);
    let ign = SigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: restorer(),
        mask: 0,
    };
    if sigaction_install(SIGCHLD, &ign, None) != 0 {
        fail(b"sigchld install ign");
    }
    let ignored = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if ignored < 0 {
        fail(b"sigchld fork ignored child");
    }
    if ignored == 0 {
        exit(9);
    }
    if wait4_syscall(ignored, &mut status, 0) != ignored {
        fail(b"sigchld ignored reap pid");
    }
    if status != 9 << 8 {
        fail_code(b"sigchld ignored reap status", status as isize);
    }
    // Give a would-be notification every chance to arrive; none may. Same
    // syscall-per-iteration loop, bounded, so a notification that was queued by
    // mistake would be delivered here and counted.
    for _ in 0..10_000 {
        unsafe { raw_syscall(NR::GetPid as usize, 0, 0, 0) };
    }
    if CHLD_HITS.load(Ordering::SeqCst) != 0 {
        fail_code(
            b"sigchld ignored but delivered",
            CHLD_HITS.load(Ordering::SeqCst) as isize,
        );
    }

    // Leave no handler behind for the tests that follow.
    let dfl = SigAction {
        handler: 0,
        flags: 0,
        restorer: restorer(),
        mask: 0,
    };
    if sigaction_install(SIGCHLD, &dfl, None) != 0 {
        fail(b"sigchld restore default");
    }
    write_all(1, b"abi-demo: sigchld ok\n");
}

fn test_wait4() {
    let mut status: i32 = 0;
    // No children yet (or none matching): every selector reports ECHILD;
    // unknown option bits are rejected with EINVAL before any child scan.
    if wait4_syscall(-1, &mut status, 0) != -10
        || wait4_syscall(0, &mut status, 0) != -10
        || wait4_syscall(0x7fff_0000, &mut status, 0) != -10
        || wait4_syscall(-2, &mut status, 0) != -10
        || wait4_syscall(-1, &mut status, 0x10) != -22
    {
        fail(b"wait4 empty einval/echild");
    }

    // Specific child, normal exit: wait4(pid) reaps it and reports the code.
    let child = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if child < 0 {
        fail(b"wait4 fork exit child");
    }
    if child == 0 {
        exit(7);
    }
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    let waited = wait4_syscall(child, &mut status, 0);
    if waited != child || status != 7 << 8 {
        fail(b"wait4 specific exit status");
    }

    // Wildcard (-1) with WNOHANG reports 0 while the child is alive; after
    // SIGKILL the child is reaped with the signal number in the low 7 bits.
    let spiny = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if spiny < 0 {
        fail(b"wait4 fork signal child");
    }
    if spiny == 0 {
        // A syscall per iteration gives the kernel a U-mode return path on
        // which the pending SIGKILL is delivered.
        loop {
            unsafe { raw_syscall(NR::GetPid as usize, 0, 0, 0) };
        }
    }
    let mut status: i32 = 0;
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    if wait4_syscall(-1, &mut status, 1) != 0 {
        fail(b"wait4 wnohang alive");
    }
    if unsafe { raw_syscall(NR::Kill as usize, spiny as usize, 9, 0) } as isize != 0 {
        fail(b"wait4 kill sigkill");
    }
    let waited = wait4_syscall(-1, &mut status, 0);
    if waited != spiny || status != 9 {
        fail(b"wait4 signal status");
    }
    // Both children reaped: any wildcard wait is ECHILD again.
    if wait4_syscall(-1, &mut status, 0) != -10 {
        fail(b"wait4 all reaped echild");
    }
    write_all(1, b"abi-demo: wait4 ok\n");

    // Blocking wait4 sleeps on the process waiter queue and must be
    // interruptible: a caught SIGUSR1 wakes it with -EINTR, and a second
    // wait4 then blocks until the child exits normally.
    let parent_pid = getpid() as i32;
    USR1_HITS.store(0, Ordering::SeqCst);
    let act = SigAction {
        handler: usr1_handler as *const () as usize,
        flags: 0,
        restorer: restorer(),
        mask: 0,
    };
    if sigaction_install(SIGUSR1, &act, None) != 0
        || sigprocmask_how(SIG_SETMASK, Some(0), None) != 0
    {
        fail(b"wait4 install usr1");
    }
    let intr = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if intr < 0 {
        fail(b"wait4 fork eintr child");
    }
    if intr == 0 {
        sleep_ms(50);
        if kill_syscall(parent_pid, SIGUSR1) != 0 {
            exit(99);
        }
        sleep_ms(200);
        exit(0);
    }
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    let r = wait4_syscall(intr, &mut status, 0);
    if r != -EINTR || USR1_HITS.load(Ordering::SeqCst) != 1 {
        fail_code(b"wait4 eintr", r);
    }
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    let r = wait4_syscall(intr, &mut status, 0);
    if r != intr || status != 0 {
        fail_code(b"wait4 after eintr", r);
    }
    let dfl = SigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let _ = sigaction_install(SIGUSR1, &dfl, None);
    write_all(1, b"abi-demo: wait4 blocking ok\n");
}

fn pread_syscall(fd: usize, buf: *mut u8, len: usize, off: i64) -> isize {
    (unsafe {
        raw_syscall6(
            NR::Pread as usize,
            fd,
            buf as usize,
            len,
            off as usize,
            0,
            0,
        )
    }) as isize
}

fn pwrite_syscall(fd: usize, buf: *const u8, len: usize, off: i64) -> isize {
    (unsafe {
        raw_syscall6(
            NR::Pwrite as usize,
            fd,
            buf as usize,
            len,
            off as usize,
            0,
            0,
        )
    }) as isize
}

fn test_pread_pwrite() {
    const O_RDWR: usize = 2;
    const O_CREAT: usize = 512;
    const O_TRUNC: usize = 1024;
    const EBADF: isize = 9;
    const SEEK_CUR: usize = 1;
    let path = b"/abi_demo_pread\0";
    let fd = unsafe {
        raw_syscall6(
            NR::Open as usize,
            path.as_ptr() as usize,
            O_CREAT | O_RDWR | O_TRUNC,
            0o600,
            0,
            0,
            0,
        ) as isize
    };
    if fd < 0 {
        fail_code(b"pread open", fd);
    }
    let fd = fd as usize;
    let data = b"abcdef";
    if (unsafe { raw_syscall(NR::Write as usize, fd, data.as_ptr() as usize, data.len()) }) as isize
        != 6
    {
        fail(b"pread write");
    }
    let cur = (unsafe { raw_syscall(NR::Lseek as usize, fd, 0, SEEK_CUR) }) as isize;
    if cur != 6 {
        fail_code(b"pread write offset", cur);
    }
    let mut buf = [0u8; 8];
    let n = pread_syscall(fd, buf.as_mut_ptr(), 4, 2);
    if n != 4 || &buf[..4] != b"cdef" {
        fail_code(b"pread content", n);
    }
    let cur = (unsafe { raw_syscall(NR::Lseek as usize, fd, 0, SEEK_CUR) }) as isize;
    if cur != 6 {
        fail_code(b"pread moved offset", cur);
    }
    let n = pwrite_syscall(fd, b"XY".as_ptr(), 2, 3);
    if n != 2 {
        fail_code(b"pwrite len", n);
    }
    let cur = (unsafe { raw_syscall(NR::Lseek as usize, fd, 0, SEEK_CUR) }) as isize;
    if cur != 6 {
        fail_code(b"pwrite moved offset", cur);
    }
    let n = pread_syscall(fd, buf.as_mut_ptr(), 8, 0);
    if n != 6 || &buf[..6] != b"abcXYf" {
        fail_code(b"pwrite content", n);
    }
    if pread_syscall(fd, buf.as_mut_ptr(), 8, 6) != 0 {
        fail(b"pread eof");
    }
    if pread_syscall(fd, buf.as_mut_ptr(), 8, 4) != 2 || &buf[..2] != b"Yf" {
        fail(b"pread short tail");
    }
    if pread_syscall(fd, buf.as_mut_ptr(), 8, -1) != -EINVAL
        || pwrite_syscall(fd, b"Z".as_ptr(), 1, -1) != -EINVAL
    {
        fail(b"pread negative offset");
    }
    if pread_syscall(9999, buf.as_mut_ptr(), 1, 0) != -EBADF
        || pwrite_syscall(9999, b"Z".as_ptr(), 1, 0) != -EBADF
    {
        fail(b"pread bad fd");
    }
    if pread_syscall(fd, buf.as_mut_ptr(), 0, 0) != 0
        || pwrite_syscall(fd, b"Z".as_ptr(), 0, 0) != 0
    {
        fail(b"pread zero count");
    }
    let ro =
        unsafe { raw_syscall6(NR::Open as usize, path.as_ptr() as usize, 0, 0, 0, 0, 0) as isize };
    if ro < 0 {
        fail_code(b"pread open ro", ro);
    }
    let ro = ro as usize;
    if pwrite_syscall(ro, b"Z".as_ptr(), 1, 0) != -13 {
        fail(b"pwrite read-only");
    }
    // On LP64 `off_t`/`lseek` are 64-bit: a 4 GiB seek must round-trip
    // through the return register and the shared file offset instead of
    // being truncated to the low 32 bits.
    #[cfg(target_pointer_width = "64")]
    {
        const SEEK_SET: usize = 0;
        const LARGE: usize = 1usize << 32;
        let moved = unsafe { raw_syscall(NR::Lseek as usize, fd, LARGE, SEEK_SET) } as isize;
        if moved < 0 || moved as usize != LARGE {
            fail_code(b"lseek lp64 set", moved);
        }
        let cur = unsafe { raw_syscall(NR::Lseek as usize, fd, 0, SEEK_CUR) } as isize;
        if cur < 0 || cur as usize != LARGE {
            fail_code(b"lseek lp64 cur", cur);
        }
        let restored =
            unsafe { raw_syscall(NR::Lseek as usize, fd, data.len(), SEEK_SET) } as isize;
        if restored != data.len() as isize {
            fail_code(b"lseek lp64 restore", restored);
        }
    }
    unsafe {
        raw_syscall(NR::Close as usize, ro, 0, 0);
        raw_syscall(NR::Close as usize, fd, 0, 0);
        let unlinked = (raw_syscall(NR::Unlink as usize, path.as_ptr() as usize, 0, 0)) as isize;
        if unlinked != 0 {
            fail_code(b"pread unlink", unlinked);
        }
    }
    write_all(1, b"abi-demo: pread/pwrite ok\n");
}

fn pipe2_syscall(fds: &mut [i32; 2], flags: usize) -> isize {
    (unsafe { raw_syscall(NR::Pipe2 as usize, fds.as_mut_ptr() as usize, flags, 0) }) as isize
}

fn test_pipe() {
    const O_NONBLOCK: usize = 16384;
    const EBADF: isize = 9;
    const EFAULT: isize = 14;
    const ESPIPE: isize = 29;
    const EPIPE: isize = 32;

    let mut fds = [-1i32; 2];
    if pipe2_syscall(&mut fds, 0) != 0 || fds[0] < 3 || fds[1] < 3 || fds[0] == fds[1] {
        fail(b"pipe2 create");
    }
    let (read_fd, write_fd) = (fds[0] as usize, fds[1] as usize);
    // Only O_CLOEXEC / O_NONBLOCK are accepted; a null output pointer is EFAULT.
    if pipe2_syscall(&mut fds, 0x1) != -EINVAL {
        fail(b"pipe2 bad flags");
    }
    if (unsafe { raw_syscall(NR::Pipe2 as usize, 0, 0, 0) }) as isize != -EFAULT {
        fail(b"pipe2 null fds");
    }
    let msg = b"hello";
    if (unsafe {
        raw_syscall(
            NR::Write as usize,
            write_fd,
            msg.as_ptr() as usize,
            msg.len(),
        )
    }) as isize
        != 5
    {
        fail(b"pipe write");
    }
    let mut buf = [0u8; 8];
    if (unsafe { raw_syscall(NR::Read as usize, read_fd, buf.as_mut_ptr() as usize, 5) }) as isize
        != 5
        || &buf[..5] != msg
    {
        fail(b"pipe read");
    }
    // The wrong end for an operation is EBADF; pipes are not seekable.
    if (unsafe { raw_syscall(NR::Read as usize, write_fd, buf.as_mut_ptr() as usize, 1) }) as isize
        != -EBADF
    {
        fail(b"pipe read write-end");
    }
    if (unsafe { raw_syscall(NR::Write as usize, read_fd, b"x".as_ptr() as usize, 1) }) as isize
        != -EBADF
    {
        fail(b"pipe write read-end");
    }
    if (unsafe { raw_syscall(NR::Lseek as usize, read_fd, 0, 0) }) as isize != -ESPIPE {
        fail(b"pipe lseek");
    }
    // Closing the last write end makes a drained pipe report end of file.
    if (unsafe { raw_syscall(NR::Write as usize, write_fd, b"!".as_ptr() as usize, 1) }) as isize
        != 1
    {
        fail(b"pipe trailing write");
    }
    if (unsafe { raw_syscall(NR::Close as usize, write_fd, 0, 0) }) as isize != 0 {
        fail(b"pipe close write");
    }
    if (unsafe { raw_syscall(NR::Read as usize, read_fd, buf.as_mut_ptr() as usize, 8) }) as isize
        != 1
        || buf[0] != b'!'
    {
        fail(b"pipe trailing read");
    }
    if (unsafe { raw_syscall(NR::Read as usize, read_fd, buf.as_mut_ptr() as usize, 8) }) as isize
        != 0
    {
        fail(b"pipe eof");
    }
    if (unsafe { raw_syscall(NR::Close as usize, read_fd, 0, 0) }) as isize != 0 {
        fail(b"pipe close read");
    }

    // Non-blocking pipe: empty read is EAGAIN and a write with no readers is EPIPE.
    let mut nb = [-1i32; 2];
    if pipe2_syscall(&mut nb, O_NONBLOCK) != 0 {
        fail(b"pipe2 nonblock");
    }
    let (nb_read, nb_write) = (nb[0] as usize, nb[1] as usize);
    if (unsafe { raw_syscall(NR::Read as usize, nb_read, buf.as_mut_ptr() as usize, 1) }) as isize
        != -EAGAIN
    {
        fail(b"pipe nonblock eagain");
    }
    if (unsafe { raw_syscall(NR::Write as usize, nb_write, b"xy".as_ptr() as usize, 2) }) as isize
        != 2
    {
        fail(b"pipe nonblock write");
    }
    if (unsafe { raw_syscall(NR::Read as usize, nb_read, buf.as_mut_ptr() as usize, 8) }) as isize
        != 2
        || &buf[..2] != b"xy"
    {
        fail(b"pipe nonblock read");
    }
    if (unsafe { raw_syscall(NR::Close as usize, nb_read, 0, 0) }) as isize != 0 {
        fail(b"pipe nonblock close read");
    }
    if (unsafe { raw_syscall(NR::Write as usize, nb_write, b"z".as_ptr() as usize, 1) }) as isize
        != -EPIPE
    {
        fail(b"pipe epipe");
    }
    if (unsafe { raw_syscall(NR::Close as usize, nb_write, 0, 0) }) as isize != 0 {
        fail(b"pipe nonblock close write");
    }
    write_all(1, b"abi-demo: pipe ok\n");
}

fn readlink_syscall(path: &[u8], buf: &mut [u8]) -> isize {
    (unsafe {
        raw_syscall(
            NR::Readlink as usize,
            path.as_ptr() as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        )
    }) as isize
}

fn test_symlink() {
    const O_RDWR: usize = 2;
    const O_CREAT: usize = 512;
    const O_TRUNC: usize = 1024;
    const ENOENT: isize = 2;
    const EEXIST: isize = 17;
    const EINVAL: isize = 22;

    let target = b"/abi_demo_sym_target\0";
    let link = b"/abi_demo_sym_link\0";
    unsafe {
        raw_syscall(NR::Unlink as usize, target.as_ptr() as usize, 0, 0);
        raw_syscall(NR::Unlink as usize, link.as_ptr() as usize, 0, 0);
    }

    let created = (unsafe {
        raw_syscall(
            NR::Symlink as usize,
            target.as_ptr() as usize,
            link.as_ptr() as usize,
            0,
        )
    }) as isize;
    if created != 0 {
        fail_code(b"symlink create", created);
    }

    let mut buf = [0u8; 64];
    let n = readlink_syscall(link, &mut buf);
    let want = &target[..target.len() - 1];
    if n != want.len() as isize || &buf[..want.len()] != want {
        fail_code(b"symlink readlink", n);
    }
    let mut small = [0u8; 4];
    if readlink_syscall(link, &mut small) != 4 || &small != b"/abi" {
        fail(b"symlink truncation");
    }
    let again = (unsafe {
        raw_syscall(
            NR::Symlink as usize,
            target.as_ptr() as usize,
            link.as_ptr() as usize,
            0,
        )
    }) as isize;
    if again != -EEXIST {
        fail_code(b"symlink exists", again);
    }
    // A dangling link reports ENOENT until its target exists.
    let dangling = unsafe {
        raw_syscall6(
            NR::Open as usize,
            link.as_ptr() as usize,
            O_RDWR,
            0,
            0,
            0,
            0,
        ) as isize
    };
    if dangling != -ENOENT {
        fail_code(b"symlink dangling", dangling);
    }
    // Creating through the link creates the target, which is then visible by
    // its own name.
    let fd = unsafe {
        raw_syscall6(
            NR::Open as usize,
            link.as_ptr() as usize,
            O_CREAT | O_RDWR | O_TRUNC,
            0o600,
            0,
            0,
            0,
        ) as isize
    };
    if fd < 0 {
        fail_code(b"symlink follow open", fd);
    }
    let fd = fd as usize;
    if (unsafe { raw_syscall(NR::Write as usize, fd, b"sym".as_ptr() as usize, 3) }) as isize != 3 {
        fail(b"symlink write");
    }
    unsafe { raw_syscall(NR::Close as usize, fd, 0, 0) };
    let direct = unsafe {
        raw_syscall6(
            NR::Open as usize,
            target.as_ptr() as usize,
            O_RDWR,
            0,
            0,
            0,
            0,
        ) as isize
    };
    if direct < 0 {
        fail_code(b"symlink target open", direct);
    }
    let direct = direct as usize;
    let mut got = [0u8; 4];
    if (unsafe { raw_syscall(NR::Read as usize, direct, got.as_mut_ptr() as usize, 3) }) as isize
        != 3
        || &got[..3] != b"sym"
    {
        fail(b"symlink target content");
    }
    unsafe { raw_syscall(NR::Close as usize, direct, 0, 0) };
    if readlink_syscall(target, &mut buf) != -EINVAL {
        fail(b"readlink regular");
    }
    if readlink_syscall(link, &mut []) != -EINVAL {
        fail(b"readlink zero size");
    }
    if readlink_syscall(b"/abi_demo_missing\0", &mut buf) != -ENOENT {
        fail(b"readlink missing");
    }
    unsafe {
        if (raw_syscall(NR::Unlink as usize, link.as_ptr() as usize, 0, 0)) as isize != 0 {
            fail(b"symlink unlink link");
        }
        if (raw_syscall(NR::Unlink as usize, target.as_ptr() as usize, 0, 0)) as isize != 0 {
            fail(b"symlink unlink target");
        }
    }
    if readlink_syscall(link, &mut buf) != -ENOENT {
        fail(b"readlink after unlink");
    }
    write_all(1, b"abi-demo: symlink ok\n");
}

#[unsafe(no_mangle)]
unsafe extern "C" fn abi_demo_main() -> ! {
    let pid = getpid();
    if pid == 0 || pid > 0x7fff_ffff {
        fail(b"getpid");
    }
    test_timer_pending_and_handler(pid);
    test_altstack_and_layout(pid);
    test_sigtimedwait(pid);
    test_kill(pid);
    test_periodic_overrun();
    test_mqueue_staging();
    test_mprotect();
    test_munmap();
    test_pread_pwrite();
    test_pipe();
    test_symlink();
    test_wait4();
    test_sigchld();
    // Runs last: it lowers this process's descriptor limit for good.
    test_limits_and_sysconf();
    write_all(1, b"abi-demo: all ok\n");
    exit(0)
}
