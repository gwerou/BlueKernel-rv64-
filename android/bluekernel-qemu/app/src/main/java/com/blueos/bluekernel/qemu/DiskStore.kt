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

import android.content.Context
import java.io.File
import java.io.IOException

/**
 * Owns the guest block device backing file.
 *
 * The disk is a sparse 8 GiB raw image inside the app's private storage:
 * `RandomAccessFile.setLength` only reserves the size on ext4/f2fs. BlueKernel's
 * AArch64 board mounts `/fat` as a required filesystem, so a blank image is not
 * enough — [seed] clones the FAT image produced by the BlueKernel build
 * (`out/.../user_app_fat.img`) and then pads the file to 8 GiB. rust-fatfs only
 * reads the BPB geometry, so the padded tail is simply unused.
 */
object DiskStore {

    const val DISK_BYTES: Long = 8L * 1024L * 1024L * 1024L

    private const val IMAGE_DIR = "images"
    private const val DISK_DIR = "disks"
    private const val DISK_NAME = "bluekernel-disk.img"
    private const val KERNEL_NAME = "bluekernel-kernel.elf"
    private const val SEED_MARKER = ".seeded"

    fun kernelFile(context: Context): File =
        File(context.filesDir, "$IMAGE_DIR/$KERNEL_NAME")

    fun diskFile(context: Context): File =
        File(context.filesDir, "$DISK_DIR/$DISK_NAME")

    fun isSeeded(context: Context): Boolean =
        File(context.filesDir, "$DISK_DIR/$SEED_MARKER").isFile

    fun clearSeedMarker(context: Context) {
        File(context.filesDir, "$DISK_DIR/$SEED_MARKER").delete()
    }

    /** Creates a blank sparse 8 GiB disk when none exists. */
    @Throws(IOException::class)
    fun ensureBlank(context: Context): File {
        val disk = diskFile(context)
        disk.parentFile?.mkdirs()
        if (!disk.isFile || disk.length() < DISK_BYTES) {
            disk.parentFile?.mkdirs()
            java.io.RandomAccessFile(disk, "rw").use { it.setLength(DISK_BYTES) }
        }
        return disk
    }

    /** Clones [source] (the build's FAT image) to the head of a fresh 8 GiB disk. */
    @Throws(IOException::class)
    fun seed(context: Context, source: File): File {
        val disk = diskFile(context)
        disk.parentFile?.mkdirs()
        java.io.RandomAccessFile(disk, "rw").use { out ->
            out.setLength(0)
            source.inputStream().use { input ->
                val buffer = ByteArray(1 shl 20)
                while (true) {
                    val read = input.read(buffer)
                    if (read < 0) break
                    out.write(buffer, 0, read)
                }
            }
            out.setLength(DISK_BYTES)
        }
        File(context.filesDir, "$DISK_DIR/$SEED_MARKER").writeText("fat")
        return disk
    }

    /** Copies an imported kernel image out of a SAF URI into app storage. */
    @Throws(IOException::class)
    fun importKernel(context: Context, source: java.io.InputStream): File {
        val kernel = kernelFile(context)
        kernel.parentFile?.mkdirs()
        kernel.outputStream().use { output -> source.copyTo(output) }
        return kernel
    }
}
