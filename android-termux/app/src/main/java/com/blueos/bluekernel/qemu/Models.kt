package com.blueos.bluekernel.qemu

import java.io.File

const val GUEST_RAM_MB = 1024
const val DISK_BYTES = 8L * 1024 * 1024 * 1024

enum class Machine(
    val eMachine: Int,
    val label: String,
    val qemuSystem: String,
    val termuxPackage: String,
    val defaultCores: Int,
) {
    RISCV64(243, "RISC-V 64", "qemu-system-riscv64", "qemu-system-riscv64-headless", 8),
    AARCH64(183, "AArch64", "qemu-system-aarch64", "qemu-system-aarch64-headless", 8);

    val archArg: String get() = if (this == RISCV64) "riscv64" else "aarch64"
}

data class ImageInfo(
    val machine: Machine,
    val kind: String,
    val entry: Long?,
)

object ImageInspector {
    /**
     * BlueKernel's `shell` is an ELF64. Also accept a raw arm64 Image because
     * some build variants produce that instead.
     */
    fun inspect(file: File): ImageInfo? {
        if (!file.isFile || file.length() < 64) return null
        return runCatching {
            java.io.RandomAccessFile(file, "r").use { raf ->
                val header = ByteArray(64)
                raf.readFully(header)
                if (header[0] == 0x7f.toByte() && header[1] == 'E'.code.toByte()
                    && header[2] == 'L'.code.toByte() && header[3] == 'F'.code.toByte()
                ) {
                    if (header[4] != 2.toByte()) return@use null
                    val eMachine = u16(header, 18)
                    val entry = u64(header, 24)
                    val machine = when (eMachine) {
                        Machine.RISCV64.eMachine -> Machine.RISCV64
                        Machine.AARCH64.eMachine -> Machine.AARCH64
                        else -> return@use null
                    }
                    ImageInfo(machine, "ELF64", entry)
                } else {
                    // arm64 raw Image has the ASCII "ARM\x64" magic at 0x38.
                    if (header.size >= 64 &&
                        header[0x38] == 'A'.code.toByte() &&
                        header[0x39] == 'R'.code.toByte() &&
                        header[0x3a] == 'M'.code.toByte() &&
                        header[0x3b] == 0x64.toByte()
                    ) {
                        ImageInfo(Machine.AARCH64, "arm64 Image", null)
                    } else {
                        null
                    }
                }
            }
        }.getOrNull()
    }

    private fun u16(b: ByteArray, off: Int): Int =
        (b[off].toInt() and 0xff) or ((b[off + 1].toInt() and 0xff) shl 8)

    private fun u64(b: ByteArray, off: Int): Long {
        var v = 0L
        for (i in 7 downTo 0) v = (v shl 8) or (b[off + i].toLong() and 0xff)
        return v
    }
}
