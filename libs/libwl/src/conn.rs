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

//! A connection and its object table: the part of Wayland that sits on top of
//! [`crate::wire`].
//!
//! Every message names an object by id, and the id is chosen by whoever
//! creates it — a client picks the id of its registry, a compositor picks the
//! id of a surface it creates. Both ends therefore keep the same table: id to
//! interface, so an incoming opcode can be interpreted. That table is
//! [`Objects`], and it is small and fixed because this userland has no heap
//! growth to spare: ids come from a counter that skips ids still in use, and a
//! full table fails the call rather than allocating.
//!
//! `Connection` is the transport itself: one descriptor, one message being
//! built, and the descriptors it will carry. `request` builds a message,
//! `flush` sends it, and `receive` reads the other direction with its
//! descriptors. One message per send keeps descriptors unambiguous — a
//! `recvmsg` that carried several messages would make the `h` index of the
//! later ones ambiguous, which is a problem this crate does not have yet
//! because it never batches.

use crate::proto::Interface;
use crate::wire::{self, Writer, MAX_FDS, MAX_MESSAGE};

/// The id every connection starts with: `wl_display` is object 1 on both ends,
/// and no one has to be told.
pub const DISPLAY_ID: u32 = 1;

/// Most objects one connection can name.
pub const MAX_OBJECTS: usize = 96;

/// Most descriptors one `receive` collects.
pub const MAX_RECEIVE_FDS: usize = 8;

/// One entry of the table.
#[derive(Clone, Copy, Debug)]
pub struct Object {
    pub id: u32,
    pub interface: &'static Interface,
}

/// Id to interface, with ids allocated on demand.
#[derive(Debug)]
pub struct Objects {
    slots: [Option<Object>; MAX_OBJECTS],
    next: u32,
}

impl Objects {
    /// A table holding only `wl_display`.
    pub fn new() -> Self {
        let mut slots = [None; MAX_OBJECTS];
        slots[0] = Some(Object {
            id: DISPLAY_ID,
            interface: &crate::proto::WL_DISPLAY,
        });
        Self { slots, next: 2 }
    }

    /// Number of objects in the table.
    pub fn len(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// Whether only `wl_display` is in the table.
    pub fn is_empty(&self) -> bool {
        self.len() <= 1
    }

    /// Add `object`, or fail when the table is full or the id is taken.
    ///
    /// A duplicate is a protocol error rather than a replacement: the two ends
    /// would otherwise disagree about what the id means.
    pub fn insert(&mut self, object: Object) -> Option<()> {
        if self.get(object.id).is_some() {
            return None;
        }
        for slot in self.slots.iter_mut() {
            if slot.is_none() {
                *slot = Some(object);
                return Some(());
            }
        }
        None
    }

    /// The interface `id` names, if it is in the table.
    pub fn get(&self, id: u32) -> Option<&'static Interface> {
        self.slots
            .iter()
            .flatten()
            .find(|object| object.id == id)
            .map(|object| object.interface)
    }

    /// Every object in the table, in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = Object> + '_ {
        self.slots.iter().flatten().copied()
    }

    /// The first object of interface `name`.
    pub fn find(&self, name: &str) -> Option<Object> {
        self.iter().find(|object| object.interface.name == name)
    }

    /// Take `id` out of the table.
    pub fn remove(&mut self, id: u32) -> Option<Object> {
        for slot in self.slots.iter_mut() {
            let Some(object) = *slot else { continue };
            if object.id == id {
                *slot = None;
                return Some(object);
            }
        }
        None
    }

    /// The next id to hand out, reserving it.
    ///
    /// Ids in the table are skipped, because a peer that is still using one
    /// would otherwise see its object change meaning underneath it.
    pub fn allocate(&mut self) -> Option<u32> {
        // The counter stays below the top of the id space: the low ids are the
        // ones a client and a compositor both name by convention.
        while self.next < 0xff00_0000 {
            let id = self.next;
            self.next += 1;
            if self.get(id).is_none() {
                return Some(id);
            }
        }
        None
    }
}

impl Default for Objects {
    fn default() -> Self {
        Self::new()
    }
}

/// Which table an opcode is looked up in.
///
/// The direction is not cosmetic: `wl_surface`'s opcode 0 is `destroy` as a
/// request and would be `enter`'s neighbour as an event, so a reader that
/// guessed would decode the wrong signature.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// This end is the compositor: incoming messages are requests.
    Requests,
    /// This end is a client: incoming messages are events.
    Events,
}

/// One decoded message, borrowed from the buffer it arrived in.
pub struct Event<'a> {
    /// Object the message was addressed to.
    pub object: u32,
    /// That object's interface, or `None` when this end does not know the id.
    pub interface: Option<&'static Interface>,
    /// Whether the interface has this opcode in the direction being read.
    ///
    /// A message can name an object this end knows and still be
    /// unintelligible — a newer peer's request at a higher version — and the
    /// two cases need different answers: an unknown object is ignored, an
    /// unknown request is a protocol error the peer has to hear about.
    pub known: bool,
    /// Request or event number.
    pub opcode: u16,
    /// Decoded arguments, empty when the object or the opcode is unknown.
    pub values: wire::heapless_vec::Values<'a>,
    /// Descriptors that arrived with the batch, indexed by `Value::Fd`.
    pub fds: &'a [i32],
}

/// Walk every message in `buf`, handing each to `handler`.
///
/// A message for an object this end does not know is delivered with
/// `interface: None` and no arguments, and the walk continues from the next
/// message: the size word is enough to stay synchronised, which is what lets a
/// newer peer talk to an older one.
///
/// The handler gets the table so it can create the objects a constructor
/// request names — `new_id` is chosen by the sender, so the receiver just
/// records it.
///
/// Returns how many bytes were consumed, or `None` when a header is not a
/// header.
pub fn dispatch<C>(
    context: &mut C,
    objects: &mut Objects,
    direction: Direction,
    buf: &[u8],
    fds: &[i32],
    handler: &mut dyn FnMut(&mut C, &mut Objects, Event<'_>),
) -> Option<usize> {
    let mut pos = 0;
    while pos + wire::HEADER_LEN <= buf.len() {
        let message = &buf[pos..];
        let header = wire::Header::parse(message)?;
        let interface = objects.get(header.object);
        let mut values = wire::heapless_vec::Values::new();
        let mut known = false;
        if let Some(interface) = interface {
            let entry = match direction {
                Direction::Requests => interface.message(header.opcode, false),
                Direction::Events => interface.message(header.opcode, true),
            };
            if let Some(entry) = entry {
                known = true;
                values = wire::decode(entry.signature, message)?;
            }
        }
        handler(
            context,
            objects,
            Event {
                object: header.object,
                interface,
                known,
                opcode: header.opcode,
                values,
                fds,
            },
        );
        pos += header.size as usize;
    }
    Some(pos)
}

/// One end of a Wayland connection.
pub struct Connection {
    fd: i32,
    /// The message being built, and whether it is waiting to be sent.
    outgoing: [u8; MAX_MESSAGE],
    outgoing_len: usize,
    pending: bool,
    outgoing_fds: [i32; MAX_FDS],
    outgoing_fd_count: usize,
}

impl Connection {
    /// Wrap `fd`, which must be a connected `AF_UNIX` socket.
    pub fn new(fd: i32) -> Self {
        Self {
            fd,
            outgoing: [0; MAX_MESSAGE],
            outgoing_len: 0,
            pending: false,
            outgoing_fds: [0; MAX_FDS],
            outgoing_fd_count: 0,
        }
    }

    /// The descriptor this end reads and writes.
    pub fn fd(&self) -> i32 {
        self.fd
    }

    /// Whether a built message has not been sent yet.
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// Build one request, sending whatever was built before it.
    ///
    /// `args` writes the arguments in the order the interface's signature
    /// names them; the closure's `None` aborts the message rather than sending
    /// a truncated one.
    pub fn request(
        &mut self,
        object: u32,
        opcode: u16,
        args: impl FnOnce(&mut Writer) -> Option<()>,
    ) -> Option<()> {
        if self.pending {
            self.flush()?;
        }
        let mut writer = Writer::new(&mut self.outgoing, object, opcode)?;
        args(&mut writer)?;
        let (len, fds, fd_count) = writer.finish();
        self.outgoing_len = len;
        self.outgoing_fds = fds;
        self.outgoing_fd_count = fd_count;
        self.pending = true;
        Some(())
    }

    /// Send the message `request` built.
    pub fn flush(&mut self) -> Option<()> {
        if !self.pending {
            return Some(());
        }
        let sent = crate::fd::send(
            self.fd,
            &self.outgoing[..self.outgoing_len],
            &self.outgoing_fds[..self.outgoing_fd_count],
        )?;
        if sent != self.outgoing_len {
            return None;
        }
        self.pending = false;
        self.outgoing_len = 0;
        self.outgoing_fd_count = 0;
        Some(())
    }

    /// Read whatever has arrived, with the descriptors it carried.
    ///
    /// Returns the byte count and how many descriptors landed in `fds`.
    pub fn receive(
        &self,
        buf: &mut [u8],
        fds: &mut [i32; MAX_RECEIVE_FDS],
    ) -> Option<(usize, usize)> {
        crate::fd::receive(self.fd, buf, fds)
    }
}

/// Bytes read from a connection that no message has consumed yet.
///
/// A stream delivers messages in pieces: one read may stop in the middle of a
/// message, and one send may carry several. A reader that waits for a specific
/// event therefore keeps the tail until the rest of its message arrives,
/// instead of assuming the whole answer came at once.
pub struct Framer {
    buf: [u8; MAX_MESSAGE],
    len: usize,
}

impl Default for Framer {
    fn default() -> Self {
        Self::new()
    }
}

impl Framer {
    pub fn new() -> Self {
        Self {
            buf: [0; MAX_MESSAGE],
            len: 0,
        }
    }

    /// Bytes held that no message has consumed yet.
    pub fn pending(&self) -> usize {
        self.len
    }

    /// Read whatever has arrived into the tail.
    ///
    /// Returns the byte count and how many descriptors came with it; a count of
    /// zero is the peer closing.
    pub fn fill(
        &mut self,
        conn: &Connection,
        fds: &mut [i32; MAX_RECEIVE_FDS],
    ) -> Option<(usize, usize)> {
        self.fill_flags(conn, fds, 0)
    }

    /// [`fill`](Self::fill) with the receive flags passed through.
    ///
    /// A server that watches several clients cannot block on any one of them,
    /// so it asks with [`crate::fd::DONTWAIT`] and reads `None` as "nothing yet"
    /// rather than "gone": a peer that closed reports zero bytes instead.
    pub fn fill_flags(
        &mut self,
        conn: &Connection,
        fds: &mut [i32; MAX_RECEIVE_FDS],
        flags: i32,
    ) -> Option<(usize, usize)> {
        if self.len == self.buf.len() {
            return None;
        }
        let (len, fd_count) =
            crate::fd::receive_flags(conn.fd(), &mut self.buf[self.len..], fds, flags)?;
        self.len += len;
        Some((len, fd_count))
    }

    /// The first whole message, if the buffer holds one.
    pub fn message(&self) -> Option<&[u8]> {
        let header = wire::Header::parse(&self.buf[..self.len])?;
        if header.size as usize > self.len {
            return None;
        }
        Some(&self.buf[..header.size as usize])
    }

    /// Drop the `size` bytes of the message `message` handed out.
    pub fn advance(&mut self, size: usize) {
        if size >= self.len {
            self.len = 0;
            return;
        }
        self.buf.copy_within(size..self.len, 0);
        self.len -= size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto;
    use crate::wire::{self, Writer};

    fn message(object: u32, opcode: u16, args: &dyn Fn(&mut Writer)) -> ([u8; 64], usize) {
        let mut buf = [0u8; 64];
        let mut writer = Writer::new(&mut buf, object, opcode).unwrap();
        args(&mut writer);
        let (len, _, _) = writer.finish();
        (buf, len)
    }

    #[test]
    fn a_framer_keeps_a_message_until_its_tail_arrives() {
        let (buf, len) = message(DISPLAY_ID, 1, &|w| {
            w.object(7).unwrap();
        });
        let mut framer = Framer::new();
        framer.buf[..len / 2].copy_from_slice(&buf[..len / 2]);
        framer.len = len / 2;
        assert!(framer.message().is_none());
        framer.buf[framer.len..len].copy_from_slice(&buf[framer.len..len]);
        framer.len = len;
        let whole = framer.message().expect("whole message");
        assert_eq!(whole.len(), len);
        assert_eq!(wire::Header::parse(whole).map(|h| h.opcode), Some(1));
    }

    #[test]
    fn a_framer_hands_out_batched_messages_one_at_a_time() {
        let (first, first_len) = message(DISPLAY_ID, 0, &|_w| {});
        let (second, second_len) = message(2, 1, &|w| {
            w.uint(9).unwrap();
        });
        let mut framer = Framer::new();
        framer.buf[..first_len].copy_from_slice(&first[..first_len]);
        framer.buf[first_len..first_len + second_len].copy_from_slice(&second[..second_len]);
        framer.len = first_len + second_len;
        let head = framer.message().expect("first");
        assert_eq!(head.len(), first_len);
        let size = head.len();
        framer.advance(size);
        let next = framer.message().expect("second");
        assert_eq!(next.len(), second_len);
        assert_eq!(wire::Header::parse(next).map(|h| h.object), Some(2));
    }

    #[test]
    fn a_new_table_holds_the_display() {
        let objects = Objects::new();
        assert_eq!(objects.len(), 1);
        assert_eq!(
            objects.get(DISPLAY_ID).map(|interface| interface.name),
            Some("wl_display")
        );
    }

    #[test]
    fn allocate_skips_ids_in_use() {
        let mut objects = Objects::new();
        let first = objects.allocate().unwrap();
        assert_eq!(first, 2);
        objects
            .insert(Object {
                id: first,
                interface: &proto::WL_REGISTRY,
            })
            .unwrap();
        assert_eq!(objects.allocate().unwrap(), 3);
    }

    #[test]
    fn insert_refuses_a_taken_id() {
        let mut objects = Objects::new();
        assert!(objects
            .insert(Object {
                id: DISPLAY_ID,
                interface: &proto::WL_REGISTRY,
            })
            .is_none());
    }

    #[test]
    fn remove_frees_the_id_for_reuse() {
        let mut objects = Objects::new();
        let id = objects.allocate().unwrap();
        objects
            .insert(Object {
                id,
                interface: &proto::WL_CALLBACK,
            })
            .unwrap();
        assert!(objects.remove(id).is_some());
        assert!(objects.get(id).is_none());
    }

    #[test]
    fn a_full_table_fails_instead_of_growing() {
        let mut objects = Objects::new();
        for _ in 1..MAX_OBJECTS {
            let id = objects.allocate().unwrap();
            objects
                .insert(Object {
                    id,
                    interface: &proto::WL_CALLBACK,
                })
                .unwrap();
        }
        assert_eq!(objects.len(), MAX_OBJECTS);
        assert!(objects.allocate().is_some());
        let id = objects.allocate().unwrap();
        assert!(objects
            .insert(Object {
                id,
                interface: &proto::WL_CALLBACK,
            })
            .is_none());
    }

    #[test]
    fn dispatch_walks_every_message_in_a_batch() {
        let mut objects = Objects::new();
        objects
            .insert(Object {
                id: 2,
                interface: &proto::WL_REGISTRY,
            })
            .unwrap();
        let (first, first_len) = message(2, 0, &|w| {
            w.uint(1).unwrap();
            w.string(Some("wl_compositor")).unwrap();
            w.uint(4).unwrap();
        });
        let (second, second_len) = message(2, 1, &|w| {
            w.uint(9).unwrap();
        });
        let mut batch = [0u8; 128];
        batch[..first_len].copy_from_slice(&first[..first_len]);
        batch[first_len..first_len + second_len].copy_from_slice(&second[..second_len]);
        let mut names = [0u32; 4];
        let mut count = 0;
        let mut seen: [u16; 4] = [0; 4];
        let mut handler = |names: &mut [u32; 4], _objects: &mut Objects, event: Event| {
            assert!(event.known);
            seen[count] = event.opcode;
            if let Some(wire::Value::Uint(name)) = event.values.get(0) {
                names[count] = name;
            }
            count += 1;
        };
        let consumed = dispatch(
            &mut names,
            &mut objects,
            Direction::Events,
            &batch[..first_len + second_len],
            &[],
            &mut handler,
        )
        .unwrap();
        assert_eq!(consumed, first_len + second_len);
        assert_eq!(count, 2);
        assert_eq!(names[0], 1);
    }

    #[test]
    fn an_unknown_object_is_skipped_and_the_next_message_still_parses() {
        let mut objects = Objects::new();
        let (unknown, unknown_len) = message(0xdead, 0x7f, &|w| {
            w.uint(0xa1).unwrap();
            w.string(Some("future")).unwrap();
        });
        let (known, known_len) = message(DISPLAY_ID, 1, &|w| {
            w.uint(7).unwrap();
        });
        let mut batch = [0u8; 128];
        batch[..unknown_len].copy_from_slice(&unknown[..unknown_len]);
        batch[unknown_len..unknown_len + known_len].copy_from_slice(&known[..known_len]);
        let mut count = 0;
        let mut handler = |count: &mut usize, _objects: &mut Objects, event: Event| {
            if event.interface.is_none() {
                assert_eq!(event.object, 0xdead);
                assert_eq!(event.values.len(), 0);
            } else {
                assert_eq!(*count, 1);
                assert!(event.known);
            }
            *count += 1;
        };
        let consumed = dispatch(
            &mut count,
            &mut objects,
            Direction::Events,
            &batch[..unknown_len + known_len],
            &[],
            &mut handler,
        )
        .unwrap();
        assert_eq!(consumed, unknown_len + known_len);
        assert_eq!(count, 2);
    }

    #[test]
    fn an_unknown_opcode_on_a_known_object_is_reported_as_unknown() {
        let mut objects = Objects::new();
        let (buf, len) = message(DISPLAY_ID, 9, &|_w| {});
        let mut known = true;
        let mut handler = |known: &mut bool, _objects: &mut Objects, event: Event| {
            *known = event.known;
        };
        dispatch(
            &mut known,
            &mut objects,
            Direction::Events,
            &buf[..len],
            &[],
            &mut handler,
        )
        .unwrap();
        assert!(!known);
    }

    /// `wl_surface`'s opcode 0 is `destroy` as a request and `enter` as an
    /// event, so the direction decides which signature the arguments follow.
    #[test]
    fn the_direction_picks_the_table() {
        let mut objects = Objects::new();
        objects
            .insert(Object {
                id: 3,
                interface: &proto::WL_SURFACE,
            })
            .unwrap();
        // `enter` carries one object; read as a request the same bytes would be
        // `destroy`, which carries nothing.
        let (buf, len) = message(3, 0, &|w| {
            w.object(1).unwrap();
        });
        let mut counts = [0usize; 2];
        let mut events = |counts: &mut [usize; 2], _objects: &mut Objects, event: Event| {
            counts[0] = event.values.len();
        };
        dispatch(
            &mut counts,
            &mut objects,
            Direction::Events,
            &buf[..len],
            &[],
            &mut events,
        )
        .unwrap();
        let mut requests = |counts: &mut [usize; 2], _objects: &mut Objects, event: Event| {
            counts[1] = event.values.len();
        };
        dispatch(
            &mut counts,
            &mut objects,
            Direction::Requests,
            &buf[..len],
            &[],
            &mut requests,
        )
        .unwrap();
        assert_eq!(counts[0], 1);
        assert_eq!(counts[1], 0);
    }
}
