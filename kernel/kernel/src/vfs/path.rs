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

//! Provides utility functions for path processing
use crate::{
    error::{code, Error},
    vfs::{
        dcache::Dcache,
        file::{AccessMode, File, OpenFlags},
        inode_mode::{mode_t, InodeFileType, InodeMode},
        root::get_root_dir,
    },
};
use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
};
use spin::{Mutex as SpinMutex, Once};

/// The working directory for callers that are not inside a process: kernel
/// threads, the boot path, and the kernel's own unit tests.
///
/// A user process never touches this one — it has an [`FsEnv`] of its own (see
/// [`crate::vfs::fsenv`]), which is what makes `cd` in one process leave every
/// other process where it was. This static used to be the *only* working
/// directory, one per kernel; the FIXME that asked for it to move into an
/// `FsEnv` was answered by moving the per-process part out, and this is what is
/// left for the contexts that have no process to hang it on.
static KERNEL_WORKING_DIR: Once<SpinMutex<Arc<Dcache>>> = Once::new();

/// The calling thread's process, when there is one to ask.
///
/// `init_vfs` runs before the scheduler, and until the scheduler is up there is
/// no running thread whose process could be asked — boot code is kernel context
/// and gets the kernel's own directory.
#[cfg(enable_process)]
fn caller_process() -> Option<Arc<crate::process::Process>> {
    crate::scheduler::has_running_thread()
        .then(crate::process::current_process)
        .flatten()
}

/// The working directory of the calling thread's process, or the kernel's own
/// when there is no process.
pub fn get_working_dir() -> Arc<Dcache> {
    #[cfg(enable_process)]
    if let Some(process) = caller_process() {
        return process.fs_env().cwd();
    }
    KERNEL_WORKING_DIR
        .call_once(|| {
            let dir: &'static Arc<Dcache> = get_root_dir();
            SpinMutex::new(dir.clone())
        })
        .lock()
        .clone()
}

/// Move the calling thread's process to `dir`, or the kernel's own working
/// directory when there is no process.
///
/// A `chdir` in one thread of a process is visible to its siblings, which is
/// what `CLONE_FS` means on Linux and what threads of one process expect; a
/// `fork`ed child gets a copy instead (see [`crate::vfs::fsenv::FsEnv::duplicate`]).
pub fn set_working_dir(dir: Arc<Dcache>) -> Result<(), Error> {
    #[cfg(enable_process)]
    if let Some(process) = caller_process() {
        process.fs_env().set_cwd(dir);
        return Ok(());
    }
    let mut working_dir = KERNEL_WORKING_DIR
        .call_once(|| {
            let dir: &'static Arc<Dcache> = get_root_dir();
            SpinMutex::new(dir.clone())
        })
        .lock();
    *working_dir = dir;
    Ok(())
}

enum FilePath<'a> {
    Absolute(&'a str),
    Relative(&'a str),
}

impl<'a> FilePath<'a> {
    pub fn new(path: &'a str) -> Self {
        if path.starts_with('/') {
            FilePath::Absolute(path)
        } else {
            FilePath::Relative(path)
        }
    }
}

pub fn lookup_path(path: &str) -> Option<Arc<Dcache>> {
    match FilePath::new(path) {
        FilePath::Absolute(path) => lookup_in_dir(get_root_dir(), path.trim_start_matches('/')),
        FilePath::Relative(path) => lookup_in_dir(&get_working_dir(), path),
    }
}

/// Resolve `path` without following a symbolic link in its final component.
/// Parent directory components are still followed, matching `O_NOFOLLOW`.
pub fn lookup_path_nofollow(path: &str) -> Option<Arc<Dcache>> {
    let (parent, name) = find_parent_and_name(path)?;
    parent.lookup(name).ok()
}

/// Longest chain of symbolic links one lookup will follow.
const MAX_SYMLINK_DEPTH: usize = 32;

fn read_link_target(dcache: &Arc<Dcache>) -> Option<String> {
    let mut buf = [0u8; 256];
    let n = dcache.inode().readlink(&mut buf).ok()?;
    core::str::from_utf8(&buf[..n]).ok().map(String::from)
}

fn resolve_path(base: Arc<Dcache>, path: &str, depth: usize) -> Option<Arc<Dcache>> {
    if depth > MAX_SYMLINK_DEPTH {
        return None;
    }
    let mut current = base;
    let mut cur_path = path;
    while !cur_path.is_empty() {
        let (name, rest) = match cur_path.split_once('/') {
            Some((name, rest)) => (name, rest.trim_start_matches('/')),
            None => (cur_path, ""),
        };
        if name.is_empty() {
            cur_path = rest;
            continue;
        }
        let next = current.lookup(name).ok()?;
        if next.type_() == InodeFileType::SymLink {
            let target = read_link_target(&next)?;
            let combined = if rest.is_empty() {
                target
            } else {
                format!("{}/{}", target, rest)
            };
            if combined.starts_with('/') {
                return resolve_path(
                    get_root_dir().clone(),
                    combined.trim_start_matches('/'),
                    depth + 1,
                );
            }
            return resolve_path(current, &combined, depth + 1);
        }
        if rest.is_empty() {
            return Some(next);
        }
        if next.type_() != InodeFileType::Directory {
            return None;
        }
        current = next;
        cur_path = rest;
    }
    Some(current)
}

/// Resolve a path for `open(..., O_CREAT)` down to the directory that should
/// receive the new entry and its final name, following symbolic links in
/// every component — including a dangling *final* link, whose target is where
/// the new file belongs (POSIX). Returns `EEXIST`-free results only for a
/// missing final component (or a non-link final entry, which the caller's
/// create then rejects as `EEXIST`).
fn resolve_creation_parent(path: &str) -> Result<(Arc<Dcache>, String), Error> {
    let (mut dir, mut rel) = match FilePath::new(path) {
        FilePath::Absolute(p) => (
            get_root_dir().clone(),
            p.trim_start_matches('/').to_string(),
        ),
        FilePath::Relative(p) => (get_working_dir(), p.to_string()),
    };
    let mut depth = 0usize;
    loop {
        if depth > MAX_SYMLINK_DEPTH {
            return Err(code::ELOOP);
        }
        let (comp, rest) = match rel.split_once('/') {
            Some((comp, rest)) => (comp, rest.trim_start_matches('/')),
            None => (rel.as_str(), ""),
        };
        if comp.is_empty() {
            if rest.is_empty() {
                return Err(code::ENOENT);
            }
            rel = rest.to_string();
            continue;
        }
        if rest.is_empty() {
            match dir.lookup(comp) {
                Ok(entry) if entry.type_() == InodeFileType::SymLink => {
                    let target = read_link_target(&entry).ok_or(code::ENOENT)?;
                    if target.starts_with('/') {
                        dir = get_root_dir().clone();
                    }
                    rel = target.trim_start_matches('/').to_string();
                    depth += 1;
                    continue;
                }
                // Missing (the usual creation case) or a non-link that raced
                // into existence; the caller's `new_child` reports EEXIST for
                // the latter.
                _ => return Ok((dir, comp.to_string())),
            }
        }
        let next = dir.lookup(comp).map_err(|_| code::ENOENT)?;
        if next.type_() == InodeFileType::SymLink {
            let target = read_link_target(&next).ok_or(code::ENOENT)?;
            if target.starts_with('/') {
                dir = get_root_dir().clone();
            }
            rel = format!("{}/{}", target.trim_start_matches('/'), rest);
            depth += 1;
            continue;
        }
        if next.type_() != InodeFileType::Directory {
            return Err(code::ENOTDIR);
        }
        dir = next;
        rel = rest.to_string();
    }
}

pub fn find_parent_and_name(path: &str) -> Option<(Arc<Dcache>, &str)> {
    match FilePath::new(path) {
        FilePath::Relative(path) => {
            let (parent, name) = split_path(path)?;
            let dir = get_working_dir();
            let parent = lookup_in_dir(&dir, parent)?;
            Some((parent, name))
        }
        FilePath::Absolute(path) => {
            let (parent, name) = split_path(path)?;
            let dir = get_root_dir();
            let parent = lookup_in_dir(dir, parent.trim_start_matches('/'))?;
            Some((parent, name))
        }
    }
}

pub fn open_path(path: &str, flags: i32, mode: mode_t) -> Result<File, Error> {
    // TODO: add support for symlink
    let open_flags = OpenFlags::from_bits_truncate(flags);
    let access_mode = AccessMode::from(flags);
    let dcache = match if open_flags.contains(OpenFlags::O_NOFOLLOW) {
        lookup_path_nofollow(path)
    } else {
        lookup_path(path)
    } {
        Some(dcache) => {
            if open_flags.contains(OpenFlags::O_NOFOLLOW)
                && dcache.type_() == InodeFileType::SymLink
            {
                return Err(code::ELOOP);
            }
            if open_flags.contains(OpenFlags::O_CREAT) && open_flags.contains(OpenFlags::O_EXCL) {
                return Err(code::EEXIST);
            }
            if open_flags.contains(OpenFlags::O_DIRECTORY)
                && dcache.type_() != InodeFileType::Directory
            {
                return Err(code::ENOTDIR);
            }
            dcache
        }
        None => {
            if open_flags.contains(OpenFlags::O_CREAT) {
                if open_flags.contains(OpenFlags::O_DIRECTORY) || path.ends_with('/') {
                    return Err(code::ENOTDIR);
                }
                // Follow symlinks through to the creation site: a dangling
                // final link whose target does not exist yet must create the
                // *target*, not fail on the link's own name.
                let (parent, name) = resolve_creation_parent(path)?;
                if !parent.mode().is_writable() {
                    return Err(code::EACCES);
                }

                parent.new_child(&name, InodeFileType::Regular, InodeMode::from(mode), || {
                    None
                })?
            } else {
                return Err(code::ENOENT);
            }
        }
    };
    // Linux applies O_TRUNC only to regular files. Device nodes and other
    // special files ignore it, which allows shell redirection such as
    // `echo 1 > /dev/led_b` to open a character device successfully.
    if open_flags.contains(OpenFlags::O_TRUNC)
        && access_mode.is_writable()
        && dcache.type_().is_regular_file()
    {
        dcache.inode().resize(0)?;
    }

    let file = File::new(dcache, AccessMode::from(flags), open_flags)?;
    Ok(file)
}

/// Split path into parent directory and filename
/// Returns (parent_path, file_name) or None
pub fn split_path(path: &str) -> Option<(&str, &str)> {
    if path.is_empty() {
        return None;
    }

    let (path_clean, end_with_slash) = match path.strip_suffix('/') {
        Some(p) => (p, true),
        None => (path, false),
    };

    if path_clean.is_empty() {
        return Some(("/", "."));
    }

    match path_clean.rsplit_once('/') {
        Some((parent, name)) => {
            let parent = if parent.is_empty() { "/" } else { parent };
            let name = if end_with_slash {
                &path[parent.len() + 1..]
            } else {
                name
            };
            Some((parent, name))
        }
        None => Some((".", path_clean)),
    }
}

/// Normalize path by removing "." and ".."
/// Returns normalized path or None
pub fn normalize_path(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }

    let is_absolute = path.starts_with('/');
    let mut result = String::with_capacity(path.len());
    let mut skip_count = 0;

    // Process path components in reverse order to handle ".." correctly
    for component in path.split('/').rev() {
        match component {
            "" | "." => continue,
            ".." => {
                skip_count += 1;
            }
            _ => {
                if skip_count > 0 {
                    skip_count -= 1;
                } else {
                    if !result.is_empty() {
                        result.insert(0, '/');
                    }
                    result.insert_str(0, component);
                }
            }
        }
    }

    // Handle remaining ".." for relative paths
    if !is_absolute {
        for _ in 0..skip_count {
            if !result.is_empty() {
                result.insert(0, '/');
            }
            result.insert_str(0, "..");
        }
    }

    // Handle empty result
    if result.is_empty() {
        result = if is_absolute {
            String::from("/")
        } else {
            String::from(".")
        };
    } else if is_absolute {
        result.insert(0, '/');
    }

    Some(result)
}

/// Join two paths
/// If path is absolute path then return path directly
pub fn join_path(base: &str, path: &str) -> Option<String> {
    if base.is_empty() {
        return normalize_path(path);
    }

    if path.starts_with('/') {
        return normalize_path(path);
    }

    let mut joined = String::from(base);
    if !base.ends_with('/') {
        joined.push('/');
    }
    joined.push_str(path);

    normalize_path(&joined)
}

/// Check if the path is valid
pub fn is_valid_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }

    if path == "/" {
        return true;
    }

    let mut iter = path.split('/');

    // Handle absolute path
    if path.starts_with('/') {
        // First component should be empty for absolute path
        if !iter.next().unwrap_or("").is_empty() {
            return false;
        }
    }

    for component in iter {
        if component.is_empty() || component.contains('\0') {
            return false;
        }
    }

    true
}

fn lookup_in_dir(dir: &Arc<Dcache>, path: &str) -> Option<Arc<Dcache>> {
    resolve_path(dir.clone(), path, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use blueos_test_macro::test;
    #[cfg(use_defmt)]
    use defmt::println;
    #[cfg(not(use_defmt))]
    use semihosting::println;

    #[test]
    fn test_is_valid_path() {
        // Valid paths
        assert!(is_valid_path("/"));
        assert!(is_valid_path("/usr"));
        assert!(is_valid_path("/usr/bin"));
        assert!(is_valid_path("usr/bin"));
        assert!(is_valid_path("./usr/bin"));
        assert!(is_valid_path("../usr/bin"));

        // Invalid paths
        assert!(!is_valid_path(""));
        assert!(!is_valid_path("//"));
        assert!(!is_valid_path("/usr//bin"));
        assert!(!is_valid_path("/usr/\0bin"));
        assert!(!is_valid_path("usr//bin"));
    }

    #[test]
    fn test_normalize_path() {
        // Absolute paths
        assert_eq!(normalize_path("/"), Some("/".to_string()));
        assert_eq!(normalize_path("/usr/bin"), Some("/usr/bin".to_string()));
        assert_eq!(normalize_path("/usr/./bin"), Some("/usr/bin".to_string()));
        assert_eq!(normalize_path("/usr/../bin"), Some("/bin".to_string()));
        assert_eq!(normalize_path("/usr/../../bin"), Some("/bin".to_string()));

        // Relative paths
        assert_eq!(normalize_path("usr/bin"), Some("usr/bin".to_string()));
        assert_eq!(normalize_path("./usr/bin"), Some("usr/bin".to_string()));
        assert_eq!(normalize_path("../usr/bin"), Some("../usr/bin".to_string()));
        assert_eq!(normalize_path("usr/./bin"), Some("usr/bin".to_string()));
        assert_eq!(normalize_path("usr/../bin"), Some("bin".to_string()));

        // Edge cases
        assert_eq!(normalize_path(""), None);
        assert_eq!(normalize_path("."), Some(".".to_string()));
        assert_eq!(normalize_path(".."), Some("..".to_string()));
    }

    #[test]
    fn test_split_path() {
        // Absolute paths
        assert_eq!(split_path("/usr/bin"), Some(("/usr", "bin")));
        assert_eq!(split_path("/usr/bin/"), Some(("/usr", "bin/")));
        assert_eq!(split_path("/usr/bin/test"), Some(("/usr/bin", "test")));
        assert_eq!(split_path("/usr"), Some(("/", "usr")));
        assert_eq!(split_path("/"), Some(("/", ".")));

        // Relative paths
        assert_eq!(split_path("usr/bin"), Some(("usr", "bin")));
        assert_eq!(split_path("usr/bin/"), Some(("usr", "bin/")));
        assert_eq!(split_path("usr/bin/test"), Some(("usr/bin", "test")));
        assert_eq!(split_path("bin"), Some((".", "bin")));

        // Edge cases
        assert_eq!(split_path(""), None);
    }

    #[test]
    fn test_join_path() {
        // Absolute paths
        assert_eq!(join_path("/usr", "/bin"), Some("/bin".to_string()));
        assert_eq!(join_path("/usr", "bin"), Some("/usr/bin".to_string()));
        assert_eq!(join_path("/usr/", "bin"), Some("/usr/bin".to_string()));

        // Relative paths
        assert_eq!(join_path("usr", "bin"), Some("usr/bin".to_string()));
        assert_eq!(join_path("usr/", "bin"), Some("usr/bin".to_string()));
        assert_eq!(join_path(".", "bin"), Some("bin".to_string()));
        assert_eq!(join_path("..", "bin"), Some("../bin".to_string()));

        // Edge cases
        assert_eq!(join_path("", "bin"), Some("bin".to_string()));
    }
}
