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

//! The errno numbers a Linux program expects, which are not the ones this
//! kernel speaks internally.
//!
//! The kernel's `error::code` values come from `libc`, and for this target
//! `libc` describes the BlueOS/newlib numbering. That numbering agrees with
//! Linux for the errors a file API produces — `ENOENT` is 2 in both, `EINVAL`
//! is 22 in both — which is why the difference stayed invisible for so long,
//! and disagrees for the rest. The failures are not cosmetic: `ETIMEDOUT` is
//! 116 here but 110 on Linux, and Linux 116 is `ESTALE`, so a program waiting
//! on a futex was told the file handle was stale. `ENOSYS` (88 vs 38),
//! `ENAMETOOLONG` (91 vs 36) and every socket error land on some *other*
//! defined errno, which a program then acts on.
//!
//! So the translation happens once, at the one point every Linux-ABI syscall
//! returns through: [`from_native`]. The table below is generated from the two
//! definitions that ship in this repository — `libs/libc/src/unix/newlib` for
//! the native numbers and `libs/libc/src/unix/linux_like` for the Linux ones —
//! and only lists the numbers that differ; everything else is an identity.
//!
//! `EAI_*` values are not errnos (they are `getaddrinfo` results, and the
//! negative ones are returned in the same register) and are deliberately absent.

// The list is a table; splitting it would make it harder to check against the
// two headers it came from.
#![allow(clippy::match_same_arms)]

/// The Linux number for an errno this kernel produced.
///
/// Numbers that agree in both tables fall through unchanged.
fn to_linux(native: i32) -> isize {
    match native {
        libc::ENOMSG => 42,
        libc::EIDRM => 43,
        libc::EDEADLK => 35,
        libc::ENOLCK => 37,
        libc::EMULTIHOP => 72,
        libc::EBADMSG => 74,
        libc::ENOSYS => 38,
        // `EOPNOTSUPP` is 95 in both tables, but newlib's `ENOTSUP` is 134
        // while Linux's `EOPNOTSUPP` — its `ENOTSUP` — is 95. A handler that
        // says "not supported" with the first spelling was handing a Linux
        // program an undefined number.
        libc::ENOTSUP => 95,
        libc::ENOTEMPTY => 39,
        libc::ENAMETOOLONG => 36,
        libc::ELOOP => 40,
        libc::EAFNOSUPPORT => 97,
        libc::EPROTOTYPE => 91,
        libc::ENOTSOCK => 88,
        libc::ENOPROTOOPT => 92,
        libc::EADDRINUSE => 98,
        libc::ECONNABORTED => 103,
        libc::ENETUNREACH => 101,
        libc::ENETDOWN => 100,
        libc::ETIMEDOUT => 110,
        libc::EHOSTDOWN => 112,
        libc::EHOSTUNREACH => 113,
        libc::EINPROGRESS => 115,
        libc::EALREADY => 114,
        libc::EDESTADDRREQ => 89,
        libc::EMSGSIZE => 90,
        libc::EPROTONOSUPPORT => 93,
        libc::EADDRNOTAVAIL => 99,
        libc::ENETRESET => 102,
        libc::EISCONN => 106,
        libc::ENOTCONN => 107,
        libc::ETOOMANYREFS => 109,
        libc::EDQUOT => 122,
        libc::ESTALE => 116,
        libc::EILSEQ => 84,
        libc::EOVERFLOW => 75,
        libc::ECANCELED => 125,
        libc::ENOTRECOVERABLE => 131,
        libc::EOWNERDEAD => 130,
        other => other as isize,
    }
}

/// Rewrite a system call's return value from the native numbering to Linux's.
///
/// Only values in `-4095..=-1` are treated as errors, the same range Linux
/// uses: a handler that returns an address or a length can return something
/// large and negative when read as `isize`, and translating that would corrupt
/// a success.
pub(crate) fn from_native(ret: usize) -> usize {
    let value = ret as isize;
    if (-4096..0).contains(&value) {
        (-to_linux(-value as i32)) as usize
    } else {
        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    // The ones that made this module necessary: each of them used to reach user
    // space as a *different* Linux error, or as none at all.
    #[test]
    fn the_disagreeing_numbers_are_translated() {
        assert_eq!(to_linux(libc::ETIMEDOUT), 110);
        assert_eq!(to_linux(libc::ENOSYS), 38);
        assert_eq!(to_linux(libc::ENAMETOOLONG), 36);
        assert_eq!(to_linux(libc::ENOTEMPTY), 39);
        // 116 is `ESTALE` on Linux, which is what a futex timeout used to look
        // like.
        assert_eq!(to_linux(libc::ESTALE), 116);
        // The other spelling of "not supported": 134 here, 95 there.
        assert_eq!(to_linux(libc::ENOTSUP), 95);
        assert_eq!(to_linux(libc::EOPNOTSUPP), 95);
    }

    #[test]
    fn the_shared_numbers_are_left_alone() {
        assert_eq!(to_linux(libc::ENOENT), 2);
        assert_eq!(to_linux(libc::EINVAL), 22);
        assert_eq!(to_linux(libc::EAGAIN), 11);
        assert_eq!(to_linux(libc::EEXIST), 17);
    }

    #[test]
    fn success_is_not_an_error() {
        // `-1` is `usize::MAX`: not an errno in the range, so untouched.
        assert_eq!(from_native(usize::MAX), usize::MAX);
        // A pointer, as a `usize`, is negative as `isize` but far outside the
        // error range.
        assert_eq!(from_native(0xffff_ffc0_0000_1000), 0xffff_ffc0_0000_1000);
        // Real errors are rewritten, with the sign kept.
        assert_eq!(
            from_native(-(libc::ETIMEDOUT as isize) as usize),
            -110isize as usize
        );
    }
}
