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

import android.app.Application
import android.net.Uri
import android.provider.OpenableColumns
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

data class UiState(
    val kernelName: String? = null,
    val machine: Machine? = null,
    val imageDetail: String? = null,
    val cores: Int = 8,
    val diskBytes: Long = 0L,
    val diskSeeded: Boolean = false,
    val qemuReady: Boolean = false,
    val busy: Boolean = false,
    val message: String? = null,
)

class HomeViewModel(application: Application) : AndroidViewModel(application) {

    private val _ui = MutableStateFlow(UiState())
    val ui: StateFlow<UiState> = _ui.asStateFlow()

    val engine: StateFlow<QemuState> = QemuEngine.state

    init {
        restoreSession()
    }

    private fun restoreSession() {
        val app = getApplication<Application>()
        val kernel = DiskStore.kernelFile(app)
        if (!kernel.isFile) return

        val info = ImageInspector.inspect(kernel)
        val machine = info?.machine
        val disk = DiskStore.diskFile(app)
        _ui.update {
            it.copy(
                kernelName = "kernel.elf",
                machine = machine,
                imageDetail = info?.let(::describe),
                cores = machine?.defaultCores ?: it.cores,
                diskBytes = if (disk.isFile) disk.length() else 0L,
                diskSeeded = DiskStore.isSeeded(app),
                qemuReady = machine != null && QemuBinary.resolve(app, machine) != null,
            )
        }
    }

    fun importKernel(uri: Uri) {
        val app = getApplication<Application>()
        _ui.update { it.copy(busy = true) }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val name = displayName(uri) ?: "kernel.elf"
                val kernel = app.contentResolver.openInputStream(uri)?.use { input ->
                    DiskStore.importKernel(app, input)
                } ?: throw IllegalStateException("无法读取所选文件")

                val info = ImageInspector.inspect(kernel)
                val machine = info?.machine
                DiskStore.ensureBlank(app)
                _ui.update {
                    it.copy(
                        kernelName = name,
                        machine = machine,
                        imageDetail = info?.let(::describe),
                        cores = machine?.defaultCores ?: it.cores,
                        diskBytes = DiskStore.DISK_BYTES,
                        qemuReady = machine != null && QemuBinary.resolve(app, machine) != null,
                        busy = false,
                        message = if (machine == null) {
                            "不是 AArch64 / RISC-V 64 的 ELF 或 arm64 Image"
                        } else {
                            null
                        },
                    )
                }
            } catch (t: Throwable) {
                _ui.update { it.copy(busy = false, message = t.message ?: "导入失败") }
            }
        }
    }

    /**
     * Seeds the 8 GiB disk with the FAT image the BlueKernel build emits
     * (`out/.../user_app_fat.img`). The AArch64 board mounts `/fat` as a
     * required filesystem, so booting its image against a blank disk fails.
     */
    fun importFatBase(uri: Uri) {
        val app = getApplication<Application>()
        _ui.update { it.copy(busy = true) }
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val staging = File(app.cacheDir, "fat-base.img")
                app.contentResolver.openInputStream(uri)?.use { input ->
                    staging.outputStream().use { output -> input.copyTo(output) }
                } ?: throw IllegalStateException("无法读取所选文件")

                DiskStore.seed(app, staging)
                staging.delete()
                _ui.update {
                    it.copy(
                        busy = false,
                        diskBytes = DiskStore.DISK_BYTES,
                        diskSeeded = true,
                        message = "已写入 FAT 基础镜像并扩展到 8 GiB",
                    )
                }
            } catch (t: Throwable) {
                _ui.update { it.copy(busy = false, message = t.message ?: "导入失败") }
            }
        }
    }

    fun start() {
        val app = getApplication<Application>()
        val kernel = DiskStore.kernelFile(app)
        if (!kernel.isFile) {
            _ui.update { it.copy(message = "请先选择内核镜像") }
            return
        }
        if (_ui.value.machine == null) {
            _ui.update { it.copy(message = "镜像架构无法识别") }
            return
        }
        viewModelScope.launch {
            val disk = withContext(Dispatchers.IO) { DiskStore.ensureBlank(app) }
            _ui.update { it.copy(diskBytes = DiskStore.DISK_BYTES) }
            QemuService.start(app, kernel.absolutePath, disk.absolutePath, _ui.value.cores)
        }
    }

    fun setCores(cores: Int) = _ui.update { it.copy(cores = cores) }

    fun stop() = QemuEngine.stop()

    fun send(line: String) {
        if (line.isNotBlank()) QemuEngine.send(line)
    }

    fun clearConsole() = QemuEngine.clearConsole()

    fun rebuildBlankDisk() {
        val app = getApplication<Application>()
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val disk = DiskStore.diskFile(app)
                disk.delete()
                DiskStore.clearSeedMarker(app)
                DiskStore.ensureBlank(app)
                _ui.update {
                    it.copy(
                        diskBytes = DiskStore.DISK_BYTES,
                        diskSeeded = false,
                        message = "已新建 8 GiB 空白磁盘",
                    )
                }
            } catch (t: Throwable) {
                _ui.update { it.copy(message = t.message ?: "重建磁盘失败") }
            }
        }
    }

    fun clearMessage() = _ui.update { it.copy(message = null) }

    private fun describe(info: ImageInfo): String {
        val entry = info.entry?.let { " · entry 0x" + it.toString(16) }.orEmpty()
        return "${info.kind} · ${info.machine.label}$entry"
    }

    private suspend fun displayName(uri: Uri): String? = withContext(Dispatchers.IO) {
        getApplication<Application>().contentResolver
            .query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { cursor ->
                if (cursor.moveToFirst()) cursor.getString(0) else null
            }
    }
}
