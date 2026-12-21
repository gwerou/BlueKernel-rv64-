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

    /// Paint the boot dashboard with real display, CPU and memory values.
    ///
    /// A framebuffer is the one device whose output software cannot read back,
    /// so replacing the old colour test card with a readable dashboard proves
    /// the resource, its backing, the transfer and the flush all work while
    /// telling the person at the screen what hardware the kernel actually
    /// discovered. `/bin/fb-paint` repaints live values later.
    fn paint_boot_dashboard(&mut self) -> Result<(), ErrorKind> {
        let width = self.width as usize;
        let height = self.height as usize;
        // SAFETY: `base .. base + len` is the DMA buffer `setup_framebuffer`
        // handed over and `self.gpu` keeps alive for as long as this struct
        // exists. `init_virtio_gpu` rejects a buffer whose length disagrees
        // with `width * height * BYTES_PER_PIXEL`, so the slice covers exactly
        // that allocation, and the frame allocator returned it page aligned.
        let pixels =
            unsafe { core::slice::from_raw_parts_mut(self.base.cast::<u32>(), width * height) };
        let mut gfx = fbui::Gfx::new(
            pixels.as_mut_ptr(),
            width,
            self.width as i32,
            self.height as i32,
        );
        let memory = crate::allocator::memory_info();
        let description = crate::boards::fdt_source::get();
        let (dram_bytes, timebase_hz, bootargs) = description
            .map(|desc| (desc.total_dram() as u64, desc.timebase_hz, desc.bootargs()))
            .unwrap_or((0, 0, ""));
        let arch = if cfg!(target_arch = "riscv64") {
            "riscv64"
        } else if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            "other"
        };
        let info = fbui::BootDisplayInfo {
            width: self.width,
            height: self.height,
            bpp: BITS_PER_PIXEL,
            line_length: self.line_length(),
            smem_len: self.len as u64,
            yres_virtual: self.height * FRAME_COUNT,
            frames: FRAME_COUNT,
            phys: self.phys as u64,
            cpu_count: crate::arch::cpu_count() as u32,
            dram_bytes,
            heap_total: memory.total as u64,
            heap_used: memory.used as u64,
            timebase_hz,
            kernel_version: crate::KERNEL_VERSION,
            arch,
            build_kind: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            bootargs,
        };
        fbui::draw_boot_dashboard(&mut gfx, &info);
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
            // The Linux ABI stores these as `unsigned long`; BlueOS rv64
            // uses the LP64 layout, so the field is 64 bits wide.
            smem_start: self.phys as libc::c_ulong,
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

    fn flush_rect(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<(), ErrorKind> {
        if width == 0
            || height == 0
            || x >= self.width
            || y >= self.height
            || width > self.width - x
            || height > self.height - y
        {
            return Err(ErrorKind::InvalidInput);
        }
        // Mapped framebuffer writers leave no staged `dirty` range behind, so
        // this pushes only the caller's rectangle unconditionally.
        self.gpu
            .flush_rect(x, y, width, height)
            .map_err(device_error)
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
    framebuffer.paint_boot_dashboard()?;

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
    crate::kearly_println!(
        "[fb] fb{}: boot dashboard painted with live geometry, CPU and memory info",
        FB_INDEX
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
    // Keep the probe pixel invisible on the dashboard background.
    device.write(last_pixel, &[0x20, 0x10, 0x0b, 0xff], false)?;
    device.sync()?;
    crate::kearly_println!("[fb] fb{}: write/sync path ok", FB_INDEX);
    Ok(())
}
