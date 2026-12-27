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

//! The core `wayland.xml` interfaces, as tables rather than generated code.
//!
//! `wayland-scanner` normally turns an XML protocol description into a Rust
//! module, and the build runs it before compiling the crate. This kernel's
//! userland is a static image with no loader and no build-time code
//! generation in the loop, so the same information lives here: one table entry
//! per interface, each request and event named with the signature of its
//! arguments. [`crate::wire::decode`] walks a signature to turn a message into
//! values, so an interface costs a line of data instead of a hand-written
//! parser.
//!
//! Only the interfaces a compositor and its clients actually exchange are
//! here. Adding one is a table entry, not a new dependency.

use crate::wire::Arg;

/// The argument kinds of one request or event, in wire order.
///
/// The codes are the ones `wayland.xml` uses: `i` int, `u` uint, `f` fixed,
/// `s` string, `a` array, `o` object, `n` new object id, `h` file descriptor.
/// `Signature::new` is a `const fn` that checks them, so a typo in a table
/// below is a compile error rather than a message nobody can parse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Signature {
    text: &'static str,
}

impl Signature {
    /// Wrap a signature, checking every code at compile time.
    pub const fn new(text: &'static str) -> Self {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'i' | b'u' | b'f' | b's' | b'a' | b'o' | b'n' | b'h' | b'?' => {}
                _ => panic!("unknown Wayland argument code in signature"),
            }
            i += 1;
        }
        Self { text }
    }

    /// The codes themselves, for diagnostics.
    pub const fn text(&self) -> &'static str {
        self.text
    }

    /// How many arguments the message carries.
    ///
    /// `?` marks the argument after it nullable and is not an argument itself,
    /// so it does not count.
    pub const fn len(&self) -> usize {
        let bytes = self.text.as_bytes();
        let mut count = 0;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'?' {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// Whether the message carries no arguments.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The codes one at a time, in wire order, with `?` dropped: it qualifies
    /// the argument that follows rather than being one.
    pub fn iter(&self) -> impl Iterator<Item = Arg> + '_ {
        self.text
            .bytes()
            .filter(|code| *code != b'?')
            .map(|code| match code {
                b'i' => Arg::Int,
                b'u' => Arg::Uint,
                b'f' => Arg::Fixed,
                b's' => Arg::Str,
                b'a' => Arg::Array,
                b'o' => Arg::Object,
                b'n' => Arg::NewId,
                b'h' => Arg::Fd,
                _ => unreachable!("Signature::new checked every code"),
            })
    }
}

/// One request or event of an interface.
#[derive(Clone, Copy, Debug)]
pub struct Message {
    pub name: &'static str,
    pub signature: Signature,
}

impl Message {
    const fn new(name: &'static str, signature: &'static str) -> Self {
        Self {
            name,
            signature: Signature::new(signature),
        }
    }
}

/// One protocol interface: its name, its requests and the events it sends.
#[derive(Clone, Copy, Debug)]
pub struct Interface {
    pub name: &'static str,
    pub requests: &'static [Message],
    pub events: &'static [Message],
}

impl Interface {
    /// The request or event named `opcode`, if the interface has one.
    pub fn message(&self, opcode: u16, event: bool) -> Option<&'static Message> {
        let table = if event { self.events } else { self.requests };
        table.get(opcode as usize)
    }
}

const WL_DISPLAY_REQUESTS: &[Message] = &[
    // `sync` creates the callback whose `done` event is the round trip.
    Message::new("sync", "n"),
    Message::new("get_registry", "n"),
];

const WL_DISPLAY_EVENTS: &[Message] = &[
    // A protocol error carries the object at fault and a message; a client
    // that reads it has to stop using the connection.
    Message::new("error", "ous"),
    Message::new("delete_id", "u"),
];

const WL_REGISTRY_REQUESTS: &[Message] = &[Message::new("bind", "usun")];

const WL_REGISTRY_EVENTS: &[Message] = &[
    // Announcement order is the highest version first: the third argument is a
    // version number, not an id, so it is a `u` and not an `n`.
    Message::new("global", "usu"),
    Message::new("global_remove", "u"),
];

const WL_CALLBACK_EVENTS: &[Message] = &[Message::new("done", "u")];

const WL_COMPOSITOR_REQUESTS: &[Message] = &[
    Message::new("create_surface", "n"),
    Message::new("create_region", "n"),
];

const WL_REGION_REQUESTS: &[Message] = &[
    Message::new("destroy", ""),
    Message::new("add", "iiii"),
    Message::new("subtract", "iiii"),
];

const WL_SURFACE_REQUESTS: &[Message] = &[
    Message::new("destroy", ""),
    // `attach` is how a buffer reaches a surface; a NULL buffer unmaps it.
    Message::new("attach", "oii"),
    Message::new("damage", "iiii"),
    Message::new("frame", "n"),
    Message::new("set_opaque_region", "o"),
    Message::new("set_input_region", "o"),
    Message::new("commit", ""),
    Message::new("set_buffer_transform", "i"),
    Message::new("set_buffer_scale", "i"),
    Message::new("damage_buffer", "iiii"),
];

const WL_SURFACE_EVENTS: &[Message] = &[
    Message::new("enter", "o"),
    Message::new("leave", "o"),
    Message::new("preferred_buffer_scale", "i"),
    Message::new("preferred_buffer_transform", "u"),
];

const WL_SHM_REQUESTS: &[Message] = &[
    // The pool is a descriptor plus its size: `memfd` is exactly that.
    Message::new("create_pool", "nhi"),
    Message::new("release", ""),
];

const WL_SHM_EVENTS: &[Message] = &[Message::new("format", "u")];

const WL_SHM_POOL_REQUESTS: &[Message] = &[
    Message::new("create_buffer", "niiiiu"),
    Message::new("destroy", ""),
    Message::new("resize", "i"),
];

const WL_OUTPUT_REQUESTS: &[Message] = &[Message::new("release", "")];

/// A display, as the client sees it: physical size, one current mode, and the
/// `done` that ends the batch so a reader knows the description is complete.
///
/// `geometry` and `mode` are what an application needs before it can size a
/// surface, which is why the compositor sends them with the bind.
const WL_OUTPUT_EVENTS: &[Message] = &[
    Message::new("geometry", "iiiiissi"),
    Message::new("mode", "uiii"),
    Message::new("done", ""),
    Message::new("scale", "i"),
];

const WL_BUFFER_REQUESTS: &[Message] = &[Message::new("destroy", "")];

const WL_BUFFER_EVENTS: &[Message] = &[Message::new("release", "")];

const WL_SEAT_REQUESTS: &[Message] = &[
    Message::new("get_pointer", "n"),
    Message::new("get_keyboard", "n"),
    Message::new("get_touch", "n"),
    Message::new("release", ""),
];

const WL_SEAT_EVENTS: &[Message] = &[Message::new("capabilities", "u"), Message::new("name", "s")];

const WL_POINTER_REQUESTS: &[Message] = &[
    // The `u` before the surface is the serial of the enter event; the object
    // and the two ints are the hotspot.
    Message::new("set_cursor", "u?oii"),
    Message::new("release", ""),
];

// The opcode is the position in this table, so an event that is left out
// shifts every one after it: a client would decode `frame` as `axis_source`.
// The list is therefore the whole v9 set even where this kernel does not send
// the newer axes yet.
const WL_POINTER_EVENTS: &[Message] = &[
    Message::new("enter", "uoff"),
    Message::new("leave", "uo"),
    Message::new("motion", "uff"),
    Message::new("button", "uuuu"),
    Message::new("axis", "uuf"),
    Message::new("frame", ""),
    Message::new("axis_source", "u"),
    Message::new("axis_stop", "uu"),
    Message::new("axis_discrete", "uui"),
    Message::new("axis_value120", "ui"),
    Message::new("axis_relative_direction", "uu"),
];

const WL_KEYBOARD_REQUESTS: &[Message] = &[Message::new("release", "")];

const WL_KEYBOARD_EVENTS: &[Message] = &[
    Message::new("keymap", "uhu"),
    Message::new("enter", "uoa"),
    Message::new("leave", "uo"),
    Message::new("key", "uuuu"),
    Message::new("modifiers", "uuuuu"),
    Message::new("repeat_info", "ii"),
];

pub static WL_DISPLAY: Interface = Interface {
    name: "wl_display",
    requests: WL_DISPLAY_REQUESTS,
    events: WL_DISPLAY_EVENTS,
};

pub static WL_REGISTRY: Interface = Interface {
    name: "wl_registry",
    requests: WL_REGISTRY_REQUESTS,
    events: WL_REGISTRY_EVENTS,
};

pub static WL_CALLBACK: Interface = Interface {
    name: "wl_callback",
    requests: &[],
    events: WL_CALLBACK_EVENTS,
};

pub static WL_COMPOSITOR: Interface = Interface {
    name: "wl_compositor",
    requests: WL_COMPOSITOR_REQUESTS,
    events: &[],
};

pub static WL_REGION: Interface = Interface {
    name: "wl_region",
    requests: WL_REGION_REQUESTS,
    events: &[],
};

pub static WL_SURFACE: Interface = Interface {
    name: "wl_surface",
    requests: WL_SURFACE_REQUESTS,
    events: WL_SURFACE_EVENTS,
};

pub static WL_SHM: Interface = Interface {
    name: "wl_shm",
    requests: WL_SHM_REQUESTS,
    events: WL_SHM_EVENTS,
};

pub static WL_SHM_POOL: Interface = Interface {
    name: "wl_shm_pool",
    requests: WL_SHM_POOL_REQUESTS,
    events: &[],
};

pub static WL_OUTPUT: Interface = Interface {
    name: "wl_output",
    requests: WL_OUTPUT_REQUESTS,
    events: WL_OUTPUT_EVENTS,
};

pub static WL_BUFFER: Interface = Interface {
    name: "wl_buffer",
    requests: WL_BUFFER_REQUESTS,
    events: WL_BUFFER_EVENTS,
};

pub static WL_SEAT: Interface = Interface {
    name: "wl_seat",
    requests: WL_SEAT_REQUESTS,
    events: WL_SEAT_EVENTS,
};

pub static WL_POINTER: Interface = Interface {
    name: "wl_pointer",
    requests: WL_POINTER_REQUESTS,
    events: WL_POINTER_EVENTS,
};

pub static WL_KEYBOARD: Interface = Interface {
    name: "wl_keyboard",
    requests: WL_KEYBOARD_REQUESTS,
    events: WL_KEYBOARD_EVENTS,
};

/// Every interface this layer knows, for the name lookup below.
pub static INTERFACES: &[&Interface] = &[
    &WL_DISPLAY,
    &WL_REGISTRY,
    &WL_CALLBACK,
    &WL_COMPOSITOR,
    &WL_REGION,
    &WL_SURFACE,
    &WL_SHM,
    &WL_SHM_POOL,
    &WL_OUTPUT,
    &WL_BUFFER,
    &WL_SEAT,
    &WL_POINTER,
    &WL_KEYBOARD,
];

/// The interface a `wl_registry.global` event named.
pub fn lookup(name: &str) -> Option<&'static Interface> {
    INTERFACES
        .iter()
        .copied()
        .find(|interface| interface.name == name)
}
