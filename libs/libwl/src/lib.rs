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

//! A Wayland protocol core small enough to live inside this kernel's userland.
//!
//! The pieces a Wayland connection is made of are all here already: a named
//! `AF_UNIX` socket (`bind`/`connect`/`accept`, `getsockname`), `memfd` plus
//! `MAP_SHARED` for the pixel pool, `SCM_RIGHTS` for handing that pool over,
//! `eventfd` and `poll` for the compositor's loop. What was missing is the
//! protocol itself — and the upstream implementation of it (`wayland-backend`)
//! has no pure Rust path: both its backends go through `wayland-sys`, whose
//! build script demands a C libwayland found by `pkg-config`. This userland
//! links statically with its own libc and has no dynamic loader, so the choice
//! is to port libwayland or to speak the wire format directly. This crate does
//! the second: the format is a documented, stable ABI, and every tool a client
//! needs on our side is a few hundred lines of `core`.
//!
//! [`wire`] is the byte format, [`proto`] the core interfaces as data, and
//! [`conn`] the connection and object table on top of them: ids to interfaces,
//! `sendmsg`/`recvmsg` so a descriptor travels with the message that names it,
//! and one walk over a batch that leaves the stream synchronised even when it
//! meets a message it cannot interpret. [`comp`] is the compositor side built
//! on that, with [`shm`] for the pools a client draws into.

#![no_std]

pub mod client;
pub mod comp;
pub mod conn;
pub mod fd;
pub mod proto;
pub mod shell;
pub mod shm;
pub mod wire;

pub use client::Client;
pub use comp::{Canvas, Compositor};
pub use conn::{Connection, Direction, Objects};
pub use proto::{Interface, Message, Signature};
pub use wire::{decode, Arg, Header, Reader, Value, Writer, HEADER_LEN, MAX_FDS, MAX_MESSAGE};
