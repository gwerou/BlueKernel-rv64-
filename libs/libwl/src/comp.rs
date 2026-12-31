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

//! The compositor half of a session: the requests a client's window is made
//! of, answered into pixels.
//!
//! [`crate::conn`] gets a batch of messages off a socket and keeps the object
//! ids straight; this turns those requests into what the screen shows. The
//! path is short on purpose — `wl_shm.create_pool` maps the descriptor the
//! client sent, `wl_shm_pool.create_buffer` records a rectangle inside that
//! mapping, and `wl_surface.commit` copies the rectangle into the output and
//! hands the buffer back. Nothing is allocated and nothing is copied twice:
//! a frame is a `memcpy` of rows out of a pool both ends already share.
//!
//! The output is a [`Canvas`] rather than a framebuffer, because the same code
//! has to run where there is no `/dev/fb0` at all. A device compositor
//! implements it over the scanout and gets `/bin/fb-paint`'s pixels on the
//! panel; the check in this tree implements it over memory and gets the same
//! pixels where they can be compared with what the client wrote.

use crate::conn::{self, Connection, Event, Objects};
use crate::proto;
use crate::shm;
use crate::wire::Value;

/// `WL_SHM_FORMAT_XRGB8888`: one 32-bit word per pixel, alpha ignored. The one
/// format every `wl_shm` client can be asked for, and the one the scanout of
/// this board already takes.
pub const FORMAT_XRGB8888: u32 = 1;

/// Pools a session may hold open at once.
pub const MAX_POOLS: usize = 8;

/// Buffers, live or attached, across all pools.
pub const MAX_BUFFERS: usize = 16;

/// Surfaces, which is to say windows: one per client application.
pub const MAX_SURFACES: usize = 8;

/// `WL_DISPLAY_ERROR_INVALID_METHOD`.
const INVALID_METHOD: u32 = 1;

/// `WL_DISPLAY_ERROR_INVALID_ARGUMENT`: what a pool, buffer or surface that
/// cannot exist is reported as. The finer `wl_shm` errors say the same thing
/// with more words, and a client has to handle this one anyway.
const INVALID_ARGUMENT: u32 = 2;

/// The globals a session offers, with the versions this implementation speaks.
pub const GLOBALS: [(&str, u32); 4] = [
    ("wl_compositor", 4),
    ("wl_shm", 1),
    ("wl_output", 2),
    ("wl_seat", 9),
];

/// `wl_seat.capabilities` bits.
pub const CAPABILITY_POINTER: u32 = 1;
pub const CAPABILITY_KEYBOARD: u32 = 2;

/// Where a compositor's frames end up.
pub trait Canvas {
    /// Pixels across.
    fn width(&self) -> u32;
    /// Pixels down.
    fn height(&self) -> u32;
    /// Store one pixel, in the pool's own byte order.
    fn put(&mut self, x: u32, y: u32, pixel: u32);
    /// Read one back, which is how a check compares a frame with its source.
    fn get(&self, x: u32, y: u32) -> u32;
    /// Fill an axis-aligned rectangle, clipped to the surface. The default
    /// keeps the per-pixel `put` path so every canvas can use it; a canvas
    /// backed by linear memory overrides it with a row-wise store.
    fn fill_rect(&mut self, x: i32, y: i32, width: u32, height: u32, pixel: u32) {
        let (cw, ch) = (self.width() as i32, self.height() as i32);
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(width as i32).min(cw);
        let y1 = y.saturating_add(height as i32).min(ch);
        for row in y0..y1 {
            for column in x0..x1 {
                self.put(column as u32, row as u32, pixel);
            }
        }
    }
    /// Blend a flat colour over an axis-aligned rectangle with `alpha` 0..=255,
    /// clipped to the surface. The default loops through `get`/`put`; a canvas
    /// that knows its memory layout can blend a row at a time without the
    /// trait call per pixel.
    fn blend_rect(&mut self, x: i32, y: i32, width: u32, height: u32, pixel: u32, alpha: u32) {
        let a = alpha.min(255);
        if a == 0 || width == 0 || height == 0 {
            return;
        }
        if a == 255 {
            self.fill_rect(x, y, width, height, pixel);
            return;
        }
        let (cw, ch) = (self.width() as i32, self.height() as i32);
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(width as i32).min(cw);
        let y1 = y.saturating_add(height as i32).min(ch);
        for row in y0..y1 {
            for column in x0..x1 {
                let under = self.get(column as u32, row as u32);
                self.put(
                    column as u32,
                    row as u32,
                    crate::shell::blend(under, pixel, a),
                );
            }
        }
    }
}

/// A client's pixel storage: a descriptor, its length, and the mapping of it.
#[derive(Clone, Copy)]
pub struct Pool {
    /// Which client created it: ids are per connection, so the client has to be
    /// part of what a pool is.
    owner: u32,
    id: u32,
    fd: i32,
    size: u32,
    base: *mut u8,
}

/// A rectangle inside a [`Pool`], ready to be shown.
#[derive(Clone, Copy)]
pub struct Buffer {
    owner: u32,
    id: u32,
    pool: u32,
    offset: u32,
    width: u32,
    height: u32,
    stride: u32,
}

/// A window: the buffer last committed to it, and where it sits.
#[derive(Clone, Copy)]
pub struct Surface {
    owner: u32,
    id: u32,
    /// `None` until the client attaches something, which is a window that
    /// exists but shows nothing.
    buffer: Option<u32>,
    pending: Option<u32>,
    x: i32,
    y: i32,
}

/// The compositor's state: what clients have created, and the output.
pub struct Compositor<C: Canvas> {
    canvas: C,
    pools: [Option<Pool>; MAX_POOLS],
    buffers: [Option<Buffer>; MAX_BUFFERS],
    surfaces: [Option<Surface>; MAX_SURFACES],
    /// Frames shown, so a client that stops drawing is visible in a log.
    pub commits: usize,
    /// Buffers handed back, which a client waits for before reusing one.
    pub releases: usize,
    /// The mode sent in answer to a `wl_output` bind, once it has been sent.
    described: Option<(u32, u32)>,
}

impl<C: Canvas> Compositor<C> {
    /// A compositor with no clients yet, drawing into `canvas`.
    pub fn new(canvas: C) -> Self {
        Self {
            canvas,
            pools: [None; MAX_POOLS],
            buffers: [None; MAX_BUFFERS],
            surfaces: [None; MAX_SURFACES],
            commits: 0,
            releases: 0,
            described: None,
        }
    }

    /// The output, for a caller that wants to look at what was drawn.
    pub fn canvas(&self) -> &C {
        &self.canvas
    }

    /// The output, for a caller that draws on it itself — a desktop painting
    /// a wallpaper under a window, or a frame around one.
    pub fn canvas_mut(&mut self) -> &mut C {
        &mut self.canvas
    }

    /// Move a surface and put its last frame down again at the new spot.
    ///
    /// A window that is maximised changes size for the desktop, but the client
    /// keeps drawing the same buffer: what moves is where the compositor places
    /// it, so a reposition has to re-blit from the buffer already stored. Says
    /// whether the surface exists and had something to place.
    pub fn place(&mut self, owner: u32, surface: u32, x: i32, y: i32) -> bool {
        let mut placed = None;
        for slot in self.surfaces.iter_mut() {
            if let Some(window) = slot {
                if window.owner == owner && window.id == surface {
                    window.x = x;
                    window.y = y;
                    placed = Some(*window);
                }
            }
        }
        let Some(surface) = placed else {
            return false;
        };
        let Some(buffer) = surface.buffer else {
            return false;
        };
        // The wallpaper underneath belongs to the caller: this only puts the
        // client's own pixels back where the desktop asked for them.
        self.blit(surface, buffer);
        true
    }

    /// The size of the buffer in a window, if that window has one.
    ///
    /// A desktop frames a window at the size its client drew, so it has to ask
    /// the compositor rather than assume: a client is free to commit anything
    /// that fits its pool.
    pub fn size(&self, owner: u32, surface: u32) -> Option<(u32, u32)> {
        for window in self.surfaces.iter().flatten() {
            if window.owner != owner || window.id != surface {
                continue;
            }
            let buffer_id = window.buffer?;
            for buffer in self.buffers.iter().flatten() {
                if buffer.owner == owner && buffer.id == buffer_id {
                    return Some((buffer.width, buffer.height));
                }
            }
        }
        None
    }

    /// Drop every client's objects, keeping the canvas.
    ///
    /// Object ids are per client, so the second program a desktop starts has a
    /// surface 3 that is not the first program's: keeping the old mapping would
    /// draw the wrong buffer, or refuse a pool it thinks it has already mapped.
    /// The pools are unmapped here rather than leaked, since the client is gone
    /// and nothing can reach those pages again.
    pub fn forget_clients(&mut self) {
        for pool in self.pools.iter_mut() {
            if let Some(pool) = pool.take() {
                unsafe { shm::unmap(pool.base, pool.size as usize) };
            }
        }
        self.buffers = [None; MAX_BUFFERS];
        self.surfaces = [None; MAX_SURFACES];
        self.described = None;
    }

    /// Drop one client's surface, its buffers and the pool behind them.
    ///
    /// A window that closed leaves nothing reachable: the pool is a mapping the
    /// client lent this end, so unmapping it here is what keeps opening and
    /// closing windows from filling the fixed tables. The other clients' pools
    /// are untouched, which is why this is per surface rather than the blanket
    /// [`forget_clients`](Self::forget_clients).
    pub fn forget_client(&mut self, owner: u32) {
        for slot in self.surfaces.iter_mut() {
            if slot.map(|window| window.owner) == Some(owner) {
                *slot = None;
            }
        }
        for slot in self.buffers.iter_mut() {
            if slot.map(|held| held.owner) == Some(owner) {
                *slot = None;
            }
        }
        for slot in self.pools.iter_mut() {
            if slot.map(|mapped| mapped.owner) == Some(owner) {
                if let Some(mapped) = slot.take() {
                    unsafe { shm::unmap(mapped.base, mapped.size as usize) };
                }
            }
        }
    }

    /// The display mode sent to a client that bound `wl_output`, if one did.
    ///
    /// The description is written to the connection, so a caller reading its
    /// own log can report what the client was told without asking the client.
    pub fn described(&self) -> Option<(u32, u32)> {
        self.described
    }

    /// Answer one request.
    ///
    /// `Ok(())` when the request was handled or safely ignored: a client is
    /// allowed to send requests this implementation does not care about, and
    /// dropping one it will never hear about again is correct. `Err(())` means
    /// a `wl_display.error` was sent and the client is expected to close.
    pub fn handle(
        &mut self,
        owner: u32,
        conn: &mut Connection,
        objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        // An object this end never heard of belongs to a newer peer: skip it,
        // the stream stays framed, and nothing has to be said.
        let Some(interface) = event.interface else {
            return Ok(());
        };
        // A known object with an opcode its interface does not have is a
        // protocol error, and the peer waits for the answer.
        if !event.known {
            self.error(conn, event.object, INVALID_METHOD, "no such request");
            return Err(());
        }
        match (interface.name, event.opcode) {
            ("wl_display", 0) => self.sync(conn, objects, event),
            ("wl_display", 1) => self.get_registry(conn, objects, event),
            ("wl_registry", 0) => self.bind(conn, objects, event),
            ("wl_compositor", 0) => self.create_surface(owner, conn, objects, event),
            ("wl_shm", 0) => self.create_pool(owner, conn, objects, event),
            ("wl_shm_pool", 0) => self.create_buffer(owner, conn, objects, event),
            ("wl_shm_pool", 1) => {
                self.destroy_pool(owner, objects, event);
                Ok(())
            }
            ("wl_surface", 0) => {
                self.destroy_surface(owner, objects, event);
                Ok(())
            }
            ("wl_surface", 1) => {
                self.attach(owner, event);
                Ok(())
            }
            ("wl_surface", 6) => self.commit(owner, conn, objects, event),
            ("wl_buffer", 0) => {
                self.destroy_buffer(owner, objects, event);
                Ok(())
            }
            // `damage`, `set_buffer_scale` and the rest of `wl_surface` carry
            // hints this implementation does not need: it copies whole
            // buffers, so a hint changes nothing it would draw.
            _ => Ok(()),
        }
    }

    /// `wl_display.sync`: a `done` for the id the client chose, then the id is
    /// released. Keeping it would leak the client's id space one round trip at
    /// a time.
    fn sync(
        &mut self,
        conn: &mut Connection,
        objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        let Some(Value::NewId(callback)) = event.values.get(0) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "sync without id");
            return Err(());
        };
        objects
            .insert(conn::Object {
                id: callback,
                interface: &proto::WL_CALLBACK,
            })
            .ok_or(())?;
        conn.request(callback, 0, |w| w.uint(callback)).ok_or(())?;
        conn.flush().ok_or(())?;
        objects.remove(callback);
        conn.request(conn::DISPLAY_ID, 1, |w| w.uint(callback))
            .ok_or(())?;
        conn.flush().ok_or(())
    }

    /// `wl_display.get_registry`: one `global` per interface, named by its
    /// position plus one, because zero is not a name the protocol uses.
    fn get_registry(
        &mut self,
        conn: &mut Connection,
        objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        let Some(Value::NewId(registry)) = event.values.get(0) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "no registry id");
            return Err(());
        };
        objects
            .insert(conn::Object {
                id: registry,
                interface: &proto::WL_REGISTRY,
            })
            .ok_or(())?;
        for (index, (name, version)) in GLOBALS.iter().enumerate() {
            conn.request(registry, 0, |w| {
                w.uint(index as u32 + 1)?;
                w.string(Some(name))?;
                w.uint(*version)
            })
            .ok_or(())?;
        }
        conn.flush().ok_or(())
    }

    /// `wl_registry.bind`: the id is the client's, and the interface comes from
    /// the name in the request rather than from this end's table, so a client
    /// that binds something this compositor does not implement gets an object
    /// it can talk to and no answers.
    fn bind(
        &mut self,
        conn: &mut Connection,
        objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        let (Some(Value::Uint(_name)), Some(Value::Str(interface))) =
            (event.values.get(0), event.values.get(1))
        else {
            self.error(conn, event.object, INVALID_ARGUMENT, "bind without name");
            return Err(());
        };
        let (Some(Value::Uint(version)), Some(Value::NewId(id))) =
            (event.values.get(2), event.values.get(3))
        else {
            self.error(conn, event.object, INVALID_ARGUMENT, "bind without id");
            return Err(());
        };
        let Some(name) = interface else {
            self.error(
                conn,
                event.object,
                INVALID_ARGUMENT,
                "bind without interface",
            );
            return Err(());
        };
        let Some(known) = proto::lookup(name) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "unknown interface");
            return Err(());
        };
        objects
            .insert(conn::Object {
                id,
                interface: known,
            })
            .ok_or(())?;
        // A client will not allocate a pool before it knows a format, so the
        // announcement is part of the bind rather than an optional extra.
        if known.name == "wl_shm" {
            conn.request(id, 0, |w| w.uint(FORMAT_XRGB8888)).ok_or(())?;
            conn.flush().ok_or(())?;
        }
        // An application cannot size a surface without knowing the display, so
        // the description travels with the bind: one geometry, the current
        // mode, and `done` to close the batch. Physical size is reported as the
        // panel's millimetres at 96 dpi, which is what a desktop of this shape
        // would claim; no client here resolves it.
        if known.name == "wl_output" {
            let (width, height) = (self.canvas.width() as i32, self.canvas.height() as i32);
            conn.request(id, 0, |w| {
                w.int(0)?;
                w.int(0)?;
                w.int(width * 254 / 960)?;
                w.int(height * 254 / 960)?;
                w.int(0)?;
                w.string(Some("BlueKernel"))?;
                w.string(Some("framebuffer"))?;
                w.int(0)
            })
            .ok_or(())?;
            conn.request(id, 1, |w| {
                w.uint(1)?;
                w.int(width)?;
                w.int(height)?;
                w.int(60_000)
            })
            .ok_or(())?;
            conn.request(id, 2, |_w| Some(())).ok_or(())?;
            conn.flush().ok_or(())?;
            self.described = Some((width as u32, height as u32));
        }
        // A seat announces what it can send before a client asks for any of
        // it: this desktop has a pointer and a keyboard, and the client decides
        // which to create from that answer.
        if known.name == "wl_seat" {
            conn.request(id, 0, |w| w.uint(CAPABILITY_POINTER | CAPABILITY_KEYBOARD))
                .ok_or(())?;
            conn.flush().ok_or(())?;
        }
        let _ = version;
        Ok(())
    }

    /// `wl_compositor.create_surface`.
    fn create_surface(
        &mut self,
        owner: u32,
        conn: &mut Connection,
        objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        let Some(Value::NewId(id)) = event.values.get(0) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "no surface id");
            return Err(());
        };
        objects
            .insert(conn::Object {
                id,
                interface: &proto::WL_SURFACE,
            })
            .ok_or(())?;
        for slot in self.surfaces.iter_mut() {
            if slot.is_none() {
                *slot = Some(Surface {
                    owner,
                    id,
                    buffer: None,
                    pending: None,
                    x: 0,
                    y: 0,
                });
                return Ok(());
            }
        }
        self.error(conn, id, INVALID_ARGUMENT, "too many surfaces");
        Err(())
    }

    /// `wl_shm.create_pool`: the descriptor arrives as `SCM_RIGHTS` data and is
    /// mapped, after which the client's writes are this compositor's reads.
    fn create_pool(
        &mut self,
        owner: u32,
        conn: &mut Connection,
        objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        let (Some(Value::NewId(id)), Some(Value::Fd(index)), Some(Value::Int(size))) = (
            event.values.get(0),
            event.values.get(1),
            event.values.get(2),
        ) else {
            self.error(
                conn,
                event.object,
                INVALID_ARGUMENT,
                "malformed create_pool",
            );
            return Err(());
        };
        let Some(&fd) = event.fds.get(index as usize) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "missing descriptor");
            return Err(());
        };
        if size <= 0 {
            self.error(conn, event.object, INVALID_ARGUMENT, "empty pool");
            return Err(());
        }
        let Some(base) = shm::map(fd, size as u32) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "cannot map pool");
            return Err(());
        };
        objects
            .insert(conn::Object {
                id,
                interface: &proto::WL_SHM_POOL,
            })
            .ok_or(())?;
        for slot in self.pools.iter_mut() {
            if slot.is_none() {
                *slot = Some(Pool {
                    owner,
                    id,
                    fd,
                    size: size as u32,
                    base,
                });
                return Ok(());
            }
        }
        // No slot left: the mapping is dropped here rather than leaked, since
        // the client keeps its own descriptor and loses nothing by it.
        unsafe { shm::unmap(base, size as usize) };
        self.error(conn, id, INVALID_ARGUMENT, "too many pools");
        Err(())
    }

    /// `wl_shm_pool.create_buffer`: the rectangle is checked against the pool
    /// before it is recorded, because a buffer that runs past its mapping would
    /// be read out of bounds on the frame that commits it.
    fn create_buffer(
        &mut self,
        owner: u32,
        conn: &mut Connection,
        objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        let (Some(Value::NewId(id)), Some(Value::Int(offset)), Some(Value::Int(width))) = (
            event.values.get(0),
            event.values.get(1),
            event.values.get(2),
        ) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "malformed buffer");
            return Err(());
        };
        let (Some(Value::Int(height)), Some(Value::Int(stride)), Some(Value::Uint(format))) = (
            event.values.get(3),
            event.values.get(4),
            event.values.get(5),
        ) else {
            self.error(conn, event.object, INVALID_ARGUMENT, "malformed buffer");
            return Err(());
        };
        let Some(pool) = self.pool(owner, event.object) else {
            self.error(
                conn,
                event.object,
                INVALID_ARGUMENT,
                "buffer outside a pool",
            );
            return Err(());
        };
        if width <= 0 || height <= 0 {
            self.error(conn, id, INVALID_ARGUMENT, "empty buffer");
            return Err(());
        }
        if format != FORMAT_XRGB8888 {
            self.error(conn, id, INVALID_ARGUMENT, "unsupported format");
            return Err(());
        }
        let minimum = width as u32 * 4;
        if (stride as u32) < minimum {
            self.error(conn, id, INVALID_ARGUMENT, "stride shorter than a row");
            return Err(());
        }
        let end = offset as u32 + stride as u32 * height as u32;
        if offset < 0 || end > pool.size {
            self.error(conn, id, INVALID_ARGUMENT, "buffer past its pool");
            return Err(());
        }
        objects
            .insert(conn::Object {
                id,
                interface: &proto::WL_BUFFER,
            })
            .ok_or(())?;
        for slot in self.buffers.iter_mut() {
            if slot.is_none() {
                *slot = Some(Buffer {
                    owner,
                    id,
                    pool: pool.id,
                    offset: offset as u32,
                    width: width as u32,
                    height: height as u32,
                    stride: stride as u32,
                });
                return Ok(());
            }
        }
        self.error(conn, id, INVALID_ARGUMENT, "too many buffers");
        Err(())
    }

    /// `wl_shm_pool.destroy`: the mapping goes back with it. The descriptor is
    /// the client's and is not closed here.
    fn destroy_pool(&mut self, owner: u32, objects: &mut Objects, event: Event) {
        let mut released = None;
        for slot in self.pools.iter_mut() {
            let Some(pool) = *slot else { continue };
            if pool.owner == owner && pool.id == event.object {
                *slot = None;
                released = Some(pool);
            }
        }
        if let Some(pool) = released {
            // The pages are this pool's alone while it lives, and it no longer
            // does.
            unsafe { shm::unmap(pool.base, pool.size as usize) };
        }
        // A destroyed pool takes its buffers with it: the protocol says so, and
        // their ids are the client's to release.
        for slot in self.buffers.iter_mut() {
            let Some(buffer) = *slot else { continue };
            if released.map(|pool| (pool.owner, pool.id)) == Some((buffer.owner, buffer.pool)) {
                *slot = None;
            }
        }
        objects.remove(event.object);
    }

    /// `wl_surface.destroy`.
    fn destroy_surface(&mut self, owner: u32, objects: &mut Objects, event: Event) {
        for slot in self.surfaces.iter_mut() {
            let Some(surface) = *slot else { continue };
            if surface.owner == owner && surface.id == event.object {
                *slot = None;
            }
        }
        objects.remove(event.object);
    }

    /// `wl_buffer.destroy`.
    fn destroy_buffer(&mut self, owner: u32, objects: &mut Objects, event: Event) {
        for slot in self.buffers.iter_mut() {
            let Some(buffer) = *slot else { continue };
            if buffer.owner == owner && buffer.id == event.object {
                *slot = None;
            }
        }
        objects.remove(event.object);
    }

    /// `wl_surface.attach`: remembered until the commit. A null buffer detaches
    /// the surface, which is a window that keeps its place and shows nothing.
    fn attach(&mut self, owner: u32, event: Event) {
        let buffer = match event.values.get(0) {
            Some(Value::Object(id)) if id != 0 => Some(id),
            _ => None,
        };
        let x = match event.values.get(1) {
            Some(Value::Int(x)) => x,
            _ => 0,
        };
        let y = match event.values.get(2) {
            Some(Value::Int(y)) => y,
            _ => 0,
        };
        for slot in self.surfaces.iter_mut() {
            let Some(surface) = slot else { continue };
            if surface.owner == owner && surface.id == event.object {
                surface.pending = buffer;
                surface.x = x;
                surface.y = y;
            }
        }
    }

    /// `wl_surface.commit`: the pending buffer becomes the window's contents,
    /// and is handed back so the client may draw the next frame into it.
    fn commit(
        &mut self,
        owner: u32,
        conn: &mut Connection,
        _objects: &mut Objects,
        event: Event,
    ) -> Result<(), ()> {
        let mut shown = None;
        for slot in self.surfaces.iter_mut() {
            let Some(surface) = slot else { continue };
            if surface.owner == owner && surface.id == event.object {
                surface.buffer = surface.pending;
                shown = Some(*surface);
            }
        }
        let Some(surface) = shown else {
            return Ok(());
        };
        let Some(buffer_id) = surface.buffer else {
            return Ok(());
        };
        self.blit(surface, buffer_id);
        self.commits += 1;
        // A buffer is single-use until released: the client waits for this
        // before writing the next frame, so the copy above has to be done.
        //
        // The release itself is best effort. A client that has already closed
        // its end cannot hear it, and that says nothing about *this* request:
        // the frame is on the output either way, and a compositor that
        // answered a closed connection with a protocol error would take itself
        // down every time a window quit.
        if conn.request(buffer_id, 0, |_w| Some(())).is_some() {
            self.releases += 1;
            let _ = conn.flush();
        }
        Ok(())
    }

    /// Copy one buffer into the output at the surface's position, clipped to
    /// both the buffer and the output.
    fn blit(&mut self, surface: Surface, buffer_id: u32) {
        let Some(buffer) = self.buffer(surface.owner, buffer_id) else {
            return;
        };
        let Some(pool) = self.pool(buffer.owner, buffer.pool) else {
            return;
        };
        let width = self.canvas.width() as i64;
        let height = self.canvas.height() as i64;
        for row in 0..buffer.height as i64 {
            let y = surface.y as i64 + row;
            if y < 0 || y >= height {
                continue;
            }
            for column in 0..buffer.width as i64 {
                let x = surface.x as i64 + column;
                if x < 0 || x >= width {
                    continue;
                }
                let at = buffer.offset as usize
                    + buffer.stride as usize * row as usize
                    + 4 * column as usize;
                // The pool is mapped for this process and the bounds were
                // checked when the buffer was created.
                let pixel = unsafe { *(pool.base.add(at) as *const u32) };
                self.canvas.put(x as u32, y as u32, pixel);
            }
        }
    }

    fn pool(&self, owner: u32, id: u32) -> Option<Pool> {
        self.pools
            .iter()
            .flatten()
            .find(|pool| pool.owner == owner && pool.id == id)
            .copied()
    }

    fn buffer(&self, owner: u32, id: u32) -> Option<Buffer> {
        self.buffers
            .iter()
            .flatten()
            .find(|buffer| buffer.owner == owner && buffer.id == id)
            .copied()
    }

    /// Tell the client which request it may not send, which is the only answer
    /// the protocol has for one.
    fn error(&mut self, conn: &mut Connection, object: u32, code: u32, message: &str) {
        let _ = conn.request(conn::DISPLAY_ID, 0, |w| {
            w.object(object)?;
            w.uint(code)?;
            w.string(Some(message))
        });
        let _ = conn.flush();
    }
}
