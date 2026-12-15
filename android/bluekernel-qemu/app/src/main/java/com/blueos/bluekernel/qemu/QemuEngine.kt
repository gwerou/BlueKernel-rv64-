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
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.withContext

/** Guest RAM handed to QEMU. BlueKernel maps the low 128 MiB today. */
const val GUEST_MEMORY_MB: Int = 1024

data class QemuState(
    val running: Boolean = false,
    val machine: Machine? = null,
    val exitCode: Int? = null,
    val error: String? = null,
    val console: String = "",
)

/**
 * Single process-wide owner of the QEMU child process.
 *
 * The console is QEMU's stdio: `-nographic` (RV64) or `-chardev stdio` (AArch64)
 * multiplexes the guest UART onto the child's stdin/stdout, so the terminal view
 * is just the byte stream read here. Output is coalesced before publishing to
 * keep Compose from recomposing once per 4 KiB chunk.
 */
object QemuEngine {

    private const val MAX_CONSOLE_CHARS = 256 * 1024
    private const val FLUSH_INTERVAL_MS = 60L

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    private val _state = MutableStateFlow(QemuState())
    val state: StateFlow<QemuState> = _state.asStateFlow()

    private val console = StringBuilder()
    private val consoleLock = Any()
    private var consoleDirty = false

    private var process: Process? = null

    init {
        scope.launch {
            while (isActive) {
                delay(FLUSH_INTERVAL_MS)
                val snapshot = synchronized(consoleLock) {
                    if (!consoleDirty) return@synchronized null
                    consoleDirty = false
                    console.toString()
                }
                if (snapshot != null) {
                    _state.update { it.copy(console = snapshot) }
                }
            }
        }
    }

    fun start(context: Context, imagePath: String, diskPath: String, cores: Int) {
        if (_state.value.running) return
        clearConsole()
        _state.update { it.copy(error = null, exitCode = null) }

        val app = context.applicationContext
        scope.launch {
            try {
                val image = File(imagePath)
                val info = ImageInspector.inspect(image)
                    ?: throw IllegalStateException("无法识别镜像格式，需要一个 AArch64 / RISC-V 64 的 ELF（或 arm64 Image）")
                val machine = info.machine
                val binary = QemuBinary.resolve(app, machine)
                    ?: throw IllegalStateException(
                        "缺少 ${machine.executableName}：请先用 tools/build-qemu-android.sh 生成并打包到 jniLibs"
                    )
                val disk = File(diskPath)

                val command = buildList {
                    add(binary.absolutePath)
                    addAll(machine.qemuArgs(image, disk, GUEST_MEMORY_MB, cores))
                }

                val child = ProcessBuilder(command)
                    .directory(app.filesDir)
                    .redirectErrorStream(true)
                    .apply {
                        environment()["HOME"] = app.filesDir.absolutePath
                        environment()["TMPDIR"] = app.cacheDir.absolutePath
                        environment()["LD_LIBRARY_PATH"] = app.applicationInfo.nativeLibraryDir
                    }
                    .start()

                process = child
                _state.update { it.copy(running = true, machine = machine) }
                readConsole(child)
                val exit = withContext(Dispatchers.IO) {
                    child.waitFor()
                }
                process = null
                _state.update { it.copy(running = false, exitCode = exit) }
            } catch (t: Throwable) {
                process = null
                _state.update {
                    it.copy(running = false, error = t.message ?: t.toString())
                }
            }
        }
    }

    fun stop() {
        val child = process ?: return
        process = null
        child.destroy()
        scope.launch(Dispatchers.IO) {
            if (!child.waitFor(1, TimeUnit.SECONDS)) {
                child.destroyForcibly()
            }
        }
        _state.update { it.copy(running = false) }
    }

    /** Writes one line to the guest UART. */
    fun send(line: String) {
        val child = process ?: return
        try {
            child.outputStream.write((line + "\r").toByteArray(Charsets.UTF_8))
            child.outputStream.flush()
        } catch (_: java.io.IOException) {
            // The guest closed the pipe; the exit monitor reports the failure.
        }
    }

    fun clearConsole() {
        synchronized(consoleLock) {
            console.setLength(0)
            consoleDirty = false
        }
        _state.update { it.copy(console = "") }
    }

    private fun readConsole(child: Process) {
        Thread({
            val buffer = ByteArray(4096)
            try {
                child.inputStream.use { input ->
                    while (true) {
                        val read = input.read(buffer)
                        if (read < 0) break
                        appendConsole(String(buffer, 0, read, Charsets.UTF_8))
                    }
                }
            } catch (_: java.io.IOException) {
                // Process teardown closes the stream.
            }
        }, "qemu-console").apply {
            isDaemon = true
            start()
        }
    }

    private fun appendConsole(text: String) {
        synchronized(consoleLock) {
            console.append(text)
            if (console.length > MAX_CONSOLE_CHARS) {
                console.delete(0, console.length - MAX_CONSOLE_CHARS)
            }
            consoleDirty = true
        }
    }
}
