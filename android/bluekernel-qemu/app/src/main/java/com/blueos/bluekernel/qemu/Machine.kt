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
 * Guest architecture of a BlueKernel image and the matching QEMU front-end.
 *
 * [cores] mirrors the board defconfig that produces the image
 * (`CONFIG_NUM_CORES`): qemu_virt64_aarch64 ships 8, qemu_riscv64 ships 32.
 * QEMU's `-smp` has to match, otherwise the secondary harts the kernel starts
 * through PSCI/SBI never come online.
 */
enum class Machine(
    val eMachine: Int,
    val label: String,
    val executableName: String,
    val libraryName: String,
    val cores: Int,
) {
    AARCH64(183, "AArch64", "qemu-system-aarch64", "libqemu-system-aarch64.so", 8),
    RISCV64(243, "RISC-V 64", "qemu-system-riscv64", "libqemu-system-riscv64.so", 32);

    /**
     * QEMU arguments for booting [image] with an attached raw block device.
     *
     * The argument list follows the board .gni files in the BlueKernel tree
     * (`build/boards/qemu_virt64_aarch64.gni`, `build/boards/qemu_riscv64.gni`)
     * with the serial console routed through stdio instead of a log file.
     */
    fun qemuArgs(image: File, disk: File, memoryMb: Int): List<String> = when (this) {
        AARCH64 -> listOf(
            "-M", "virt,virtualization=on,gic-version=3",
            "-cpu", "cortex-a53",
            "-smp", cores.toString(),
            "-m", memoryMb.toString(),
            "-display", "none",
            "-chardev", "stdio,id=con,mux=on",
            "-serial", "chardev:con",
            "-mon", "chardev=con,mode=readline",
            "-global", "virtio-mmio.force-legacy=false",
            "-device", "virtio-rng-device,bus=virtio-mmio-bus.1",
            "-drive", "file=${disk.absolutePath},if=none,format=raw,id=hd",
            "-device", "virtio-blk-device,bus=virtio-mmio-bus.3,drive=hd",
            "-kernel", image.absolutePath,
        )

        RISCV64 -> listOf(
            "-M", "virt",
            "-bios", "none",
            "-smp", cores.toString(),
            "-m", memoryMb.toString(),
            "-nographic",
            "-drive", "file=${disk.absolutePath},if=none,format=raw,id=hd",
            "-device", "virtio-blk-device,drive=hd",
            "-kernel", image.absolutePath,
        )
    }

    companion object {
        private const val EI_NIDENT = 16
        private const val ELFCLASS64 = 2
        private const val E_MACHINE_OFFSET = 18

        /** Sniffs the ELF header of [file] and maps `e_machine` to a [Machine]. */
        fun detect(file: File): Machine? {
            if (!file.isFile || file.length() < EI_NIDENT + 2) return null
            val header = ByteArray(EI_NIDENT + 2)
            val read = try {
                file.inputStream().use { input ->
                    var total = 0
                    while (total < header.size) {
                        val n = input.read(header, total, header.size - total)
                        if (n < 0) break
                        total += n
                    }
                    total
                }
            } catch (_: IOException) {
                return null
            }
            if (read < header.size) return null
            if (header[0] != 0x7F.toByte() ||
                header[1] != 'E'.code.toByte() ||
                header[2] != 'L'.code.toByte() ||
                header[3] != 'F'.code.toByte()
            ) {
                return null
            }
            if (header[4].toInt() != ELFCLASS64) return null
            val machine = (header[E_MACHINE_OFFSET].toInt() and 0xFF) or
                ((header[E_MACHINE_OFFSET + 1].toInt() and 0xFF) shl 8)
            return entries.firstOrNull { it.eMachine == machine }
        }
    }
}
