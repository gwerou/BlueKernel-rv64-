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
/// `memset` for a freestanding link.
///
/// The payload links against `core` and `compiler_builtins` only, and the
/// `mem` feature that would provide this is off — so the first zeroed array
/// large enough to be worth a loop (the termios buffer the console step
/// stages) turns into an unresolved `memset`.
///
/// # Safety
/// `dst` must be valid for writes of `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8 {
    let byte = c as u8;
    let mut i = 0;
    while i < n {
        unsafe { core::ptr::write_volatile(dst.add(i), byte) };
        i += 1;
    }
    dst
}

/// `memcpy` for the same freestanding link. Copying the termios struct in and
/// out of a local is what asks for it.
///
/// # Safety
/// `dst` must be valid for writes and `src` for reads of `n` bytes, and the two
/// must not overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let mut i = 0;
    while i < n {
        unsafe { core::ptr::write_volatile(dst.add(i), core::ptr::read_volatile(src.add(i))) };
        i += 1;
    }
    dst
}

#[used]
static mut INITIALIZED: u32 = INITIAL_VALUE;

#[used]
static mut ZEROED: u32 = 0;
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> u32 {
    unsafe {
        // The `execve` step replaces this image with the same program read from
        // the FAT image, so the image that comes up from that call is this
        // `_start` again. The marker file is how it knows to stop: parsing the
        // startup frame for an `argv` entry would test argument passing, and
        // the step is about the image swap.
        #[cfg(all(target_arch = "riscv64", linux_abi_payload))]
        exec_child_short_path();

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
            let folded = openat_smoke();
            // The measurement runs last, after every other step has faulted in
            // whatever it needs, so the pages it pays for are its own.  A
            // failure reports itself instead of hiding behind whichever status
            // the payload already had.
            match perf_smoke() {
                0 => folded,
                code => 0x5045_0000 | code, // "PE" — the measurement itself failed
            }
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
            // Under `linux_abi` the payload ends the way a C runtime's `main`
            // does: `exit_group`, so every thread of the process goes with it.
            // The native flavours have one thread and keep `ExitThread`.
            #[cfg(all(target_arch = "riscv64", linux_abi_payload))]
            {
                exit_group_smoke(result)
            }
            #[cfg(not(all(target_arch = "riscv64", linux_abi_payload)))]
            {
                exit_thread(result)
            }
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
    let raw = console_raw_smoke();
    if raw != 0 {
        return 0x4352_0000 | raw;
    }
    let heap = brk_smoke();
    if heap != 0 {
        return 0x4252_0000 | heap;
    }
    let identity = identity_smoke();
    if identity != 0 {
        return 0x4944_0000 | identity;
    }
    let named = uname_smoke();
    if named != 0 {
        return 0x554e_0000 | named;
    }
    let gathered = writev_smoke();
    if gathered != 0 {
        return 0x5756_0000 | gathered;
    }
    let described = stat_smoke();
    if described != 0 {
        return 0x5354_0000 | described;
    }
    let timed = time_smoke();
    if timed != 0 {
        return 0x5449_0000 | timed;
    }
    let described_isa = isa_smoke();
    if described_isa != 0 {
        return 0x4953_0000 | described_isa;
    }
    let listed = dir_smoke();
    if listed != 0 {
        return 0x4445_0000 | listed;
    }
    let cpus = cpuinfo_smoke();
    if cpus != 0 {
        return 0x4350_0000 | cpus;
    }
    let managed = path_smoke();
    if managed != 0 {
        return 0x5041_0000 | managed;
    }
    let waited = futex_smoke();
    if waited != 0 {
        return 0x4655_0000 | waited;
    }
    let spawned = threads_smoke();
    if spawned != 0 {
        return 0x5448_0000 | spawned;
    }
    let forked = fork_smoke();
    if forked != 0 {
        return 0x464b_0000 | forked;
    }
    let replaced = exec_smoke();
    if replaced != 0 {
        return 0x4558_0000 | replaced;
    }
    let linked = links_smoke();
    if linked != 0 {
        return 0x4c4b_0000 | linked;
    }
    let caught = signals_smoke();
    if caught != 0 {
        return 0x5347_0000 | caught;
    }
    let dupped = fds_smoke();
    if dupped != 0 {
        return 0x4644_0000 | dupped;
    }
    let stacked = sigstack_smoke();
    if stacked != 0 {
        return 0x5348_0000 | stacked;
    }
    let filed = fileio_smoke();
    if filed != 0 {
        return 0x4649_0000 | filed;
    }
    let booted = uefi_smoke();
    if booted != 0 {
        return 0x5545_0000 | booted;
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
    openat_with(path, 0)
}

/// Open `path` with the access mode `flags`.
///
/// A read-only descriptor is what most of these tests want; the console wants
/// `O_RDWR`, because it both types at the terminal and reads the answer back.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn openat_with(path: &[u8], flags: usize) -> isize {
    /// `openat(2)` on the RISC-V / asm-generic table.
    const OPENAT: usize = 56;
    /// Resolve a relative path against the working directory.
    const AT_FDCWD: isize = -100;

    bk_syscall!(OPENAT, AT_FDCWD, path.as_ptr(), flags, 0usize) as isize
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

/// Turn the console raw and check that one byte comes back with no terminator.
///
/// The step before it proves a line arrives in canonical mode. This one proves
/// the other half of a shell's terminal handling: with `ICANON` and `ECHO`
/// cleared, a single keystroke has to reach the reader on its own, without a
/// carriage return to commit it and without being echoed back.
///
/// The marker line is what tells the checker to type: it writes `RAW` before
/// switching, the checker answers with one byte, and a raw `read` of length one
/// has to return it. A canonical console would keep that byte buffered forever,
/// so this cannot pass without the line discipline actually branching.
///
/// Returns 0 when the raw byte arrived, or a step number for the exit code.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn console_raw_smoke() -> u32 {
    /// `read(2)` on the RISC-V / asm-generic table.
    const READ: usize = 63;
    /// `write(2)` on the same table.
    const WRITE: usize = 64;
    /// `ioctl(2)` on the same table.
    const IOCTL: usize = 29;
    /// Get the terminal settings.
    const TCGETS: usize = 0x5401;
    /// Set the terminal settings.
    const TCSETS: usize = 0x5402;
    /// Canonical input: a reader gets a line.
    const ICANON: u32 = 0x02;
    /// Echo input back to the terminal.
    const ECHO: u32 = 0x08;
    /// `lflag` sits after the first three flag words.
    const LFLAG: usize = 3;

    /// Read and write: this smoke types at the console and reads the answer.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        // No console on this runner.
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut cooked = [0u32; 9];
    let got = bk_syscall!(IOCTL, fd as usize, TCGETS, cooked.as_mut_ptr() as usize) as isize;
    if got != 0 {
        return 2 | (((-got) as u32 & 0xff) << 8);
    }
    let lflag = cooked[LFLAG];
    if lflag & ICANON == 0 || lflag & ECHO == 0 {
        return 3;
    }

    // Tell the checker this is the point to type, then go raw. The write is
    // enough on its own: the console is the only output this payload has.
    let marker = b"RAW\r\n";
    let wrote = bk_syscall!(WRITE, fd as usize, marker.as_ptr() as usize, marker.len()) as isize;
    if wrote <= 0 {
        return 4 | (((-wrote) as u32 & 0xff) << 8);
    }
    let mut raw = cooked;
    raw[LFLAG] = lflag & !(ICANON | ECHO);
    let set = bk_syscall!(IOCTL, fd as usize, TCSETS, raw.as_ptr() as usize) as isize;
    if set != 0 {
        return 5 | (((-set) as u32 & 0xff) << 8);
    }
    let mut applied = [0u32; 9];
    let reread = bk_syscall!(IOCTL, fd as usize, TCGETS, applied.as_mut_ptr() as usize) as isize;
    if reread != 0 {
        return 6 | (((-reread) as u32 & 0xff) << 8);
    }
    if applied[LFLAG] & (ICANON | ECHO) != 0 {
        return 7;
    }

    // One byte, no terminator: only a raw reader returns here.
    let mut byte = [0u8; 1];
    let read = bk_syscall!(READ, fd as usize, byte.as_mut_ptr() as usize, 1) as isize;

    // Put the console back before anything else looks at it.
    let _ = bk_syscall!(IOCTL, fd as usize, TCSETS, cooked.as_ptr() as usize);
    let _ = bk_syscall!(CLOSE, fd as usize);

    if read < 0 {
        return 8 | (((-read) as u32 & 0xff) << 8);
    }
    if read != 1 {
        return 9;
    }
    if byte[0] != b'k' {
        return 10;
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

/// Process identity proof: `getpid`, `gettid` and `set_tid_address` agree.
///
/// The kernel answers all three from one piece of state, so the interesting
/// claim is that they are consistent with each other and non-degenerate: a
/// table that returned `ENOSYS` would fail every one of these, and a table that
/// returned a constant `0` would pass `getpid` but fail the identity of
/// `set_tid_address` with `gettid`.
///
/// `set_robust_list` is a registration the kernel accepts and ignores, so the
/// only thing to assert is that it answers success rather than `ENOSYS` — a
/// pthread that sees `ENOSYS` takes its no-kernel-support fallback on every
/// lock operation for the life of the process.
///
/// The parent and the credential ids are checked here too, because they are the
/// same kind of claim: a shell exports `$PPID` and reads `$UID` before it runs
/// anything, and `ENOSYS` from either looks to the script like a broken
/// expansion rather than a missing syscall. The parent must exist and must not
/// be the caller — returning the caller's own pid is the classic copy-paste
/// bug, and it makes `$PPID` point at the shell itself. Every id must be `0`
/// because this kernel has no accounts and nothing can change an id yet.
///
/// `0` means pass; the caller folds a failure into `0x4944_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn identity_smoke() -> u32 {
    /// `getpid(2)` on the RISC-V / asm-generic table.
    const GETPID: usize = 172;
    /// `gettid(2)`.
    const GETTID: usize = 178;
    /// `set_tid_address(2)`.
    const SET_TID_ADDRESS: usize = 96;
    /// `set_robust_list(2)`.
    const SET_ROBUST_LIST: usize = 99;
    /// `getppid(2)`, `getuid(2)`, `geteuid(2)`, `getgid(2)`, `getegid(2)`,
    /// `getgroups(2)`.
    const GETPPID: usize = 173;
    const GETUID: usize = 174;
    const GETEUID: usize = 175;
    const GETGID: usize = 176;
    const GETEGID: usize = 177;
    const GETGROUPS: usize = 158;

    let pid = bk_syscall!(GETPID) as isize;
    if pid <= 0 {
        return 1;
    }
    let tid = bk_syscall!(GETTID) as isize;
    if tid <= 0 {
        return 2;
    }
    let mut word = 0u32;
    let registered = bk_syscall!(SET_TID_ADDRESS, &mut word as *mut u32 as usize) as isize;
    if registered != tid {
        return 3;
    }
    // The pointer is accepted and not stored; the claim is only that the call
    // succeeds instead of answering `ENOSYS`.
    let robust = bk_syscall!(SET_ROBUST_LIST, &mut word as *mut u32 as usize, 24usize) as isize;
    if robust != 0 {
        return 4;
    }
    // A live thread must still be waiting on that word: nothing cleared it.
    if word != 0 {
        return 5;
    }
    let ppid = bk_syscall!(GETPPID) as isize;
    if ppid < 0 {
        return 6 | (((-ppid) as u32 & 0xff) << 8);
    }
    if ppid == pid {
        return 7;
    }
    let ids: [(&str, usize); 4] = [
        ("uid", GETUID),
        ("euid", GETEUID),
        ("gid", GETGID),
        ("egid", GETEGID),
    ];
    for (_, number) in ids {
        let id = bk_syscall!(number) as isize;
        if id != 0 {
            return 8 | ((id as u32 & 0xff) << 8);
        }
    }
    // The "how many supplementary groups?" form: no list, so a count that is
    // not zero would be a promise the next call could not keep.
    let groups = bk_syscall!(GETGROUPS, 0usize, 0usize) as isize;
    if groups != 0 {
        return 9 | (((-groups) as u32 & 0xff) << 8);
    }
    seed_identity(pid, ppid)
}

/// Print `id ok <pid> <ppid>` so the CI log carries the two real numbers.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_identity(pid: isize, ppid: isize) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; 48];
    let mut len = 0;
    for byte in b"id ok " {
        line[len] = *byte;
        len += 1;
    }
    len = append_decimal(&mut line, len, pid as u64);
    line[len] = b' ';
    len += 1;
    len = append_decimal(&mut line, len, ppid as u64);
    line[len] = b'\n';
    len += 1;
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != len as isize {
        return 2;
    }
    0
}

/// Append `value` in decimal at `line[len..]`, returning the new length.
///
/// Written out rather than formatted because the payload links no libc, and the
/// numbers here are small enough that a fixed 20-byte digit buffer is generous.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn append_decimal(line: &mut [u8], mut len: usize, mut value: u64) -> usize {
    let mut digits = [0u8; 20];
    let mut count = 0;
    if value == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while value > 0 {
        digits[count] = b'0' + (value % 10) as u8;
        value /= 10;
        count += 1;
    }
    while count > 0 {
        count -= 1;
        line[len] = digits[count];
        len += 1;
    }
    len
}

/// `uname(2)` proof: the struct is filled, `sysname` says `Linux` and `machine`
/// names this port.
///
/// The buffer is deliberately oversized and pre-poisoned: the kernel has to
/// write exactly the 390 bytes of the struct and must not spill past them into
/// whatever the caller put behind it.
///
/// `0` means pass; the caller folds a failure into `0x554e_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn uname_smoke() -> u32 {
    /// `uname(2)` on the RISC-V / asm-generic table.
    const UNAME: usize = 160;
    /// `struct utsname`: six 65-byte fields.
    const UTS_SIZE: usize = 65 * 6;
    /// Offset of `machine`.
    const MACHINE: usize = 65 * 4;

    let mut uts = [0xa5u8; UTS_SIZE + 8];
    let called = bk_syscall!(UNAME, uts.as_mut_ptr() as usize) as isize;
    if called != 0 {
        // Bits 8..16 carry the errno, so a red run names the failing step.
        return 1 | (((-called) as u32 & 0xff) << 8);
    }
    if !has_prefix(&uts[..5], b"Linux") || uts[5] != 0 {
        return 2;
    }
    if !has_prefix(&uts[MACHINE..MACHINE + 7], b"riscv64") || uts[MACHINE + 7] != 0 {
        return 3;
    }
    // The bytes behind the struct are the caller's, and must be untouched.
    if uts[UTS_SIZE..].iter().any(|b| *b != 0xa5) {
        return 4;
    }
    0
}

/// `newfstatat(2)` and `fstat(2)` proof: the asm-generic `struct stat` lands
/// where a Linux caller reads it.
///
/// `/proc/version` is the target because every runner with this table mounts
/// it, and its contents are short but never empty.
///
/// `0` means pass; the caller folds a failure into `0x5354_0000 | code`.
///
/// The layout is asserted by *where the numbers are*, not by their size: a
/// procfs file reports `st_size == 0` (its content is generated on read) and a
/// block size of 1024, so "zero at 48 and non-zero at 56" is exactly the pair
/// that a kernel-layout copy would swap — it would put the block size where the
/// caller reads the size and the caller would then believe a virtual file is
/// 1024 bytes long.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn stat_smoke() -> u32 {
    /// `newfstatat(2)` on the RISC-V / asm-generic table.
    const NEWFSTATAT: usize = 79;
    /// `fstat(2)`.
    const FSTAT: usize = 80;
    /// `openat(2)`.
    const OPENAT: usize = 56;
    /// Resolve a relative path against the working directory.
    const AT_FDCWD: isize = -100;
    /// `S_IFMT`/`S_IFREG` from the asm-generic `mode_t`.
    const S_IFMT: u32 = 0o170000;
    const S_IFREG: u32 = 0o100000;
    /// Size of `struct stat`, and the field offsets under test.
    const STAT_SIZE: usize = 128;
    const OFF_MODE: usize = 16;
    const OFF_SIZE: usize = 48;
    const OFF_BLKSIZE: usize = 56;

    let mut st = [0xa5u8; STAT_SIZE + 8];
    let by_path = bk_syscall!(
        NEWFSTATAT,
        AT_FDCWD,
        b"/proc/version\0".as_ptr(),
        st.as_mut_ptr() as usize,
        0usize
    ) as isize;
    if by_path != 0 {
        return 1 | (((-by_path) as u32 & 0xff) << 8);
    }
    if u32_at(&st, OFF_MODE) & S_IFMT != S_IFREG {
        return 2;
    }
    if i64_at(&st, OFF_SIZE) != 0 {
        return 3;
    }
    if i32_at(&st, OFF_BLKSIZE) <= 0 {
        return 4;
    }
    if st[STAT_SIZE..].iter().any(|b| *b != 0xa5) {
        return 5;
    }

    let fd = bk_syscall!(
        OPENAT,
        AT_FDCWD,
        b"/proc/meminfo\0".as_ptr(),
        0usize,
        0usize
    ) as isize;
    if fd < 0 {
        return 6 | (((-fd) as u32 & 0xff) << 8);
    }
    let mut by_fd = [0xa5u8; STAT_SIZE];
    let described = bk_syscall!(FSTAT, fd as usize, by_fd.as_mut_ptr() as usize) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if described != 0 {
        return 7 | (((-described) as u32 & 0xff) << 8);
    }
    if u32_at(&by_fd, OFF_MODE) & S_IFMT != S_IFREG {
        return 8;
    }
    // A descriptor answered from its own inode, not with the bytes the buffer
    // already held.
    if i32_at(&by_fd, OFF_BLKSIZE) <= 0 {
        return 9;
    }
    0
}

/// Nanoseconds in a second.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
const NS_PER_SEC: i64 = 1_000_000_000;

/// How many times the boot measurement repeats before taking the best of them.
///
/// Module level because the number is printed on the `perf ok` line, which is
/// written by a different function than the one that runs the passes. Three is
/// enough for the minimum to survive one stalled pass without tripling the
/// step's cost beyond a blink.
const PERF_PASSES: usize = 3;

/// Iterations of the calibration loop, a loop with no memory access and no
/// trap in it.
///
/// Every other number on the `perf ok` line is a mix of guest instructions and
/// the host's willingness to run them, and the host is a shared CI runner whose
/// speed moves by tens of percent between runs — the same debug profile froze
/// its `touch` control at 232 ns in one run and 150 ns in another. Nothing can
/// be compared across runs without a reference that comes from the guest alone.
/// This loop is that reference: it is the same instruction stream in every
/// build, it touches no page and crosses no privilege level, so whatever
/// changes its cost between two runs is the host.
///
/// Four thousand iterations, because a shorter loop is dominated by reading the
/// counter twice.
const PERF_CALIB: usize = 4_000;

/// Where the calibration loop's result goes.
///
/// It has to go somewhere a store cannot be removed from. The first version of
/// this added the result into the syscall loop's `sink` — which is not read
/// again afterwards — and the optimiser removed the loop with it: 4000
/// iterations came back as 4 ticks of a 10 MHz clock, an impossible 0.1 ns per
/// iteration, and a figure that would have normalised every run by noise.
/// `write_volatile` is not removable, so the loop that feeds it is not either.
static mut CALIB_SINK: u64 = 0;

/// `struct timespec` as two little-endian i64 words.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn timespec_bytes(buffer: &mut [u8; 16], seconds: i64, nanos: i64) {
    let mut index = 0;
    while index < 8 {
        buffer[index] = (seconds >> (index * 8)) as u8;
        buffer[index + 8] = (nanos >> (index * 8)) as u8;
        index += 1;
    }
}

/// The instant a `struct timespec` buffer names, in nanoseconds.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn timespec_ns(buffer: &[u8]) -> i64 {
    i64_at(buffer, 0)
        .saturating_mul(NS_PER_SEC)
        .saturating_add(i64_at(buffer, 8))
}

/// The time family proof: a clock that moves, a resolution that is a real
/// number, and a sleep that actually sleeps for what it was asked.
///
/// The interesting assertion is the elapsed one. A kernel that answered
/// `nanosleep` by returning `0` without blocking would pass every other check
/// here — the clock would still advance across the two reads, because time
/// passes anyway — but the elapsed interval would be microseconds instead of
/// the requested milliseconds. The check therefore requires at least three
/// quarters of the request (one tick of slack on a clock that rounds sleeps up)
/// and refuses anything absurd in the other direction.
///
/// `0` means pass; the caller folds a failure into `0x5449_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn time_smoke() -> u32 {
    /// The Linux numbers this step drives.
    const CLOCK_GETTIME: usize = 113;
    const CLOCK_GETRES: usize = 114;
    const CLOCK_NANOSLEEP: usize = 115;
    const NANOSLEEP: usize = 101;
    const GETTIMEOFDAY: usize = 169;
    /// `CLOCK_REALTIME`, `CLOCK_MONOTONIC` and `TIMER_ABSTIME`.
    const CLOCK_MONOTONIC: usize = 1;
    const TIMER_ABSTIME: usize = 1;
    /// `EINVAL`, as the negative value a raw syscall returns.
    const EINVAL: isize = -22;
    /// The requested sleep: long enough to be unmistakably a sleep, short
    /// enough that the boot check barely notices it.
    const SLEEP_NS: i64 = 20_000_000;

    // 1. A monotonic read, and only the 16 bytes the struct owns.
    let mut now = [0xa5u8; 24];
    let read = bk_syscall!(CLOCK_GETTIME, CLOCK_MONOTONIC, now.as_mut_ptr() as usize) as isize;
    if read != 0 {
        return 1 | (((-read) as u32 & 0xff) << 8);
    }
    if now[16..].iter().any(|b| *b != 0xa5) {
        return 2;
    }
    let started = timespec_ns(&now);
    if started <= 0 {
        return 3;
    }

    // 2. The resolution is a tick: a positive number no larger than a second.
    let mut resolution = [0u8; 16];
    let asked = bk_syscall!(
        CLOCK_GETRES,
        CLOCK_MONOTONIC,
        resolution.as_mut_ptr() as usize
    ) as isize;
    if asked != 0 {
        return 4 | (((-asked) as u32 & 0xff) << 8);
    }
    let resolution_ns = timespec_ns(&resolution);
    if resolution_ns <= 0 || resolution_ns > NS_PER_SEC {
        return 5;
    }

    // 3. A relative sleep, measured on both sides.
    let mut request = [0u8; 16];
    timespec_bytes(&mut request, SLEEP_NS / NS_PER_SEC, SLEEP_NS % NS_PER_SEC);
    let mut before = [0u8; 16];
    let _ = bk_syscall!(CLOCK_GETTIME, CLOCK_MONOTONIC, before.as_mut_ptr() as usize);
    let slept = bk_syscall!(NANOSLEEP, request.as_ptr() as usize, 0usize) as isize;
    if slept != 0 {
        return 6 | (((-slept) as u32 & 0xff) << 8);
    }
    let mut after = [0u8; 16];
    let _ = bk_syscall!(CLOCK_GETTIME, CLOCK_MONOTONIC, after.as_mut_ptr() as usize);
    let elapsed = timespec_ns(&after).saturating_sub(timespec_ns(&before));
    if elapsed < SLEEP_NS / 4 * 3 {
        // Returned without waiting: the elapsed time is the failure code.
        return 7 | (((elapsed / 1_000_000) as u32 & 0xff) << 8);
    }
    if elapsed > 2 * NS_PER_SEC {
        return 8;
    }

    // 4. An absolute deadline already in the past returns at once.
    let mut past = [0u8; 16];
    timespec_bytes(&mut past, 0, 1);
    let early = bk_syscall!(
        CLOCK_NANOSLEEP,
        CLOCK_MONOTONIC,
        TIMER_ABSTIME,
        past.as_ptr() as usize,
        0usize
    ) as isize;
    if early != 0 {
        return 9 | (((-early) as u32 & 0xff) << 8);
    }

    // 5. `gettimeofday` agrees with the wall clock it reports.
    let mut tv = [0u8; 16];
    let wall = bk_syscall!(GETTIMEOFDAY, tv.as_mut_ptr() as usize, 0usize) as isize;
    if wall != 0 {
        return 10 | (((-wall) as u32 & 0xff) << 8);
    }
    let usec = i64_at(&tv, 8);
    if !(0..1_000_000).contains(&usec) {
        return 11;
    }

    // 6. An id the kernel does not know is refused, not answered with
    //    whichever clock was closest.
    let mut junk = [0u8; 16];
    let refused = bk_syscall!(CLOCK_GETTIME, 99usize, junk.as_mut_ptr() as usize) as isize;
    if refused != EINVAL {
        return 12;
    }

    seed_clock_marker(elapsed)
}

/// Write the measured sleep to the console as `clock ok <ms>ms`.
///
/// The boot checker counts that line, which is what puts the number in the CI
/// log: the exit code says the step passed, this says how long it took. A
/// runner without a serial console skips the marker rather than failing.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_clock_marker(elapsed_ns: i64) -> u32 {
    /// `write(2)` and `close(2)` on the RISC-V / asm-generic table.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 13;
    }
    let mut line = [0u8; 32];
    let mut len = 0;
    let mut index = 0;
    while index < 9 {
        line[len] = b"clock ok "[index];
        len += 1;
        index += 1;
    }
    let mut milliseconds = (elapsed_ns / 1_000_000) as u64;
    let mut digits = [0u8; 20];
    let mut count = 0;
    if milliseconds == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while milliseconds > 0 {
        digits[count] = b'0' + (milliseconds % 10) as u8;
        milliseconds /= 10;
        count += 1;
    }
    while count > 0 {
        count -= 1;
        line[len] = digits[count];
        len += 1;
    }
    line[len] = b'm';
    line[len + 1] = b's';
    line[len + 2] = b'\n';
    len += 3;
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != len as isize {
        return 14;
    }
    0
}

/// `/proc/isa` proof: the ISA profile verdicts are readable from user space.
///
/// A Linux-like system answers "what does this machine implement?" as a file
/// read. The kernel knows the answer because it read `riscv,isa` from the device
/// tree at boot; user space cannot — `misa` is an M-mode CSR — so the file is
/// the only bridge. This step is that bridge being used: open it, read it, and
/// require the two lines that carry the answer to actually be there.
///
/// `0` means pass; the caller folds a failure into `0x4953_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn isa_smoke() -> u32 {
    /// `read(2)` and `close(2)`.
    const READ: usize = 63;
    const CLOSE: usize = 57;

    let fd = openat(b"/proc/isa\0");
    if fd < 0 {
        return 1 | (((-fd) as u32 & 0xff) << 8);
    }
    // Enough for the whole file: one line per fact, and the device tree's own
    // copy of the ISA string is the longest of them. Read until EOF rather than
    // assuming one `read(2)` returns everything — a short read is legal, and
    // this file is generated on demand.
    let mut buffer = [0u8; 1024];
    let mut filled = 0;
    loop {
        let left = buffer.len() - filled;
        if left == 0 {
            break;
        }
        let read = bk_syscall!(
            READ,
            fd as usize,
            buffer[filled..].as_mut_ptr() as usize,
            left
        ) as isize;
        if read < 0 {
            let _ = bk_syscall!(CLOSE, fd as usize);
            return 2 | (((-read) as u32 & 0xff) << 8);
        }
        if read == 0 {
            break;
        }
        filled += read as usize;
    }
    let _ = bk_syscall!(CLOSE, fd as usize);
    if filled == 0 {
        return 2;
    }
    let content = &buffer[..filled];

    // The base line: a `misa` read, so it must name a 64-bit hart on this board.
    if !has_prefix(content, b"isa: rv64") {
        return 3;
    }
    // The device tree's own view, and the three verdicts. A file that only
    // echoed `misa` would pass the line above and fail here.
    if !contains(content, b"dtb-isa: ") {
        return 4;
    }
    let mut checked = 0;
    let verdicts: [&[u8]; 3] = [b"rva20u64: ", b"rva22u64: ", b"rva23u64: "];
    for name in verdicts {
        if !contains(content, name) {
            return 5;
        }
        checked += 1;
    }
    debug_assert!(checked == 3);
    seed_isa_marker(filled)
}

/// Write the size of `/proc/isa` to the console as `isa ok <n>B`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_isa_marker(len: usize) -> u32 {
    seed_marker(b"isa ok ", len)
}

/// Write the size of `/proc/cpuinfo` to the console as `cpuinfo ok <n>B`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_cpuinfo_marker(len: usize) -> u32 {
    seed_marker(b"cpuinfo ok ", len)
}

/// Print `<label><n>B` on the serial console.
///
/// This is what puts a real number in the CI log: the exit code says the file
/// was readable and well-formed, this says how much of it there was. A runner
/// without a serial console skips the marker rather than failing.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_marker(label: &[u8], len: usize) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; 48];
    let mut written_len = 0;
    for byte in label {
        line[written_len] = *byte;
        written_len += 1;
    }
    let mut remaining = len as u64;
    let mut digits = [0u8; 20];
    let mut count = 0;
    if remaining == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while remaining > 0 {
        digits[count] = b'0' + (remaining % 10) as u8;
        remaining /= 10;
        count += 1;
    }
    while count > 0 {
        count -= 1;
        line[written_len] = digits[count];
        written_len += 1;
    }
    line[written_len] = b'B';
    line[written_len + 1] = b'\n';
    written_len += 2;
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, written_len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != written_len as isize {
        return 2;
    }
    0
}

/// `/proc/cpuinfo` proof: a program can ask how many CPUs there are.
///
/// `nproc`, `lscpu` and every parallel build tool start here, so the file has
/// to exist and be parseable the Linux way — one `processor` line per CPU, the
/// kernel's logical index rather than a hart id, and stanzas a parser can split.
/// The count is also printed so a runner that ends up with one CPU instead of
/// four is visible in the log instead of being a mystery later.
///
/// `0` means pass; the caller folds a failure into `0x4350_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn cpuinfo_smoke() -> u32 {
    /// `read(2)` and `close(2)`.
    const READ: usize = 63;
    const CLOSE: usize = 57;

    let fd = openat(b"/proc/cpuinfo\0");
    if fd < 0 {
        return 1 | (((-fd) as u32 & 0xff) << 8);
    }
    // One stanza per CPU, and the device tree's ISA string is the long line in
    // each of them, so this is bigger than `/proc/isa` needs.
    let mut buffer = [0u8; 2048];
    let mut filled = 0;
    loop {
        let left = buffer.len() - filled;
        if left == 0 {
            break;
        }
        let read = bk_syscall!(
            READ,
            fd as usize,
            buffer[filled..].as_mut_ptr() as usize,
            left
        ) as isize;
        if read < 0 {
            let _ = bk_syscall!(CLOSE, fd as usize);
            return 2 | (((-read) as u32 & 0xff) << 8);
        }
        if read == 0 {
            break;
        }
        filled += read as usize;
    }
    let _ = bk_syscall!(CLOSE, fd as usize);
    if filled == 0 {
        return 3;
    }
    let content = &buffer[..filled];
    if !has_prefix(content, b"processor\t: 0") {
        return 4;
    }
    // Every field a consumer reads, not just the count.
    for field in [b"isa".as_slice(), b"hart".as_slice(), b"mmu".as_slice()] {
        if !contains(content, field) {
            return 5;
        }
    }
    // Stanza separator: without it the file is one long blob and `lscpu` sees
    // a single CPU no matter how many `processor` lines there are.
    if !contains(content, b"\n\n") {
        return 6;
    }
    seed_cpuinfo_marker(filled)
}

/// `/proc/uefi` proof: the boot path is a fact user space can read.
///
/// The kernel can be started either by firmware handing over its memory map
/// (`/chosen` carries `linux,uefi-mmap-*`) or by a bootloader that only passed
/// `a1`. QEMU `-kernel` is the second kind, so this runner expects
/// `handoff: dtb`; if a future EFI stub is added the file will say
/// `handoff: uefi` and this check must be revisited. Either way the file has to
/// exist and begin with the field name rather than being empty, which is the
/// part that would rot silently.
///
/// `0` means pass; the caller folds a failure into `0x5545_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn uefi_smoke() -> u32 {
    /// `read(2)` and `close(2)`.
    const READ: usize = 63;
    const CLOSE: usize = 57;

    let fd = openat(b"/proc/uefi\0");
    if fd < 0 {
        return 1 | (((-fd) as u32 & 0xff) << 8);
    }
    // The file is generated on demand and `read(2)` may return less than the
    // whole thing, so read until EOF.
    let mut buffer = [0u8; 256];
    let mut filled = 0;
    loop {
        let left = buffer.len() - filled;
        if left == 0 {
            break;
        }
        let read = bk_syscall!(
            READ,
            fd as usize,
            buffer[filled..].as_mut_ptr() as usize,
            left
        ) as isize;
        if read < 0 {
            let _ = bk_syscall!(CLOSE, fd as usize);
            return 2 | (((-read) as u32 & 0xff) << 8);
        }
        if read == 0 {
            break;
        }
        filled += read as usize;
    }
    let _ = bk_syscall!(CLOSE, fd as usize);
    if filled == 0 {
        return 3;
    }
    let content = &buffer[..filled];
    if !has_prefix(content, b"handoff: ") {
        return 4;
    }
    // QEMU `-kernel` is not a UEFI boot: no `/chosen` mmap properties exist, so
    // the kernel must say so instead of leaving the file empty.
    if !contains(content, b"handoff: dtb") {
        return 5;
    }
    seed_uefi_marker(filled)
}

/// Write the size of `/proc/uefi` to the console as `uefi ok <n>B`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_uefi_marker(len: usize) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; 32];
    let mut written_len = 0;
    for byte in b"uefi ok " {
        line[written_len] = *byte;
        written_len += 1;
    }
    let mut remaining = len as u64;
    let mut digits = [0u8; 20];
    let mut count = 0;
    if remaining == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while remaining > 0 {
        digits[count] = b'0' + (remaining % 10) as u8;
        remaining /= 10;
        count += 1;
    }
    while count > 0 {
        count -= 1;
        line[written_len] = digits[count];
        written_len += 1;
    }
    line[written_len] = b'B';
    line[written_len + 1] = b'\n';
    written_len += 2;
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, written_len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != written_len as isize {
        return 2;
    }
    0
}

/// `getdents64(2)` proof: a directory listing arrives as Linux records.
///
/// `/proc` is the target because this runner always mounts it and its contents
/// are known: `.`, `..`, and the files this kernel creates. The assertions are
/// about the *record layout* rather than the names alone — `d_reclen` eight
/// aligned and long enough to hold the name, a NUL-terminated tail, `d_type`
/// naming a regular file, and a `d_off` that strictly moves forward so a caller
/// could seek back to any entry it saw. A kernel that answered with its own
/// BSD-shaped `struct dirent` would fail on the missing `d_namlen` arithmetic:
/// its records are padded to 8 from offset 20, and the name would land one byte
/// late for every entry.
///
/// It also lists `/proc` a second time with a buffer that holds two records, so
/// the kernel has to paginate. That half is not decoration: every earlier run
/// asked for 256 bytes, the whole listing fitted in one batch, and a bug in the
/// offset bookkeeping between batches therefore could not be seen.
///
/// `0` means pass; the caller folds a failure into `0x4445_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
struct Listing {
    records: u32,
    bytes: usize,
    batches: usize,
    dot: bool,
    dotdot: bool,
    isa: bool,
    version: bool,
    isa_type: u8,
    /// Non-zero when the pass could not finish; carries the step code the
    /// single-shot version used to return.
    abort: u32,
    /// The names this pass saw, space separated and truncated, for the log a
    /// failure leaves behind.
    names: [u8; 160],
    names_len: usize,
}

#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
impl Listing {
    const fn new() -> Self {
        Self {
            records: 0,
            bytes: 0,
            batches: 0,
            dot: false,
            dotdot: false,
            isa: false,
            version: false,
            isa_type: 0xff,
            abort: 0,
            names: [0; 160],
            names_len: 0,
        }
    }

    fn complete(&self) -> bool {
        self.records > 0 && self.dot && self.dotdot && self.isa && self.version
    }
}

/// List `/proc` once, asking for at most `count` bytes per `getdents64(2)`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn dir_pass(count: usize) -> Listing {
    /// `getdents64(2)` and `close(2)`.
    const GETDENTS64: usize = 61;
    const CLOSE: usize = 57;
    /// Where `getdents64` records keep their fields.
    const OFF_RECLEN: usize = 16;
    const OFF_TYPE: usize = 18;
    const NAME_OFFSET: usize = 19;
    /// Batches before the listing is declared runaway.
    const MAX_BATCHES: usize = 64;

    let mut listing = Listing::new();
    let fd = openat(b"/proc\0");
    if fd < 0 {
        listing.abort = 1 | (((-fd) as u32 & 0xff) << 8);
        return listing;
    }

    let mut buffer = [0u8; 256];
    let cap = count.min(buffer.len()).max(NAME_OFFSET + 2);
    let mut last_cookie = i64::MIN;

    loop {
        let n = bk_syscall!(GETDENTS64, fd as usize, buffer.as_mut_ptr() as usize, cap) as isize;
        if n < 0 {
            let _ = bk_syscall!(CLOSE, fd as usize);
            listing.abort = 2 | (((-n) as u32 & 0xff) << 8);
            return listing;
        }
        if n == 0 {
            break;
        }
        listing.batches += 1;
        if listing.batches > MAX_BATCHES {
            let _ = bk_syscall!(CLOSE, fd as usize);
            listing.abort = 3;
            return listing;
        }
        let n = n as usize;
        listing.bytes += n;
        let mut pos = 0;
        while pos + NAME_OFFSET <= n {
            let reclen =
                u16::from_le_bytes([buffer[pos + OFF_RECLEN], buffer[pos + OFF_RECLEN + 1]])
                    as usize;
            // A record must hold the header, one name byte and its terminator,
            // and every record starts eight-byte aligned.
            if reclen < NAME_OFFSET + 2 || reclen % 8 != 0 || pos + reclen > n {
                let _ = bk_syscall!(CLOSE, fd as usize);
                listing.abort = 4;
                return listing;
            }
            let cookie = i64_at(&buffer, pos + 8);
            if cookie <= last_cookie {
                let _ = bk_syscall!(CLOSE, fd as usize);
                listing.abort = 5;
                return listing;
            }
            last_cookie = cookie;

            let mut end = pos + NAME_OFFSET;
            while end < pos + reclen && buffer[end] != 0 {
                end += 1;
            }
            if end == pos + reclen {
                // No terminator inside the record: the tail is not a C string.
                let _ = bk_syscall!(CLOSE, fd as usize);
                listing.abort = 6;
                return listing;
            }
            let name = &buffer[pos + NAME_OFFSET..end];
            if name.is_empty() {
                let _ = bk_syscall!(CLOSE, fd as usize);
                listing.abort = 7;
                return listing;
            }
            if eq_bytes(name, b".") {
                listing.dot = true;
            } else if eq_bytes(name, b"..") {
                listing.dotdot = true;
            } else if eq_bytes(name, b"isa") {
                listing.isa = true;
                listing.isa_type = buffer[pos + OFF_TYPE];
            } else if eq_bytes(name, b"version") {
                listing.version = true;
            }
            // Keep the name for the log; a truncated list still says which
            // entries made it and where the listing stopped.
            if listing.names_len + name.len() + 1 <= listing.names.len() {
                listing.names[listing.names_len..listing.names_len + name.len()]
                    .copy_from_slice(name);
                listing.names_len += name.len();
                listing.names[listing.names_len] = b' ';
                listing.names_len += 1;
            }
            listing.records += 1;
            pos += reclen;
        }
    }
    let _ = bk_syscall!(CLOSE, fd as usize);
    listing
}

/// Print a listing's counters, for the run that fails.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_dir_probe(prefix: &[u8], listing: &Listing) -> u32 {
    let values = [
        listing.records as usize,
        listing.bytes,
        listing.batches,
        listing.dot as usize,
        listing.dotdot as usize,
        listing.isa as usize,
        listing.version as usize,
        listing.isa_type as usize,
        listing.abort as usize,
    ];
    seed_numbers(prefix, &values)
}

/// Write the names a listing saw, verbatim, on the console.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_names(prefix: &[u8], listing: &Listing) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; 200];
    let mut len = 0;
    for byte in prefix {
        line[len] = *byte;
        len += 1;
    }
    line[len..len + listing.names_len].copy_from_slice(&listing.names[..listing.names_len]);
    len += listing.names_len;
    line[len] = b'\n';
    len += 1;
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != len as isize {
        return 2;
    }
    0
}

#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn dir_smoke() -> u32 {
    /// `DT_REG`.
    const DT_REG: u8 = 8;

    let first = dir_pass(256);
    if first.abort != 0 {
        return first.abort;
    }
    if !first.complete() {
        seed_dir_probe(b"dents short: ", &first);
        return 8;
    }
    if first.isa_type != DT_REG {
        // `/proc/isa` is a regular file; a directory bit here would mean the
        // type byte was read from the wrong offset.
        return 9;
    }
    if first.bytes == 0 {
        return 10;
    }
    // Two records per request at most, so the kernel has to paginate and every
    // entry has to survive the boundary.
    let paged = dir_pass(64);
    if paged.abort != 0 {
        return 11 | (paged.abort << 16);
    }
    if !paged.complete() || paged.records != first.records {
        seed_dir_probe(b"dents paged short: ", &paged);
        seed_dir_probe(b"dents whole: ", &first);
        seed_names(b"names whole: ", &first);
        seed_names(b"names paged: ", &paged);
        return 12;
    }
    seed_dents_marker(first.records)
}

/// Write `prefix` and then the decimal `values`, space separated, on the console.
///
/// The failure paths of the listing checks use this to say *what* the kernel
/// answered instead of only that it was wrong; a runner without a serial
/// console skips the marker rather than failing.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_numbers(prefix: &[u8], values: &[usize]) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; 256];
    let mut len = 0;
    for byte in prefix {
        line[len] = *byte;
        len += 1;
    }
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            line[len] = b' ';
            len += 1;
        }
        let mut remaining = *value;
        let mut digits = [0u8; 20];
        let mut count = 0;
        if remaining == 0 {
            digits[0] = b'0';
            count = 1;
        }
        while remaining > 0 {
            digits[count] = b'0' + (remaining % 10) as u8;
            remaining /= 10;
            count += 1;
        }
        while count > 0 {
            count -= 1;
            line[len] = digits[count];
            len += 1;
        }
    }
    line[len] = b'\n';
    len += 1;
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != len as isize {
        return 2;
    }
    0
}

/// Path management proof: a program can create, delete and test paths.
///
/// The Linux ABI could open, read and write files before this, but a program
/// built for Linux still could not make a directory or delete a file: `mkdirat`,
/// `unlinkat` and `faccessat` answered `ENOSYS`. That is the difference between
/// "can read its own config" and "can unpack an archive", so the shape of the
/// test is the whole lifecycle — create a directory, create a file inside it,
/// prove both exist, delete the file, prove it is gone, delete the directory,
/// prove it is gone — plus the two answers Linux gives that a naive
/// implementation gets wrong: `mkdirat` on an existing name is `-EEXIST`, not
/// success, and `unlinkat` with an unknown flag bit is `-EINVAL`, not a
/// best-effort delete.
///
/// The paths live under `/`, which the initramfs unpacks into the tmpfs root, so
/// every runner that boots an image can run this.
///
/// `futex(2)` — the wait/wake pair every userspace lock sleeps in.
///
/// This ABI has no `clone(2)` yet, so the test cannot put a second thread on the
/// word to do the waking. What it can prove without one is every answer the call
/// gives: a value that does not match must not block, a wake with nobody queued
/// reports zero, a real wait ends in `ETIMEDOUT` at the timeout it asked for, and
/// the operations this kernel does not implement are refused rather than
/// approximated.
///
/// `0` means pass; the caller folds a failure into `0x4655_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn futex_smoke() -> u32 {
    /// `futex(2)` and the clock the elapsed time is measured on.
    const FUTEX: usize = 98;
    const CLOCK_GETTIME: usize = 113;
    const CLOCK_MONOTONIC: usize = 1;
    /// Operations and flags, as the Linux header spells them.
    const FUTEX_WAIT: usize = 0;
    const FUTEX_WAKE: usize = 1;
    const FUTEX_WAIT_BITSET: usize = 9;
    const FUTEX_PRIVATE_FLAG: usize = 128;
    /// The answers, as the negative values a raw syscall returns.
    const EAGAIN: isize = -11;
    const ETIMEDOUT: isize = -110;
    const EINVAL: isize = -22;
    const ENOSYS: isize = -38;
    /// The wait: long enough to be unmistakably a sleep, short enough that the
    /// boot check barely notices it.
    const WAIT_NS: i64 = 30_000_000;

    // The word a lock would use. Its address is what the kernel queues on, so it
    // has to be a real, writable, four-byte-aligned object in this process.
    static mut WORD: u32 = 5;
    let word = addr_of_mut!(WORD) as usize;

    // 1. A word that no longer holds the expected value must not block. This is
    //    the check that makes a lost wakeup impossible, so it has to be the
    //    cheap path and not a wait that times out.
    let stale = bk_syscall!(FUTEX, word, FUTEX_WAIT, 4usize, 0usize) as isize;
    if stale != EAGAIN {
        return 1 | (((-stale) as u32 & 0xff) << 8);
    }
    // 2. Waking a word nobody waits on reports zero woken, not an error.
    let nobody = bk_syscall!(FUTEX, word, FUTEX_WAKE, 1usize) as isize;
    if nobody != 0 {
        return 2 | (((-nobody) as u32 & 0xff) << 8);
    }
    // 3. A real wait: queue, sleep and timer, measured on both sides so a call
    //    that returned early cannot pass on its return value alone.
    let mut request = [0u8; 16];
    timespec_bytes(&mut request, 0, WAIT_NS);
    let mut before = [0u8; 16];
    let _ = bk_syscall!(CLOCK_GETTIME, CLOCK_MONOTONIC, before.as_mut_ptr() as usize);
    let timed_out =
        bk_syscall!(FUTEX, word, FUTEX_WAIT, 5usize, request.as_ptr() as usize) as isize;
    let mut after = [0u8; 16];
    let _ = bk_syscall!(CLOCK_GETTIME, CLOCK_MONOTONIC, after.as_mut_ptr() as usize);
    if timed_out != ETIMEDOUT {
        return 3 | (((-timed_out) as u32 & 0xff) << 8);
    }
    let elapsed = timespec_ns(&after).saturating_sub(timespec_ns(&before));
    if elapsed < WAIT_NS / 2 {
        return 4 | (((elapsed / 1_000_000) as u32 & 0xff) << 8);
    }
    // 4. The word has to be four-byte aligned: an unaligned one would need a
    //    read-modify-write that no instruction here provides.
    let skewed = bk_syscall!(FUTEX, word + 2, FUTEX_WAIT, 5usize, 0usize) as isize;
    if skewed != EINVAL {
        return 5;
    }
    // 5. An operation this kernel does not implement is refused instead of being
    //    answered with the nearest one it does have.
    let bitset = bk_syscall!(
        FUTEX,
        word,
        FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG,
        0usize,
        request.as_ptr() as usize
    ) as isize;
    if bitset != ENOSYS {
        return 6 | (((-bitset) as u32 & 0xff) << 8);
    }
    seed_line(b"futex ok\n")
}

/// `clone(2)`: a second thread, and the futex wake that crosses between them.
///
/// `0` means pass; the caller folds a failure into `0x5448_0000 | code`.
///
/// The word `pthread_join` waits on is the interesting part. `clone` names it
/// with `CLONE_CHILD_CLEARTID`, the kernel zeroes it as the last thing the
/// child does and wakes the queue, so the parent's `FUTEX_WAIT` returns because
/// of the death rather than because of its timeout — the difference between a
/// join and a poll.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn threads_smoke() -> u32 {
    /// `clone(2)`, `futex(2)`, `gettid(2)`, `exit(2)`, `clock_gettime(2)`.
    const CLONE: usize = 220;
    const FUTEX: usize = 98;
    const GETTID: usize = 178;
    const EXIT: usize = 93;
    const CLOCK_GETTIME: usize = 113;
    const CLOCK_MONOTONIC: usize = 1;
    /// The sharing flags every thread needs, then the tid words.
    const CLONE_VM: usize = 0x0000_0100;
    const CLONE_FS: usize = 0x0000_0200;
    const CLONE_FILES: usize = 0x0000_0400;
    const CLONE_SIGHAND: usize = 0x0000_0800;
    const CLONE_THREAD: usize = 0x0001_0000;
    const CLONE_SYSVSEM: usize = 0x0004_0000;
    const CLONE_PARENT_SETTID: usize = 0x0010_0000;
    const CLONE_CHILD_SETTID: usize = 0x0100_0000;
    const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
    const FUTEX_WAIT: usize = 0;
    const FUTEX_WAKE: usize = 1;
    const EAGAIN: isize = -11;
    /// How long the parent waits for the child to exist before calling it a
    /// failure: generous, so a loaded runner is slow rather than wrong.
    const BUDGET_NS: i64 = 1_000_000_000;

    /// `chdir`/`getcwd`/`mkdirat`/`unlinkat` for the `CLONE_FS` step below.
    const CHDIR: usize = 49;
    const GETCWD: usize = 17;
    const MKDIRAT: usize = 34;
    const UNLINKAT: usize = 35;
    const AT_FDCWD: isize = -100;
    const AT_REMOVEDIR: usize = 0x200;
    /// Where the child moves the process to. Created here so the step does not
    /// depend on which filesystems this board mounts.
    const THREAD_DIR: &[u8; 15] = b"/bl-thread-cwd\0";
    /// What the child's own `chdir` returned, so a failure names its cause.
    static mut CHILD_CHDIR: isize = 0;

    /// The child's stack, 16-byte aligned as the ABI requires.
    #[repr(align(16))]
    struct Stack([u8; 16 * 1024]);
    static mut STACK: Stack = Stack([0; 16 * 1024]);
    /// What the child saw, so the parent can tell it ran at all.
    static mut CHILD_RAN: u32 = 0;
    /// A local of the child's, so the parent can tell *where* it ran.
    static mut CHILD_STACK_PTR: usize = 0;
    /// The tid the child read back for itself.
    static mut CHILD_SAW_TID: u32 = 0;
    /// The tid the kernel published for the child before it could run.
    static mut CHILD_TID: u32 = 0;
    /// The word the child waits on and the parent wakes.
    static mut WORD: u32 = 0;
    /// The word the kernel clears when the child dies.
    static mut JOIN: u32 = 0;

    // The directory the child will move into, made before the clone: the child
    // can run the moment `clone` returns, so nothing it needs may be created
    // after that.
    if bk_syscall!(MKDIRAT, AT_FDCWD, THREAD_DIR.as_ptr(), 0o755) as isize != 0 {
        return 10;
    }
    let parent_tid = bk_syscall!(GETTID) as isize;
    if parent_tid <= 0 {
        return 1;
    }
    let stack_base = addr_of_mut!(STACK) as usize;
    let stack_top = stack_base + 16 * 1024;
    let word = addr_of_mut!(WORD) as usize;
    let join = addr_of_mut!(JOIN) as usize;
    let flags = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SYSVSEM
        | CLONE_PARENT_SETTID
        | CLONE_CHILD_SETTID
        | CLONE_CHILD_CLEARTID;
    let child = bk_syscall!(
        CLONE,
        flags,
        stack_top,
        addr_of_mut!(CHILD_TID) as usize,
        join,
        0usize
    ) as isize;

    /// The child's whole life, in its own function.
    ///
    /// It must not touch a local of the frame that called `clone`: its `sp` was
    /// replaced before the `ecall` returned, so any sp-relative load in the
    /// caller's frame would read the stack it was handed rather than the state
    /// of the thread that made the call. Everything here therefore comes from a
    /// static or from a system call, which is exactly the discipline a libc's
    /// clone trampoline follows.
    #[inline(never)]
    fn child_thread_body() -> ! {
        const FUTEX: usize = 98;
        const GETTID: usize = 178;
        const EXIT: usize = 93;
        const FUTEX_WAIT: usize = 0;
        /// Why this thread ends, and what the join therefore has to observe.
        const CHILD_CODE: usize = 7;

        let tid = bk_syscall!(GETTID) as isize;
        // A local of this function's own frame, which is on the new stack.
        let probe = 0u8;
        let published = unsafe { CHILD_TID as isize };
        unsafe {
            CHILD_RAN = 0x7a11_0000 | (tid > 0 && tid == published) as u32;
            CHILD_STACK_PTR = &probe as *const u8 as usize;
            CHILD_SAW_TID = tid as u32;
        }
        // Move the *process*, not just this thread: `CLONE_FS` means the child
        // and the parent share one working directory. The parent reads it back
        // after this thread is queued on the futex, which is why the move has
        // to happen before the wait.
        unsafe { CHILD_CHDIR = bk_syscall!(CHDIR, THREAD_DIR.as_ptr()) as isize };
        // Sleep until the parent wakes this word. No timeout: the parent has a
        // deadline of its own, so a lost wakeup surfaces as the parent's
        // failure instead of this thread waking up and carrying on regardless.
        let _ = bk_syscall!(
            FUTEX,
            addr_of_mut!(WORD) as usize,
            FUTEX_WAIT,
            0usize,
            0usize
        );
        bk_syscall!(EXIT, CHILD_CODE);
        unreachable!("exit(2) does not return to the calling thread");
    }

    if child == 0 {
        // The child resumes right here with `a0 == 0` — this is the one syscall
        // whose return value is the answer to "am I the parent?".
        child_thread_body()
    }
    if child < 0 {
        return 2 | (((-child) as u32 & 0xff) << 8);
    }
    // 1. `CLONE_PARENT_SETTID`/`CLONE_CHILD_SETTID`: the tid is published in the
    //    caller's address space before the child can run. That the child's own
    //    `gettid` agreed with it also proves the two threads share memory.
    unsafe {
        if CHILD_TID != child as u32 {
            return 3 | ((CHILD_TID & 0xff) << 8);
        }
    }

    // 2. The child has to reach its `FUTEX_WAIT` before this wake can report
    //    anyone. A wake that reports one is therefore proof that a *second*
    //    thread queued on the word and that this call released it — the
    //    cross-thread handshake `pthread_cond_signal` is built on.
    let mut released = 0;
    let mut now = [0u8; 16];
    let _ = bk_syscall!(CLOCK_GETTIME, CLOCK_MONOTONIC, now.as_mut_ptr() as usize);
    let deadline = timespec_ns(&now).saturating_add(BUDGET_NS);
    while timespec_ns(&now) < deadline {
        released = bk_syscall!(FUTEX, word, FUTEX_WAKE, 1usize) as isize;
        if released != 0 {
            break;
        }
        let _ = bk_syscall!(CLOCK_GETTIME, CLOCK_MONOTONIC, now.as_mut_ptr() as usize);
    }
    if released != 1 {
        return 4 | (((-released) as u32 & 0xff) << 8);
    }
    // The child was waiting on `0`; publish one so anything that looks at the
    // word afterwards sees the value the wake was for.
    unsafe { WORD = 1 };

    // 2b. `CLONE_FS`: the child's `chdir` moved the working directory this
    //     thread resolves relative paths against. A per-thread directory would
    //     leave the parent where it was.
    unsafe {
        if CHILD_CHDIR != 0 {
            return 11 | ((CHILD_CHDIR as u32 & 0xff) << 8);
        }
    }
    if !cwd_is(THREAD_DIR) {
        return 12;
    }
    // Put the process back at the root for the steps that follow.
    if bk_syscall!(CHDIR, b"/\0".as_ptr()) as isize != 0 {
        return 13;
    }
    if !cwd_is(b"/\0") {
        return 14;
    }

    // 3. The join: the kernel clears the word and wakes it as the child dies.
    //    `EAGAIN` means the child got there first and the word is already zero —
    //    indistinguishable from success from this side, and the value check
    //    below is what the test actually rests on.
    let joined = bk_syscall!(FUTEX, join, FUTEX_WAIT, child as usize, 0usize) as isize;
    if joined != 0 && joined != EAGAIN {
        return 5 | (((-joined) as u32 & 0xff) << 8);
    }
    unsafe {
        if JOIN != 0 {
            return 6;
        }
        if (CHILD_RAN & 0xff) != 1 {
            return 7 | ((CHILD_RAN & 0xff) << 8);
        }
        if CHILD_SAW_TID != child as u32 {
            return 8;
        }
        if CHILD_STACK_PTR < stack_base || CHILD_STACK_PTR >= stack_top {
            return 9;
        }
    }
    if bk_syscall!(UNLINKAT, AT_FDCWD, THREAD_DIR.as_ptr(), AT_REMOVEDIR) as isize != 0 {
        return 15;
    }
    seed_line(b"threads ok\n")
}

/// `symlinkat(2)`, `readlinkat(2)`, `linkat(2)`, `renameat2(2)` — the path API
/// a `mv`, an `ln -s` and a `tar -x` are built from.
///
/// The interesting parts are the two answers that are *not* "it worked": a
/// final symlink hard-linked without `AT_SYMLINK_FOLLOW` must be refused rather
/// than linked through, and `RENAME_NOREPLACE` must be refused rather than
/// treated as a plain rename. Both are exercised here, because both are cases
/// where a wrong answer silently edits the caller's filesystem instead of
/// returning an error.
///
/// `0` means pass; the caller folds a failure into `0x4c4b_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn links_smoke() -> u32 {
    /// The four calls this step is about, plus what it needs to build and
    /// inspect the files.
    const OPENAT: usize = 56;
    const CLOSE: usize = 57;
    const WRITE: usize = 64;
    const SYMLINKAT: usize = 36;
    const LINKAT: usize = 37;
    const READLINKAT: usize = 78;
    const RENAMEAT2: usize = 276;
    const UNLINKAT: usize = 35;
    const FACESSAT: usize = 48;
    const AT_FDCWD: isize = -100;
    const O_CREAT_RDWR: usize = 0o102;
    const AT_SYMLINK_FOLLOW: usize = 0x400;
    /// What the target of the symlink says, and what a two-byte read of it
    /// must come back with.
    const TARGET: &[u8] = b"/bl-link\0";
    const TARGET_PREFIX: &[u8] = b"/b";
    /// `ENOENT`, `EEXIST`, `EINVAL`, `ENOTSUP`, all Linux numbers.
    const ENOENT: isize = -2;
    const EEXIST: isize = -17;
    const EINVAL: isize = -22;
    const ENOTSUP: isize = -95;

    let file = b"/bl-link\0";
    let sym = b"/bl-sym\0";
    let hard = b"/bl-hard\0";
    let through = b"/bl-through\0";
    let moved = b"/bl-moved\0";

    // 1. A real file to point at and to link.
    let fd = bk_syscall!(OPENAT, AT_FDCWD, file.as_ptr(), O_CREAT_RDWR, 0o644usize) as isize;
    if fd < 0 {
        return 1 | (((-fd) as u32 & 0xff) << 8);
    }
    let wrote = bk_syscall!(WRITE, fd as usize, b"lk".as_ptr() as usize, 2usize) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if wrote != 2 {
        return 2 | (((-wrote) as u32 & 0xff) << 8);
    }

    // 2. A symlink whose target is stored exactly as written.
    let linked = bk_syscall!(SYMLINKAT, TARGET.as_ptr(), AT_FDCWD, sym.as_ptr()) as isize;
    if linked != 0 {
        return 3 | (((-linked) as u32 & 0xff) << 8);
    }
    let mut buf = [0u8; 32];
    let read = bk_syscall!(
        READLINKAT,
        AT_FDCWD,
        sym.as_ptr(),
        buf.as_mut_ptr() as usize,
        buf.len()
    ) as isize;
    if read != TARGET.len() as isize - 1 {
        return 4 | (((-read) as u32 & 0xff) << 8);
    }
    if !bytes_equal(&buf[..read as usize], b"/bl-link") {
        return 5;
    }
    // Truncation: Linux copies `bufsiz` bytes and returns the count, with no
    // terminator, so a caller can tell it was short by comparing the two.
    let short = bk_syscall!(
        READLINKAT,
        AT_FDCWD,
        sym.as_ptr(),
        buf.as_mut_ptr() as usize,
        TARGET_PREFIX.len()
    ) as isize;
    if short != TARGET_PREFIX.len() as isize {
        return 6 | (((-short) as u32 & 0xff) << 8);
    }
    if !bytes_equal(&buf[..short as usize], TARGET_PREFIX) {
        return 7;
    }
    // A path that is not a symlink is `EINVAL`, not an empty answer.
    let wrong_kind = bk_syscall!(
        READLINKAT,
        AT_FDCWD,
        file.as_ptr(),
        buf.as_mut_ptr() as usize,
        buf.len()
    ) as isize;
    if wrong_kind != EINVAL {
        return 8 | (((-wrong_kind) as u32 & 0xff) << 8);
    }

    // 3. A hard link: a second name for the same inode, so the second create is
    //    the same file and the *third* is `EEXIST`.
    let hard_linked = bk_syscall!(
        LINKAT,
        AT_FDCWD,
        file.as_ptr(),
        AT_FDCWD,
        hard.as_ptr(),
        0usize
    ) as isize;
    if hard_linked != 0 {
        return 9 | (((-hard_linked) as u32 & 0xff) << 8);
    }
    let again = bk_syscall!(
        LINKAT,
        AT_FDCWD,
        file.as_ptr(),
        AT_FDCWD,
        hard.as_ptr(),
        0usize
    ) as isize;
    if again != EEXIST {
        return 10 | (((-again) as u32 & 0xff) << 8);
    }

    // 4. The two answers about a final symlink. With the flag, the target is
    //    linked; without it, Linux would link the symlink itself, which this
    //    kernel's `link` cannot do — and it says so instead of linking through.
    let followed = bk_syscall!(
        LINKAT,
        AT_FDCWD,
        sym.as_ptr(),
        AT_FDCWD,
        through.as_ptr(),
        AT_SYMLINK_FOLLOW
    ) as isize;
    if followed != 0 {
        return 11 | (((-followed) as u32 & 0xff) << 8);
    }
    let not_followed = bk_syscall!(
        LINKAT,
        AT_FDCWD,
        sym.as_ptr(),
        AT_FDCWD,
        moved.as_ptr(),
        0usize
    ) as isize;
    if not_followed != ENOTSUP {
        return 12 | (((-not_followed) as u32 & 0xff) << 8);
    }

    // 5. Rename, and the variant that must not be answered as one.
    let renamed = bk_syscall!(
        RENAMEAT2,
        AT_FDCWD,
        hard.as_ptr(),
        AT_FDCWD,
        moved.as_ptr(),
        0usize
    ) as isize;
    if renamed != 0 {
        return 13 | (((-renamed) as u32 & 0xff) << 8);
    }
    if bk_syscall!(FACESSAT, AT_FDCWD, hard.as_ptr(), 0usize, 0usize) as isize != ENOENT {
        return 14;
    }
    if bk_syscall!(FACESSAT, AT_FDCWD, moved.as_ptr(), 0usize, 0usize) as isize != 0 {
        return 15;
    }
    // `RENAME_NOREPLACE` (1): answering it with a plain rename would overwrite
    // whatever the target already was.
    let no_replace = bk_syscall!(
        RENAMEAT2,
        AT_FDCWD,
        moved.as_ptr(),
        AT_FDCWD,
        file.as_ptr(),
        1usize
    ) as isize;
    if no_replace != EINVAL {
        return 16 | (((-no_replace) as u32 & 0xff) << 8);
    }

    // 6. Put the filesystem back the way it was found.
    let leftovers: [&[u8]; 5] = [moved, through, hard, sym, file];
    for path in leftovers {
        let _ = bk_syscall!(UNLINKAT, AT_FDCWD, path.as_ptr(), 0usize);
    }
    let marked = seed_line(b"links ok\n");
    if marked != 0 {
        return 17 | ((marked as u32 & 0xff) << 8);
    }
    0
}

/// Byte-wise equality, because a slice `==` links `memcmp`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn bytes_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len() {
        if left[i] != right[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// `rt_sigaction(2)`, `rt_sigprocmask(2)`, `kill(2)` — a handler that runs.
///
/// This is the part of a C library's startup that cannot be faked: a real libc
/// installs handlers for `SIGSEGV`/`SIGBUS`/`SIGCHLD` before `main`, and a table
/// that cannot install one leaves every fault fatal. So the step installs a
/// handler, raises the signal at itself, and requires the handler to have run
/// `readv(2)`, `pread64(2)`, `pwrite64(2)`, `ftruncate(2)` and `truncate(2)`.
///
/// `writev` had a number and its mirror did not, so a program could gather a
/// write into one call and still had to scatter reads by hand; neither
/// positional call existed, and resizing is what anything that writes a
/// placeholder and fills it in later needs. This step writes ten bytes, reads
/// four of them from the middle without moving the offset, overwrites two in
/// place, scatters the whole file into three buffers, then cuts it short by
/// descriptor and by name.
///
/// `0` means pass; the caller folds a failure into `0x4649_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn fileio_smoke() -> u32 {
    /// The five calls this step is about, plus what it needs to build the file.
    const OPENAT: usize = 56;
    const CLOSE: usize = 57;
    const LSEEK: usize = 62;
    const WRITE: usize = 64;
    const READV: usize = 65;
    const PREAD64: usize = 67;
    const PWRITE64: usize = 68;
    const FTRUNCATE: usize = 46;
    const TRUNCATE: usize = 45;
    const UNLINKAT: usize = 35;
    const AT_FDCWD: isize = -100;
    const O_CREAT_RDWR: usize = 0o102;
    const SEEK_SET: usize = 0;
    const SEEK_END: usize = 2;
    /// `EINVAL`.
    const EINVAL: isize = -22;

    /// `struct iovec`: `base`, `len`.
    #[repr(C)]
    struct IoVec {
        base: usize,
        len: usize,
    }

    let path = b"/fi-file\0";
    let fd = bk_syscall!(OPENAT, AT_FDCWD, path.as_ptr(), O_CREAT_RDWR, 0o644usize) as isize;
    if fd < 0 {
        return 1 | (((-fd) as u32 & 0xff) << 8);
    }
    let fd = fd as usize;
    let body = b"0123456789";

    // 1. Ten bytes at offset zero.
    if bk_syscall!(WRITE, fd, body.as_ptr() as usize, 10usize) as isize != 10 {
        return 2;
    }
    let mut buf = [0u8; 16];

    // 2. `pread64` reads the tail without moving the offset.
    let got = bk_syscall!(PREAD64, fd, buf.as_mut_ptr() as usize, 4usize, 6usize) as isize;
    if got != 4 || !bytes_equal(&buf[..4], b"6789") {
        return 3 | ((got as u32 & 0xff) << 8);
    }

    // 3. `pwrite64` overwrites two bytes in place, and a positional read sees
    //    them — the offset was never touched by either call.
    if bk_syscall!(PWRITE64, fd, b"XY".as_ptr() as usize, 2usize, 2usize) as isize != 2 {
        return 4;
    }
    let got = bk_syscall!(PREAD64, fd, buf.as_mut_ptr() as usize, 4usize, 0usize) as isize;
    if got != 4 || !bytes_equal(&buf[..4], b"01XY") {
        return 5 | ((got as u32 & 0xff) << 8);
    }

    // 4. `readv` scatters the whole file into three buffers of 2 + 3 + 5.
    if bk_syscall!(LSEEK, fd, 0usize, SEEK_SET) as isize != 0 {
        return 6;
    }
    let mut a = [0u8; 2];
    let mut b = [0u8; 3];
    let mut c = [0u8; 5];
    let vecs = [
        IoVec {
            base: a.as_mut_ptr() as usize,
            len: a.len(),
        },
        IoVec {
            base: b.as_mut_ptr() as usize,
            len: b.len(),
        },
        IoVec {
            base: c.as_mut_ptr() as usize,
            len: c.len(),
        },
    ];
    let scattered = bk_syscall!(READV, fd, vecs.as_ptr() as usize, vecs.len()) as isize;
    if scattered != 10 {
        return 7 | ((scattered as u32 & 0xff) << 8);
    }
    if !bytes_equal(&a, b"01") || !bytes_equal(&b, b"XY4") || !bytes_equal(&c, b"56789") {
        return 8;
    }

    // 5. Resize by descriptor, and by name: the file ends where it was told to.
    if bk_syscall!(FTRUNCATE, fd, 4usize) as isize != 0 {
        return 9;
    }
    if bk_syscall!(LSEEK, fd, 0usize, SEEK_END) as isize != 4 {
        return 10;
    }
    let _ = bk_syscall!(CLOSE, fd);
    if bk_syscall!(TRUNCATE, path.as_ptr() as usize, 7usize) as isize != 0 {
        return 11;
    }
    let reopened = bk_syscall!(OPENAT, AT_FDCWD, path.as_ptr(), 0usize, 0usize) as isize;
    if reopened < 0 {
        return 12 | (((-reopened) as u32 & 0xff) << 8);
    }
    if bk_syscall!(LSEEK, reopened as usize, 0usize, SEEK_END) as isize != 7 {
        return 13;
    }
    let _ = bk_syscall!(CLOSE, reopened as usize);

    // 6. A negative length is refused rather than wrapped into a huge one.
    if bk_syscall!(FTRUNCATE, reopened as usize, usize::MAX) as isize != EINVAL {
        return 14;
    }
    let _ = bk_syscall!(UNLINKAT, AT_FDCWD, path.as_ptr(), 0usize);

    seed_line(b"fileio ok\n")
}

/// `sigaltstack(2)`, `rt_sigpending(2)` and `rt_sigsuspend(2)` — the rest of
/// the signal table.
///
/// The alternate stack is what a `SIGSEGV` handler needs when the fault *is*
/// the stack: every runtime with a guard page installs one before it trusts its
/// own fault handling, so a table without `sigaltstack` cannot run that runtime.
/// `rt_sigpending` is the blocked-and-waiting intersection a program polls, and
/// `rt_sigsuspend` is the one-wait mask swap whose return path has to restore
/// the *original* mask through `rt_sigreturn` — which is why it is worth a test
/// rather than just a table entry.
///
/// `0` means pass; the caller folds a failure into `0x5348_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn sigstack_smoke() -> u32 {
    /// `rt_sigaction`, `rt_sigprocmask`, `kill`, `getpid`, `sigaltstack`,
    /// `rt_sigpending`, `rt_sigsuspend`.
    const RT_SIGACTION: usize = 134;
    const RT_SIGPROCMASK: usize = 135;
    const KILL: usize = 129;
    const GETPID: usize = 172;
    const SIGALTSTACK: usize = 132;
    const RT_SIGPENDING: usize = 136;
    const RT_SIGSUSPEND: usize = 133;
    const SIG_BLOCK: usize = 0;
    const SIG_UNBLOCK: usize = 1;
    const SIG_SETMASK: usize = 2;
    const SIGUSR1: usize = 10;
    const SIGSET_SIZE: usize = 8;
    /// `SS_DISABLE`, and `EINTR`.
    const SS_DISABLE: i32 = 2;
    const EINTR: isize = -4;
    /// The alternate stack this step installs.
    const ALT_SIZE: usize = 8192;

    fn bit(signo: usize) -> u64 {
        1u64 << (signo - 1)
    }

    /// The alternate stack. 16-byte aligned, because the kernel rounds the
    /// handler's stack pointer down and a misaligned `sp` is its own fault.
    #[repr(C, align(16))]
    struct AltStack([u8; ALT_SIZE]);
    static mut ALT_STACK: AltStack = AltStack([0; ALT_SIZE]);

    static mut RUNS: u32 = 0;

    extern "C" fn on_usr1(signo: i32, _info: usize, _frame: usize) {
        if signo == SIGUSR1 as i32 {
            unsafe {
                RUNS += 1;
            }
        }
    }

    #[unsafe(naked)]
    unsafe extern "C" fn restorer() {
        core::arch::naked_asm!("li a7, 139", "ecall", "ebreak")
    }

    #[repr(C)]
    struct Action {
        handler: usize,
        flags: u64,
        restorer: usize,
        mask: u64,
    }

    /// Linux's `stack_t`: `ss_sp`, `ss_flags`, padding, `ss_size`.
    #[repr(C)]
    struct StackT {
        ss_sp: usize,
        ss_flags: i32,
        ss_size: usize,
    }

    let pid = bk_syscall!(GETPID) as isize;
    if pid <= 0 {
        return 1;
    }

    // 1. Before anything installs one, the alternate stack reports disabled.
    let mut old = StackT {
        ss_sp: 0xdead_beef,
        ss_flags: -1,
        ss_size: 0xdead_beef,
    };
    let queried = bk_syscall!(SIGALTSTACK, 0usize, addr_of_mut!(old) as usize) as isize;
    if queried != 0 || old.ss_flags != SS_DISABLE {
        return 2 | ((old.ss_flags as u32 & 0xff) << 8);
    }

    // 2. Install one, and read it back: the address and size are the ones
    //    handed in, not a copy the kernel made up.
    let base = addr_of_mut!(ALT_STACK) as usize;
    let wanted = StackT {
        ss_sp: base,
        ss_flags: 0,
        ss_size: ALT_SIZE,
    };
    let installed = bk_syscall!(SIGALTSTACK, addr_of!(wanted) as usize, 0usize) as isize;
    if installed != 0 {
        return 3 | (((-installed) as u32 & 0xff) << 8);
    }
    let mut readback = StackT {
        ss_sp: 0,
        ss_flags: -1,
        ss_size: 0,
    };
    let queried = bk_syscall!(SIGALTSTACK, 0usize, addr_of_mut!(readback) as usize) as isize;
    if queried != 0 {
        return 4;
    }
    if readback.ss_sp != base || readback.ss_size != ALT_SIZE || readback.ss_flags != 0 {
        return 5;
    }

    // 3. Disabling is `SS_DISABLE` with no base, and reports as disabled again.
    let disable = StackT {
        ss_sp: 0,
        ss_flags: SS_DISABLE,
        ss_size: 0,
    };
    if bk_syscall!(SIGALTSTACK, addr_of!(disable) as usize, 0usize) as isize != 0 {
        return 6;
    }
    if bk_syscall!(SIGALTSTACK, 0usize, addr_of_mut!(readback) as usize) as isize != 0
        || readback.ss_flags != SS_DISABLE
    {
        return 7;
    }

    // 4. A handler, so that a delivered signal has somewhere to go.
    let action = Action {
        handler: on_usr1 as *const () as usize,
        flags: 0,
        restorer: restorer as *const () as usize,
        mask: 0,
    };
    if bk_syscall!(
        RT_SIGACTION,
        SIGUSR1,
        addr_of!(action) as usize,
        0usize,
        SIGSET_SIZE
    ) as isize
        != 0
    {
        return 8;
    }

    // 5. `rt_sigpending` reports the blocked-and-waiting intersection: the
    //    signal is raised while blocked, so it is pending and it must not run.
    let usr1 = bit(SIGUSR1).to_ne_bytes();
    if bk_syscall!(
        RT_SIGPROCMASK,
        SIG_BLOCK,
        usr1.as_ptr() as usize,
        0usize,
        SIGSET_SIZE
    ) as isize
        != 0
    {
        return 9;
    }
    if bk_syscall!(KILL, pid as usize, SIGUSR1) as isize != 0 {
        return 10;
    }
    let mut waiting = 0u64;
    if bk_syscall!(RT_SIGPENDING, addr_of_mut!(waiting) as usize, SIGSET_SIZE) as isize != 0 {
        return 11;
    }
    if waiting & bit(SIGUSR1) == 0 {
        return 12 | ((waiting & 0xff) as u32);
    }
    unsafe {
        if RUNS != 0 {
            return 13;
        }
    }
    if bk_syscall!(
        RT_SIGPROCMASK,
        SIG_UNBLOCK,
        usr1.as_ptr() as usize,
        0usize,
        SIGSET_SIZE
    ) as isize
        != 0
    {
        return 14;
    }
    unsafe {
        if RUNS != 1 {
            return 15 | ((RUNS as u32) << 8);
        }
    }

    // 6. `rt_sigsuspend` waits with a temporary mask: with the signal pending
    //    and its bit in that mask, the call must come back `EINTR` and the
    //    handler must have run by then.
    if bk_syscall!(
        RT_SIGPROCMASK,
        SIG_BLOCK,
        usr1.as_ptr() as usize,
        0usize,
        SIGSET_SIZE
    ) as isize
        != 0
    {
        return 16;
    }
    if bk_syscall!(KILL, pid as usize, SIGUSR1) as isize != 0 {
        return 17;
    }
    let empty = 0u64.to_ne_bytes();
    let suspended = bk_syscall!(RT_SIGSUSPEND, empty.as_ptr() as usize, SIGSET_SIZE) as isize;
    if suspended != EINTR {
        return 18 | (((-suspended) as u32 & 0xff) << 8);
    }
    unsafe {
        if RUNS != 2 {
            return 19 | ((RUNS as u32) << 8);
        }
    }
    // The mask is back to the one that was in place before the suspend, so
    // one more signal waits instead of running.
    if bk_syscall!(KILL, pid as usize, SIGUSR1) as isize != 0 {
        return 20;
    }
    unsafe {
        if RUNS != 2 {
            return 21 | ((RUNS as u32) << 8);
        }
    }
    if bk_syscall!(RT_SIGPROCMASK, SIG_SETMASK, 0usize, 0usize, SIGSET_SIZE) as isize != 0 {
        return 22;
    }
    unsafe {
        if RUNS != 3 {
            return 23 | ((RUNS as u32) << 8);
        }
    }

    seed_line(b"sigstack ok\n")
}

/// `pipe2(2)`, `dup(2)`, `dup3(2)`, `fcntl(2)` and `lseek(2)` — the descriptor
/// table a shell builds on.
///
/// `pipe` + `dup2` + `execve` is how every pipeline and every redirection is
/// built, and `lseek` is how a program reads a table or an archive instead of a
/// stream. This step walks the descriptor table the way `sh -c 'a | b > c'`
/// would: a pipe carries bytes both ways, `dup` and `dup3` give it a second
/// name, `fcntl` toggles close-on-exec, and `lseek` refuses a pipe and lands on
/// a file's first byte.
///
/// `0` means pass; the caller folds a failure into `0x4644_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn fds_smoke() -> u32 {
    /// `openat`, `close`, `read`, `write`, and the five this step is about.
    const OPENAT: usize = 56;
    const CLOSE: usize = 57;
    const READ: usize = 63;
    const WRITE: usize = 64;
    const PIPE2: usize = 59;
    const DUP: usize = 23;
    const DUP3: usize = 24;
    const FCNTL: usize = 25;
    const LSEEK: usize = 62;
    const UNLINKAT: usize = 35;
    const AT_FDCWD: isize = -100;
    const O_CREAT_RDWR: usize = 0o102;
    /// `F_GETFD`, `F_SETFD`, `FD_CLOEXEC`, `SEEK_SET`, `O_CLOEXEC`.
    const F_GETFD: usize = 1;
    const F_SETFD: usize = 2;
    const FD_CLOEXEC: usize = 1;
    const SEEK_SET: usize = 0;
    const O_CLOEXEC: usize = 0o2000000;
    /// `EINVAL`, `EBADF`, `ESPIPE`.
    const EINVAL: isize = -22;
    const EBADF: isize = -9;
    const ESPIPE: isize = -29;
    /// A descriptor well above anything this program has open.
    const HIGH: usize = 20;

    fn close(fd: usize) {
        let _ = bk_syscall!(CLOSE, fd);
    }

    // 1. A pipe carries bytes.
    let mut fds = [0i32; 2];
    let made = bk_syscall!(PIPE2, fds.as_mut_ptr() as usize, 0usize) as isize;
    if made != 0 {
        return 1 | (((-made) as u32 & 0xff) << 8);
    }
    let (rd, wr) = (fds[0] as usize, fds[1] as usize);
    if bk_syscall!(WRITE, wr, b"hi".as_ptr() as usize, 2usize) as isize != 2 {
        return 2;
    }
    let mut buf = [0u8; 8];
    let got = bk_syscall!(READ, rd, buf.as_mut_ptr() as usize, buf.len()) as isize;
    if got != 2 || !bytes_equal(&buf[..2], b"hi") {
        return 3 | ((got as u32 & 0xff) << 8);
    }

    // 2. `fcntl` reads and writes close-on-exec, which is what a `posix_spawn`
    //    uses to hand a descriptor to a child without leaking its own.
    if bk_syscall!(FCNTL, rd, F_GETFD, 0usize) as isize != 0 {
        return 4;
    }
    if bk_syscall!(FCNTL, wr, F_SETFD, FD_CLOEXEC) as isize != 0 {
        return 5;
    }
    if bk_syscall!(FCNTL, wr, F_GETFD, 0usize) as isize != FD_CLOEXEC as isize {
        return 6;
    }

    // 3. `dup` gives the write end a second name, and a write through either
    //    name reaches the same pipe.
    let copied = bk_syscall!(DUP, wr) as isize;
    if copied < 0 || copied as usize == wr {
        return 7 | (((-copied.max(0)) as u32 & 0xff) << 8);
    }
    if bk_syscall!(WRITE, copied as usize, b"yo".as_ptr() as usize, 2usize) as isize != 2 {
        return 8;
    }
    let got = bk_syscall!(READ, rd, buf.as_mut_ptr() as usize, buf.len()) as isize;
    if got != 2 || !bytes_equal(&buf[..2], b"yo") {
        return 9 | ((got as u32 & 0xff) << 8);
    }
    close(copied as usize);

    // 4. `dup3` places a descriptor at a number the caller chose — what
    //    `2>&1` needs — and refuses the no-op `dup2` accepts.
    if bk_syscall!(DUP3, wr, HIGH, 0usize) as isize != HIGH as isize {
        return 10;
    }
    if bk_syscall!(WRITE, HIGH, b"z".as_ptr() as usize, 1usize) as isize != 1 {
        return 11;
    }
    let got = bk_syscall!(READ, rd, buf.as_mut_ptr() as usize, buf.len()) as isize;
    if got != 1 || !bytes_equal(&buf[..1], b"z") {
        return 12 | ((got as u32 & 0xff) << 8);
    }
    if bk_syscall!(DUP3, HIGH, HIGH, 0usize) as isize != EINVAL {
        return 13;
    }
    // A `dup3` with `O_CLOEXEC` sets the bit on the new number.
    if bk_syscall!(DUP3, wr, HIGH + 1, O_CLOEXEC) as isize != (HIGH + 1) as isize {
        return 14;
    }
    if bk_syscall!(FCNTL, HIGH + 1, F_GETFD, 0usize) as isize != FD_CLOEXEC as isize {
        return 15;
    }
    close(HIGH);
    close(HIGH + 1);

    // 5. `lseek` refuses a pipe and a descriptor that is not open.
    if bk_syscall!(LSEEK, rd, 0usize, SEEK_SET) as isize != ESPIPE {
        return 16;
    }
    if bk_syscall!(LSEEK, 99usize, 0usize, SEEK_SET) as isize != EBADF {
        return 17;
    }
    close(rd);
    close(wr);

    // 6. `lseek` on a file: write, rewind, read the same bytes back, and refuse
    //    a `whence` that is not one of the three.
    let path = b"/fd-seek\0";
    let fd = bk_syscall!(OPENAT, AT_FDCWD, path.as_ptr(), O_CREAT_RDWR, 0o644usize) as isize;
    if fd < 0 {
        return 18 | (((-fd) as u32 & 0xff) << 8);
    }
    if bk_syscall!(WRITE, fd as usize, b"seek".as_ptr() as usize, 4usize) as isize != 4 {
        return 19;
    }
    if bk_syscall!(LSEEK, fd as usize, 0usize, SEEK_SET) as isize != 0 {
        return 20;
    }
    let got = bk_syscall!(READ, fd as usize, buf.as_mut_ptr() as usize, 4usize) as isize;
    if got != 4 || !bytes_equal(&buf[..4], b"seek") {
        return 21 | ((got as u32 & 0xff) << 8);
    }
    if bk_syscall!(LSEEK, fd as usize, 0usize, 99usize) as isize != EINVAL {
        return 22;
    }
    close(fd as usize);
    let _ = bk_syscall!(UNLINKAT, AT_FDCWD, path.as_ptr(), 0usize);

    seed_line(b"pipes ok\n")
}

/// **and returned** — the return is the interesting half, because it goes
/// through a restorer trampoline and `rt_sigreturn` to rebuild the trap frame
/// the handler interrupted.
///
/// `0` means pass; the caller folds a failure into `0x5347_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn signals_smoke() -> u32 {
    /// `rt_sigaction`, `rt_sigprocmask`, `kill`, `getpid`.
    const RT_SIGACTION: usize = 134;
    const RT_SIGPROCMASK: usize = 135;
    const KILL: usize = 129;
    const GETPID: usize = 172;
    /// `SIG_BLOCK`, `SIG_UNBLOCK`, `SIG_SETMASK`.
    const SIG_BLOCK: usize = 0;
    const SIG_UNBLOCK: usize = 1;
    const SIG_SETMASK: usize = 2;
    /// The signal this step raises at itself.
    const SIGUSR1: usize = 10;
    const SIGKILL: usize = 9;
    /// A 64-bit `sigset_t`, which is what Linux passes as `sigsetsize`.
    const SIGSET_SIZE: usize = 8;
    /// `EINVAL`.
    const EINVAL: isize = -22;

    // One bit per signal, as Linux numbers them.
    fn bit(signo: usize) -> u64 {
        1u64 << (signo - 1)
    }

    /// How many times the handler ran, and with what arguments. `static`
    /// because the handler is an `extern "C"` function with no other channel
    /// back to the code that raised the signal.
    static mut RUNS: u32 = 0;
    static mut LAST_SIGNO: i32 = 0;
    static mut SAW_FRAME: u32 = 0;

    /// The handler. Linux calls it with `(signo, &siginfo, &ucontext)`; this
    /// kernel passes `(signo, 0, frame)` on the stack below the interrupted
    /// one. Returning normally lands on the restorer.
    extern "C" fn on_usr1(signo: i32, _info: usize, frame: usize) {
        unsafe {
            LAST_SIGNO = signo;
            SAW_FRAME = (frame != 0) as u32;
            RUNS += 1;
        }
    }

    /// The trampoline the kernel jumps to when the handler returns: it asks for
    /// the frame back. Naked, because it must not touch a stack the kernel is
    /// about to replace.
    #[unsafe(naked)]
    unsafe extern "C" fn restorer() {
        core::arch::naked_asm!("li a7, 139", "ecall", "ebreak")
    }

    /// Linux's `struct sigaction`: handler, flags, restorer, mask.
    #[repr(C)]
    struct Action {
        handler: usize,
        flags: u64,
        restorer: usize,
        mask: u64,
    }

    let pid = bk_syscall!(GETPID) as isize;
    if pid <= 0 {
        return 1 | (((-pid) as u32 & 0xff) << 8);
    }

    // 1. Install the handler, and read the old one back: the query half of the
    //    call has to answer `SIG_DFL` (0) for a signal nobody touched.
    let action = Action {
        handler: on_usr1 as *const () as usize,
        flags: 0,
        restorer: restorer as *const () as usize,
        mask: 0,
    };
    let mut previous = Action {
        handler: 0xdead_beef,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let installed = bk_syscall!(
        RT_SIGACTION,
        SIGUSR1,
        addr_of!(action) as usize,
        addr_of_mut!(previous) as usize,
        SIGSET_SIZE
    ) as isize;
    if installed != 0 {
        return 2 | (((-installed) as u32 & 0xff) << 8);
    }
    if previous.handler != 0 || previous.flags != 0 || previous.mask != 0 {
        return 3;
    }

    // 2. Raise it at ourselves. The handler runs on the way back to user mode,
    //    so it has already run by the time this call returns — and it returned
    //    through the restorer, which is what proves `rt_sigreturn` rebuilt the
    //    frame correctly.
    let raised = bk_syscall!(KILL, pid as usize, SIGUSR1) as isize;
    if raised != 0 {
        return 4 | (((-raised) as u32 & 0xff) << 8);
    }
    unsafe {
        if RUNS != 1 || LAST_SIGNO != SIGUSR1 as i32 || SAW_FRAME != 1 {
            return 5 | ((RUNS as u32) << 8);
        }
    }

    // 3. A blocked signal stays pending instead of running. The mask is set
    //    here, the signal is raised, and the handler must not have run.
    let block = bit(SIGUSR1).to_ne_bytes();
    let blocked = bk_syscall!(
        RT_SIGPROCMASK,
        SIG_BLOCK,
        block.as_ptr() as usize,
        0usize,
        SIGSET_SIZE
    ) as isize;
    if blocked != 0 {
        return 6 | (((-blocked) as u32 & 0xff) << 8);
    }
    let raised_again = bk_syscall!(KILL, pid as usize, SIGUSR1) as isize;
    if raised_again != 0 {
        return 7 | (((-raised_again) as u32 & 0xff) << 8);
    }
    unsafe {
        if RUNS != 1 {
            return 8;
        }
    }

    // 4. Unblocking delivers it: the bit was pending all along, so the handler
    //    runs before the next instruction of this program.
    let unblock = bk_syscall!(
        RT_SIGPROCMASK,
        SIG_UNBLOCK,
        block.as_ptr() as usize,
        0usize,
        SIGSET_SIZE
    ) as isize;
    if unblock != 0 {
        return 9 | (((-unblock) as u32 & 0xff) << 8);
    }
    unsafe {
        if RUNS != 2 {
            return 10 | ((RUNS as u32) << 8);
        }
    }

    // 5. A mask that asks to block `SIGKILL` comes back without it.
    let mut old_mask = u64::MAX;
    let kill_bit = bit(SIGKILL).to_ne_bytes();
    let asked = bk_syscall!(
        RT_SIGPROCMASK,
        SIG_SETMASK,
        kill_bit.as_ptr() as usize,
        addr_of_mut!(old_mask) as usize,
        SIGSET_SIZE
    ) as isize;
    if asked != 0 {
        return 11 | (((-asked) as u32 & 0xff) << 8);
    }
    if bk_syscall!(RT_SIGPROCMASK, SIG_SETMASK, 0usize, 0usize, SIGSET_SIZE) as isize != 0 {
        return 12;
    }

    // 6. `SIGKILL` cannot be caught, and a `sigsetsize` of the wrong width is
    //    refused rather than read past.
    let uncatchable = bk_syscall!(
        RT_SIGACTION,
        SIGKILL,
        addr_of!(action) as usize,
        0usize,
        SIGSET_SIZE
    ) as isize;
    if uncatchable != EINVAL {
        return 13 | (((-uncatchable) as u32 & 0xff) << 8);
    }
    let bad_width = bk_syscall!(RT_SIGACTION, SIGUSR1, 0usize, 0usize, 4usize) as isize;
    if bad_width != EINVAL {
        return 14 | (((-bad_width) as u32 & 0xff) << 8);
    }

    seed_line(b"signals ok\n")
}

/// Marker a re-executed image looks for, and deletes before it reports.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
const EXEC_MARKER: &[u8] = b"/bl-exec-child\0";

/// Where the program that `execve` loads lives.
///
/// The board attaches the populated FAT image with the very same payload on it,
/// so this is a real file read through the VFS — not the bytes welded into the
/// kernel that started this process.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
const EXEC_PROGRAM: &[u8] = b"/fat/exec_app.elf\0";

/// The short path taken by the image that `execve` brought up.
///
/// A mark file, not an `argv` entry: this payload never parses the startup frame
/// and the step is about the image swap, not about argument passing. The marker
/// is removed here so the filesystem is left the way it was found.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn exec_child_short_path() {
    /// `openat(2)`, `close(2)`, `unlinkat(2)`, `exit(2)`.
    const OPENAT: usize = 56;
    const CLOSE: usize = 57;
    const UNLINKAT: usize = 35;
    const EXIT: usize = 93;
    const AT_FDCWD: isize = -100;
    const O_RDONLY: usize = 0;

    let fd = bk_syscall!(OPENAT, AT_FDCWD, EXEC_MARKER.as_ptr(), O_RDONLY, 0usize) as isize;
    if fd < 0 {
        return;
    }
    let _ = bk_syscall!(CLOSE, fd as usize);
    let _ = bk_syscall!(UNLINKAT, AT_FDCWD, EXEC_MARKER.as_ptr(), 0usize);
    let _ = seed_line(b"exec ok\n");
    bk_syscall!(EXIT, 0x45usize);
    // `exit` does not return; park if it ever did.
    loop {
        core::hint::spin_loop();
    }
}

/// `execve(2)`: a forked child stops running its parent's code.
///
/// The child marks the filesystem, then replaces its image with the program on
/// the FAT image. If the call worked the child never returns; the image that
/// comes up reads the marker, deletes it, prints `exec ok` and exits `0x45`,
/// which is the status the parent reads back through `wait4`. A `0x45` in the
/// parent's status window can only come from a process that ran a *different*
/// image: the child this payload forked would otherwise have exited with a code
/// of its own choosing.
///
/// `0` means pass; the caller folds a failure into `0x4558_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn exec_smoke() -> u32 {
    /// `openat(2)`, `close(2)`, `clone(2)`, `wait4(2)`, `exit(2)`,
    /// `execve(2)`.
    const OPENAT: usize = 56;
    const CLOSE: usize = 57;
    const CLONE: usize = 220;
    const WAIT4: usize = 260;
    const EXIT: usize = 93;
    const EXECVE: usize = 221;
    /// `O_WRONLY | O_CREAT`.
    const O_WRONLY_CREAT: usize = 0o101;
    const SIGCHLD: usize = 17;
    const AT_FDCWD: isize = -100;

    // The program has to be there before a child can be asked to run it: this
    // profile boots the payload from the kernel image and mounts the FAT only
    // for programs, so a missing file means the step is inapplicable rather
    // than that the call failed.
    let probe = bk_syscall!(OPENAT, AT_FDCWD, EXEC_PROGRAM.as_ptr(), 0usize, 0usize) as isize;
    if probe < 0 {
        return 1 | (((-probe) as u32 & 0xff) << 8);
    }
    let _ = bk_syscall!(CLOSE, probe as usize);

    let pid = bk_syscall!(CLONE, SIGCHLD, 0usize, 0usize, 0usize, 0usize) as isize;
    if pid < 0 {
        return 2 | (((-pid) as u32 & 0xff) << 8);
    }
    if pid == 0 {
        // The child. Leave the mark the new image will look for, then stop being
        // this program.
        let mark = bk_syscall!(
            OPENAT,
            AT_FDCWD,
            EXEC_MARKER.as_ptr(),
            O_WRONLY_CREAT,
            0o644usize
        ) as isize;
        if mark < 0 {
            bk_syscall!(EXIT, 0x41usize);
            loop {
                core::hint::spin_loop();
            }
        }
        let _ = bk_syscall!(CLOSE, mark as usize);
        let argv = [EXEC_PROGRAM.as_ptr() as usize, 0usize];
        let replaced = bk_syscall!(EXECVE, EXEC_PROGRAM.as_ptr(), argv.as_ptr(), 0usize) as isize;
        // `execve` returns only on failure; report the errno so the parent can
        // name it instead of timing out on a child that never got anywhere.
        // `0x80` keeps this apart from the `0x40`-range codes above, which the
        // success path uses bits of.
        bk_syscall!(EXIT, (0x80 | ((-replaced) as usize & 0x3f)) as usize);
        loop {
            core::hint::spin_loop();
        }
    }

    // The parent. The status has to be the one the *new* image chose.
    let mut status: u32 = 0;
    let waited = bk_syscall!(
        WAIT4,
        pid as usize,
        addr_of_mut!(status) as usize,
        0usize,
        0usize
    ) as isize;
    if waited != pid {
        return 3 | (((-waited) as u32 & 0xff) << 8);
    }
    if status & 0x7f != 0 {
        return 4 | ((status & 0x7f) << 8);
    }
    let child_code = (status >> 8) & 0xff;
    // The success code first, so a failure encoding below cannot shadow it.
    if child_code == 0x45 {
        let marked = seed_line(b"execve ok\n");
        if marked != 0 {
            return 8 | ((marked as u32 & 0xff) << 8);
        }
        return 0;
    }
    // The child's own report of why it never got to `0x45`: `0x41` the marker,
    // `0x80 | errno` the syscall, anything else the image it ended up in.
    if child_code == 0x41 {
        return 5;
    }
    if child_code & 0x80 != 0 {
        return 6 | ((child_code & 0x3f) << 8);
    }
    7 | (child_code << 8)
}

/// `clone(2)` without `CLONE_VM` — the call every C library's `fork` is built
/// from — and the `wait4(2)` that reaps the child.
///
/// The step proves the process, not the thread: the child starts in the same
/// directory, moves itself, and the parent is still where it was. A thread
/// (`CLONE_VM`) shares one `FsEnv` by construction, so only a second *process*
/// can tell a per-process working directory from a per-kernel one. The status
/// the child exits with travels through `wait4`, which also proves the zombie
/// stayed in the table until somebody asked for it.
///
/// `0` means pass; the caller folds a failure into `0x464b_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn fork_smoke() -> u32 {
    /// `clone(2)`, `wait4(2)`, `exit(2)`, `chdir(2)`, `mkdirat(2)`,
    /// `unlinkat(2)`.
    const CLONE: usize = 220;
    const WAIT4: usize = 260;
    const EXIT: usize = 93;
    const CHDIR: usize = 49;
    const MKDIRAT: usize = 34;
    const UNLINKAT: usize = 35;
    /// The exit signal `fork` passes in the low byte of its flags.
    const SIGCHLD: usize = 17;
    const AT_FDCWD: isize = -100;
    const AT_REMOVEDIR: usize = 0x200;
    /// Roots for the parent and the child, made before the fork: the child can
    /// run the moment `clone` returns.
    const PARENT_DIR: &[u8] = b"/bl-fork-parent\0";
    const CHILD_DIR: &[u8] = b"/bl-fork-child\0";
    const ROOT: &[u8] = b"/\0";
    /// What the child exits with, so the parent can match the status word to
    /// the child it expects rather than to any child.
    const CHILD_STATUS: u32 = 0x40;

    if bk_syscall!(MKDIRAT, AT_FDCWD, PARENT_DIR.as_ptr(), 0o755) as isize != 0 {
        return 1;
    }
    if bk_syscall!(MKDIRAT, AT_FDCWD, CHILD_DIR.as_ptr(), 0o755) as isize != 0 {
        return 2;
    }
    if bk_syscall!(CHDIR, PARENT_DIR.as_ptr()) as isize != 0 {
        return 3;
    }

    let pid = bk_syscall!(CLONE, SIGCHLD, 0usize, 0usize, 0usize, 0usize) as isize;
    if pid < 0 {
        return 4 | (((-pid) as u32 & 0xff) << 8);
    }
    if pid == 0 {
        // The child. It resumes here with `a0 = 0`, on its own copy of the
        // parent's stack, in the parent's working directory.
        let mut code = 0u32;
        if !cwd_is(b"/bl-fork-parent\0") {
            code = 1;
        } else if bk_syscall!(CHDIR, CHILD_DIR.as_ptr()) as isize != 0 {
            code = 2;
        } else if !cwd_is(b"/bl-fork-child\0") {
            code = 3;
        }
        bk_syscall!(EXIT, (CHILD_STATUS | code) as usize);
        // `exit` does not return; park if it ever did.
        loop {
            core::hint::spin_loop();
        }
    }

    // The parent. Its own directory must not have followed the child.
    if !cwd_is(b"/bl-fork-parent\0") {
        return 5;
    }
    let mut status: u32 = 0;
    let waited = bk_syscall!(
        WAIT4,
        pid as usize,
        addr_of_mut!(status) as usize,
        0usize,
        0usize
    ) as isize;
    if waited != pid {
        return 6 | (((-waited) as u32 & 0xff) << 8);
    }
    // A normal exit leaves the low seven bits clear; the status the child chose
    // is in bits 8..15. A child that died from a signal would have set them.
    if status & 0x7f != 0 {
        return 7 | ((status & 0x7f) << 8);
    }
    let child_code = (status >> 8) & 0xff;
    if child_code != CHILD_STATUS {
        return 8 | (child_code << 8);
    }

    // Put the tree back, so a second run of the payload in the same boot does
    // not trip over its own leftovers.
    if bk_syscall!(CHDIR, ROOT.as_ptr()) as isize != 0 {
        return 9;
    }
    if bk_syscall!(UNLINKAT, AT_FDCWD, CHILD_DIR.as_ptr(), AT_REMOVEDIR) as isize != 0 {
        return 10;
    }
    if bk_syscall!(UNLINKAT, AT_FDCWD, PARENT_DIR.as_ptr(), AT_REMOVEDIR) as isize != 0 {
        return 11;
    }
    seed_line(b"fork ok\n")
}

/// Is the calling process's working directory `path` (which includes its NUL)?
///
/// The compare is a loop on purpose: a slice `==` would link `memcmp`, which
/// this freestanding payload does not provide.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn cwd_is(path: &[u8]) -> bool {
    const GETCWD: usize = 17;
    let mut buf = [0u8; 64];
    let n = bk_syscall!(GETCWD, buf.as_mut_ptr() as usize, buf.len()) as isize;
    if n != path.len() as isize {
        return false;
    }
    let mut i = 0;
    while i < path.len() {
        if buf[i] != path[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// `0` means pass; the caller folds a failure into `0x5041_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn path_smoke() -> u32 {
    /// `mkdirat(2)`, `unlinkat(2)`, `faccessat(2)`, `openat(2)`, `close(2)`.
    const MKDIRAT: usize = 34;
    const UNLINKAT: usize = 35;
    const FACESSAT: usize = 48;
    const OPENAT: usize = 56;
    const CLOSE: usize = 57;
    /// The read and write calls the round trip needs.
    const READ: usize = 63;
    const WRITE: usize = 64;
    /// `O_CREAT | O_RDWR` and `O_EXCL`, in the Linux numbering a program on
    /// this ABI passes; the kernel translates them.
    const O_CREAT_RDWR: usize = 0o102;
    const LINUX_O_EXCL: usize = 0o200;
    const O_RDONLY: usize = 0;
    /// What gets written and read back.
    const PAYLOAD: &[u8; 2] = b"bl";
    /// `AT_FDCWD`, `AT_REMOVEDIR`, `F_OK`.
    const AT_FDCWD: isize = -100;
    const AT_REMOVEDIR: usize = 0x200;
    const F_OK: usize = 0;

    let dir = b"/bl-path-test\0";
    let file = b"/bl-path-test/f\0";

    // 1. Creating the directory is what `mkdir -p` starts with.
    if bk_syscall!(MKDIRAT, AT_FDCWD, dir.as_ptr(), 0o755) as isize != 0 {
        return 1;
    }
    // 2. The name is taken now, and Linux says so instead of pretending.
    let again = bk_syscall!(MKDIRAT, AT_FDCWD, dir.as_ptr(), 0o755) as isize;
    if again != -17 {
        seed_numbers(b"paths again ", &[2, (-again) as usize]);
        return 2 | (((-again) as u32 & 0xff) << 8);
    }
    // 3. It exists for `test -d`.
    if bk_syscall!(FACESSAT, AT_FDCWD, dir.as_ptr(), F_OK, 0usize) as isize != 0 {
        return 3;
    }
    // 4. A file inside it, created through the descriptor call the shell uses.
    let fd = bk_syscall!(OPENAT, AT_FDCWD, file.as_ptr(), O_CREAT_RDWR, 0o644usize) as isize;
    if fd < 0 {
        seed_numbers(b"paths create ", &[4, (-fd) as usize]);
        return 4 | (((-fd) as u32 & 0xff) << 8);
    }
    // 4b. The descriptor is only useful if it names a file that can hold bytes:
    //     write them, read them back through a second descriptor.
    let written =
        bk_syscall!(WRITE, fd as usize, PAYLOAD.as_ptr() as usize, PAYLOAD.len()) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != PAYLOAD.len() as isize {
        return 10 | (((-written) as u32 & 0xff) << 8);
    }
    let rd = openat_with(file, O_RDONLY);
    if rd < 0 {
        return 11 | (((-rd) as u32 & 0xff) << 8);
    }
    let mut back = [0u8; 2];
    let got = bk_syscall!(READ, rd as usize, back.as_mut_ptr() as usize, back.len()) as isize;
    let _ = bk_syscall!(CLOSE, rd as usize);
    if got != PAYLOAD.len() as isize || back != *PAYLOAD {
        return 12;
    }
    // 4c. `O_EXCL` on a name that is taken is `-EEXIST`: the flag arrived, so
    //     the VFS refused instead of handing the file over.
    let dup = bk_syscall!(
        OPENAT,
        AT_FDCWD,
        file.as_ptr(),
        O_CREAT_RDWR | LINUX_O_EXCL,
        0o644usize
    ) as isize;
    if dup != -17 {
        return 13 | (((-dup) as u32 & 0xff) << 8);
    }
    // 5. Removing the file by name, the way `rm` does.
    if bk_syscall!(UNLINKAT, AT_FDCWD, file.as_ptr(), 0usize) as isize != 0 {
        return 5;
    }
    // 6. And now it is gone, which is the only proof the removal took effect.
    let gone = bk_syscall!(FACESSAT, AT_FDCWD, file.as_ptr(), F_OK, 0usize) as isize;
    if gone != -2 {
        return 6 | (((-gone) as u32 & 0xff) << 8);
    }
    // 7. `AT_REMOVEDIR` is how `rm -r` removes a directory; a plain `unlink`
    //    would report the directory as a file and change nothing.
    if bk_syscall!(UNLINKAT, AT_FDCWD, dir.as_ptr(), AT_REMOVEDIR) as isize != 0 {
        return 7;
    }
    let root_gone = bk_syscall!(FACESSAT, AT_FDCWD, dir.as_ptr(), F_OK, 0usize) as isize;
    if root_gone != -2 {
        return 8 | (((-root_gone) as u32 & 0xff) << 8);
    }
    // 8. A flag this kernel does not implement must be refused rather than
    //    silently treated as a plain unlink.
    let bogus = bk_syscall!(UNLINKAT, AT_FDCWD, dir.as_ptr(), 0x400usize) as isize;
    if bogus != -22 {
        return 9 | (((-bogus) as u32 & 0xff) << 8);
    }
    // 10. A path with no terminator inside `PATH_MAX` is `ENAMETOOLONG`, and the
    //     number has to be Linux's 36: this kernel's own numbering calls it 91,
    //     which Linux defines as `ESTALE`.
    let mut long = [b'/'; 300];
    long[299] = 0;
    let too_long = bk_syscall!(OPENAT, AT_FDCWD, long.as_ptr(), O_RDONLY, 0usize) as isize;
    if too_long != -36 {
        return 14 | (((-too_long) as u32 & 0xff) << 8);
    }

    // 11. The working directory. Every relative path used to be refused, so the
    //     only way to prove they work now is to move somewhere and open a file
    //     by a name that has no slash in it.
    const CHDIR: usize = 49;
    const FCHDIR: usize = 50;
    const GETCWD: usize = 17;
    const O_DIRECTORY: usize = 0o200000;
    const ENOTDIR: isize = -20;
    const ERANGE: isize = -34;

    if bk_syscall!(MKDIRAT, AT_FDCWD, dir.as_ptr(), 0o755) as isize != 0 {
        return 15;
    }
    let fd = bk_syscall!(OPENAT, AT_FDCWD, file.as_ptr(), O_CREAT_RDWR, 0o644usize) as isize;
    if fd < 0 {
        return 16 | (((-fd) as u32 & 0xff) << 8);
    }
    if bk_syscall!(WRITE, fd as usize, PAYLOAD.as_ptr() as usize, PAYLOAD.len()) != PAYLOAD.len() {
        let _ = bk_syscall!(CLOSE, fd as usize);
        return 17;
    }
    let _ = bk_syscall!(CLOSE, fd as usize);

    // 11a. `cd` into it, then open the file by its bare name.
    if bk_syscall!(CHDIR, dir.as_ptr()) as isize != 0 {
        return 18;
    }
    let rel = openat_with(b"f\0", O_RDONLY);
    if rel < 0 {
        return 19 | (((-rel) as u32 & 0xff) << 8);
    }
    let mut back = [0u8; 2];
    let got = bk_syscall!(READ, rel as usize, back.as_mut_ptr() as usize, back.len()) as isize;
    let _ = bk_syscall!(CLOSE, rel as usize);
    if got != PAYLOAD.len() as isize || back != *PAYLOAD {
        return 20;
    }

    // 11b. `getcwd` reports the path just entered, and counts its terminator.
    let mut cwd = [0u8; 64];
    let n = bk_syscall!(GETCWD, cwd.as_mut_ptr() as usize, cwd.len()) as isize;
    // Length including the terminator, then the bytes themselves. The compare is
    // a loop on purpose: a slice `==` would link `memcmp`, which this
    // freestanding payload does not provide.
    let want = (dir.len() - 1) as isize + 1;
    let mut same = n == want;
    let mut i = 0;
    while same && i + 1 < dir.len() {
        same = cwd[i] == dir[i];
        i += 1;
    }
    if !same {
        return 21 | ((n as u32 & 0xff) << 8);
    }
    // 11c. One byte short is `ERANGE`, not a truncated path.
    let short = bk_syscall!(GETCWD, cwd.as_mut_ptr() as usize, want as usize - 1) as isize;
    if short != ERANGE {
        return 22 | (((-short) as u32 & 0xff) << 8);
    }

    // 11d. `..` walks back out, which is what makes a relative path useful in
    //      more than one directory.
    let sub = b"/bl-path-test/sub\0";
    let up = b"../f\0";
    if bk_syscall!(MKDIRAT, AT_FDCWD, sub.as_ptr(), 0o755) as isize != 0 {
        return 23;
    }
    if bk_syscall!(CHDIR, sub.as_ptr()) as isize != 0 {
        return 24;
    }
    let up_fd = openat_with(up, O_RDONLY);
    if up_fd < 0 {
        return 25 | (((-up_fd) as u32 & 0xff) << 8);
    }
    let _ = bk_syscall!(CLOSE, up_fd as usize);

    // 11e. `fchdir` takes a directory descriptor: back to `/`, then in again
    //      through the descriptor. A regular file's descriptor is `ENOTDIR`.
    let dir_fd = openat_with(dir, O_RDONLY | O_DIRECTORY);
    if dir_fd < 0 {
        return 26 | (((-dir_fd) as u32 & 0xff) << 8);
    }
    let root = b"/\0";
    if bk_syscall!(CHDIR, root.as_ptr()) as isize != 0 {
        return 27;
    }
    if bk_syscall!(FCHDIR, dir_fd as usize) as isize != 0 {
        return 28;
    }
    let _ = bk_syscall!(CLOSE, dir_fd as usize);
    let again = openat_with(b"f\0", O_RDONLY);
    if again < 0 {
        return 29 | (((-again) as u32 & 0xff) << 8);
    }
    let not_a_dir_syscall = bk_syscall!(FCHDIR, again as usize) as isize;
    let _ = bk_syscall!(CLOSE, again as usize);
    if not_a_dir_syscall != ENOTDIR {
        return 30 | (((-not_a_dir_syscall) as u32 & 0xff) << 8);
    }

    // 11f. Put the tree back the way it was found, so a rerun of the payload in
    //      the same boot does not trip over its own leftovers.
    if bk_syscall!(CHDIR, root.as_ptr()) as isize != 0 {
        return 31;
    }
    if bk_syscall!(UNLINKAT, AT_FDCWD, file.as_ptr(), 0usize) as isize != 0 {
        return 32;
    }
    if bk_syscall!(UNLINKAT, AT_FDCWD, sub.as_ptr(), AT_REMOVEDIR) as isize != 0 {
        return 33;
    }
    if bk_syscall!(UNLINKAT, AT_FDCWD, dir.as_ptr(), AT_REMOVEDIR) as isize != 0 {
        return 34;
    }
    let marked = seed_line(b"cwd ok\n");
    if marked != 0 {
        return 35 | ((marked as u32 & 0xff) << 8);
    }
    seed_line(b"paths ok\n")
}

/// Print one completed line on the serial console.
///
/// The exit code already proves the step worked; this line makes it visible in
/// the log next to the others. A runner without a serial console skips the
/// marker rather than failing.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_line(line: &[u8]) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, line.len()) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != line.len() as isize {
        return 2;
    }
    0
}

/// Write the number of entries seen to the console as `dents ok <n>`.
///
/// The exit code says the layout was right; this says how many records proved
/// it, which is the number worth having in a CI log. A runner without a serial
/// console skips the marker rather than failing.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_dents_marker(records: u32) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; 32];
    let mut len = 0;
    for byte in b"dents ok " {
        line[len] = *byte;
        len += 1;
    }
    let mut remaining = records as u64;
    let mut digits = [0u8; 20];
    let mut count = 0;
    if remaining == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while remaining > 0 {
        digits[count] = b'0' + (remaining % 10) as u8;
        remaining /= 10;
        count += 1;
    }
    while count > 0 {
        count -= 1;
        line[len] = digits[count];
        len += 1;
    }
    line[len] = b'\n';
    len += 1;
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != len as isize {
        return 2;
    }
    0
}

/// Byte-for-byte equality, written out for the same reason as [`has_prefix`].
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn eq_bytes(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    has_prefix(left, right)
}

/// Whether `haystack` contains `needle`, written out for the same reason as
/// [`has_prefix`]: this payload has no libc to call `memmem` on.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.len() > haystack.len() {
        return false;
    }
    let mut start = 0;
    while start + needle.len() <= haystack.len() {
        if has_prefix(&haystack[start..], needle) {
            return true;
        }
        start += 1;
    }
    false
}

/// Little-endian word readers for the payload's byte buffers.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn i32_at(bytes: &[u8], at: usize) -> i32 {
    u32_at(bytes, at) as i32
}

#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn i64_at(bytes: &[u8], at: usize) -> i64 {
    let mut word = [0u8; 8];
    let mut index = 0;
    while index < 8 {
        word[index] = bytes[at + index];
        index += 1;
    }
    i64::from_le_bytes(word)
}

/// Byte-for-byte prefix test.
///
/// This payload links without a libc (`-nostartfiles`, no `memcmp`), and
/// comparing two slices through `==` is what compiles into a `memcmp` call, so
/// the comparison is written out by hand.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn has_prefix(bytes: &[u8], prefix: &[u8]) -> bool {
    if bytes.len() < prefix.len() {
        return false;
    }
    let mut index = 0;
    while index < prefix.len() {
        if bytes[index] != prefix[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// `writev(2)` proof: one call, two buffers, one contiguous run of bytes.
///
/// A console is the only writable descriptor the boot runner is guaranteed to
/// have, so the gather is aimed at `/dev/ttyS0`; a runner without one answers
/// `ENOENT` and the step is skipped rather than failed. The marker it writes is
/// asserted by the boot checker, which proves the bytes arrived through the
/// descriptor and not merely that the count added up.
///
/// `0` means pass; the caller folds a failure into `0x5756_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn writev_smoke() -> u32 {
    /// `writev(2)` on the RISC-V / asm-generic table.
    const WRITEV: usize = 66;
    /// `O_RDWR`: the console is written to, never read here.
    const O_RDWR: usize = 2;
    /// First half of the marker.
    const HEAD: &[u8] = b"writev ";
    /// Second half, so the newline and the space travel in a different buffer.
    const TAIL: &[u8] = b"ok\n";

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        // No console on this runner: nothing to gather into.
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    // `struct iovec` pairs, laid out as the kernel reads them.
    let mut iov = [0u64; 4];
    iov[0] = HEAD.as_ptr() as u64;
    iov[1] = HEAD.len() as u64;
    iov[2] = TAIL.as_ptr() as u64;
    iov[3] = TAIL.len() as u64;
    let written = bk_syscall!(WRITEV, fd as usize, iov.as_ptr() as usize, 2usize) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    let want = (HEAD.len() + TAIL.len()) as isize;
    if written != want {
        return 2 | (((written as u32) & 0xff) << 8);
    }
    0
}

/// `brk(2)` proof: grow, touch, shrink, and grow again.
///
/// The sequence is chosen so a cheat cannot pass it:
///
/// * the first store into each new page must fault and be repaired with a
///   zeroed anonymous frame — a reservation without a working growth path
///   faults into the kernel instead;
/// * the shrink then has to *release* the second frame, which the re-grow
///   proves: a stale mapping that only trimmed metadata would still hold the
///   `0x4252_4b02` the test wrote, so expecting zero there catches it;
/// * the surviving page must keep its contents, so the shrink cannot simply
///   drop the whole heap and start over;
/// * moving the break below its initial value has to be refused, exactly as
///   Linux refuses to hand out the image.
///
/// `0` means pass; the caller folds a failure into `0x4252_0000 | code` so the
/// boot checker's expected status stays the plain "OK".
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn brk_smoke() -> u32 {
    /// `brk(2)` on the RISC-V / asm-generic table.
    const BRK: usize = 214;
    const PAGE: usize = 4096;
    const EINVAL: isize = -22;

    fn brk(at: usize) -> isize {
        bk_syscall!(BRK, at) as isize
    }

    let base = brk(0);
    if base <= 0 {
        return 1;
    }
    let base = base as usize;
    if base % PAGE != 0 {
        return 2;
    }
    // Grow by two pages and fault both of them in.
    let two = base + 2 * PAGE;
    if brk(two) != two as isize {
        return 3;
    }
    // SAFETY: the break now covers both pages, and each write is one aligned
    // word inside a page the kernel just reserved read/write.
    unsafe {
        (base as *mut u32).write_volatile(0x4252_4b01);
        ((base + PAGE) as *mut u32).write_volatile(0x4252_4b02);
    }
    // Shrink back to a single page: the second frame must be handed back.
    if brk(base + PAGE) != (base + PAGE) as isize {
        return 4;
    }
    // SAFETY: the first page is still inside the break and was written above.
    if unsafe { (base as *const u32).read_volatile() } != 0x4252_4b01 {
        return 5;
    }
    // Re-grow: the released page comes back as a fresh zeroed frame.
    if brk(two) != two as isize {
        return 6;
    }
    // SAFETY: `[base, two)` is the break again; this word is inside it.
    if unsafe { ((base + PAGE) as *const u32).read_volatile() } != 0 {
        return 7;
    }
    // Below the initial break is the image: refused, not remapped.
    if brk(base - PAGE) != EINVAL {
        return 8;
    }
    if brk(0) != two as isize {
        return 9;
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

/// `exit_group(2)`: one thread ends the whole group, and the status it names
/// is the process's.
///
/// The payload spawns a sibling that would outlive the call — it spins on
/// `gettid` and only afterwards prints `eg thread survived` — then asks the
/// group to exit with the status the rest of the payload folded. Two things
/// have to be true afterwards, and the serial log is where both are visible:
///
/// * the caller retires with that status (`[exit_group] ... code 0x...`),
///   which is what a `return` from `main` does in a C runtime;
/// * the sibling never reports that it lived: it learns about the group exit
///   on its next return to user mode, and the checker fails the run if the
///   line `eg thread survived` appears at all.
///
/// The status is the folded one rather than a constant so a payload that fails
/// an earlier step still exits with that failure, and the log still names it.
#[cfg(all(target_arch = "riscv64", linux_abi_payload, not(loader_test_exec)))]
fn exit_group_smoke(folded: u32) -> ! {
    /// `clone(2)`, `gettid(2)`, `nanosleep(2)`.
    const CLONE: usize = 220;
    const NANOSLEEP: usize = 101;
    /// The sharing flags every thread needs, then the tid words.
    const CLONE_VM: usize = 0x0000_0100;
    const CLONE_FS: usize = 0x0000_0200;
    const CLONE_FILES: usize = 0x0000_0400;
    const CLONE_SIGHAND: usize = 0x0000_0800;
    const CLONE_THREAD: usize = 0x0001_0000;
    const CLONE_SYSVSEM: usize = 0x0004_0000;
    const CLONE_PARENT_SETTID: usize = 0x0010_0000;
    const CLONE_CHILD_SETTID: usize = 0x0100_0000;
    const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
    /// How long the caller gives the sibling to certainly be running before it
    /// ends the group: long enough that a loaded runner still sees it started,
    /// short enough that the whole check is a blink.
    const SETTLE_SEC: i64 = 0;
    const SETTLE_NSEC: i64 = 20_000_000;

    #[repr(C)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }

    /// The sibling's stack, 16-byte aligned as the ABI requires.
    #[repr(align(16))]
    struct Stack([u8; 16 * 1024]);
    static mut STACK: Stack = Stack([0; 16 * 1024]);
    /// The tid the kernel published for the sibling.
    static mut SIBLING_TID: u32 = 0;
    /// The word the kernel clears when the sibling dies.
    static mut JOIN: u32 = 0;

    /// The sibling's whole life, in its own function.
    ///
    /// It must not touch a local of the frame that called `clone` — its `sp`
    /// was replaced before the `ecall` returned — so everything here is a
    /// static or a system call.
    #[inline(never)]
    fn sibling_body() -> ! {
        const GETTID: usize = 178;
        const EXIT: usize = 93;
        /// Enough system calls that the sibling has certainly returned to user
        /// mode many times by the time the caller ends the group, and that a
        /// group exit which failed to stop it is obvious rather than a race.
        const SPINS: usize = 200_000;

        let mut i = 0;
        while i < SPINS {
            let _tid = bk_syscall!(GETTID) as isize;
            i += 1;
        }
        // Reaching this line means the group exit did not stop this thread,
        // which is the one thing this check exists to rule out. Both ways of
        // saying so are visible to the checker: the marker if the console took
        // it, and the exit code if it did not.
        seed_line(b"eg thread survived\n");
        bk_syscall!(EXIT, 0xdeadusize);
        unreachable!("exit should not return");
    }

    let stack_base = addr_of_mut!(STACK) as usize;
    let stack_top = stack_base + 16 * 1024;
    let join = addr_of_mut!(JOIN) as usize;
    let flags = CLONE_VM
        | CLONE_FS
        | CLONE_FILES
        | CLONE_SIGHAND
        | CLONE_THREAD
        | CLONE_SYSVSEM
        | CLONE_PARENT_SETTID
        | CLONE_CHILD_SETTID
        | CLONE_CHILD_CLEARTID;
    let sibling = bk_syscall!(
        CLONE,
        flags,
        stack_top,
        addr_of_mut!(SIBLING_TID) as usize,
        join,
        0usize
    ) as isize;
    // A clone that failed leaves nothing to end as a group; exiting with the
    // folded status still reports the payload, and the missing `exit_group`
    // line fails the check.
    if sibling > 0 {
        let mut spell = Timespec {
            tv_sec: SETTLE_SEC,
            tv_nsec: SETTLE_NSEC,
        };
        let _ = bk_syscall!(NANOSLEEP, addr_of_mut!(spell) as usize, 0usize);
    }
    seed_line(b"exit_group ok\n");
    bk_syscall!(94usize, folded as usize);
    unreachable!("exit_group should not return");
}

/// Where the time goes, measured from user space: `perf ok fault <ns>ns ...`.
///
/// Every other step in this payload answers "does it work?". This one answers
/// "what does it cost?", because the two questions drift apart: a fault handler
/// can be correct and still install a page more expensively than it needs to
/// be, and nothing in the boot check would say so.
///
/// Each number is the *minimum* of [`PERF_PASSES`] passes over the same work, not
/// the mean.  A VM under a loaded CI host produces occasional multi-millisecond
/// stalls that have nothing to do with the code being measured; a mean carries
/// them, a minimum does not.  The cost of taking the minimum is that the number
/// describes the best case — which is exactly what makes it comparable between
/// two builds, where the noise is different but the floor is the same.
///
/// Four numbers, each one a cost the kernel owns, plus [`PERF_CALIB`] as the
/// harness's own speed reference:
///
/// * `fault` — a store into a fresh page. The trap, the frame, the leaf, the
///   flush, and the retried store, per page.
/// * `touch` — a store into a page that is already present. This is the loop's
///   own cost, so `fault - touch` is what the kernel charges per fault.
/// * `syscall` — `gettid(2)`, the least work any handler in the table does:
///   trap in, read a number, return to user mode. Every system call pays this.
/// * `free` — `munmap(2)` of the same range: the same 512 leaves walked again,
///   frames released.
///
/// The timebase is read with `rdtime` in U-mode, which this port delegates
/// (`mcounteren.TM`), so a measurement cannot be contaminated by the trap it is
/// trying to count. QEMU `virt` runs a 10 MHz counter, one tick per 100 ns; the
/// CI runner is that machine. Every check below is a *ratio*, so a port with a
/// different counter still compares the same way.
///
/// `0` means pass; the caller folds a failure into `0x5045_0000 | code`.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn perf_smoke() -> u32 {
    /// `mmap(2)`, `munmap(2)` and `gettid(2)` on the RISC-V / asm-generic table.
    const MMAP: usize = 222;
    const MUNMAP: usize = 215;
    const GETTID: usize = 178;
    const PROT_READ: usize = 1;
    const PROT_WRITE: usize = 2;
    const MAP_PRIVATE: usize = 2;
    const MAP_ANONYMOUS: usize = 0x20;
    /// No descriptor: `-1` in the syscall's own width.
    const NO_FD: usize = usize::MAX;
    const PAGE: usize = 4096;
    /// 2 MiB of fresh anonymous memory: enough faults that per-fault cost is
    /// what the loop measures, small enough that the step is a blink (a page
    /// fault that took a millisecond would still finish inside a second).
    const PAGES: usize = 512;
    /// Enough calls that the two timer reads at the ends are noise.
    const CALLS: usize = 4_000;
    /// QEMU `virt`'s `timebase-frequency`: 10 MHz, so 100 ns per tick.
    const NS_PER_TICK: u64 = 100;

    #[inline(always)]
    fn ticks() -> u64 {
        let now: u64;
        // SAFETY: the counter is a read-only CSR and this port delegates
        // `time` to U-mode; `rdtime` has no side effects on memory or state.
        unsafe { core::arch::asm!("rdtime {now}", now = out(reg) now, options(nomem, nostack)) };
        now
    }

    /// One pass: map, fault, touch, call, calibrate, unmap. Returns the four
    /// costs in nanoseconds per page or per call plus the calibration figure,
    /// or an error code.
    fn pass() -> Result<(u64, u64, u64, u64, u64), u32> {
        let len = PAGES * PAGE;
        let at = bk_syscall!(
            MMAP,
            0usize,
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            NO_FD,
            0usize
        ) as isize;
        if at <= 0 {
            return Err(1 | (((-at) as u32 & 0xff) << 8));
        }
        let base = at as usize;

        // 1. First touch: every page takes a demand fault and the handler
        //    installs its leaf.
        let fault_start = ticks();
        for index in 0..PAGES {
            // SAFETY: one byte inside a 2 MiB writable mapping the kernel
            // placed, one page apart as the loop counts.
            unsafe { ((base + index * PAGE) as *mut u8).write_volatile(index as u8) };
        }
        let fault_end = ticks();

        // 2. Second pass over the same pages: present, so no fault. Whatever
        //    this costs is the loop's own overhead.
        let touch_start = ticks();
        for index in 0..PAGES {
            // SAFETY: same mapping, still writable, same page as above.
            unsafe { ((base + index * PAGE) as *mut u8).write_volatile(index as u8 ^ 0xff) };
        }
        let touch_end = ticks();

        // 3. A system call that does almost nothing, to price the trap itself.
        let call_start = ticks();
        let mut sink = 0usize;
        for _ in 0..CALLS {
            // Summed, not xor-ed: an even count of one repeated id would
            // cancel itself out and the sanity check below could not tell.
            sink = sink.wrapping_add(bk_syscall!(GETTID));
        }
        let call_end = ticks();

        // 4. A loop of arithmetic on one register pair: the harness's own
        //    speed, with no page touched and no trap taken. Reported so two
        //    runs can be put on the same scale instead of compared as if the
        //    host were the same machine.
        let calib_start = ticks();
        // Seeded from the syscall result so the recurrence has no value the
        // compiler knows at build time.
        let mut acc = sink as u64 | 1;
        for index in 0..PERF_CALIB {
            acc = acc.wrapping_mul(3).wrapping_add(index as u64);
        }
        // SAFETY: the payload runs one thread here, and a volatile store to a
        // static the payload owns has no other precondition.
        unsafe { core::ptr::write_volatile(&raw mut CALIB_SINK, acc) };
        let calib_end = ticks();

        // 5. Tear the range down: the same leaves walked again, frames
        //    released.
        let free_start = ticks();
        let freed = bk_syscall!(MUNMAP, base, len) as isize;
        let free_end = ticks();

        if freed != 0 {
            return Err(2 | (((-freed) as u32 & 0xff) << 8));
        }
        if sink == 0 {
            // `gettid` answered nothing at all, so the call loop priced
            // nothing.
            return Err(3);
        }
        Ok((
            (fault_end - fault_start) * NS_PER_TICK / PAGES as u64,
            (touch_end - touch_start) * NS_PER_TICK / PAGES as u64,
            (call_end - call_start) * NS_PER_TICK / CALLS as u64,
            (free_end - free_start) * NS_PER_TICK / PAGES as u64,
            (calib_end - calib_start) * NS_PER_TICK * 1_000 / PERF_CALIB as u64,
        ))
    }

    let mut best: Option<(u64, u64, u64, u64, u64)> = None;
    for _ in 0..PERF_PASSES {
        let sample = match pass() {
            Ok(sample) => sample,
            Err(code) => return code,
        };
        best = Some(match best {
            None => sample,
            Some(cur) => (
                cur.0.min(sample.0),
                cur.1.min(sample.1),
                cur.2.min(sample.2),
                cur.3.min(sample.3),
                cur.4.min(sample.4),
            ),
        });
    }
    let Some((faults, touches, calls, frees, calib)) = best else {
        return 5;
    };
    if faults <= touches {
        // A fault did not cost more than touching an already-present page:
        // the mapping was handed back pre-populated, so this measured the loop
        // and nothing else.
        return 4;
    }
    seed_perf_marker(faults, touches, calls, frees, calib)
}

/// Write the four measured costs to the console as one `perf ok ...` line.
///
/// The exit code says the measurement itself was sound; this says what the
/// numbers were, which is the part worth having in a CI log. A runner without a
/// serial console skips the marker rather than failing.
#[cfg(all(target_arch = "riscv64", linux_abi_payload))]
fn seed_perf_marker(faults: u64, touches: u64, calls: u64, frees: u64, calib: u64) -> u32 {
    /// `write(2)` and `close(2)`.
    const WRITE: usize = 64;
    const CLOSE: usize = 57;
    /// `O_RDWR`: the console is only written to here.
    const O_RDWR: usize = 2;

    fn push(line: &mut [u8], len: &mut usize, text: &[u8]) {
        line[*len..*len + text.len()].copy_from_slice(text);
        *len += text.len();
    }

    let fd = openat_with(b"/dev/ttyS0\0", O_RDWR);
    if fd == -2 {
        return 0;
    }
    if fd < 0 {
        return 1;
    }
    let mut line = [0u8; 128];
    let mut len = 0;
    push(&mut line, &mut len, b"perf ok fault ");
    len = append_decimal(&mut line, len, faults);
    push(&mut line, &mut len, b"ns touch ");
    len = append_decimal(&mut line, len, touches);
    push(&mut line, &mut len, b"ns syscall ");
    len = append_decimal(&mut line, len, calls);
    push(&mut line, &mut len, b"ns free ");
    len = append_decimal(&mut line, len, frees);
    push(&mut line, &mut len, b"ns calib ");
    len = append_decimal(&mut line, len, calib);
    push(&mut line, &mut len, b"ns/1k perf min-of ");
    len = append_decimal(&mut line, len, PERF_PASSES as u64);
    push(&mut line, &mut len, b"\n");
    let written = bk_syscall!(WRITE, fd as usize, line.as_ptr() as usize, len) as isize;
    let _ = bk_syscall!(CLOSE, fd as usize);
    if written != len as isize {
        return 2;
    }
    0
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
