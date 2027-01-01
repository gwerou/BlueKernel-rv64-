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

use crate::devices::{Device, DeviceClass, DeviceId, DeviceManager};
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use blueos_infra::tinyrwlock::RwLock;
use embedded_io::ErrorKind;
use libc::{
    BKFBIO_FLUSH_RECT, BKFBIO_MOVE_CURSOR, BKFBIO_SET_CURSOR, FBIOGET_FSCREENINFO,
    FBIOGET_VSCREENINFO, FBIOPAN_DISPLAY, FBIOPUT_VSCREENINFO,
};

/// Linux framebuffer character-device major number.
pub const FRAMEBUFFER_MAJOR: usize = 29;

/// Kernel representation of Linux `struct fb_bitfield`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FramebufferBitfield {
    /// Bit offset from the right.
    pub offset: u32,
    /// Bitfield length in bits.
    pub length: u32,
    /// Non-zero when the most significant bit is on the right.
    pub msb_right: u32,
}

/// Kernel representation of Linux `struct fb_fix_screeninfo`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FramebufferFixedInfo {
    /// Identification string.
    pub id: [libc::c_char; 16],
    /// Start of framebuffer memory as BlueOS `c_ulong` (`u64` on LP64,
    /// `u32` on 32-bit targets).
    pub smem_start: libc::c_ulong,
    /// Framebuffer memory length in bytes.
    pub smem_len: u32,
    /// Framebuffer type.
    pub type_: u32,
    /// Interleave information for interleaved planes.
    pub type_aux: u32,
    /// Visual type.
    pub visual: u32,
    /// Zero when horizontal panning is unsupported.
    pub xpanstep: u16,
    /// Zero when vertical panning is unsupported.
    pub ypanstep: u16,
    /// Zero when vertical wrapping is unsupported.
    pub ywrapstep: u16,
    /// Bytes per line.
    pub line_length: u32,
    /// Start of memory-mapped I/O as BlueOS `c_ulong` (`u64` on LP64,
    /// `u32` on 32-bit targets).
    pub mmio_start: libc::c_ulong,
    /// Memory-mapped I/O length in bytes.
    pub mmio_len: u32,
    /// Accelerator identifier.
    pub accel: u32,
    /// Driver capabilities.
    pub capabilities: u16,
    /// Reserved for ABI compatibility.
    pub reserved: [u16; 2],
    /// Tail padding that keeps the 32-bit layout at 80 bytes. On LP64 the
    /// two `c_ulong` addresses make the natural layout 80 bytes, matching
    /// Linux's rv64 `struct fb_fix_screeninfo`.
    #[cfg(target_pointer_width = "32")]
    pub reserved_tail: [u8; 12],
}

// The fbdev ioctl staging buffer is fixed at 80 bytes; both pointer widths
// (32-bit with reserved_tail, LP64 with widened c_ulong addresses) must match.
crate::static_assert!(core::mem::size_of::<FramebufferFixedInfo>() == 80);

/// Kernel representation of Linux `struct fb_var_screeninfo`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FramebufferVariableInfo {
    /// Visible horizontal resolution in pixels.
    pub xres: u32,
    /// Visible vertical resolution in pixels.
    pub yres: u32,
    /// Virtual horizontal resolution in pixels.
    pub xres_virtual: u32,
    /// Virtual vertical resolution in pixels.
    pub yres_virtual: u32,
    /// Horizontal offset from virtual to visible resolution.
    pub xoffset: u32,
    /// Vertical offset from virtual to visible resolution.
    pub yoffset: u32,
    /// Pixel depth in bits.
    pub bits_per_pixel: u32,
    /// Grayscale mode.
    pub grayscale: u32,
    /// Red component bitfield.
    pub red: FramebufferBitfield,
    /// Green component bitfield.
    pub green: FramebufferBitfield,
    /// Blue component bitfield.
    pub blue: FramebufferBitfield,
    /// Transparency component bitfield.
    pub transp: FramebufferBitfield,
    /// Non-standard pixel format marker.
    pub nonstd: u32,
    /// Activation flags.
    pub activate: u32,
    /// Physical screen height in millimeters.
    pub height: u32,
    /// Physical screen width in millimeters.
    pub width: u32,
    /// Acceleration flags.
    pub accel_flags: u32,
    /// Pixel clock in picoseconds.
    pub pixclock: u32,
    /// Left margin in pixels.
    pub left_margin: u32,
    /// Right margin in pixels.
    pub right_margin: u32,
    /// Upper margin in pixels.
    pub upper_margin: u32,
    /// Lower margin in pixels.
    pub lower_margin: u32,
    /// Horizontal sync length in pixels.
    pub hsync_len: u32,
    /// Vertical sync length in pixels.
    pub vsync_len: u32,
    /// Sync flags.
    pub sync: u32,
    /// Video mode flags.
    pub vmode: u32,
    /// Rotation angle.
    pub rotate: u32,
    /// Color space identifier.
    pub colorspace: u32,
    /// Reserved for ABI compatibility.
    pub reserved: [u32; 4],
}

/// One changed rectangle of the visible frame for [`FramebufferOps::flush_rect`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FramebufferFlushRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One hardware cursor plane image for [`FramebufferOps::set_cursor`].
///
/// The syscall layer copies the bitmap out of the caller's address space and
/// rewrites `pixels` to a kernel buffer before the driver sees this struct, so
/// the driver never dereferences a user pointer. `x`,`y` is the cursor image
/// origin in visible-frame coordinates, and `hot_x`,`hot_y` is the pointer
/// hotspot inside the image (always zero for the BlueOS arrow).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FramebufferCursor {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub pixels: usize,
}

/// Position update for an already installed hardware cursor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FramebufferCursorPosition {
    pub x: i32,
    pub y: i32,
}

const _: [(); 12] = [(); core::mem::size_of::<FramebufferBitfield>()];
const _: [(); 16] = [(); core::mem::size_of::<FramebufferFlushRect>()];
const _: [(); 32] = [(); core::mem::size_of::<FramebufferCursor>()];
const _: [(); 8] = [(); core::mem::size_of::<FramebufferCursorPosition>()];
const _: [(); 80] = [(); core::mem::size_of::<FramebufferFixedInfo>()];
const _: [(); 160] = [(); core::mem::size_of::<FramebufferVariableInfo>()];

unsafe fn load_user_variable_info(
    ptr: *const FramebufferVariableInfo,
) -> Result<FramebufferVariableInfo, ErrorKind> {
    if ptr.is_null() {
        return Err(ErrorKind::InvalidInput);
    }
    Ok(unsafe { *ptr })
}

unsafe fn store_user_fixed_info(
    ptr: *mut FramebufferFixedInfo,
    fixed_info: &FramebufferFixedInfo,
) -> Result<(), ErrorKind> {
    if ptr.is_null() {
        return Err(ErrorKind::InvalidInput);
    }
    unsafe { *ptr = *fixed_info };
    Ok(())
}

unsafe fn store_user_variable_info(
    ptr: *mut FramebufferVariableInfo,
    variable_info: &FramebufferVariableInfo,
) -> Result<(), ErrorKind> {
    if ptr.is_null() {
        return Err(ErrorKind::InvalidInput);
    }
    unsafe { *ptr = *variable_info };
    Ok(())
}

/// Driver-facing framebuffer operations.
pub trait FramebufferOps {
    /// Return fixed framebuffer metadata.
    fn fixed_info(&self) -> Result<FramebufferFixedInfo, ErrorKind>;

    /// Return variable framebuffer metadata.
    fn variable_info(&self) -> Result<FramebufferVariableInfo, ErrorKind>;

    /// Validate and apply a variable-info update, returning the effective state.
    fn set_variable_info(
        &mut self,
        variable_info: &FramebufferVariableInfo,
    ) -> Result<FramebufferVariableInfo, ErrorKind>;

    /// Read framebuffer bytes starting at `offset`.
    fn read_bytes(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, ErrorKind>;

    /// Write framebuffer bytes starting at `offset`.
    fn write_bytes(&mut self, offset: u64, buf: &[u8]) -> Result<usize, ErrorKind>;

    /// Return the framebuffer byte length.
    fn byte_len(&self) -> Result<u64, ErrorKind>;

    /// Push staged pixels to the display.
    ///
    /// Memory-backed panels already hold the pixels they were given, so the
    /// default is a no-op. Devices that must copy the buffer somewhere else
    /// (virtio-gpu transfers to the host) override this and stage writes
    /// instead of paying a round trip per `write_bytes`.
    fn flush(&mut self) -> Result<(), ErrorKind> {
        Ok(())
    }

    /// The last descriptor naming this framebuffer has been closed.
    ///
    /// The default is [`flush`](Self::flush): a caller that drew and exited
    /// without printing/syncing still expects its pixels on the glass. A
    /// console-style device overrides this to hand the panel back in the
    /// state the next owner (or the boot console) expects to find it.
    fn release(&mut self) -> Result<(), ErrorKind> {
        self.flush()
    }

    /// Push only one changed rectangle of the currently visible frame.
    ///
    /// Coordinates are relative to the visible frame (the driver adds the
    /// active `yoffset`); memory-backed panels already show their writes, so
    /// the default is a no-op. virtio-gpu overrides this with a bounded
    /// TRANSFER_TO_HOST_2D + RESOURCE_FLUSH instead of resubmitting a full
    /// 1080p surface for every cursor step.
    fn flush_rect(&mut self, _x: u32, _y: u32, _width: u32, _height: u32) -> Result<(), ErrorKind> {
        Ok(())
    }

    /// Make the frame starting at row `yoffset` of the virtual buffer the
    /// visible one.
    ///
    /// [`flush`](Self::flush) is a "finish the write I staged" request: it is
    /// allowed to do nothing when nothing was staged. A pan is the other kind
    /// of request — the caller may have drawn straight into mapped pages, so
    /// there is no staging state to consult and the frame has to go out
    /// unconditionally. `yoffset` is what turns the call into a page flip on
    /// a double-buffered device; a single-buffered one ignores it.
    fn pan(&mut self, yoffset: u32) -> Result<(), ErrorKind> {
        let _ = yoffset;
        self.flush()
    }

    /// Install a hardware cursor plane image and place it at `x`,`y`.
    ///
    /// `image` holds `width * height` 32-bit pixels in the scanout's format
    /// (little-endian `0xAARRGGBB`, alpha zero meaning transparent). Devices
    /// without a cursor plane keep the default error so a compositor falls
    /// back to drawing the pointer into the framebuffer.
    fn set_cursor(
        &mut self,
        _image: &[u8],
        _x: i32,
        _y: i32,
        _hot_x: u32,
        _hot_y: u32,
    ) -> Result<(), ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    /// Move an installed hardware cursor plane to `x`,`y` without uploading
    /// the image again.
    fn move_cursor(&mut self, _x: i32, _y: i32) -> Result<(), ErrorKind> {
        Err(ErrorKind::Unsupported)
    }
}

/// Character-device wrapper for a framebuffer implementation.
pub struct FramebufferDevice<T: FramebufferOps> {
    name: String,
    id: DeviceId,
    ops: Arc<RwLock<T>>,
}

unsafe impl<T: FramebufferOps> Send for FramebufferDevice<T> {}
unsafe impl<T: FramebufferOps> Sync for FramebufferDevice<T> {}

impl<T: FramebufferOps + 'static> FramebufferDevice<T> {
    /// Create a framebuffer device named `fb{index}` with Linux framebuffer major `29`.
    #[must_use]
    pub fn new(index: usize, ops: Arc<RwLock<T>>) -> Self {
        Self::with_id(
            format!("fb{index}"),
            DeviceId::new(FRAMEBUFFER_MAJOR, index),
            ops,
        )
    }

    /// Create a framebuffer device with an explicit name and device id.
    #[must_use]
    pub fn with_id(name: String, id: DeviceId, ops: Arc<RwLock<T>>) -> Self {
        Self { name, id, ops }
    }

    /// Register a framebuffer device named `fb{index}`.
    pub fn register(index: usize, ops: Arc<RwLock<T>>) -> Result<(), ErrorKind> {
        Self::register_device(Arc::new(Self::new(index, ops)))
    }

    /// Register an already constructed framebuffer device.
    pub fn register_device(device: Arc<Self>) -> Result<(), ErrorKind> {
        let name = device.name.clone();
        log::debug!("Registering framebuffer device: {}", name);
        DeviceManager::get().register_device(name, device)
    }

    /// Return the device name.
    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// Return the device identifier.
    #[must_use]
    pub const fn device_id(&self) -> DeviceId {
        self.id
    }

    /// Return fixed framebuffer metadata.
    pub fn fixed_info(&self) -> Result<FramebufferFixedInfo, ErrorKind> {
        self.ops.read().fixed_info()
    }

    /// Return variable framebuffer metadata.
    pub fn variable_info(&self) -> Result<FramebufferVariableInfo, ErrorKind> {
        self.ops.read().variable_info()
    }

    /// Validate and apply a variable-info update, returning the effective state.
    pub fn set_variable_info(
        &self,
        variable_info: &FramebufferVariableInfo,
    ) -> Result<FramebufferVariableInfo, ErrorKind> {
        self.ops.write().set_variable_info(variable_info)
    }
}

impl<T: FramebufferOps + 'static> Device for FramebufferDevice<T> {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn class(&self) -> DeviceClass {
        DeviceClass::Char
    }

    fn id(&self) -> DeviceId {
        self.id
    }

    fn read(&self, pos: u64, buf: &mut [u8], _is_nonblocking: bool) -> Result<usize, ErrorKind> {
        if buf.is_empty() {
            return Ok(0);
        }

        let byte_len = self.ops.read().byte_len()?;
        if pos >= byte_len {
            return Ok(0);
        }

        let remaining = byte_len - pos;
        let read_len =
            usize::try_from(remaining).map_or(buf.len(), |remaining| remaining.min(buf.len()));
        self.ops.write().read_bytes(pos, &mut buf[..read_len])
    }

    fn write(&self, pos: u64, buf: &[u8], _is_nonblocking: bool) -> Result<usize, ErrorKind> {
        if buf.is_empty() {
            return Ok(0);
        }

        let byte_len = self.ops.read().byte_len()?;
        if pos >= byte_len {
            return Ok(0);
        }

        let remaining = byte_len - pos;
        let write_len =
            usize::try_from(remaining).map_or(buf.len(), |remaining| remaining.min(buf.len()));
        self.ops.write().write_bytes(pos, &buf[..write_len])
    }

    fn ioctl(&self, request: u32, arg: usize) -> Result<(), ErrorKind> {
        match request {
            req if req == FBIOGET_FSCREENINFO as u32 => {
                let fixed_info = self.ops.read().fixed_info()?;
                unsafe { store_user_fixed_info(arg as *mut FramebufferFixedInfo, &fixed_info) }
            }
            req if req == FBIOGET_VSCREENINFO as u32 => {
                let variable_info = self.ops.read().variable_info()?;
                unsafe {
                    store_user_variable_info(arg as *mut FramebufferVariableInfo, &variable_info)
                }
            }
            req if req == BKFBIO_FLUSH_RECT as u32 => {
                if arg == 0 {
                    return Err(ErrorKind::InvalidInput);
                }
                let rect = unsafe { core::ptr::read_unaligned(arg as *const FramebufferFlushRect) };
                if rect.width == 0 || rect.height == 0 {
                    return Err(ErrorKind::InvalidInput);
                }
                self.ops
                    .write()
                    .flush_rect(rect.x, rect.y, rect.width, rect.height)
            }
            req if req == FBIOPAN_DISPLAY as u32 => {
                // The argument is an `fb_var_screeninfo` whose `yoffset` picks
                // the frame to show; the caller may have drawn straight into
                // mapped pages, so this has to be `pan`, not `flush` (a mapped
                // writer leaves no staging state behind and `flush` would
                // then have nothing to push).
                let requested_info =
                    unsafe { load_user_variable_info(arg as *const FramebufferVariableInfo)? };
                self.ops.write().pan(requested_info.yoffset)
            }
            req if req == BKFBIO_SET_CURSOR as u32 => {
                if arg == 0 {
                    return Err(ErrorKind::InvalidInput);
                }
                let cursor = unsafe { core::ptr::read_unaligned(arg as *const FramebufferCursor) };
                if cursor.width == 0
                    || cursor.height == 0
                    || cursor.hot_x >= cursor.width
                    || cursor.hot_y >= cursor.height
                    || cursor.pixels == 0
                {
                    return Err(ErrorKind::InvalidInput);
                }
                let len = (cursor.width as usize)
                    .checked_mul(cursor.height as usize)
                    .and_then(|n| n.checked_mul(4))
                    .ok_or(ErrorKind::InvalidInput)?;
                let image = unsafe { core::slice::from_raw_parts(cursor.pixels as *const u8, len) };
                self.ops
                    .write()
                    .set_cursor(image, cursor.x, cursor.y, cursor.hot_x, cursor.hot_y)
            }
            req if req == BKFBIO_MOVE_CURSOR as u32 => {
                if arg == 0 {
                    return Err(ErrorKind::InvalidInput);
                }
                let pos =
                    unsafe { core::ptr::read_unaligned(arg as *const FramebufferCursorPosition) };
                self.ops.write().move_cursor(pos.x, pos.y)
            }
            req if req == FBIOPUT_VSCREENINFO as u32 => {
                let requested_info =
                    unsafe { load_user_variable_info(arg as *const FramebufferVariableInfo)? };
                let effective_info = self.ops.write().set_variable_info(&requested_info)?;
                unsafe {
                    store_user_variable_info(arg as *mut FramebufferVariableInfo, &effective_info)
                }
            }
            _ => Err(ErrorKind::InvalidData),
        }
    }

    fn capacity(&self) -> Result<u64, ErrorKind> {
        self.ops.read().byte_len()
    }

    fn sync(&self) -> Result<(), ErrorKind> {
        self.ops.write().flush()
    }

    /// Closing the last descriptor runs [`FramebufferOps::release`]: the
    /// default pushes staged pixels, virtio-gpu hands the panel back blank so
    /// a process that exits (normally or not) cannot leave a stale last frame.
    fn close(&self) -> Result<(), ErrorKind> {
        self.ops.write().release()
    }
}
