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

#![no_main]
#![no_std]

#[cfg(all(not(loader_test_exec), not(linux_abi_payload)))]
use blueos_header::syscalls::NR::{ExitThread, GetPid, Wait4};
#[cfg(not(loader_test_exec))]
use blueos_scal::bk_syscall;
use core::ptr::{addr_of, addr_of_mut};

const INITIAL_VALUE: u32 = 0x1357_2468;
const WRITTEN_VALUE: u32 = 0x89ab_cdef;
#[used]
static mut INITIALIZED: u32 = INITIAL_VALUE;

#[used]
static mut ZEROED: u32 = 0;
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> u32 {
    unsafe {
        #[cfg(all(target_arch = "riscv64", not(loader_test_exec), not(linux_abi_payload)))]
        fork_smoke();

        let initialized = addr_of!(INITIALIZED).read_volatile();
        let zeroed = addr_of!(ZEROED).read_volatile();
        let result = if initialized != INITIAL_VALUE || zeroed != 0 {
            0
        } else {
            addr_of_mut!(ZEROED).write_volatile(WRITTEN_VALUE);
            initialized ^ addr_of!(ZEROED).read_volatile()
        };
        // Under `linux_abi` the payload also drives the descriptor path: a
        // clean image opens and closes a real file, so a status of "OK" proves
        // user-pointer reading, VFS lookup and fd allocation all worked. A
        // damaged image keeps its own status instead of masking the failure.
        #[cfg(all(target_arch = "riscv64", linux_abi_payload))]
        let result = if result == (INITIAL_VALUE ^ WRITTEN_VALUE) {
            openat_smoke()
        } else {
            0x4441_0000 // "DA" — initialized data did not survive the load
        };
        // Two link-time flavours of this fixture exit differently:
        //
        // * `boot_exec_app` is the first user process embedded in the kernel.
        //   The kernel forges its initial user context without a meaningful
        //   LR, so a plain `ret` would fault fetching at VA 0. Terminate
        //   through the kernel's syscall interface instead; the result rides
        //   in x0 for the kernel-side exit handler.
        // * `loader_test_app` is invoked by the loader integration test as an
        //   ordinary `extern "C" fn() -> u32` and its return value is asserted
        //   against EXPECTED_RESULT. The test thread is the kernel's own test
        //   runner, so it must not exit itself; return normally instead.
        #[cfg(loader_test_exec)]
        {
            result
        }
        #[cfg(not(loader_test_exec))]
        {
            exit_thread(result)
        }
    }
}

/// Fork + waitpid proof for the RV64 boot payload.
///
/// The child returns from `Fork` with `a0 = 0`, then exits with a distinct
/// status (0x464f52 = "FOR"). The parent observes a positive PID, blocks in
/// `Wait4` until the child commits zombie, then exits with its own status
/// (0x465041 = "FPA"). The checker asserts both lines arrived — which now
/// *requires* the parent's wait to wake on the child's zombie transition.
#[cfg(all(target_arch = "riscv64", not(loader_test_exec), not(linux_abi_payload)))]
fn fork_smoke() {
    use blueos_header::syscalls::NR::Fork;

    let pid = bk_syscall!(Fork) as isize;
    if pid < 0 {
        exit_thread(0x46_0000u32.wrapping_add((-pid) as u32));
    }
    if pid == 0 {
        // Child: announce we resumed with a0 = 0, then exit.
        let _ = bk_syscall!(GetPid);
        exit_thread(0x46_4f52); // "FOR"
    }
    // Parent: wait for the child to commit zombie, then reap.
    let mut status: u32 = 0;
    let waited = bk_syscall!(
        Wait4,
        pid as usize,
        core::ptr::addr_of_mut!(status) as usize,
        0usize,
        0usize
    ) as isize;
    if waited < 0 || waited != pid as isize {
        exit_thread(0x57_0000u32.wrapping_add(((-waited) as u32) & 0xFFFF));
    }
    exit_thread(0x46_5041); // "FPA"
}

/// `close(2)` on the RISC-V / asm-generic table.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
const CLOSE: usize = 57;

/// `openat`/`mmap`/`close` proof for the Linux ABI payload.
///
/// The `linux_abi` table routes Linux numbers only, so the BlueOS numbering is
/// not available here: `openat` (56), `mmap` (222) and `close` (57) are issued
/// directly.
///
/// A runner with a GPU gets the whole path: open `/dev/fb0`, map one page of
/// it, write a pixel and read it back — the first store faults, so a correct
/// status means the kernel mapped the device frame rather than allocating one.
/// A runner without a display answers `ENOENT` and the payload falls back to
/// opening `/proc/meminfo`, which every board with this table mounts.
///
/// The status travels out through the exit code the kernel prints:
/// `0x4f4b0000` ("OK", descriptor path only), `0x46420001` ("FB" + readback
/// matched), or a failure code carrying the errno that came back.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn openat_smoke() -> u32 {
    let placed = anon_place_smoke();
    if placed != 0 {
        return 0x504c_0000 | placed;
    }
    let typed = console_input_smoke();
    if typed != 0 {
        return 0x434f_0000 | typed;
    }

    let fb = openat(b"/dev/fb0\0");
    if fb >= 0 {
        return fb_mmap_smoke(fb);
    }
    // ENOENT (-2): this runner has no display, so exercise the descriptor path
    // on a file that is always there instead of failing.
    if fb != -2 {
        return 0x4f45_0000 | (fb as u32 & 0xff);
    }
    let fd = openat(b"/proc/meminfo\0");
    if fd < 0 {
        return 0x4f45_0000 | (fd as u32 & 0xff);
    }
    let closed = bk_syscall!(CLOSE, fd as usize) as isize;
    if closed != 0 {
        return 0x4345_0000 | (closed as u32 & 0xff);
    }
    0x4f4b_0000
}

/// `openat(2)` with `AT_FDCWD`, returning the descriptor or a negative errno.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn openat(path: &[u8]) -> isize {
    /// `openat(2)` on the RISC-V / asm-generic table.
    const OPENAT: usize = 56;
    /// Resolve a relative path against the working directory.
    const AT_FDCWD: isize = -100;

    bk_syscall!(OPENAT, AT_FDCWD, path.as_ptr(), 0usize, 0usize) as isize
}

/// Read one line typed at the console.
///
/// The test runner starts QEMU with `-nographic`, so the emulator's stdin *is*
/// the guest's serial line: the checker writes `hi\n` there as soon as this
/// process is spawned, and those bytes reach the UART exactly like a terminal
/// typing at it.
///
/// What that exercises is the whole console input path a shell needs: the UART
/// receive interrupt, the tty line discipline (canonical mode hands the reader a
/// whole line, terminator included) and the staged `read` that copies out of
/// the driver's buffer. A board without this console answers `ENOENT` and the
/// step is skipped, so only a runner with a serial line can fail it.
///
/// Returns 0 when the line arrived, or a step number for the exit code.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn console_input_smoke() -> u32 {
    /// `read(2)` on the RISC-V / asm-generic table.
    const READ: usize = 63;
    /// Long enough for `hi\n` with room to spare.
    const LINE: usize = 16;

    let fd = openat(b"/dev/ttyS0\0");
    if fd == -2 {
        // No console on this runner: nothing to type at.
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; LINE];
    let read = bk_syscall!(READ, fd as usize, line.as_mut_ptr() as usize, LINE) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if read < 0 {
        // Bits 8..16 carry the errno, so a red run names the failing step.
        return 2 | (((-read) as u32 & 0xff) << 8);
    }
    // Canonical mode returns the line with its terminator; anything shorter
    // means the discipline handed out a partial read.
    if read < 2 {
        return 3;
    }
    if line[0] != b'h' || line[1] != b'i' {
        return 4;
    }
    0
}

/// Map two anonymous pages without `MAP_FIXED` and store into both.
///
/// Two claims are under test. Placement: the kernel used to start every
/// mapping at `mmap_min`, so the second call collided with the first and came
/// back `EEXIST`; it now scans for a free hole, so the two addresses must
/// differ. And the store: a freshly placed page has no PTE yet, so a store is
/// a cause-15 page fault the kernel has to repair by allocating a zero frame.
///
/// Returns 0 when both pages took the value written to them, or the failing
/// step number for the exit code to carry out.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn anon_place_smoke() -> u32 {
    /// `mmap(2)` on the RISC-V / asm-generic table.
    const MMAP: usize = 222;
    const PROT_READ: usize = 1;
    const PROT_WRITE: usize = 2;
    const MAP_PRIVATE: usize = 2;
    const MAP_ANONYMOUS: usize = 0x20;
    /// No descriptor: `-1` in the syscall's own width.
    const NO_FD: usize = usize::MAX;

    let mut pages = [0usize; 2];
    for (step, slot) in pages.iter_mut().enumerate() {
        let at = bk_syscall!(
            MMAP,
            0usize,
            4096usize,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            NO_FD,
            0usize
        ) as isize;
        if at <= 0 {
            return 1 + step as u32;
        }
        *slot = at as usize;
    }
    if pages[0] == pages[1] {
        return 3;
    }
    for (step, page) in pages.iter().enumerate() {
        let word = *page as *mut u32;
        // SAFETY: each page is a writable mapping the kernel just placed, and
        // one word is inside it.
        unsafe { word.write_volatile(0x414e_0000 | step as u32) };
        // SAFETY: same page, just written.
        let read_back = unsafe { word.read_volatile() };
        if read_back != 0x414e_0000 | step as u32 {
            return 4 + step as u32;
        }
    }
    0
}

/// Map one framebuffer page and round-trip a pixel through it.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn fb_mmap_smoke(fd: isize) -> u32 {
    /// `mmap(2)` on the RISC-V / asm-generic table.
    const MMAP: usize = 222;
    const PROT_READ: usize = 1;
    const PROT_WRITE: usize = 2;
    const MAP_SHARED: usize = 1;
    const MAP_FIXED: usize = 0x10;
    /// Where the test maps the framebuffer: clear of the image and the stack.
    const AT: usize = 0x2000_0000;

    let mapped = bk_syscall!(
        MMAP,
        AT,
        4096usize,
        PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_FIXED,
        fd as usize,
        0usize
    ) as isize;
    if mapped != AT as isize {
        return 0x464d_0000 | (mapped as u32 & 0xff);
    }

    // No page table entry exists yet, so this store faults and the kernel has to
    // answer it with the device frame behind the mapping.
    let pixel = AT as *mut u32;
    // SAFETY: the kernel returned exactly this address for a mapped page, and
    // the mapping was requested writable.
    unsafe { pixel.write_volatile(0x00ff_00ff) };
    // SAFETY: same page, just written.
    let read_back = unsafe { pixel.read_volatile() };
    let _ = bk_syscall!(CLOSE, fd as usize);
    0x4642_0000 | (read_back == 0x00ff_00ff) as u32
}

/// Terminate the thread with the `NR::ExitThread` syscall, issued from EL0
/// through `blueos_scal`'s `bk_syscall!` (the `svc` lives in
/// `platform::syscall1`, the single sanctioned trap site).
///
/// Only built for `boot_exec_app`; the `loader_test_app` flavour must return
/// to the caller instead (see `_start`).
///
/// Under `linux_abi` the kernel routes Linux syscall numbers only
/// (`exit` = 93) and does not dispatch the BlueOS numbering, so the payload
/// issues the Linux number there. Both paths end the calling thread.
#[cfg(not(loader_test_exec))]
fn exit_thread(result: u32) -> ! {
    #[cfg(not(linux_abi_payload))]
    bk_syscall!(ExitThread, result as usize);
    #[cfg(linux_abi_payload)]
    bk_syscall!(93usize, result as usize);
    unreachable!("exit should not return");
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
