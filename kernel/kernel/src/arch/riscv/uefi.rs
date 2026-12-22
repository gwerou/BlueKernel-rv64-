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

//! The UEFI handoff contract, as the kernel side of it.
//!
//! On RISC-V the firmware hands a kernel three things: the hart id, the device
//! tree, and — when the boot went through UEFI — a description of the memory
//! UEFI was using, published in `/chosen` of that device tree:
//!
//! | property                        | meaning                              |
//! |---------------------------------|--------------------------------------|
//! | `linux,uefi-system-table`       | physical address of the EFI system table |
//! | `linux,uefi-mmap-start`         | physical address of the descriptor array |
//! | `linux,uefi-mmap-size`          | size of that array in bytes          |
//! | `linux,uefi-mmap-desc-size`     | bytes per descriptor                 |
//! | `linux,uefi-mmap-desc-ver`      | descriptor layout version            |
//!
//! Every one of them is a `u64` cell (`<u64>` in DTB terms). This module reads
//! them, walks the descriptor array, and reduces it to the numbers the kernel
//! actually needs: how many entries there are, how much memory is *usable* now
//! that boot services are gone, and how much stays reserved for runtime
//! services.
//!
//! The array itself lives in firmware-owned memory that the kernel is free to
//! reuse later, so nothing here keeps the address around: the walk happens once,
//! at boot, and only the summary is retained. That is also why the parser is a
//! pure function over bytes — it is testable on the host without a firmware.
//!
//! What this module deliberately does *not* do is load the image. Turning the
//! kernel into something a firmware can `StartImage()` needs a PE/COFF
//! executable — machine type `IMAGE_FILE_MACHINE_RISCV64`, a `.reloc` section
//! the firmware can apply, and an `EFI_LOADED_IMAGE_PROTOCOL` entry point that
//! calls `ExitBootServices()` before jumping to the kernel — none of which this
//! crate's build can emit today: the vendored `rustc` has no
//! `riscv64-*-uefi` target and cannot `-Z build-std`. Everything *after* that
//! handoff lives here, and it is the half that can be verified on the host.

/// Smallest descriptor the specification defines: type, pad, physical start,
/// virtual start, page count, attributes.
pub const DESC_SIZE_MIN: usize = 40;

/// `EFI_MEMORY_DESCRIPTOR.Type`, the values a booted kernel cares about.
pub mod memory_type {
    pub const RESERVED: u32 = 0;
    pub const LOADER_CODE: u32 = 1;
    pub const LOADER_DATA: u32 = 2;
    pub const BOOT_SERVICES_CODE: u32 = 3;
    pub const BOOT_SERVICES_DATA: u32 = 4;
    pub const RUNTIME_SERVICES_CODE: u32 = 5;
    pub const RUNTIME_SERVICES_DATA: u32 = 6;
    pub const CONVENTIONAL: u32 = 7;
    pub const UNUSABLE: u32 = 8;
    pub const ACPI_RECLAIM: u32 = 9;
    pub const ACPI_NVS: u32 = 10;
    pub const MMAP_IO: u32 = 11;
    pub const MMAP_IO_PORT: u32 = 12;
    pub const PAL_CODE: u32 = 13;
    pub const PERSISTENT: u32 = 14;
    pub const UNACCEPTED: u32 = 15;
}

/// One `EFI_MEMORY_DESCRIPTOR`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Descriptor {
    /// `Type`, as one of [`memory_type`].
    pub ty: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    /// Length in 4 KiB pages, not bytes.
    pub pages: u64,
    pub attributes: u64,
}

impl Descriptor {
    /// Decode one descriptor from the front of `chunk`.
    ///
    /// `chunk` may be longer than the descriptor — the array stride is
    /// `desc_size`, which firmware is allowed to grow past the minimum — so only
    /// the first [`DESC_SIZE_MIN`] bytes are read. Anything shorter is not a
    /// descriptor and yields `None` rather than a guess.
    pub fn parse(chunk: &[u8]) -> Option<Self> {
        if chunk.len() < DESC_SIZE_MIN {
            return None;
        }
        let word = |at: usize| -> u64 {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&chunk[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        Some(Self {
            ty: word(0) as u32,
            // Bytes 4..8 are padding in the specification; the layout only
            // keeps 8-byte alignment for the addresses that follow.
            physical_start: word(8),
            virtual_start: word(16),
            pages: word(24),
            attributes: word(32),
        })
    }

    /// Bytes this entry describes.
    pub fn len_bytes(&self) -> u64 {
        self.pages.saturating_mul(PAGE_SIZE)
    }

    /// Whether the kernel may hand this memory out to anybody.
    ///
    /// Boot services are gone by the time a kernel runs, so their code and data
    /// are reusable. ACPI reclaim memory is reusable once the tables have been
    /// copied out, which this kernel does not do yet, so it stays out of the
    /// usable set for now. Runtime code and data, `Reserved`, `Unusable`,
    /// `MMAP_IO*`, `ACPI_NVS` and `Persistent` all stay reserved — the first
    /// pair because firmware still runs from it, the rest because it is not
    /// RAM the kernel owns.
    pub fn is_usable(&self) -> bool {
        matches!(
            self.ty,
            memory_type::LOADER_CODE
                | memory_type::LOADER_DATA
                | memory_type::BOOT_SERVICES_CODE
                | memory_type::BOOT_SERVICES_DATA
                | memory_type::CONVENTIONAL
        )
    }

    /// Whether firmware keeps using this memory after `ExitBootServices()`.
    pub fn is_runtime(&self) -> bool {
        matches!(
            self.ty,
            memory_type::RUNTIME_SERVICES_CODE | memory_type::RUNTIME_SERVICES_DATA
        )
    }
}

pub const PAGE_SIZE: u64 = 4096;

/// What the kernel keeps from the handoff.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub struct Summary {
    /// Descriptors walked.
    pub entries: u64,
    /// Entries that [`Descriptor::is_usable`] accepts.
    pub usable_entries: u64,
    /// Sum of `pages` over the usable entries.
    pub usable_pages: u64,
    /// Sum of `pages` over runtime-services memory.
    pub runtime_pages: u64,
    /// Bytes per descriptor firmware announced.
    pub desc_size: u32,
    /// Descriptor layout version firmware announced.
    pub desc_version: u32,
}

impl Summary {
    /// Usable memory in bytes.
    pub fn usable_bytes(&self) -> u64 {
        self.usable_pages.saturating_mul(PAGE_SIZE)
    }
}

/// Where the handoff information came from.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Handoff {
    /// No `/chosen` properties at all: booted straight from firmware or from a
    /// bootloader that only passed `a1`. This is what QEMU `-kernel` does.
    None,
    /// Descriptors are present and were walked.
    Described {
        system_table: Option<u64>,
        summary: Summary,
    },
    /// Properties are present but unusable — a descriptor size below the
    /// specification minimum, or a size that is not a whole number of
    /// descriptors. Reported rather than silently ignored.
    Malformed { system_table: Option<u64> },
}

/// Walk a descriptor array.
///
/// `desc_size` is the stride firmware announced; entries whose stride is below
/// [`DESC_SIZE_MIN`] cannot be decoded and make the whole array malformed. A
/// trailing partial descriptor (array size not a multiple of the stride) is
/// dropped: firmware does not produce one, and reading past the end of the
/// array would be worse than under-counting.
pub fn walk(bytes: &[u8], desc_size: usize) -> Option<Summary> {
    if desc_size < DESC_SIZE_MIN || bytes.len() % desc_size != 0 {
        return None;
    }
    let mut summary = Summary {
        desc_size: u32::try_from(desc_size).ok()?,
        ..Summary::default()
    };
    for chunk in bytes.chunks_exact(desc_size) {
        let Some(desc) = Descriptor::parse(chunk) else {
            return None;
        };
        summary.entries += 1;
        if desc.is_usable() {
            summary.usable_entries += 1;
            summary.usable_pages = summary.usable_pages.saturating_add(desc.pages);
        } else if desc.is_runtime() {
            summary.runtime_pages = summary.runtime_pages.saturating_add(desc.pages);
        }
    }
    Some(summary)
}

/// Build the [`Handoff`] from the values already extracted from `/chosen`.
///
/// Kept separate from the device tree so the interesting case — a firmware
/// that publishes a system table but no memory map, or a map with a bad
/// stride — is testable without synthesising a tree.
pub fn from_props(
    system_table: Option<u64>,
    mmap: Option<(usize, usize)>,
    desc_size: Option<u32>,
    desc_version: Option<u32>,
) -> Handoff {
    let Some((addr, size)) = mmap else {
        return match system_table {
            Some(table) => Handoff::Malformed {
                system_table: Some(table),
            },
            None => Handoff::None,
        };
    };
    let Some(desc_size) = desc_size else {
        return Handoff::Malformed { system_table };
    };
    if addr == 0 || size == 0 || desc_size as usize > size {
        return Handoff::Malformed { system_table };
    }
    // SAFETY: The address and length come from firmware's own `/chosen` entry
    // describing the array it published; the device tree is still valid here and
    // the region is inside DRAM the kernel has mapped. Only reads happen.
    let bytes = unsafe { core::slice::from_raw_parts(addr as *const u8, size) };
    match walk(bytes, desc_size as usize) {
        Some(mut summary) => {
            summary.desc_version = desc_version.unwrap_or(0);
            Handoff::Described {
                system_table,
                summary,
            }
        }
        None => Handoff::Malformed { system_table },
    }
}

const SUMMARY_MAX: usize = 320;

/// The handoff description, retained from boot for `/proc/uefi`.
static HANDOFF: crate::sync::spinlock::SpinLock<HandoffRecord> =
    crate::sync::spinlock::SpinLock::new(HandoffRecord::empty());

struct HandoffRecord {
    text: [u8; SUMMARY_MAX],
    len: usize,
}

impl HandoffRecord {
    const fn empty() -> Self {
        Self {
            text: [0; SUMMARY_MAX],
            len: 0,
        }
    }

    fn set(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let len = bytes.len().min(SUMMARY_MAX);
        self.text[..len].copy_from_slice(&bytes[..len]);
        self.len = len;
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.text[..self.len]).unwrap_or("")
    }
}

/// Read `/chosen`, walk the memory map if there is one, and remember it.
///
/// Returns the one-line summary the boot log wants.
pub fn record_dtb_uefi() -> alloc::string::String {
    let handoff = read_chosen();
    let text = describe(&handoff);
    HANDOFF.irqsave_lock().set(&text);
    text
}

/// The retained summary, or an empty string when nothing was recorded.
pub fn summary() -> alloc::string::String {
    HANDOFF.irqsave_lock().as_str().into()
}

/// The retained handoff as a plain string for the boot log.
pub fn describe(handoff: &Handoff) -> alloc::string::String {
    match *handoff {
        Handoff::None => alloc::string::String::from("handoff: dtb"),
        Handoff::Malformed { system_table } => alloc::format!(
            "handoff: uefi (unusable mmap, system table {})",
            fmt_addr(system_table)
        ),
        Handoff::Described {
            system_table,
            summary,
        } => alloc::format!(
            "handoff: uefi (system table {}, {} entries, desc-size {}, ver {}, {} MiB usable, {} KiB runtime)",
            fmt_addr(system_table),
            summary.entries,
            summary.desc_size,
            summary.desc_version,
            summary.usable_bytes() >> 20,
            (summary.runtime_pages * PAGE_SIZE) >> 10,
        ),
    }
}

fn fmt_addr(addr: Option<u64>) -> alloc::string::String {
    match addr {
        Some(value) => alloc::format!("0x{value:x}"),
        None => alloc::string::String::from("-"),
    }
}

/// Pull the `/chosen` properties out of the device tree.
fn read_chosen() -> Handoff {
    use flat_device_tree::Fdt;

    let addr = crate::arch::riscv::boot_dtb_addr();
    if addr.is_null() {
        return Handoff::None;
    }
    // SAFETY: `a1` came from firmware and the tree stays valid for the kernel's
    // lifetime; nothing here writes to it.
    let Ok(fdt) = (unsafe { Fdt::from_ptr(addr) }) else {
        return Handoff::None;
    };
    let Some(chosen) = fdt.find_node("/chosen") else {
        return Handoff::None;
    };
    let cell = |name: &str| -> Option<u64> {
        let prop = chosen.property(name)?;
        let bytes = prop.value;
        if bytes.len() < 8 {
            return None;
        }
        let mut word = [0u8; 8];
        word.copy_from_slice(&bytes[..8]);
        // `/chosen` cells are big-endian on every firmware: DTB integers are
        // stored in the tree's own byte order, and UEFI publishes them with
        // `dtc`-compatible `<u64>` encoding.
        Some(u64::from_be_bytes(word))
    };
    let system_table = cell("linux,uefi-system-table");
    let mmap_start = cell("linux,uefi-mmap-start");
    let mmap_size = cell("linux,uefi-mmap-size");
    let desc_size = cell("linux,uefi-mmap-desc-size");
    let desc_version = cell("linux,uefi-mmap-desc-ver");
    let mmap = match (mmap_start, mmap_size) {
        (Some(start), Some(size)) => Some((
            usize::try_from(start).unwrap_or(0),
            usize::try_from(size).unwrap_or(0),
        )),
        _ => None,
    };
    from_props(
        system_table,
        mmap,
        desc_size.and_then(|v| u32::try_from(v).ok()),
        desc_version.and_then(|v| u32::try_from(v).ok()),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        describe, from_props, memory_type, walk, Descriptor, Handoff, Summary, DESC_SIZE_MIN,
    };
    use alloc::string::ToString;
    use blueos_test_macro::test;

    /// Encode one descriptor the way firmware lays it out.
    fn encode(ty: u32, phys: u64, pages: u64) -> [u8; DESC_SIZE_MIN] {
        let mut buf = [0u8; DESC_SIZE_MIN];
        buf[0..4].copy_from_slice(&ty.to_le_bytes());
        buf[8..16].copy_from_slice(&phys.to_le_bytes());
        buf[16..24].copy_from_slice(&phys.to_le_bytes());
        buf[24..32].copy_from_slice(&pages.to_le_bytes());
        buf[32..40].copy_from_slice(&0xf_u64.to_le_bytes());
        buf
    }

    #[test]
    fn decodes_the_fields_at_their_specification_offsets() {
        let buf = encode(memory_type::CONVENTIONAL, 0x8020_0000, 0x100);
        let desc = Descriptor::parse(&buf).expect("40 bytes is a descriptor");
        assert_eq!(desc.ty, memory_type::CONVENTIONAL);
        assert_eq!(desc.physical_start, 0x8020_0000);
        assert_eq!(desc.virtual_start, 0x8020_0000);
        assert_eq!(desc.pages, 0x100);
        assert_eq!(desc.attributes, 0xf);
        assert_eq!(desc.len_bytes(), 0x100 * 4096);
        assert!(desc.is_usable());
        assert!(!desc.is_runtime());
    }

    #[test]
    fn a_short_chunk_is_not_a_descriptor() {
        assert!(Descriptor::parse(&[0u8; DESC_SIZE_MIN - 1]).is_none());
        assert!(Descriptor::parse(&[]).is_none());
    }

    #[test]
    fn classifies_every_type_the_specification_defines() {
        let usable = [
            memory_type::LOADER_CODE,
            memory_type::LOADER_DATA,
            memory_type::BOOT_SERVICES_CODE,
            memory_type::BOOT_SERVICES_DATA,
            memory_type::CONVENTIONAL,
        ];
        for ty in usable {
            assert!(
                Descriptor::parse(&encode(ty, 0, 1)).unwrap().is_usable(),
                "{ty}"
            );
        }
        let reserved = [
            memory_type::RESERVED,
            memory_type::RUNTIME_SERVICES_CODE,
            memory_type::RUNTIME_SERVICES_DATA,
            memory_type::UNUSABLE,
            memory_type::ACPI_RECLAIM,
            memory_type::ACPI_NVS,
            memory_type::MMAP_IO,
            memory_type::MMAP_IO_PORT,
            memory_type::PAL_CODE,
            memory_type::PERSISTENT,
            memory_type::UNACCEPTED,
        ];
        for ty in reserved {
            let desc = Descriptor::parse(&encode(ty, 0, 1)).unwrap();
            assert!(!desc.is_usable(), "{ty}");
        }
        assert!(
            Descriptor::parse(&encode(memory_type::RUNTIME_SERVICES_DATA, 0, 1))
                .unwrap()
                .is_runtime()
        );
        assert!(!Descriptor::parse(&encode(memory_type::CONVENTIONAL, 0, 1))
            .unwrap()
            .is_runtime());
    }

    #[test]
    fn walk_counts_usable_and_runtime_pages_separately() {
        let mut bytes = alloc::vec::Vec::new();
        for (ty, pages) in [
            (memory_type::CONVENTIONAL, 0x200u64),
            (memory_type::RUNTIME_SERVICES_DATA, 0x10),
            (memory_type::BOOT_SERVICES_CODE, 0x20),
            (memory_type::RESERVED, 0x08),
        ] {
            bytes.extend_from_slice(&encode(ty, 0x8000_0000, pages));
        }
        let summary = walk(&bytes, DESC_SIZE_MIN).expect("four whole descriptors");
        assert_eq!(summary.entries, 4);
        assert_eq!(summary.usable_entries, 2);
        assert_eq!(summary.usable_pages, 0x220);
        assert_eq!(summary.usable_bytes(), 0x220 * 4096);
        assert_eq!(summary.runtime_pages, 0x10);
        assert_eq!(summary.desc_size as usize, DESC_SIZE_MIN);
    }

    #[test]
    fn walk_accepts_a_larger_stride_and_ignores_the_padding() {
        // Two descriptors with 48-byte stride: the trailing eight bytes of each
        // record are firmware's, and the walk must not read them as fields.
        let mut wide = [0u8; 96];
        wide[..40].copy_from_slice(&encode(memory_type::CONVENTIONAL, 0x8000_0000, 0x100));
        wide[48..88].copy_from_slice(&encode(memory_type::CONVENTIONAL, 0x8001_0000, 0x100));
        let summary = walk(&wide, 48).expect("48 is a legal stride");
        assert_eq!(summary.entries, 2);
        assert_eq!(summary.usable_pages, 0x200);
        assert_eq!(summary.desc_size, 48);
    }

    #[test]
    fn walk_rejects_a_stride_below_the_minimum_or_a_partial_tail() {
        let bytes = encode(memory_type::CONVENTIONAL, 0, 1);
        assert!(walk(&bytes, DESC_SIZE_MIN - 1).is_none());
        assert!(walk(&bytes, DESC_SIZE_MIN * 2).is_none());
        assert!(
            walk(&[], DESC_SIZE_MIN).is_some(),
            "an empty map is empty, not broken"
        );
    }

    #[test]
    fn a_system_table_without_a_map_is_reported_as_malformed() {
        let table = Some(0x8700_0000u64);
        assert!(matches!(
            from_props(table, None, None, None),
            Handoff::Malformed {
                system_table: Some(0x8700_0000)
            }
        ));
        assert!(matches!(from_props(None, None, None, None), Handoff::None));
    }

    #[test]
    fn a_map_smaller_than_one_descriptor_is_malformed() {
        let table = Some(0x8700_0000u64);
        let tiny = Some((1usize, 8usize));
        assert!(matches!(
            from_props(table, tiny, Some(40), Some(1)),
            Handoff::Malformed { .. }
        ));
        assert!(matches!(
            from_props(table, Some((0, 80)), Some(40), Some(1)),
            Handoff::Malformed { .. }
        ));
    }

    #[test]
    fn the_description_names_the_source_and_the_numbers() {
        let described = Handoff::Described {
            system_table: Some(0x8700_0000),
            summary: Summary {
                entries: 3,
                usable_entries: 2,
                usable_pages: 0x8000,
                runtime_pages: 4,
                desc_size: 40,
                desc_version: 1,
            },
        };
        let text = describe(&described);
        assert!(text.to_string().contains("handoff: uefi"));
        assert!(text.to_string().contains("0x87000000"));
        assert!(text.to_string().contains("128 MiB usable"));
        assert_eq!(describe(&Handoff::None).to_string(), "handoff: dtb");
        assert!(describe(&Handoff::Malformed { system_table: None })
            .to_string()
            .contains("unusable mmap"));
    }
}
