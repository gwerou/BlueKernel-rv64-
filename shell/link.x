/*
 * Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *       http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

/* Fixed-address layout for the standalone shell image.
 *
 * The shell is an `ET_EXEC` image like `boot_exec_app`, not a static PIE: the
 * loader maps its two `PT_LOAD` segments at their link-time addresses and has
 * no relocation pass to run. `execve` then only has to swap the address space
 * and `mret` into the entry, which is the path the loader payloads already
 * prove on this board.
 *
 * The window starts at 1 GiB, above the user stack (top of the 256 GiB user
 * range is far away) and below anything the kernel maps. 64 MiB is generous
 * for a `std`-linked debug build; the loader only faults in the pages the
 * image actually uses.
 */

ENTRY(_start)

MEMORY
{
  RAM (rwx) : ORIGIN = 0x40000000, LENGTH = 0x4000000
}

PHDRS
{
  text PT_LOAD FLAGS(5);
  data PT_LOAD FLAGS(6);
}

SECTIONS
{
  .text : ALIGN(4)
  {
    KEEP(*(.text._start))
    *(.text .text.*)
    *(.rodata .rodata.*)
  } > RAM :text

  /* The RX text PT_LOAD and the RW data PT_LOAD must not share a 4K page:
     permissions apply per page, and a page covered by both segments cannot be
     writable and executable at once (the kernel rejects W|X), so an unaligned
     .data would let the RW segment's narrowing clobber X on the entry page. */
  .data : ALIGN(4096)
  {
    *(.sdata .sdata.*)
    *(.data .data.*)
  } > RAM :data

  /* Keep the RW PT_LOAD's first page off the RX text page even when `.data`
     is empty: lld may drop a zero-size `.data`, and an ALIGN(4) `.bss` would
     then begin inside the last text page. The loader protects segments in
     order, so the RW segment would clear X on the entry page and the first
     instruction fetch would fault. Aligning `.bss` itself to a page prevents
     that for images with only BSS (e.g. `/bin/abi-demo`). */
  .bss (NOLOAD) : ALIGN(4096)
  {
    *(.sbss .sbss.*)
    *(.bss .bss.*)
    *(COMMON)
  } > RAM :data

  /DISCARD/ :
  {
    *(.eh_frame*)
    *(.comment*)
  }

  ASSERT(SIZEOF(.text) > 0, "shell image has no text")
  ASSERT(. <= ORIGIN(RAM) + LENGTH(RAM), "shell image exceeds its window")
}
