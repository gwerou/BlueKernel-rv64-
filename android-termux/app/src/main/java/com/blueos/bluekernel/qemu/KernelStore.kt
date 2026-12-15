package com.blueos.bluekernel.qemu

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

object KernelStore {
    fun kernel(context: Context): File = File(context.filesDir, "kernel.elf")
    fun fatBase(context: Context): File = File(context.filesDir, "fat-base.img")
    fun hasFatBase(context: Context): Boolean = fatBase(context).length() > 0

    suspend fun importKernel(context: Context, uri: Uri): String = withContext(Dispatchers.IO) {
        val target = kernel(context)
        context.contentResolver.openInputStream(uri)?.use { input ->
            target.outputStream().use { output -> input.copyTo(output) }
        } ?: error("无法读取所选内核文件")
        displayName(context, uri) ?: target.name
    }

    suspend fun importFat(context: Context, uri: Uri): String = withContext(Dispatchers.IO) {
        val target = fatBase(context)
        context.contentResolver.openInputStream(uri)?.use { input ->
            target.outputStream().use { output -> input.copyTo(output) }
        } ?: error("无法读取 FAT 镜像")
        displayName(context, uri) ?: target.name
    }

    private fun displayName(context: Context, uri: Uri): String? {
        return runCatching {
            context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { c -> if (c.moveToFirst()) c.getString(0) else null }
        }.getOrNull()
    }
}
