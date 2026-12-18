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

use crate::{
    devices::block::init_virtio_block,
    mm::{kernel_phys_to_virt, kernel_virt_to_phys, PhysicalAddress, VirtualAddress},
};
use alloc::alloc::{alloc_zeroed, dealloc, handle_alloc_error};
use core::{alloc::Layout, mem::size_of, ptr::NonNull};
use flat_device_tree::Fdt;
use log::{debug, error, warn};
use virtio_drivers::{
    device::blk::VirtIOBlk,
    transport::{
        mmio::{MmioError, MmioTransport, VirtIOHeader},
        DeviceType, DeviceTypeError, SomeTransport, Transport,
    },
    BufferDirection, Hal, PhysAddr, PAGE_SIZE,
};
use {
    crate::sync::SpinLock,
    core::sync::atomic::{AtomicU64, Ordering},
    spin::Once,
    virtio_drivers::device::rng::VirtIORng,
};

use crate::devices::net::virtio_net_device::register_virtio_net_device;

const VIRTIO_MMIO_COMPATIBLE: &str = "virtio,mmio";
static ENTROPY_SOURCE: Once<SpinLock<VirtIORng<VirtioHal, SomeTransport<'static>>>> = Once::new();

pub(crate) fn startup_random_bytes() -> Option<[u8; 16]> {
    let mut rng = ENTROPY_SOURCE.get()?.irqsave_lock();
    let mut bytes = [0; 16];
    let mut remaining = bytes.as_mut_slice();
    while !remaining.is_empty() {
        let count = rng.request_entropy(remaining).ok()?;
        if count == 0 {
            return None;
        }
        remaining = remaining.get_mut(count..)?;
    }
    Some(bytes)
}

/// Fallback generator state, mixed once per call.
///
/// A board without a virtio-rng transport still has to answer `getrandom`:
/// `std` seeds its hash maps from it and an engine seeds its PRNG from it, and
/// both treat "no entropy" as fatal. This is xorshift64* over a counter, seeded
/// from the cycle counter and the stack addresses of the first caller — enough
/// to keep those consumers from panicking, never enough to be called
/// cryptographic.
static FALLBACK_STATE: AtomicU64 = AtomicU64::new(0);

fn fallback_bytes(buf: &mut [u8]) {
    let mut state = FALLBACK_STATE.load(Ordering::Relaxed);
    if state == 0 {
        let probe = 0u8;
        let seed = crate::time::current_clock_cycles()
            ^ ((&probe as *const u8 as u64) << 13)
            ^ 0x9E37_79B9_7F4A_7C15;
        state = if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        };
    }
    for chunk in buf.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let word = state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
    FALLBACK_STATE.store(state, Ordering::Relaxed);
}

/// Fill `buf` from virtio-rng when the transport exists, else from the
/// fallback. Returns the number of bytes written.
pub(crate) fn random_bytes(buf: &mut [u8]) -> usize {
    if let Some(source) = ENTROPY_SOURCE.get() {
        let mut rng = source.irqsave_lock();
        let mut filled = 0;
        while filled < buf.len() {
            match rng.request_entropy(&mut buf[filled..]) {
                Ok(0) | Err(_) => break,
                Ok(count) => filled += count,
            }
        }
        if filled == buf.len() {
            return filled;
        }
        // Short read: top up so a caller asking for 32 bytes never sees 8.
        drop(rng);
        fallback_bytes(&mut buf[filled..]);
        return buf.len();
    }
    fallback_bytes(buf);
    buf.len()
}

pub fn init_virtio(fdt: &Fdt) {
    find_virtio_mmio_devices(fdt);
}
fn find_virtio_mmio_devices(fdt: &Fdt) {
    for node in fdt.all_nodes() {
        if let Some(compatible) = node.compatible()
            && compatible.all().any(|c| c == VIRTIO_MMIO_COMPATIBLE)
        {
            debug!("Found VirtIO MMIO device {}", node.name);
            if let Some(region) = node.reg().next() {
                let region_size = region.size.unwrap_or(0);
                if region_size < size_of::<VirtIOHeader>() {
                    warn!(
                        "VirtIO MMIO device {} region smaller than VirtIO header size ({} < {})",
                        node.name,
                        region_size,
                        size_of::<VirtIOHeader>()
                    );
                } else {
                    let header = NonNull::new(
                        kernel_phys_to_virt(PhysicalAddress::new(region.starting_address as usize))
                            .into_raw() as *mut VirtIOHeader,
                    )
                    .unwrap();
                    // SAFETY: device tree is correct, VirtIO MMIO devices are mapped.
                    match unsafe { MmioTransport::new(header, region_size) } {
                        Err(MmioError::InvalidDeviceID(DeviceTypeError::InvalidDeviceType(0))) => {
                            warn!("Ignoring VirtIO device with zero device ID.");
                        }
                        Err(e) => {
                            warn!("Error creating VirtIO transport: {}", e);
                        }
                        Ok(mut transport) => {
                            debug!(
                                    "Detected virtio MMIO device with device type {:?}, vendor ID {:#x}, version {:?}, features {:#018x}",
                                    transport.device_type(),
                                    transport.vendor_id(),
                                    transport.version(),
                                    transport.read_device_features(),
                                );
                            init_virtio_device(transport.into());
                        }
                    }
                }
            } else {
                warn!("VirtIO MMIO device {} missing region", node.name);
            }
        }
    }
}

/// How many virtio-input devices have been published, and therefore the minor
/// number of the next `/dev/inputN`.
static INPUT_DEVICES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn init_virtio_device(transport: SomeTransport<'static>) {
    match transport.device_type() {
        DeviceType::Network => {
            crate::devices::net::virtio_net_device::register_virtio_net_device(transport);
        }
        DeviceType::Block => {
            if let Err(e) = init_virtio_block(VirtIOBlk::new(transport).unwrap()) {
                error!("Failed to init virtio blk, {:?}", e);
            }
        }
        DeviceType::GPU => {
            if let Err(e) = crate::devices::gpu::init_virtio_gpu(transport) {
                error!("Failed to init virtio-gpu, {:?}", e);
            }
        }
        DeviceType::Input => {
            // Each device is its own node, so the index only has to stay
            // distinct — the host decides how many it attaches and in what
            // order the tree lists them.
            let index = INPUT_DEVICES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if let Err(e) = crate::devices::input::init_virtio_input(transport, index) {
                error!("Failed to init virtio-input, {:?}", e);
            }
        }
        DeviceType::EntropySource => {
            if let Err(error) = ENTROPY_SOURCE.try_call_once(|| {
                let mut rng = VirtIORng::new(transport)?;
                rng.disable_interrupts();
                Ok::<_, virtio_drivers::Error>(SpinLock::new(rng))
            }) {
                warn!("Failed to initialize VirtIO RNG: {:?}", error);
            }
        }
        t => {
            debug!("Ignoring unsupported VirtIO device type {:?}", t);
        }
    }
}

#[derive(Debug)]
pub struct VirtioHal;

// SAFETY: VirtIO MMIO devices are mapped.
unsafe impl Hal for VirtioHal {
    fn dma_alloc(pages: usize, _direction: BufferDirection) -> (PhysAddr, NonNull<u8>) {
        debug_assert!(pages > 0);
        let layout = Layout::from_size_align(pages * PAGE_SIZE, PAGE_SIZE).unwrap();
        #[cfg(all(paging, target_arch = "riscv64"))]
        {
            // RV64 keeps every physical frame in the buddy heap; the boot
            // first-fit pool is never seeded there (`boot::init_frames` is
            // compiled out together with `allocator_buddy`), so asking it for
            // DMA memory returns `None` and the alloc-error handler kills the
            // boot the moment a virtio device is present. Buddy orders are
            // powers of two, which is exactly the one-run guarantee a device
            // queue needs.
            let physical = crate::allocator::frame::alloc_pages_phys(pages)
                .unwrap_or_else(|| handle_alloc_error(layout));
            let ptr = kernel_phys_to_virt(PhysicalAddress::new(physical)).into_raw() as *mut u8;
            // SAFETY: the run is exclusively owned by the caller of `dma_alloc`
            // and already zeroed by the allocator; `kernel_phys_to_virt` is the
            // identity on this port, and `layout.size() <= pages * PAGE_SIZE`
            // stays inside the run.
            (physical, NonNull::new(ptr).unwrap())
        }
        #[cfg(all(paging, not(target_arch = "riscv64")))]
        {
            let physical = crate::mm::paging::first_fit::FirstFitFrameAllocator::instance()
                .alloc_frames(pages)
                .unwrap_or_else(|| handle_alloc_error(layout));
            let ptr = kernel_phys_to_virt(physical).into_raw() as *mut u8;
            // SAFETY: `physical` is a run of `pages` frames exclusively allocated
            // by the frame allocator above, so nothing else references the range;
            // `kernel_phys_to_virt` yields the direct-map VA for it, and
            // `layout.size() == pages * PAGE_SIZE` bytes stay within the run. The
            // zeroes initialize the buffer before it is handed to the driver.
            unsafe {
                ptr.write_bytes(0, layout.size());
            }
            (physical.into_raw(), NonNull::new(ptr).unwrap())
        }
        #[cfg(not(paging))]
        {
            let vaddr = unsafe { alloc_zeroed(layout) };
            if vaddr.is_null() {
                handle_alloc_error(layout);
            }
            let paddr = kernel_virt_to_phys(VirtualAddress::new(vaddr as usize)).into_raw();
            (paddr, NonNull::new(vaddr).unwrap())
        }
    }

    unsafe fn dma_dealloc(paddr: PhysAddr, vaddr: NonNull<u8>, pages: usize) -> i32 {
        #[cfg(all(paging, target_arch = "riscv64"))]
        unsafe {
            // The block length is a power of two, so the free side recovers the
            // order from buddy metadata instead of trusting `pages`.
            crate::allocator::frame::free_pages_phys(paddr);
        }
        #[cfg(all(paging, not(target_arch = "riscv64")))]
        unsafe {
            crate::mm::paging::first_fit::FirstFitFrameAllocator::instance()
                .free_frames(PhysicalAddress::new(paddr), pages)
                .expect("release DMA pages");
        }
        #[cfg(not(paging))]
        unsafe {
            dealloc(
                vaddr.as_ptr(),
                Layout::from_size_align(pages * PAGE_SIZE, PAGE_SIZE).unwrap(),
            );
        }
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, _size: usize) -> NonNull<u8> {
        NonNull::new(kernel_phys_to_virt(PhysicalAddress::new(paddr)).into_raw() as *mut u8)
            .unwrap()
    }

    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection) -> PhysAddr {
        #[cfg(paging)]
        {
            let len = buffer.len();
            if len == 0 {
                return 0;
            }
            let (physical, bounce) = unsafe { Self::dma_alloc(len.div_ceil(PAGE_SIZE), direction) };
            if direction != BufferDirection::DeviceToDriver {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        buffer.as_ptr() as *const u8,
                        bounce.as_ptr(),
                        len,
                    );
                }
            }
            physical
        }
        #[cfg(not(paging))]
        kernel_virt_to_phys(VirtualAddress::new(buffer.as_ptr() as *mut u8 as usize)).into_raw()
    }

    unsafe fn unshare(paddr: PhysAddr, buffer: NonNull<[u8]>, direction: BufferDirection) {
        #[cfg(paging)]
        {
            let len = buffer.len();
            if len == 0 {
                return;
            }
            let bounce = NonNull::new(
                kernel_phys_to_virt(PhysicalAddress::new(paddr)).into_raw() as *mut u8
            )
            .unwrap();
            if direction != BufferDirection::DriverToDevice {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bounce.as_ptr(),
                        buffer.as_ptr() as *mut u8,
                        len,
                    );
                }
            }
            unsafe {
                Self::dma_dealloc(paddr, bounce, len.div_ceil(PAGE_SIZE));
            }
        }
    }
}

#[cfg(all(test, paging))]
mod tests {
    use super::*;
    use blueos_test_macro::test;

    #[test]
    fn dma_allocations_keep_contiguous_physical_backing() {
        let (physical, virtual_start) = VirtioHal::dma_alloc(3, BufferDirection::Both);
        for offset in (0..3 * PAGE_SIZE).step_by(PAGE_SIZE) {
            assert_eq!(
                kernel_virt_to_phys(VirtualAddress::new(
                    virtual_start.as_ptr() as usize + offset
                ))
                .into_raw(),
                physical + offset
            );
        }
        let bytes = unsafe { core::slice::from_raw_parts(virtual_start.as_ptr(), 3 * PAGE_SIZE) };
        assert!(bytes.iter().all(|b| *b == 0));
        unsafe { VirtioHal::dma_dealloc(physical, virtual_start, 3) };
    }

    #[test]
    fn dma_sharing_copies_only_in_the_requested_direction() {
        for direction in [
            BufferDirection::DriverToDevice,
            BufferDirection::DeviceToDriver,
            BufferDirection::Both,
        ] {
            let mut original = alloc::vec![0x2au8;PAGE_SIZE+17];
            let buffer = NonNull::from(original.as_mut_slice());
            let physical = unsafe { VirtioHal::share(buffer, direction) };
            let bounce = kernel_phys_to_virt(PhysicalAddress::new(physical)).into_raw() as *mut u8;
            let bytes = unsafe { core::slice::from_raw_parts_mut(bounce, original.len()) };
            let input = if direction == BufferDirection::DeviceToDriver {
                0
            } else {
                0x2a
            };
            assert!(bytes.iter().all(|b| *b == input));
            bytes.fill(0x73);
            unsafe { VirtioHal::unshare(physical, buffer, direction) };
            let output = if direction == BufferDirection::DriverToDevice {
                0x2a
            } else {
                0x73
            };
            assert!(original.iter().all(|b| *b == output));
        }
    }
}
