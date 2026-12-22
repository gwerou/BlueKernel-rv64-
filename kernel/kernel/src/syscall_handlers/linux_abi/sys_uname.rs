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

//! `uname(2)`: identity of the running system, in the asm-generic LP64
//! `struct utsname`.
//!
//! The struct is six fixed-width fields of 65 bytes each, NUL-terminated and
//! NUL-padded, so the answer is a flat 390-byte copy into user memory — no
//! length negotiation, and no way to return a partial struct.
//!
//! `sysname` says `Linux` on purpose. Every C runtime and a large share of
//! `configure`-style probes compare it against `"Linux"` and take a different
//! path — or refuse to run at all — for anything else, so the honest answer
//! (`BlueKernel`) would make the Linux ABI table unusable by the very binaries
//! it exists for. The kernel's own name travels in `version` instead, where
//! nothing compares it.

use crate::{error, mm::user_access, syscall_handlers::Context};

/// Bytes per field, terminator included.
const FIELD: usize = 65;

/// Field count of `struct utsname` on the asm-generic LP64 ABI.
const FIELDS: usize = 6;

/// Total size copied out in one go.
const SIZE: usize = FIELD * FIELDS;

/// Offset of the field that carries the kernel's own name and build.
const VERSION_OFFSET: usize = 3 * FIELD;

const SYSNAME: &str = "Linux";
const NODENAME: &str = "bluekernel";
/// `MAJOR.MINOR.PATCH` first, so version parsers see a version; the suffix is
/// where the BlueKernel identity goes, because a `-` suffix is the one position
/// every version comparison already knows to discount.
const RELEASE: &str = "0.1.0-bluekernel";
/// The `MAJOR.MINOR.PATCH` part of [`RELEASE`], kept separately so a test can
/// tie it to [`crate::KERNEL_VERSION`] instead of trusting two strings to drift
/// together.
const RELEASE_VERSION: &str = "0.1.0";
const MACHINE: &str = "riscv64";

/// Copy `value` into `field`, NUL-terminated and NUL-padded.
fn put(field: &mut [u8], value: &str) {
    let bytes = value.as_bytes();
    let len = bytes.len().min(FIELD - 1);
    field[..len].copy_from_slice(&bytes[..len]);
    field[len] = 0;
}

pub fn do_uname(out: usize) -> isize {
    if out == 0 {
        return error::code::EFAULT.to_errno() as isize;
    }
    let root = match user_access::current_root() {
        Ok(root) => root,
        Err(e) => return e.to_errno() as isize,
    };
    // `uts` starts zeroed, which is what the padding and the unused
    // `domainname` field must contain.
    let mut uts = [0u8; SIZE];
    put(&mut uts[0..FIELD], SYSNAME);
    put(&mut uts[FIELD..2 * FIELD], NODENAME);
    put(&mut uts[2 * FIELD..3 * FIELD], RELEASE);
    put(
        &mut uts[VERSION_OFFSET..VERSION_OFFSET + FIELD],
        crate::KERNEL_VERSION,
    );
    put(&mut uts[4 * FIELD..5 * FIELD], MACHINE);
    match user_access::copy_to_user(root, out, &uts) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as isize,
    }
}

#[inline]
pub fn handle_context(ctx: &Context) -> usize {
    map_args!(ctx.args, 0, out, usize);
    do_uname(out) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    /// `put` must never write past the field: a 64-byte value has to leave the
    /// terminator in place, and a longer one must be truncated rather than
    /// spill into the next field.
    #[test]
    fn put_fills_without_overrunning() {
        let mut field = [0xffu8; FIELD];
        put(&mut field, "Linux");
        assert_eq!(&field[..5], b"Linux");
        assert_eq!(field[5], 0);
        // Only the first six bytes were touched.
        assert!(field[6..].iter().all(|b| *b == 0xff));

        let long = "x".repeat(FIELD * 2);
        let mut field = [0xffu8; FIELD];
        put(&mut field, &long);
        assert_eq!(field[FIELD - 1], 0);
        assert!(field[..FIELD - 1].iter().all(|b| *b == b'x'));
    }

    /// The release string and the kernel version are two constants that have to
    /// agree; this is the test that notices when one of them is bumped alone.
    #[test]
    fn release_matches_the_kernel_version() {
        assert!(
            crate::KERNEL_VERSION.ends_with(RELEASE_VERSION),
            "release {} no longer matches {}",
            RELEASE,
            crate::KERNEL_VERSION
        );
    }
}
