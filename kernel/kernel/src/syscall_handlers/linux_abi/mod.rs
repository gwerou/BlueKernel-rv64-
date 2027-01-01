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

pub(super) mod clone;
pub(super) mod errno;
pub(super) mod futex;
pub(super) mod sys_brk;
pub(super) mod sys_close;
pub(super) mod sys_cwd;
pub(super) mod sys_epoll;
pub(super) mod sys_exec;
pub(super) mod sys_exit;
pub(super) mod sys_fd;
pub(super) mod sys_fileio;
pub(super) mod sys_fsinfo;
pub(super) mod sys_getdents64;
pub(super) mod sys_identity;
pub(super) mod sys_ioctl;
pub(super) mod sys_link;
pub(super) mod sys_memfd_eventfd;
pub(super) mod sys_munmap;
pub(super) mod sys_openat;
pub(super) mod sys_path;
pub(super) mod sys_poll;
pub(crate) use sys_poll::sys_ppoll;
pub(super) mod sys_power;
pub(super) mod sys_read;
pub(super) mod sys_rusage;
pub(super) mod sys_sched;
pub(super) mod sys_signal;
pub(super) mod sys_sockets;
pub(super) mod sys_stat;
pub(super) mod sys_time;
pub(super) mod sys_uname;
pub(super) mod sys_wait;
pub(super) mod sys_write;
pub(super) mod sys_writev;

// The wait/wake pair shares one module; the table names the inner module, the
// same way the identity and path calls below do.
pub(crate) use clone::sys_clone;
pub(crate) use futex::sys_futex;
// Four identity calls share one module because they answer from one piece of
// state; the table wants one entry point per number, so the inner modules are
// what it names.
pub(crate) use sys_epoll::{sys_epoll_create1, sys_epoll_ctl, sys_epoll_pwait};
pub(crate) use sys_identity::{
    sys_getegid, sys_geteuid, sys_getgid, sys_getgroups, sys_getpid, sys_getppid, sys_gettid,
    sys_getuid, sys_set_robust_list, sys_set_tid_address,
};
// `exit` and `exit_group` share one module for the same reason as the pairs
// above: the table names the inner module, and both calls end the thread.
pub(crate) use sys_cwd::{sys_chdir, sys_fchdir, sys_getcwd};
pub(crate) use sys_exec::sys_execve;
pub(crate) use sys_exit::sys_exit_group;
// `fork` reaps through the same `wait4` the native table uses, so the two
// cannot disagree about `WNOHANG` or about when a waiter is woken.
pub(crate) use sys_fd::{sys_dup, sys_dup3, sys_fcntl, sys_lseek, sys_pipe2};
pub(crate) use sys_fileio::{sys_ftruncate, sys_pread64, sys_pwrite64, sys_readv, sys_truncate};
pub(crate) use sys_fsinfo::{sys_fstatfs, sys_statfs, sys_sysinfo, sys_umask};
pub(crate) use sys_link::{sys_linkat, sys_readlinkat, sys_renameat2, sys_symlinkat};
pub(crate) use sys_memfd_eventfd::{sys_eventfd2, sys_memfd_create};
pub(crate) use sys_path::{sys_faccessat, sys_mkdirat, sys_unlinkat};
pub(crate) use sys_rusage::{sys_getrusage, sys_prlimit64, sys_times};
pub(crate) use sys_sched::{sys_sched_getaffinity, sys_sched_setaffinity};
pub(crate) use sys_signal::{
    sys_kill, sys_rt_sigaction, sys_rt_sigpending, sys_rt_sigprocmask, sys_rt_sigsuspend,
    sys_sigaltstack, sys_tgkill,
};
pub(crate) use sys_sockets::{
    sys_accept, sys_bind, sys_connect, sys_getsockopt, sys_listen, sys_recvfrom, sys_recvmsg,
    sys_sendmsg, sys_sendto, sys_setsockopt, sys_shutdown, sys_socket, sys_socketpair,
};
pub(crate) use sys_stat::{sys_fstat, sys_newfstatat};
pub(crate) use sys_wait::sys_wait4;
// The time family shares one module for the same reason: one staged copy in,
// one staged copy out, five numbers.
pub(crate) use sys_time::{
    sys_clock_getres, sys_clock_gettime, sys_clock_nanosleep, sys_gettimeofday, sys_nanosleep,
};
