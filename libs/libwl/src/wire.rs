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

//! The Wayland wire format: one message is an 8-byte header and a word
//! aligned argument block.
//!
//! A connection to a compositor carries nothing but these messages, so the
//! format is the whole protocol's foundation: `object` picks a protocol object
//! in this connection's table, `opcode` picks one of its requests or events,
//! and `size` bounds the arguments that follow. `size` counts the header,
//! which is what lets a reader skip a message it does not understand instead
//! of desynchronising the stream.
//!
//! Arguments are packed in the order the interface's signature names them:
//! `i` int, `u` uint, `f` fixed (24.8), `s` string, `a` array, `o` object,
//! `n` new object id, `h` file descriptor. A string carries its terminating
//! NUL in its length and is padded to a word; an array carries a byte count
//! and is padded the same way; a descriptor is an index into the descriptors
//! that travelled with the message as `SCM_RIGHTS` data, never a raw number,
//! so passing a `memfd` across a process boundary does not depend on the two
//! sides agreeing on numbers.
//!
//! This module is deliberately `core` only and allocates nothing: the encoder
//! writes into a caller-owned buffer and the decoder borrows from the message
//! it was handed, which is how both a compositor's and a client's hot path can
//! avoid a heap the kernel side does not have.

use crate::proto::Signature;

/// Bytes of a message header.
pub const HEADER_LEN: usize = 8;

/// Largest message this layer builds or reads, matching libwayland's socket
/// buffer: a sender that wants more has to split the work into several
/// requests.
pub const MAX_MESSAGE: usize = 4096;

/// Most descriptors one message may carry.
pub const MAX_FDS: usize = 4;

/// The words a message starts with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    /// Protocol object this message is addressed to.
    pub object: u32,
    /// Request or event number inside that object's interface.
    pub opcode: u16,
    /// Whole message size in bytes, header included, always a multiple of 4.
    pub size: u16,
}

impl Header {
    /// Read the header at the front of `buf`.
    ///
    /// A size below the header, above the buffer or off a word boundary is a
    /// stream that cannot be resynchronised, so it is rejected rather than
    /// clamped: the caller drops the connection.
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER_LEN {
            return None;
        }
        let object = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let word = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let size = (word & 0xffff) as usize;
        let opcode = (word >> 16) as u16;
        if size < HEADER_LEN || size > buf.len() || size % 4 != 0 {
            return None;
        }
        Some(Self {
            object,
            opcode,
            size: size as u16,
        })
    }

    /// Write the header into the first [`HEADER_LEN`] bytes of `out`.
    pub fn write(&self, out: &mut [u8]) -> Option<usize> {
        if out.len() < HEADER_LEN {
            return None;
        }
        out[..4].copy_from_slice(&self.object.to_le_bytes());
        let word = (self.size as u32 & 0xffff) | ((self.opcode as u32) << 16);
        out[4..8].copy_from_slice(&word.to_le_bytes());
        Some(HEADER_LEN)
    }
}

fn padded(len: usize) -> usize {
    (len + 3) & !3
}

/// Builds one message into a caller-owned buffer.
///
/// The header's size word is only known once the last argument is written, so
/// the buffer keeps a hole there and [`finish`](Self::finish) fills it in. A
/// writer never grows its buffer: an argument that does not fit fails the
/// call, and the caller reports the error instead of sending a truncated
/// message the peer would misread.
pub struct Writer<'a> {
    buf: &'a mut [u8],
    len: usize,
    /// Descriptors the caller handed to [`fd`](Self::fd), in message order.
    fds: [i32; MAX_FDS],
    fd_count: usize,
}

impl<'a> Writer<'a> {
    /// Start a message for `object`'s request or event number `opcode`.
    pub fn new(buf: &'a mut [u8], object: u32, opcode: u16) -> Option<Self> {
        let header = Header {
            object,
            opcode,
            size: HEADER_LEN as u16,
        };
        header.write(buf)?;
        Some(Self {
            buf,
            len: HEADER_LEN,
            fds: [0; MAX_FDS],
            fd_count: 0,
        })
    }

    /// Bytes written so far, header included.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing but the header has been written.
    pub fn is_empty(&self) -> bool {
        self.len == HEADER_LEN
    }

    fn room(&self, bytes: usize) -> Option<()> {
        if self.len + bytes > self.buf.len() {
            return None;
        }
        Some(())
    }

    /// `i`: a signed 32-bit integer.
    pub fn int(&mut self, value: i32) -> Option<()> {
        self.uint(value as u32)
    }

    /// `u`: an unsigned 32-bit integer, and the encoding every other scalar
    /// shares.
    pub fn uint(&mut self, value: u32) -> Option<()> {
        self.room(4)?;
        self.buf[self.len..self.len + 4].copy_from_slice(&value.to_le_bytes());
        self.len += 4;
        Some(())
    }

    /// `f`: 24.8 fixed point, which is the same word as an `i` on the wire.
    pub fn fixed(&mut self, value: i32) -> Option<()> {
        self.int(value)
    }

    /// `o`/`n`: an object id, including the id a constructor creates.
    pub fn object(&mut self, id: u32) -> Option<()> {
        self.uint(id)
    }

    /// `s`: a UTF-8 string with its NUL, padded to a word. `None` is the
    /// protocol's NULL string, which is a zero length and no bytes at all.
    pub fn string(&mut self, value: Option<&str>) -> Option<()> {
        match value {
            None => self.uint(0),
            Some(text) => {
                let bytes = text.as_bytes();
                // The length covers the NUL; the padding is not part of it.
                let total = padded(bytes.len() + 1);
                self.uint((bytes.len() + 1) as u32)?;
                self.room(total)?;
                self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
                // The terminator and the padding are both zero, which is what
                // a reader that trusts the length never looks at.
                for byte in &mut self.buf[self.len + bytes.len()..self.len + total] {
                    *byte = 0;
                }
                self.len += total;
                Some(())
            }
        }
    }

    /// `a`: raw bytes with a byte count, padded to a word.
    pub fn array(&mut self, bytes: &[u8]) -> Option<()> {
        let total = padded(bytes.len());
        self.uint(bytes.len() as u32)?;
        self.room(total)?;
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        for byte in &mut self.buf[self.len + bytes.len()..self.len + total] {
            *byte = 0;
        }
        self.len += total;
        Some(())
    }

    /// `h`: a descriptor, recorded here and carried as ancillary data by the
    /// send that follows.
    pub fn fd(&mut self, fd: i32) -> Option<()> {
        if self.fd_count == MAX_FDS {
            return None;
        }
        let index = self.fd_count as u32;
        self.fds[self.fd_count] = fd;
        self.fd_count += 1;
        self.uint(index)
    }

    /// Close the message and report its size and the descriptors to send with
    /// it.
    pub fn finish(self) -> (usize, [i32; MAX_FDS], usize) {
        let header = Header {
            object: u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]),
            opcode: u16::from_le_bytes([self.buf[6], self.buf[7]]),
            size: self.len as u16,
        };
        // The buffer was sized by `new`, so this cannot fail.
        let _ = header.write(self.buf);
        (self.len, self.fds, self.fd_count)
    }
}

/// Length of the leading run of whole messages in `bytes`.
///
/// A stream delivers bytes, not messages: one `recvmsg` may end in the middle
/// of a message whenever the sender's write was cut short. A caller that
/// dispatches must hand over only whole messages and keep the tail for the
/// next read, and this is what tells it where to cut.
pub fn complete(bytes: &[u8]) -> usize {
    let mut pos = 0;
    while pos + HEADER_LEN <= bytes.len() {
        let Some(header) = Header::parse(&bytes[pos..]) else {
            break;
        };
        let size = header.size as usize;
        if size < HEADER_LEN || pos + size > bytes.len() {
            break;
        }
        pos += size;
    }
    pos
}

/// Reads the arguments of one message, borrowing from its bytes.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Read the arguments of `message`, which must be one whole message
    /// starting with its header.
    pub fn new(message: &'a [u8]) -> Option<Self> {
        let header = Header::parse(message)?;
        Some(Self {
            buf: &message[HEADER_LEN..header.size as usize],
            pos: 0,
        })
    }

    /// Bytes of argument block left.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, bytes: usize) -> Option<&'a [u8]> {
        if self.pos + bytes > self.buf.len() {
            return None;
        }
        let slice = &self.buf[self.pos..self.pos + bytes];
        self.pos += bytes;
        Some(slice)
    }

    /// `u`: an unsigned 32-bit integer.
    pub fn uint(&mut self) -> Option<u32> {
        let bytes = self.take(4)?;
        Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// `i`: a signed 32-bit integer.
    pub fn int(&mut self) -> Option<i32> {
        self.uint().map(|value| value as i32)
    }

    /// `f`: 24.8 fixed point.
    pub fn fixed(&mut self) -> Option<i32> {
        self.int()
    }

    /// `o`/`n`: an object id.
    pub fn object(&mut self) -> Option<u32> {
        self.uint()
    }

    /// `s`: a borrowed string, `None` for the protocol's NULL string.
    ///
    /// The length includes a NUL that the returned slice does not: a peer that
    /// leaves it out is malformed, so the terminator is required rather than
    /// assumed.
    pub fn string(&mut self) -> Option<Option<&'a str>> {
        let len = self.uint()? as usize;
        if len == 0 {
            return Some(None);
        }
        let bytes = self.take(padded(len))?;
        if bytes[len - 1] != 0 {
            return None;
        }
        core::str::from_utf8(&bytes[..len - 1]).ok().map(Some)
    }

    /// `a`: borrowed bytes.
    pub fn array(&mut self) -> Option<&'a [u8]> {
        let len = self.uint()? as usize;
        let bytes = self.take(padded(len))?;
        Some(&bytes[..len])
    }

    /// `h`: the index of a descriptor that arrived with the message.
    pub fn fd(&mut self) -> Option<u32> {
        self.uint()
    }
}

/// The argument kinds a signature names, so a dispatcher can walk a message it
/// was not compiled against.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arg {
    Int,
    Uint,
    Fixed,
    Str,
    Array,
    Object,
    NewId,
    Fd,
}

/// One decoded argument, borrowed from the message where it is variable
/// length.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value<'a> {
    Int(i32),
    Uint(u32),
    Fixed(i32),
    Str(Option<&'a str>),
    Array(&'a [u8]),
    Object(u32),
    NewId(u32),
    Fd(u32),
}

/// Walk a signature's arguments, decoding each one.
///
/// This is what makes the codec generic: an interface table names a signature
/// and this function turns a message into values, so a new protocol interface
/// costs one table entry rather than a hand-written parse.
pub fn decode<'a>(signature: Signature, message: &'a [u8]) -> Option<heapless_vec::Values<'a>> {
    let mut reader = Reader::new(message)?;
    let mut values = heapless_vec::Values::new();
    for kind in signature.iter() {
        let value = match kind {
            Arg::Int => Value::Int(reader.int()?),
            Arg::Uint => Value::Uint(reader.uint()?),
            Arg::Fixed => Value::Fixed(reader.fixed()?),
            Arg::Str => Value::Str(reader.string()?),
            Arg::Array => Value::Array(reader.array()?),
            Arg::Object => Value::Object(reader.object()?),
            Arg::NewId => Value::NewId(reader.object()?),
            Arg::Fd => Value::Fd(reader.fd()?),
        };
        values.push(value)?;
    }
    Some(values)
}

/// A fixed capacity list of decoded arguments.
///
/// Allocating would put a heap in the path of every incoming event, and no
/// core request has more than eight arguments.
pub mod heapless_vec {
    use super::Value;

    /// Most arguments one message may carry.
    pub const MAX_ARGS: usize = 8;

    /// Decoded arguments of one message.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Values<'a> {
        items: [Option<Value<'a>>; MAX_ARGS],
        len: usize,
    }

    impl<'a> Values<'a> {
        pub fn new() -> Self {
            Self {
                items: [None; MAX_ARGS],
                len: 0,
            }
        }

        pub fn push(&mut self, value: Value<'a>) -> Option<()> {
            if self.len == MAX_ARGS {
                return None;
            }
            self.items[self.len] = Some(value);
            self.len += 1;
            Some(())
        }

        pub fn len(&self) -> usize {
            self.len
        }

        pub fn is_empty(&self) -> bool {
            self.len == 0
        }

        pub fn get(&self, index: usize) -> Option<Value<'a>> {
            self.items.get(index).copied().flatten()
        }

        pub fn iter(&self) -> impl Iterator<Item = Value<'a>> + '_ {
            self.items[..self.len].iter().filter_map(|item| *item)
        }
    }

    impl Default for Values<'_> {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto;

    fn encode(object: u32, opcode: u16, args: &dyn Fn(&mut Writer)) -> ([u8; 64], usize) {
        let mut buf = [0u8; 64];
        let mut writer = Writer::new(&mut buf, object, opcode).unwrap();
        args(&mut writer);
        let (len, _, _) = writer.finish();
        (buf, len)
    }

    #[test]
    fn header_is_little_endian_words() {
        let (buf, len) = encode(1, 1, &|w| {
            w.object(2).unwrap();
        });
        assert_eq!(len, 12);
        assert_eq!(&buf[..len], &[1, 0, 0, 0, 12, 0, 1, 0, 2, 0, 0, 0]);
    }

    #[test]
    fn strings_carry_their_nul_and_pad_to_a_word() {
        // "wl_shm" is six bytes, so the length is seven and the block eight.
        let (buf, len) = encode(2, 0, &|w| {
            w.uint(7).unwrap();
            w.string(Some("wl_shm")).unwrap();
        });
        // header, the length word, then seven bytes and the padding.
        assert_eq!(len, 8 + 4 + 4 + 8);
        let mut reader = Reader::new(&buf[..len]).unwrap();
        assert_eq!(reader.uint(), Some(7));
        assert_eq!(reader.string(), Some(Some("wl_shm")));
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn a_null_string_is_a_zero_length() {
        let (buf, len) = encode(1, 0, &|w| {
            w.string(None).unwrap();
        });
        let mut reader = Reader::new(&buf[..len]).unwrap();
        assert_eq!(reader.string(), Some(None));
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn a_string_without_its_nul_is_rejected() {
        let mut buf = [0u8; 32];
        let mut writer = Writer::new(&mut buf, 1, 0).unwrap();
        writer.uint(4).unwrap();
        // Four bytes with no terminator: the length promised one.
        writer.array(b"abcd").unwrap();
        let (len, _, _) = writer.finish();
        // The array wrote length 4 at offset 8 and `abcd` after it, which is
        // the same bytes a string of length 4 without a NUL would produce.
        let mut reader = Reader::new(&buf[..len]).unwrap();
        reader.pos = 8;
        assert_eq!(reader.string(), None);
    }

    #[test]
    fn arrays_carry_a_byte_count_and_pad() {
        let (buf, len) = encode(1, 2, &|w| {
            w.array(&[1, 2, 3]).unwrap();
        });
        let mut reader = Reader::new(&buf[..len]).unwrap();
        assert_eq!(reader.array(), Some(&[1u8, 2, 3][..]));
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn descriptors_become_indices() {
        let (buf, len) = encode(3, 0, &|w| {
            w.fd(9).unwrap();
            w.fd(11).unwrap();
        });
        let mut reader = Reader::new(&buf[..len]).unwrap();
        assert_eq!(reader.fd(), Some(0));
        assert_eq!(reader.fd(), Some(1));
    }

    #[test]
    fn finish_rewrites_the_size_it_only_learned_at_the_end() {
        let (buf, len) = encode(1, 1, &|w| {
            w.object(2).unwrap();
            w.string(Some("wl_compositor")).unwrap();
        });
        let header = Header::parse(&buf[..len]).unwrap();
        assert_eq!(header.size as usize, len);
        assert_eq!(header.opcode, 1);
    }

    #[test]
    fn a_size_off_the_buffer_is_a_broken_stream() {
        let mut buf = [0u8; 8];
        Header {
            object: 1,
            opcode: 1,
            size: 12,
        }
        .write(&mut buf)
        .unwrap();
        assert_eq!(Header::parse(&buf), None);
    }

    #[test]
    fn the_display_table_matches_the_protocol() {
        let display = proto::lookup("wl_display").unwrap();
        assert_eq!(display.requests[0].name, "sync");
        assert_eq!(display.requests[0].signature.text(), "n");
        assert_eq!(display.requests[1].name, "get_registry");
        assert_eq!(display.events[0].name, "error");
    }

    #[test]
    fn a_signature_decodes_into_values() {
        let (buf, len) = encode(2, 0, &|w| {
            w.uint(5).unwrap();
            w.string(Some("wl_shm")).unwrap();
            w.uint(1).unwrap();
        });
        let values = decode(Signature::new("usn"), &buf[..len]).unwrap();
        assert_eq!(values.len(), 3);
        assert_eq!(values.get(0), Some(Value::Uint(5)));
        assert_eq!(values.get(1), Some(Value::Str(Some("wl_shm"))));
    }

    /// Every declared message's signature has to name exactly as many
    /// arguments as the table claims, and only known codes: the check runs
    /// here as well because `Signature::new` is const only for the literals it
    /// sees, and a table entry going through a helper would slip past it.
    #[test]
    fn every_declared_signature_is_well_formed() {
        for interface in proto::INTERFACES {
            let messages = interface.requests.iter().chain(interface.events.iter());
            for message in messages {
                let codes = message.signature.text().as_bytes();
                for code in codes {
                    assert!(
                        matches!(
                            code,
                            b'i' | b'u' | b'f' | b's' | b'a' | b'o' | b'n' | b'h' | b'?'
                        ),
                        "{}.{}: bad code {:?}",
                        interface.name,
                        message.name,
                        *code as char
                    );
                }
                assert_eq!(
                    message.signature.iter().count(),
                    message.signature.len(),
                    "{}.{}: signature counts disagree",
                    interface.name,
                    message.name
                );
            }
        }
    }
}
