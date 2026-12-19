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

//! VirtIO input devices behind the evdev byte stream.
//!
//! A virtio-input device is a keyboard or a mouse, and it reports what happened
//! as `(type, code, value)` triples — exactly what evdev hands to user space.
//! The device does not describe itself as "keyboard with these keys" in any
//! other way, so the same code serves both: `EV_KEY` with `KEY_A` is a key
//! press, `EV_REL`/`REL_X` is mouse motion, `EV_SYN` closes a report.
//!
//! # Why the queue is drained by the reader
//!
//! The event virtqueue is filled by the device and consumed here through
//! `pop_pending_event`, which re-arms the descriptor it just took. Nothing in
//! that path needs an interrupt to make progress — the used ring is already
//! written by the time a reader looks at it — so a reader polls, yields, and
//! looks again. That keeps the driver free of PLIC wiring and out of the
//! interrupt path entirely; the cost is one context switch per poll while the
//! queue is empty, which is what a blocking `read` on an idle keyboard does in
//! any case.
//!
//! `struct input_event` is the 64-bit Linux layout: a `timeval`, then the
//! triple. This port leaves the timestamp zeroed — the ABI is about the event,
//! and a reader that needs wall time gets it from a clock syscall with a
//! resolution that a 100 Hz timer cannot offer anyway.

use crate::{
    devices::{virtio::VirtioHal, Device, DeviceClass, DeviceId, DeviceManager, POLLIN},
    error, scheduler,
};
use alloc::{string::String, sync::Arc, vec::Vec};
use blueos_infra::tinyrwlock::RwLock;
use embedded_io::ErrorKind;
use virtio_drivers::{
    device::input::{InputEvent, VirtIOInput},
    transport::SomeTransport,
};

/// `struct input_event` on a 64-bit Linux ABI: 16 bytes of `timeval`, then the
/// triple, then padding to 8.
const EVENT_SIZE: usize = 24;

/// Event types this driver names in its boot line.
const EV_KEY: u8 = 0x01;
const EV_REL: u8 = 0x02;

/// evdev's major number, so the ids look like the ones a Linux reader expects.
const EVDEV_MAJOR: usize = 13;

/// A virtio-input device published as a character device.
pub struct InputDevice {
    /// The driver and its pending bytes under one lock: draining the queue and
    /// handing bytes out are the same operation as far as ordering is
    /// concerned, and two readers must not interleave their records.
    inner: RwLock<InputInner>,
    index: usize,
    /// What the device called itself, for the boot line and `name()`.
    model: String,
    /// Human-readable class (`keyboard` or `pointer`), from its capability bits.
    kind: &'static str,
}

struct InputInner {
    dev: VirtIOInput<VirtioHal, SomeTransport<'static>>,
    /// Serialized `struct input_event` records not yet read.
    pending: Vec<u8>,
}

impl InputInner {
    /// Move every event the device has queued into `pending`.
    ///
    /// Returns whether the device was acknowledged, which is also the signal
    /// that it may have pending work: a stale interrupt bit is the cheapest
    /// hint that the used ring moved.
    fn drain(&mut self) -> bool {
        let acknowledged = self.dev.ack_interrupt();
        while let Some(event) = self.dev.pop_pending_event() {
            push_event(&mut self.pending, &event);
        }
        acknowledged
    }
}

/// Append one evdev record to `out`.
fn push_event(out: &mut Vec<u8>, event: &InputEvent) {
    let mut record = [0u8; EVENT_SIZE];
    // Bytes 0..16 stay zero: no timestamp, see the module note.
    record[16..18].copy_from_slice(&event.event_type.to_ne_bytes());
    record[18..20].copy_from_slice(&event.code.to_ne_bytes());
    record[20..24].copy_from_slice(&event.value.to_ne_bytes());
    out.extend_from_slice(&record);
}

impl Device for InputDevice {
    fn name(&self) -> String {
        String::from("virtio-input")
    }

    fn class(&self) -> DeviceClass {
        DeviceClass::Char
    }

    fn id(&self) -> DeviceId {
        DeviceId::new(EVDEV_MAJOR, self.index)
    }

    fn read(&self, _pos: u64, buf: &mut [u8], is_nonblocking: bool) -> Result<usize, ErrorKind> {
        self.read_with_error(0, buf, is_nonblocking)
            .map_err(|_| ErrorKind::Other)
    }

    fn read_with_error(
        &self,
        _pos: u64,
        buf: &mut [u8],
        is_nonblocking: bool,
    ) -> Result<usize, error::Error> {
        // Whole records only: half an `input_event` is not an event, and a
        // reader that asks for less than one has a bug worth reporting rather
        // than silently truncating.
        let capacity = buf.len() - buf.len() % EVENT_SIZE;
        if capacity == 0 {
            return Ok(0);
        }

        loop {
            {
                let mut inner = self.inner.write();
                if inner.pending.is_empty() {
                    inner.drain();
                }
                if !inner.pending.is_empty() {
                    let count = capacity.min(inner.pending.len());
                    buf[..count].copy_from_slice(&inner.pending[..count]);
                    inner.pending.drain(..count);
                    return Ok(count);
                }
            }
            if is_nonblocking {
                return Err(error::code::EAGAIN);
            }
            // Blocking read: let other threads run and look again. The queue is
            // re-armed on every pop, so this cannot spin on a busy device.
            scheduler::yield_me();
        }
    }

    fn poll_ready(&self, events: i16) -> i16 {
        if events & POLLIN == 0 {
            return 0;
        }
        let mut inner = self.inner.write();
        if inner.pending.is_empty() {
            inner.drain();
        }
        if inner.pending.is_empty() {
            0
        } else {
            POLLIN
        }
    }

    fn write(&self, _pos: u64, _buf: &[u8], _is_nonblocking: bool) -> Result<usize, ErrorKind> {
        // Writing to an evdev node injects an event; the device is the only
        // producer here, so say so instead of pretending.
        Err(ErrorKind::Unsupported)
    }
}

/// Count the set bits of an evdev capability bitmap.
fn bit_count(bitmap: &[u8]) -> usize {
    bitmap.iter().map(|b| b.count_ones() as usize).sum()
}

/// Bring up one virtio-input device as `/dev/input{index}`.
///
/// The capability bitmap decides how the device is described, not which device
/// it is: anything that reports keys is a keyboard to the reader, anything that
/// reports relative motion is a pointer. A device that reports neither is still
/// published — it is the host's business what it sends — but the boot line says
/// `unknown` instead of guessing.
pub fn init_virtio_input(transport: SomeTransport<'static>, index: usize) -> Result<(), ErrorKind> {
    let mut dev = VirtIOInput::new(transport).map_err(|error| {
        log::warn!("virtio-input: {error}");
        ErrorKind::Other
    })?;

    let model = dev.name().unwrap_or_else(|_| String::from("unnamed"));
    let keys = dev
        .ev_bits(EV_KEY)
        .map(|bits| bit_count(&bits))
        .unwrap_or(0);
    let axes = dev
        .ev_bits(EV_REL)
        .map(|bits| bit_count(&bits))
        .unwrap_or(0);
    let kind = match (keys, axes) {
        (0, 0) => "unknown",
        (0, _) => "pointer",
        (_, 0) => "keyboard",
        // A device that reports both is a pointer with buttons — a mouse.
        _ => "pointer",
    };

    let device = Arc::new(InputDevice {
        inner: RwLock::new(InputInner {
            dev,
            pending: Vec::new(),
        }),
        index,
        model: model.clone(),
        kind,
    });

    crate::kearly_println!(
        "[input] input{}: {} \"{}\", {} keys, {} axes, evdev {}/{}, polled",
        index,
        kind,
        model,
        keys,
        axes,
        EVDEV_MAJOR,
        index,
    );

    let name = alloc::format!("input{}", index);
    DeviceManager::get().register_device(name, device)?;
    Ok(())
}
