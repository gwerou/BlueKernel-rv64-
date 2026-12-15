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

package com.blueos.bluekernel.qemu

import java.io.File
import java.io.IOException

/**
 * What the app needs to know about a BlueKernel boot artifact.
 *
 * @property kind "ELF64" for linked executables, "arm64 Image" for the raw
 *   kernel Image that QEMU's `-kernel` also accepts.
 * @property entry ELF `e_entry`, or null for a raw Image (QEMU computes the
 *   load address from the header's `text_offset`).
 */
data class ImageInfo(
    val machine: Machine,
    val kind: String,
    val entry: Long?,
)

/**
 * Sniffs the boot artifact picked by the user.
 *
 * Both `out/.../bin/shell` (the kernel with an application linked in) and
 * `out/.../bin/kernel_image` are ELF64. An AArch64 raw `Image` is recognised by
 * the `ARM\x64` magic at offset 0x38 of its header. RISC-V has no equivalent
 * header, so its artifacts have to be ELF.
 */
object ImageInspector {

    private const val HEADER_BYTES = 0x40
    private const val ELFCLASS64 = 2
    private const val E_MACHINE_OFFSET = 18
    private const val E_ENTRY_OFFSET = 24
    private const val ARM64_MAGIC_OFFSET = 0x38
    private const val ARM64_MAGIC = 0x644d5241 // "ARM\x64"

    fun inspect(file: File): ImageInfo? {
        if (!file.isFile) return null
        val header = readHeader(file) ?: return null

        if (isElf64(header)) {
            val machine = machineOf(header) ?: return null
            return ImageInfo(machine, "ELF64", readU64(header, E_ENTRY_OFFSET))
        }

        if (readU32(header, ARM64_MAGIC_OFFSET) == ARM64_MAGIC) {
            return ImageInfo(Machine.AARCH64, "arm64 Image", null)
        }
        return null
    }

    private fun readHeader(file: File): ByteArray? {
        if (file.length() < HEADER_BYTES) return null
        val header = ByteArray(HEADER_BYTES)
        return try {
            file.inputStream().use { input ->
                var total = 0
                while (total < header.size) {
                    val read = input.read(header, total, header.size - total)
                    if (read < 0) break
                    total += read
                }
                if (total < header.size) null else header
            }
        } catch (_: IOException) {
            null
        }
    }

    private fun isElf64(header: ByteArray): Boolean =
        header[0] == 0x7F.toByte() &&
            header[1] == 'E'.code.toByte() &&
            header[2] == 'L'.code.toByte() &&
            header[3] == 'F'.code.toByte() &&
            header[4].toInt() == ELFCLASS64

    private fun machineOf(header: ByteArray): Machine? {
        val eMachine = readU16(header, E_MACHINE_OFFSET)
        return Machine.entries.firstOrNull { it.eMachine == eMachine }
    }

    private fun readU16(bytes: ByteArray, offset: Int): Int =
        (bytes[offset].toInt() and 0xFF) or ((bytes[offset + 1].toInt() and 0xFF) shl 8)

    private fun readU32(bytes: ByteArray, offset: Int): Int =
        (bytes[offset].toInt() and 0xFF) or
            ((bytes[offset + 1].toInt() and 0xFF) shl 8) or
            ((bytes[offset + 2].toInt() and 0xFF) shl 16) or
            ((bytes[offset + 3].toInt() and 0xFF) shl 24)

    private fun readU64(bytes: ByteArray, offset: Int): Long {
        var value = 0L
        for (i in 7 downTo 0) {
            value = (value shl 8) or (bytes[offset + i].toLong() and 0xFF)
        }
        return value
    }
}
