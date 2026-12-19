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

//! VirtIO-GPU behind the Linux framebuffer interface.
//!
//! A virtio-gpu device offers the guest no linear framebuffer to write into.
//! The guest owns a DMA buffer, attaches it as the backing of a 2D resource,
//! points a scanout at that resource, and then asks the device to copy the
//! pixels out with `TRANSFER_TO_HOST_2D` followed by `RESOURCE_FLUSH`. That is
//! the entire display path this port needs, so the protocol stays in here and
//! the rest of the kernel — and user space — sees an ordinary `/dev/fb0` byte
//! array.
//!
//! The resource holds two frames stacked vertically and the scanout shows one
//! of them: `yres_virtual` is twice `yres`, and `FBIOPAN_DISPLAY`'s `yoffset`
//! picks the visible frame. A caller draws into the frame that is not on the
//! glass and flips when it is done, so no partially drawn frame is ever shown
//! and a flip only transfers the frame that becomes visible.

use crate::{
    devices::{
        framebuffer::{
            FramebufferBitfield, FramebufferDevice, FramebufferFixedInfo, FramebufferOps,
            FramebufferVariableInfo,
        },
        virtio::VirtioHal,
        Device,
    },
    mm::{kernel_virt_to_phys, VirtualAddress},
};
use alloc::sync::Arc;
use blueos_infra::tinyrwlock::RwLock;
use embedded_io::ErrorKind;
use virtio_drivers::{device::gpu::VirtIOGpu, transport::SomeTransport};

/// `/dev/fb0`. No other framebuffer driver claims a slot before this one.
const FB_INDEX: usize = 0;
/// virtio-gpu's 2D format is `B8G8R8A8UNORM`: four bytes per pixel in the order
/// B, G, R, X, which a little-endian word reads back as `0xAARRGGBB`.
const BITS_PER_PIXEL: u32 = 32;
const BYTES_PER_PIXEL: u32 = BITS_PER_PIXEL / 8;
/// Frames stacked in the one 2D resource: one on the glass, one being drawn.
const FRAME_COUNT: u32 = 2;
/// Linux `FB_TYPE_PACKED_PIXELS` and `FB_VISUAL_TRUECOLOR`.
const FB_TYPE_PACKED_PIXELS: u32 = 0;
const FB_VISUAL_TRUECOLOR: u32 = 2;

const fn boot_rgb(r: u8, g: u8, b: u8) -> u32 {
    0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

fn fill_boot_rect(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: u32,
) {
    if w == 0 || h == 0 || x >= width || y >= height {
        return;
    }
    let x1 = (x + w).min(width);
    let y1 = (y + h).min(height);
    for yy in y..y1 {
        let row = &mut pixels[yy * width..yy * width + width];
        row[x..x1].fill(color);
    }
}

/// A virtio-gpu scanout presented as a framebuffer.
pub struct VirtioGpuFramebuffer {
    /// Owns the DMA buffer that `base` points into. The buffer is a
    /// frame-allocator run handed to the device, not part of this struct, so
    /// moving the struct does not move the pixels.
    gpu: VirtIOGpu<VirtioHal, SomeTransport<'static>>,
    /// Start of that DMA buffer, taken from `setup_framebuffer_pages` once.
    base: *mut u8,
    len: usize,
    width: u32,
    /// Visible height of one frame; the virtual buffer is `FRAME_COUNT` of
    /// these stacked vertically.
    height: u32,
    /// Row of the frame currently shown on the scanout.
    yoffset: u32,
    /// What `smem_start` reports. Physical memory is mapped one-to-one on this
    /// port, so it is also `base`; the field exists to name the fact.
    phys: usize,
    /// Whether `write_bytes` has staged pixels the host has not been told
    /// about yet.
    dirty: bool,
}

impl VirtioGpuFramebuffer {
    fn line_length(&self) -> u32 {
        self.width * BYTES_PER_PIXEL
    }

    /// Bytes in one visible frame.
    fn frame_len(&self) -> usize {
        self.width as usize * self.height as usize * BYTES_PER_PIXEL as usize
    }

    /// Largest `yoffset` that still leaves a whole frame inside the resource.
    fn max_yoffset(&self) -> u32 {
        self.height * (FRAME_COUNT - 1)
    }

    /// Hand the backing buffer to the host and flush the scanout, changed or
    /// not.
    fn push(&mut self) -> Result<(), ErrorKind> {
        self.gpu.flush().map_err(device_error)
    }

    /// Fill the scanout with a boot colour test card.
    ///
    /// A framebuffer is the one device whose output software cannot read back,
    /// so boot paints something unmistakable: saturated colour bars, a 32-step
    /// grayscale ramp, RGB gradients, a checkerboard, the original four
    /// quadrants and a rainbow sweep. Seeing the expected colours is proof
    /// that the resource, its backing, the transfer and the flush all work —
    /// and a wrong stride or pixel format shows up as torn colours or shifted
    /// bars instead of a silent success.
    fn paint_boot_pattern(&mut self) -> Result<(), ErrorKind> {
        const RED: u32 = 0xffff_0000;
        const GREEN: u32 = 0xff00_ff00;
        const BLUE: u32 = 0xff00_00ff;
        const WHITE: u32 = 0xffff_ffff;
        const YELLOW: u32 = 0xffff_ff00;
        const CYAN: u32 = 0xff00_ffff;
        const MAGENTA: u32 = 0xffff_00ff;
        const BLACK: u32 = 0xff00_0000;

        let width = self.width as usize;
        let height = self.height as usize;
        // SAFETY: `base .. base + len` is the DMA buffer `setup_framebuffer`
        // handed over and `self.gpu` keeps alive for as long as this struct
        // exists. `init_virtio_gpu` rejects a buffer whose length disagrees
        // with `width * height * BYTES_PER_PIXEL`, so the slice covers exactly
        // that allocation, and the frame allocator returned it page aligned.
        let pixels =
            unsafe { core::slice::from_raw_parts_mut(self.base.cast::<u32>(), width * height) };
        pixels.fill(0xff10_1826);

        // Header band with a four-colour stripe: still gives the original
        // quadrant check in a compact form.
        let header_h = (height / 12).max(1);
        fill_boot_rect(pixels, width, height, 0, 0, width, header_h, 0xff08_1020);
        let stripe_h = (header_h / 8).max(1);
        let stripe_y = header_h.saturating_sub(stripe_h);
        let stripes = [RED, GREEN, BLUE, WHITE];
        for (index, &color) in stripes.iter().enumerate() {
            let x0 = index * width / stripes.len();
            let x1 = (index + 1) * width / stripes.len();
            fill_boot_rect(
                pixels,
                width,
                height,
                x0,
                stripe_y,
                x1 - x0,
                stripe_h,
                color,
            );
        }

        // Eight saturated bars: white, yellow, cyan, green, magenta, red,
        // blue, black.
        let bars_y = height / 10;
        let bars_end = height * 45 / 100;
        let bars_h = bars_end.saturating_sub(bars_y).max(1);
        let bars = [WHITE, YELLOW, CYAN, GREEN, MAGENTA, RED, BLUE, BLACK];
        for (index, &color) in bars.iter().enumerate() {
            let x0 = index * width / bars.len();
            let x1 = (index + 1) * width / bars.len();
            fill_boot_rect(pixels, width, height, x0, bars_y, x1 - x0, bars_h, color);
        }

        // Grayscale ramp.
        let gray_y = height * 47 / 100;
        let gray_h = (height * 3 / 100).max(1);
        for step in 0..32usize {
            let value = (step * 255 / 31) as u8;
            let x0 = step * width / 32;
            let x1 = (step + 1) * width / 32;
            fill_boot_rect(
                pixels,
                width,
                height,
                x0,
                gray_y,
                x1 - x0,
                gray_h,
                boot_rgb(value, value, value),
            );
        }

        // RGB gradients: red horizontal, green vertical, blue diagonal.
        let rgb_y = height * 52 / 100;
        let rgb_end = height * 68 / 100;
        let rgb_h = rgb_end.saturating_sub(rgb_y).max(1);
        let block_w = (width / 3).max(1);
        for y in 0..rgb_h {
            let gy = if rgb_h > 1 {
                (y * 255 / (rgb_h - 1)) as u8
            } else {
                0
            };
            let screen_y = rgb_y + y;
            if screen_y >= height {
                break;
            }
            let row = screen_y * width;
            for x in 0..block_w {
                let rx = if block_w > 1 {
                    (x * 255 / (block_w - 1)) as u8
                } else {
                    0
                };
                let b = if block_w + rgb_h > 2 {
                    ((x + y) * 255 / (block_w + rgb_h - 2)) as u8
                } else {
                    0
                };
                if x < width {
                    pixels[row + x] = boot_rgb(rx, 0, 0);
                }
                if block_w + x < width {
                    pixels[row + block_w + x] = boot_rgb(0, gy, 0);
                }
                if 2 * block_w + x < width {
                    pixels[row + 2 * block_w + x] = boot_rgb(0, 0, b);
                }
            }
        }

        // Bottom third: checkerboard, four quadrants, rainbow sweep.
        let bottom_y = height * 70 / 100;
        let bottom_end = height * 98 / 100;
        let bottom_h = bottom_end.saturating_sub(bottom_y).max(1);
        let panel_w = (width / 3).max(1);

        let cell = (panel_w / 16).min(bottom_h / 8).max(1);
        let cols = panel_w.div_ceil(cell);
        let rows = bottom_h.div_ceil(cell);
        for cy in 0..rows {
            let y = bottom_y + cy * cell;
            if y >= height {
                break;
            }
            for cx in 0..cols {
                let x = cx * cell;
                if x >= panel_w || x >= width {
                    break;
                }
                let w = cell.min(panel_w - x).min(width - x);
                let h = cell.min(bottom_h - cy * cell).min(height - y);
                let color = if (cx + cy) % 2 == 0 {
                    0xffe8_f0ff
                } else {
                    0xff18_2848
                };
                fill_boot_rect(pixels, width, height, x, y, w, h, color);
            }
        }

        let mid_x = panel_w.min(width);
        let mid_w = panel_w.min(width.saturating_sub(mid_x));
        let half_w = mid_w / 2;
        let half_h = bottom_h / 2;
        fill_boot_rect(pixels, width, height, mid_x, bottom_y, half_w, half_h, RED);
        fill_boot_rect(
            pixels,
            width,
            height,
            mid_x + half_w,
            bottom_y,
            mid_w - half_w,
            half_h,
            GREEN,
        );
        fill_boot_rect(
            pixels,
            width,
            height,
            mid_x,
            bottom_y + half_h,
            half_w,
            bottom_h - half_h,
            BLUE,
        );
        fill_boot_rect(
            pixels,
            width,
            height,
            mid_x + half_w,
            bottom_y + half_h,
            mid_w - half_w,
            bottom_h - half_h,
            WHITE,
        );

        let rainbow_x = (2 * panel_w).min(width);
        let rainbow_w = width.saturating_sub(rainbow_x);
        if rainbow_w > 0 {
            for x in 0..rainbow_w {
                let t = x * 6 * 256 / rainbow_w;
                let segment = (t / 256).min(5);
                let fade = (t % 256) as u8;
                let color = match segment {
                    0 => boot_rgb(255, fade, 0),
                    1 => boot_rgb(255 - fade, 255, 0),
                    2 => boot_rgb(0, 255, fade),
                    3 => boot_rgb(0, 255 - fade, 255),
                    4 => boot_rgb(fade, 0, 255),
                    _ => boot_rgb(255, 0, 255 - fade),
                };
                let screen_x = rainbow_x + x;
                for y in bottom_y..(bottom_y + bottom_h).min(height) {
                    pixels[y * width + screen_x] = color;
                }
            }
        }

        self.push()
    }
}

impl FramebufferOps for VirtioGpuFramebuffer {
    fn fixed_info(&self) -> Result<FramebufferFixedInfo, ErrorKind> {
        let mut id = [0; 16];
        for (dst, src) in id.iter_mut().zip(b"virtio-gpu".iter()) {
            *dst = *src as libc::c_char;
        }

        Ok(FramebufferFixedInfo {
            id,
            // The Linux ABI stores these as `unsigned long`; this port's
            // `c_ulong` is 32 bits, which is enough for a 4 GiB scanout.
            smem_start: self.phys as u32,
            smem_len: self.len as u32,
            type_: FB_TYPE_PACKED_PIXELS,
            visual: FB_VISUAL_TRUECOLOR,
            line_length: self.line_length(),
            ..FramebufferFixedInfo::default()
        })
    }

    fn variable_info(&self) -> Result<FramebufferVariableInfo, ErrorKind> {
        Ok(FramebufferVariableInfo {
            xres: self.width,
            yres: self.height,
            xres_virtual: self.width,
            yres_virtual: self.height * FRAME_COUNT,
            yoffset: self.yoffset,
            bits_per_pixel: BITS_PER_PIXEL,
            red: FramebufferBitfield {
                offset: 16,
                length: 8,
                msb_right: 0,
            },
            green: FramebufferBitfield {
                offset: 8,
                length: 8,
                msb_right: 0,
            },
            blue: FramebufferBitfield {
                offset: 0,
                length: 8,
                msb_right: 0,
            },
            transp: FramebufferBitfield {
                offset: 24,
                length: 8,
                msb_right: 0,
            },
            ..FramebufferVariableInfo::default()
        })
    }

    fn set_variable_info(
        &mut self,
        requested: &FramebufferVariableInfo,
    ) -> Result<FramebufferVariableInfo, ErrorKind> {
        // The scanout is fixed at the size the host reported when the resource
        // was created; a resize would need a second resource and a new
        // scanout, so only a request for exactly the current mode is honoured.
        // The pan fields are writable: a caller may flip frames either through
        // `FBIOPAN_DISPLAY` or by setting `yoffset` here and calling
        // `FBIOPUT_VSCREENINFO`, the two ways fbdev offers.
        let current = self.variable_info()?;
        let unchanged = requested.xres == current.xres
            && requested.yres == current.yres
            && requested.bits_per_pixel == current.bits_per_pixel;
        if !unchanged || requested.xoffset != 0 {
            return Err(ErrorKind::Unsupported);
        }
        if requested.yoffset > self.max_yoffset() {
            return Err(ErrorKind::InvalidInput);
        }
        self.pan(requested.yoffset)?;
        self.variable_info()
    }

    fn read_bytes(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, ErrorKind> {
        let start = self.checked_range(offset, buf.len())?;
        // SAFETY: `checked_range` bounded `start .. start + buf.len()` by `len`,
        // which is the size of the DMA buffer `self.gpu` keeps alive.
        unsafe {
            core::ptr::copy_nonoverlapping(self.base.add(start), buf.as_mut_ptr(), buf.len());
        }
        Ok(buf.len())
    }

    fn write_bytes(&mut self, offset: u64, buf: &[u8]) -> Result<usize, ErrorKind> {
        let start = self.checked_range(offset, buf.len())?;
        // SAFETY: as in `read_bytes`.
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.base.add(start), buf.len());
        }
        // Transferring inside every write costs a command round trip per call,
        // which makes the byte-at-a-time drawing the fbdev ABI invites
        // (`lseek` + a 4-byte write per pixel) useless: one 1280x800 frame
        // would push 4 MiB to the host a million times. Stage instead, and push
        // only when the write finishes the buffer -- a sequential full-frame
        // writer then pays exactly one transfer -- or when asked to via
        // `flush` (close/fsync).
        let written_to = start + buf.len();
        if written_to == self.frame_len() || written_to == self.len {
            self.push()?;
            self.dirty = false;
        } else {
            self.dirty = true;
        }
        Ok(buf.len())
    }

    fn byte_len(&self) -> Result<u64, ErrorKind> {
        Ok(self.len as u64)
    }

    fn flush(&mut self) -> Result<(), ErrorKind> {
        if !self.dirty {
            return Ok(());
        }
        self.push()?;
        self.dirty = false;
        Ok(())
    }

    fn pan(&mut self, yoffset: u32) -> Result<(), ErrorKind> {
        if yoffset > self.max_yoffset() {
            return Err(ErrorKind::InvalidInput);
        }
        // The driver transfers the newly visible frame to the host, points
        // the scanout at it and flushes it; a caller that wrote into mapped
        // pages leaves no `dirty` trace, so this cannot be skipped when
        // `dirty` is clear.
        self.gpu.pan(yoffset).map_err(device_error)?;
        self.yoffset = yoffset;
        self.dirty = false;
        Ok(())
    }
}

impl VirtioGpuFramebuffer {
    /// Turn `offset .. offset + count` into a start index, or reject it.
    fn checked_range(&self, offset: u64, count: usize) -> Result<usize, ErrorKind> {
        let start = usize::try_from(offset).map_err(|_| ErrorKind::InvalidInput)?;
        let end = start.checked_add(count).ok_or(ErrorKind::InvalidInput)?;
        if end > self.len {
            return Err(ErrorKind::InvalidInput);
        }
        Ok(start)
    }
}

/// Map a virtio failure onto the I/O error the device layer reports.
fn device_error(error: virtio_drivers::Error) -> ErrorKind {
    log::warn!("virtio-gpu: {error}");
    ErrorKind::Other
}

/// Bring up the scanout and publish it as `/dev/fb0`.
pub fn init_virtio_gpu(transport: SomeTransport<'static>) -> Result<(), ErrorKind> {
    let mut gpu = VirtIOGpu::new(transport).map_err(device_error)?;
    let (width, height) = gpu.resolution().map_err(device_error)?;
    if width == 0 || height == 0 {
        // A machine can attach the device without offering a scanout; say so
        // instead of publishing a 0x0 framebuffer nobody can write to.
        log::error!("virtio-gpu: the host reported a {width}x{height} scanout");
        return Err(ErrorKind::InvalidData);
    }

    // `setup_framebuffer_pages` creates the 2D resource with room for both
    // frames, attaches a DMA buffer as its backing and points the scanout at
    // the first frame, all in one go — so it may only be called once, and the
    // borrow it returns is dropped in favour of the raw address the device
    // needs afterwards for `flush`/`pan`.
    let (base, len) = {
        let buffer = gpu
            .setup_framebuffer_pages(FRAME_COUNT)
            .map_err(device_error)?;
        (buffer.as_mut_ptr(), buffer.len())
    };

    let frame_bytes = width as usize * height as usize * BYTES_PER_PIXEL as usize;
    let expected = frame_bytes * FRAME_COUNT as usize;
    if len != expected {
        log::error!("virtio-gpu: backing is {len} bytes, expected {expected}");
        return Err(ErrorKind::InvalidData);
    }

    let phys = kernel_virt_to_phys(VirtualAddress::new(base as usize)).into_raw();
    let mut framebuffer = VirtioGpuFramebuffer {
        gpu,
        base,
        len,
        width,
        height,
        yoffset: 0,
        phys,
        dirty: false,
    };
    framebuffer.paint_boot_pattern()?;

    crate::kearly_println!(
        "[fb] fb{}: virtio-gpu {}x{}, {} bytes at {:#x}, scanout attached",
        FB_INDEX,
        width,
        height,
        len,
        phys
    );
    crate::kearly_println!(
        "[fb] fb{}: double-buffered, yres_virtual={} (2 frames)",
        FB_INDEX,
        height * FRAME_COUNT
    );
    let device = Arc::new(FramebufferDevice::new(
        FB_INDEX,
        Arc::new(RwLock::new(framebuffer)),
    ));
    FramebufferDevice::register_device(device.clone())?;

    // Walk the writer-visible path once: stage one pixel through
    // `Device::write` and push it with `Device::sync`. The boot pattern above
    // proves the resource, the transfer and the scanout; this proves the
    // staging rule and the sync a `/dev/fb0` writer depends on, so a regression
    // costs a CI line rather than a blank window on someone's desk.
    let last_pixel = frame_bytes as u64 - BYTES_PER_PIXEL as u64;
    device.write(last_pixel, &[0xff; BYTES_PER_PIXEL as usize], false)?;
    device.sync()?;
    crate::kearly_println!("[fb] fb{}: write/sync path ok", FB_INDEX);
    Ok(())
}
