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

//! The filesystem environment of a process: for now, where it is.
//!
//! Linux keeps this in `struct fs_struct`, which a thread group shares and
//! `fork` copies. The same shape is used here: a [`FsEnv`] holds the working
//! directory, a [`Process`](crate::process::Process) owns one, threads of that
//! process reach it through the process (they have no copy of their own, which
//! is what `CLONE_FS` means), and `fork` gives the child a [`duplicate`] that
//! starts at the same directory and then moves independently.
//!
//! Before this, the working directory was a single static in
//! [`crate::vfs::path`] — one per kernel, so `cd` in one process moved every
//! other process too. The FIXME at that static said to move it into an `FsEnv`;
//! this module is the place it moved to.
//!
//! [`duplicate`]: FsEnv::duplicate

use crate::vfs::{dcache::Dcache, root::get_root_dir};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex as SpinMutex;

/// Where a process is, for path resolution, and the file-mode mask its files
/// are created under.
pub struct FsEnv {
    cwd: SpinMutex<Arc<Dcache>>,
    /// The `umask(2)` value: permission bits a creating call may not set.
    ///
    /// It lives here because Linux keeps it in `struct fs_struct` next to the
    /// working directory, and for the same reason: it belongs to the process,
    /// `fork` copies it, and a process can only ever tighten its own children's
    /// by inheriting it. The default is the one every shell starts with.
    umask: AtomicU32,
}

/// The mask every process starts with: group and others may read and enter,
/// neither may write. This is `umask 022` in a shell.
pub const DEFAULT_UMASK: u16 = 0o022;

impl FsEnv {
    /// An environment standing at `cwd`.
    pub fn new(cwd: Arc<Dcache>) -> Arc<Self> {
        Arc::new(Self {
            cwd: SpinMutex::new(cwd),
            umask: AtomicU32::new(DEFAULT_UMASK as u32),
        })
    }

    /// An environment standing at the root. This is where every process that
    /// did not inherit a directory starts.
    pub fn root() -> Arc<Self> {
        Self::new(get_root_dir().clone())
    }

    /// The working directory, as a strong reference the caller keeps.
    ///
    /// The clone matters: the VFS holds this across its own locking, and a
    /// directory that is unmounted in the meantime must not disappear from
    /// under a lookup that already resolved it.
    pub fn cwd(&self) -> Arc<Dcache> {
        self.cwd.lock().clone()
    }

    /// The bits a new file may not carry.
    pub fn mask(&self) -> u16 {
        self.umask.load(Ordering::Relaxed) as u16
    }

    /// Set the mask, returning the one that was there: this is what `umask(2)`
    /// answers, and the pair cannot be split into a read and a write because
    /// the new value starts applying the moment it is returned.
    pub fn swap_mask(&self, new: u16) -> u16 {
        self.umask.swap((new & 0o777) as u32, Ordering::Relaxed) as u16
    }

    /// Move to `dir`. The caller has already checked that it is a directory.
    pub fn set_cwd(&self, dir: Arc<Dcache>) {
        *self.cwd.lock() = dir;
    }

    /// A copy for a `fork`ed child: the same directory now, two independent
    /// slots from here on.
    ///
    /// Independent slots are the whole point. `fork` copies `fs_struct` in
    /// Linux, so a child's `chdir` is its own business; a thread, which shares
    /// its process, sees the move immediately.
    pub fn duplicate(&self) -> Arc<Self> {
        let copy = Self::new(self.cwd());
        copy.umask
            .store(self.umask.load(Ordering::Relaxed), Ordering::Relaxed);
        copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The kernel's own harness, not the std one: a plain `#[test]` links the
    // std test crate, whose panic handler collides with this crate's.
    use blueos_test_macro::test;

    /// A duplicate starts where its parent stands and then moves alone.
    ///
    /// This is the property the per-process design exists for: with one global
    /// working directory, `cd` in a child moved the parent too.
    #[test]
    fn a_duplicate_starts_at_the_same_place_and_then_moves_alone() {
        let dir = c"/fsenv-test";
        assert_eq!(crate::vfs::syscalls::mkdir(dir.as_ptr(), 0o755), 0);

        let parent = FsEnv::root();
        let child = parent.duplicate();
        assert_eq!(parent.cwd().get_full_path(), "/");
        assert_eq!(child.cwd().get_full_path(), "/");

        let sub = crate::vfs::path::lookup_path("/fsenv-test").expect("the test directory");
        parent.set_cwd(sub);
        assert_eq!(parent.cwd().get_full_path(), "/fsenv-test");
        // The child never moved: a `fork`ed process keeps the directory it was
        // forked in, and the parent's `cd` is not its business either.
        assert_eq!(child.cwd().get_full_path(), "/");

        assert_eq!(crate::vfs::syscalls::rmdir(dir.as_ptr()), 0);
    }
}
