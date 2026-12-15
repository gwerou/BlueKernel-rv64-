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

/**
 * Guest architecture of a BlueKernel image and the matching QEMU front-end.
 *
 * [defaultCores] is the vCPU count the board is normally built for. It is only
 * a default: BlueKernel sizes its per-core tables with `CONFIG_NUM_CORES` and
 * tolerates fewer online harts (CI boots a 32-core RV64 kernel with `-smp 4`),
 * so the value can be lowered in the UI.
 */
enum class Machine(
    val eMachine: Int,
    val label: String,
    val executableName: String,
    val libraryName: String,
    val defaultCores: Int,
) {
    AARCH64(183, "AArch64", "qemu-system-aarch64", "libqemu-system-aarch64.so", 8),
    RISCV64(243, "RISC-V 64", "qemu-system-riscv64", "libqemu-system-riscv64.so", 8);

    /**
     * QEMU arguments for booting [image] with an attached raw block device.
     *
     * The argument list follows the board .gni files in the BlueKernel tree
     * (`build/boards/qemu_virt64_aarch64.gni`, `build/boards/qemu_riscv64.gni`)
     * with the serial console routed through stdio instead of a log file.
     */
    fun qemuArgs(image: File, disk: File, memoryMb: Int, cores: Int): List<String> = when (this) {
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

        // RV64 boots the kernel straight out of `-bios none` + `-kernel`; there
        // is no FAT mount on this board, so the block device is optional and a
        // blank 8 GiB image is enough.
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

    /**
     * Like [qemuArgs] but routes the guest serial over a TCP server socket.
     * Termux runs this command (because Termux's glibc QEMU cannot be exec'd
     * from our bionic process); our App connects to 127.0.0.1:[port] as a
     * socket client and treats the stream as the UART.
     *
     * `-serial tcp:0.0.0.0:PORT,server,nowait` keeps QEMU listening even
     * before our App connects, so Termux boots immediately and the App can
     * join later. `nowait` also avoids a brief hang during early boot when
     * the guest is producing output before any client is attached.
     */
    fun qemuArgsTermuxBridge(image: String, disk: String, memoryMb: Int, cores: Int, port: Int): List<String> = when (this) {
        AARCH64 -> listOf(
            "-M", "virt,virtualization=on,gic-version=3",
            "-cpu", "cortex-a53",
            "-smp", cores.toString(),
            "-m", memoryMb.toString(),
            "-display", "none",
            "-chardev", "stdio,id=con,mux=on",
            "-serial", "chardev:con",
            "-serial", "tcp:0.0.0.0:${port},server,nowait",
            "-mon", "chardev=con,mode=readline",
            "-global", "virtio-mmio.force-legacy=false",
            "-device", "virtio-rng-device,bus=virtio-mmio-bus.1",
            "-drive", "file=${disk},if=none,format=raw,id=hd",
            "-device", "virtio-blk-device,bus=virtio-mmio-bus.3,drive=hd",
            "-kernel", image,
        )

        RISCV64 -> listOf(
            "-M", "virt",
            "-bios", "none",
            "-smp", cores.toString(),
            "-m", memoryMb.toString(),
            "-display", "none",
            "-monitor", "none",
            "-serial", "tcp:0.0.0.0:${port},server,nowait",
            "-drive", "file=${disk},if=none,format=raw,id=hd",
            "-device", "virtio-blk-device,drive=hd",
            "-kernel", image,
        )
    }
}
