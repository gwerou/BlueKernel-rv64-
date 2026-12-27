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

//! The client side of the protocol: the small set of calls a program that
//! wants a window makes, in the order the protocol requires them.
//!
//! [`Compositor`](crate::comp::Compositor) is what a display server does; this
//! is what an application does — bind the globals, create a surface, hand over
//! a pool, name a buffer in it, and commit. Everything below is the same
//! sequence `/bin/wl-draw` spelled out by hand, which is exactly why it is
//! worth having once: `/bin/fb-paint` has to draw through it rather than write
//! to the scanout itself.
//!
//! Connections are descriptor based, not `std` based: this crate is `no_std`
//! and the program that owns the socket keeps it alive.

use crate::comp::{FORMAT_XRGB8888, GLOBALS};
use crate::conn::{self, Connection, Objects};
use crate::proto;

/// A connection with the core globals already bound.
pub struct Client {
    conn: Connection,
    objects: Objects,
    compositor: u32,
    shm: u32,
}

impl Client {
    /// Wrap a connected descriptor and bind every global the compositor
    /// advertises in [`GLOBALS`], in the order it advertises them.
    ///
    /// `None` means the connection did not survive the handshake; the caller
    /// still owns the descriptor and closes it by dropping the socket.
    pub fn new(fd: i32) -> Option<Self> {
        let mut client = Self {
            conn: Connection::new(fd),
            objects: Objects::new(),
            compositor: 0,
            shm: 0,
        };

        let registry = client.objects.allocate()?;
        client.objects.insert(conn::Object {
            id: registry,
            interface: &proto::WL_REGISTRY,
        })?;
        client
            .conn
            .request(conn::DISPLAY_ID, 1, |w| w.object(registry))?;
        client.conn.flush()?;

        // The two globals a frame needs. A client binds what it draws with;
        // the display description is there for one that asks.
        for (index, (interface, version)) in GLOBALS.iter().take(2).enumerate() {
            let id = client.objects.allocate()?;
            client.conn.request(registry, 0, |w| {
                w.uint(index as u32 + 1)?;
                w.string(Some(interface))?;
                w.uint(*version)?;
                w.object(id)
            })?;
            client.conn.flush()?;
            client.objects.insert(conn::Object {
                id,
                interface: proto::lookup(interface)?,
            })?;
            if *interface == "wl_compositor" {
                client.compositor = id;
            } else if *interface == "wl_shm" {
                client.shm = id;
            }
        }
        Some(client)
    }

    /// `wl_compositor.create_surface`.
    pub fn create_surface(&mut self) -> Option<u32> {
        let surface = self.objects.allocate()?;
        self.objects.insert(conn::Object {
            id: surface,
            interface: &proto::WL_SURFACE,
        })?;
        self.conn
            .request(self.compositor, 0, |w| w.object(surface))?;
        self.conn.flush()?;
        Some(surface)
    }

    /// `wl_shm.create_pool`: describe the caller's own mapping to the server.
    ///
    /// The descriptor travels with the message, so the server maps the same
    /// memory the client draws into rather than a copy.
    pub fn create_pool(&mut self, fd: i32, size: u32) -> Option<u32> {
        let pool = self.objects.allocate()?;
        self.objects.insert(conn::Object {
            id: pool,
            interface: &proto::WL_SHM_POOL,
        })?;
        self.conn.request(self.shm, 0, |w| {
            w.object(pool)?;
            w.fd(fd)?;
            w.int(size as i32)
        })?;
        self.conn.flush()?;
        Some(pool)
    }

    /// `wl_shm_pool.create_buffer`, in the one format this stack has.
    #[allow(clippy::too_many_arguments)]
    pub fn create_buffer(
        &mut self,
        pool: u32,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
    ) -> Option<u32> {
        let buffer = self.objects.allocate()?;
        self.objects.insert(conn::Object {
            id: buffer,
            interface: &proto::WL_BUFFER,
        })?;
        self.conn.request(pool, 0, |w| {
            w.object(buffer)?;
            w.int(offset)?;
            w.int(width)?;
            w.int(height)?;
            w.int(stride)?;
            w.uint(FORMAT_XRGB8888)
        })?;
        self.conn.flush()?;
        Some(buffer)
    }

    /// `wl_surface.attach` followed by `wl_surface.commit`: one frame.
    ///
    /// The attach and the commit go out together, which is also the unit the
    /// server answers with a release.
    pub fn attach_commit(&mut self, surface: u32, buffer: u32, x: i32, y: i32) -> Option<()> {
        self.conn.request(surface, 1, |w| {
            w.object(buffer)?;
            w.int(x)?;
            w.int(y)
        })?;
        self.conn.request(surface, 6, |_w| Some(()))?;
        self.conn.flush()
    }
}
