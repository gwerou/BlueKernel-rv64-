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

//! `getdents64(2)` — a directory listing in the records a Linux caller expects.
//!
//! Two layouts are in play. The kernel's own ABI renders `struct dirent` the
//! BSD way: `d_namlen` after `d_type`, and every record padded to the alignment
//! of that struct. Linux's `struct linux_dirent64` has no `d_namlen` at all —
//! the name is a NUL-terminated tail — so the record starts its name one byte
//! earlier and every length is padded to eight.
//!
//! Rather than teach every file system a second renderer, the kernel's records
//! are rendered into a staging buffer and re-packed here. The two layouts pad
//! differently — the kernel pads to `align_of::<Dirent>()` from its own
//! `d_name` offset, Linux pads to eight from nineteen — so the re-packed batch
//! can be *longer* than the staged one. Assuming otherwise is how a listing
//! silently loses entries: the kernel would have already advanced the directory
//! position past a record that never reached the caller.
//!
//! So a batch that does not fit is rewound rather than truncated:
//! [`repack`] reports how many records it staged as well as how many it
//! emitted, and the position is put back to `start + emitted` so the next call
//! renders the rest. Every entry is returned exactly once, whatever the sizes.
//!
//! `d_off` is a cookie the caller may seek the directory back to. This kernel
//! counts entries, not bytes, so the cookie is the index of the *next* entry:
//! `start + index + 1`, where `start` is the offset the batch began at.

use crate::{error, mm::user_access, syscall_handlers::Context, vfs::dirent::Dirent};

/// Offset of `d_name` in `struct linux_dirent64`: `d_ino` (8), `d_off` (8),
/// `d_reclen` (2), `d_type` (1).
const LINUX_NAME_OFFSET: usize = 19;

/// Longest batch staged per call. One page of the syscall stack is plenty for
/// an interactive `ls`, and a caller that wants more simply calls again — the
/// directory offset makes that pagination exact.
const DIR_MAX: usize = 512;

/// Longest name a record can carry, terminator included. `d_name` is a
/// 256-byte field; the kernel clamps names to 255 bytes.
const NAME_MAX: usize = 256;

/// A staging buffer with the alignment `struct dirent` records expect.
///
/// The records are read through a reference to `Dirent`, so the buffer they sit
/// in has to satisfy that struct's alignment; a plain `[u8; N]` does not.
#[repr(align(8))]
struct Stage([u8; DIR_MAX]);

/// The eight-byte-aligned length of a record carrying `name_len` bytes.
const fn record_len(name_len: usize) -> usize {
    (LINUX_NAME_OFFSET + name_len + 1 + 7) & !7
}

/// # Errors
/// - [`error::code::EINVAL`] — `buf` is null, `count` is zero, the descriptor
///   is not a directory, or the buffer cannot hold a single record.
/// - [`error::code::EFAULT`] — the destination leaves user-writable memory.
/// - [`error::code::EBADF`] — no such descriptor.
pub fn do_getdents64(fd: i32, buf: usize, count: usize) -> isize {
    if buf == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    // Linux rejects a zero-length request; answering 0 would read as end of
    // directory and end the caller's loop one call too early.
    if count == 0 {
        return error::code::EINVAL.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };

    // Never stage more than the caller asked for: that is what guarantees every
    // record rendered fits the destination.
    let want = count.min(DIR_MAX);
    let mut stage = Stage([0u8; DIR_MAX]);
    let mut start = 0usize;
    let bytes =
        super::super::vfs_syscalls::getdents_batch(fd, stage.0.as_mut_ptr(), want, &mut start);
    if bytes < 0 {
        return bytes as isize;
    }
    let bytes = bytes as usize;
    if bytes == 0 {
        return 0;
    }

    let mut out = [0u8; DIR_MAX];
    let repacked = repack(&stage.0[..bytes], start, &mut out[..want]);

    if repacked.emitted < repacked.staged {
        // The re-packed records for this batch did not all fit the caller's
        // buffer, which is normal: the two layouts pad differently. Put the
        // position back at the first record that was not described, so the next
        // call renders it instead of stepping over it.
        let resume = start + repacked.emitted;
        if super::super::vfs_syscalls::setdents_offset(fd, resume) < 0 {
            return error::code::EBADF.to_errno() as isize;
        }
    }
    let write_pos = repacked.bytes;

    if write_pos == 0 {
        // Entries were found but none could be described: the buffer is smaller
        // than one record.
        return error::code::EINVAL.to_errno() as isize;
    }
    match user_access::copy_to_user(root, buf, &out[..write_pos]) {
        Ok(()) => write_pos as isize,
        Err(e) => e.to_errno() as isize,
    }
}

/// What one [`repack`] did with a staged batch.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
struct Repacked {
    /// Bytes written to the caller's buffer.
    bytes: usize,
    /// Records described there.
    emitted: usize,
    /// Records the staged batch held, whether or not they fitted.
    staged: usize,
}

/// Re-pack kernel `struct dirent` records into `struct linux_dirent64` records.
///
/// `staged` counts the records the batch held and `emitted` the ones that fitted
/// `out`; the difference is what the caller has to ask for again. Kept free of
/// user-memory and descriptor concerns so it can be tested against synthetic
/// records — the byte layout is the part worth pinning.
fn repack(stage: &[u8], start: usize, out: &mut [u8]) -> Repacked {
    let bytes = stage.len();
    let want = out.len();
    let mut read_pos = 0;
    let mut write_pos = 0;
    let mut index = 0usize;
    let mut emitted = 0usize;
    let mut staged = 0usize;
    while read_pos + Dirent::NAME_OFFSET <= bytes {
        // Read the record's numbers while the borrow of `stage` lasts, then
        // release it: the name is copied straight from one buffer to the other,
        // so nothing has to be staged a second time.
        let (ino, bsd_len, type_, name_at, name_len) = {
            let record = unsafe { Dirent::from_buf_ref(&stage[read_pos..bytes]) };
            let bsd_len = record.reclen() as usize;
            // A record must hold the header plus at least one name byte.
            if bsd_len <= Dirent::NAME_OFFSET || read_pos + bsd_len > bytes {
                break;
            }
            let Ok(name) = record.name() else { break };
            let name_len = name.to_bytes().len();
            if name_len >= NAME_MAX {
                break;
            }
            (
                record.ino() as u64,
                bsd_len,
                record.type_() as u8,
                read_pos + Dirent::NAME_OFFSET,
                name_len,
            )
        };
        staged += 1;
        let len = record_len(name_len);
        if write_pos + len > want {
            // The Linux record is longer than the kernel's own for this name.
            // Stop here; the caller rewinds to this record and asks again.
            break;
        }

        out[write_pos..write_pos + 8].copy_from_slice(&ino.to_le_bytes());
        // The offset of the entry after this one, in this kernel's entry count.
        let cookie = (start + index + 1) as i64;
        out[write_pos + 8..write_pos + 16].copy_from_slice(&cookie.to_le_bytes());
        out[write_pos + 16..write_pos + 18].copy_from_slice(&(len as u16).to_le_bytes());
        // `d_type` values are the same numbers in both ABIs, so the byte moves
        // across unchanged.
        out[write_pos + 18] = type_;
        out[write_pos + LINUX_NAME_OFFSET..write_pos + LINUX_NAME_OFFSET + name_len]
            .copy_from_slice(&stage[name_at..name_at + name_len]);
        out[write_pos + LINUX_NAME_OFFSET + name_len] = 0;
        // Padding is unspecified by Linux; zeroing it keeps a test's view of the
        // buffer stable whatever the staging buffer held.
        let mut pad = write_pos + LINUX_NAME_OFFSET + name_len + 1;
        while pad < write_pos + len {
            out[pad] = 0;
            pad += 1;
        }

        write_pos += len;
        emitted += 1;
        read_pos += bsd_len;
        index += 1;
    }

    Repacked {
        bytes: write_pos,
        emitted,
        staged,
    }
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, fd, i32);
    map_args!(ctx.args, 1, buf, usize);
    map_args!(ctx.args, 2, count, usize);
    do_getdents64(fd, buf, count) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::dirent::DirentType;
    use blueos_test_macro::test;

    /// Lay down one kernel-shaped record the way `DirBufferReader` does.
    fn bsd_record(buffer: &mut [u8], at: usize, ino: u64, off: i64, name: &str) -> usize {
        // The kernel pads a record to `align_of::<Dirent>()`, from its own
        // `d_name` offset — one byte later than Linux's.
        let len = (Dirent::NAME_OFFSET + name.len() + 1 + 7) & !7;
        let record = Dirent::new(
            ino as libc::ino_t,
            off as libc::c_int,
            DirentType::Reg,
            name.len() as libc::c_ushort,
            len as libc::c_ushort,
        );
        let header: &[u8] = unsafe {
            core::slice::from_raw_parts(&record as *const Dirent as *const u8, Dirent::NAME_OFFSET)
        };
        buffer[at..at + Dirent::NAME_OFFSET].copy_from_slice(header);
        buffer[at + Dirent::NAME_OFFSET..at + Dirent::NAME_OFFSET + name.len()]
            .copy_from_slice(name.as_bytes());
        buffer[at + Dirent::NAME_OFFSET + name.len()] = 0;
        len
    }

    fn linux_name(out: &[u8], at: usize) -> &[u8] {
        let mut end = at + LINUX_NAME_OFFSET;
        while out[end] != 0 {
            end += 1;
        }
        &out[at + LINUX_NAME_OFFSET..end]
    }

    #[test]
    fn one_record_lands_at_the_linux_offsets() {
        let mut stage = [0u8; 64];
        let len = bsd_record(&mut stage, 0, 42, 0, "isa");
        let mut out = [0u8; 64];
        let repacked = repack(&stage[..len], 0, &mut out);
        // `19 + 3 + 1` rounds up to 24: three bytes of padding, which a caller
        // uses to step to the next record.
        assert_eq!(repacked.bytes, 24);
        assert_eq!((repacked.emitted, repacked.staged), (1, 1));
        assert_eq!(u16::from_le_bytes([out[16], out[17]]), 24);
        assert_eq!(out[18], DirentType::Reg as u8);
        assert_eq!(linux_name(&out, 0), b"isa");
        // The cookie names the entry *after* this one.
        assert_eq!(i64::from_le_bytes(out[8..16].try_into().unwrap()), 1);
    }

    #[test]
    fn records_pack_back_to_back_and_cookies_count_up() {
        let mut stage = [0u8; 128];
        let first = bsd_record(&mut stage, 0, 1, 0, ".");
        let second = bsd_record(&mut stage, first, 2, 1, "interrupts");
        let mut out = [0u8; 128];
        let repacked = repack(&stage[..first + second], 7, &mut out);
        // 19 + 10 + 1 = 30, padded to 32.
        assert_eq!(repacked.bytes, 24 + 32);
        assert_eq!(repacked.emitted, 2);
        assert_eq!(linux_name(&out, 0), b".");
        assert_eq!(linux_name(&out, 24), b"interrupts");
        // A batch that began at entry 7 keeps counting from there.
        assert_eq!(i64::from_le_bytes(out[8..16].try_into().unwrap()), 8);
        assert_eq!(i64::from_le_bytes(out[32..40].try_into().unwrap()), 9);
    }

    #[test]
    fn a_buffer_too_small_for_one_record_reports_nothing() {
        let mut stage = [0u8; 64];
        let len = bsd_record(&mut stage, 0, 42, 0, "isa");
        let mut out = [0u8; 16];
        let repacked = repack(&stage[..len], 0, &mut out);
        assert_eq!(repacked.bytes, 0);
        // Staged but not described: the caller must rewind rather than resume
        // past the record it never returned.
        assert_eq!((repacked.emitted, repacked.staged), (0, 1));
    }

    #[test]
    fn a_truncated_record_is_ignored_rather_than_read_past_the_buffer() {
        let mut stage = [0u8; 64];
        let len = bsd_record(&mut stage, 0, 42, 0, "version");
        // Hand over one byte less than the record claims: nothing to translate.
        let mut out = [0u8; 64];
        let repacked = repack(&stage[..len - 1], 0, &mut out);
        assert_eq!(repacked.bytes, 0);
        // A record that cannot even be read is not "staged": there is nothing to
        // ask for again, so no rewind is implied.
        assert_eq!(repacked.staged, 0);
    }

    #[test]
    fn a_batch_whose_records_grow_reports_what_it_left_for_the_next_call() {
        // Three records the kernel staged in 80 bytes; Linux's padding makes
        // them 80 bytes too, so 64 bytes of caller buffer hold two.
        let mut stage = [0u8; 128];
        let dot = bsd_record(&mut stage, 0, 1, 0, ".");
        let dotdot = bsd_record(&mut stage, dot, 2, 1, "..");
        let cmdline = bsd_record(&mut stage, dot + dotdot, 3, 2, "cmdline");
        let mut out = [0u8; 64];
        let repacked = repack(&stage[..dot + dotdot + cmdline], 0, &mut out);
        assert_eq!(repacked.bytes, 48);
        assert_eq!((repacked.emitted, repacked.staged), (2, 3));
        // The caller rewinds to entry 2, so the next call starts at `cmdline`
        // and its cookie still counts from the directory's start.
        let mut rest = [0u8; 64];
        let again = repack(&stage[dot + dotdot..], 2, &mut rest);
        assert_eq!(again.emitted, 1);
        assert_eq!(linux_name(&rest, 0), b"cmdline");
        assert_eq!(i64::from_le_bytes(rest[8..16].try_into().unwrap()), 3);
    }

    #[test]
    fn record_lengths_are_aligned_and_hold_the_terminator() {
        for name_len in 0..40usize {
            let len = record_len(name_len);
            assert_eq!(len % 8, 0);
            assert!(len > LINUX_NAME_OFFSET + name_len);
            // Tight: no more than seven bytes of padding.
            assert!(len - (LINUX_NAME_OFFSET + name_len + 1) < 8);
        }
    }
}
