/*
 * Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *       http://www.apache.org/licenses/LICENSE-2.0
 */

package com.blueos.bluekernel.qemu

import android.content.Context
import java.io.File
import java.io.IOException
import java.net.Socket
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

enum class Backend { EMBEDDED, TERMUX_BRIDGE }

data class QemuState(
    val running: Boolean = false,
    val backend: Backend? = null,
    val machine: Machine? = null,
    val exitCode: Int? = null,
    val error: String? = null,
    val console: String = "",
)

/**
 * Single process-wide owner of the QEMU "backend" — either a locally forked
 * native binary (future) or a TCP socket into a Termux-hosted QEMU.
 *
 * In both cases the object owns a single bidirectional byte stream that we
 * treat as the guest UART; write side is exposed via [send]. Input is read by
 * a daemon thread and flushed to the state flow every [FLUSH_INTERVAL_MS].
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

    private var embeddedProcess: Process? = null
    private var termuxBridge: TermuxBridge? = null
    private var socketThread: Thread? = null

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

    /**
     * Launch strategy:
     *  1. If Termux bridge is ready (Termux + QEMU on-device), pick the bridge.
     *     This path does NOT fork QEMU from us — Termux owns the child and we
     *     just open a TCP client socket into its `-serial tcp:...server`.
     *  2. Otherwise fall back to the embedded native binary bundled in the APK
     *     (cross-built QEMU living in nativeLibraryDir). This path currently
     *     produces a friendly error because we haven't finished the cross
     *     build, but the code path is exercised once the binary ships.
     */
    fun start(context: Context, imagePath: String, diskPath: String, cores: Int, preferTermux: Boolean = true) {
        if (_state.value.running) return
        clearConsole()
        _state.update { it.copy(error = null, exitCode = null) }

        val app = context.applicationContext

        scope.launch {
            try {
                val image = File(imagePath)
                val info = ImageInspector.inspect(image)
                    ?: throw IllegalStateException("无法识别镜像格式，需要 AArch64 / RISC-V 64 的 ELF（或 arm64 Image）")
                val machine = info.machine

                val chooseTermux = preferTermux && TermuxDiscovery.isReady(app, machine)

                if (chooseTermux) {
                    _state.update { it.copy(running = true, backend = Backend.TERMUX_BRIDGE, machine = machine) }
                    runTermuxBridge(machine)
                } else {
                    val binary = QemuBinary.resolve(app, machine)
                        ?: throw IllegalStateException(
                            buildString {
                                append("缺少 ${machine.executableName}。")
                                append("\n\n两种启动方式：")
                                append("\n · Termux 方式（推荐）：")
                                append("\n   1. 安装 Termux 并 `pkg install qemu-system-")
                                append(machine.executableName.removePrefix("qemu-system-"))
                                append("-headless`")
                                append("\n   2. 点击下方「复制 Termux 启动命令」按钮，在 Termux 里执行")
                                append("\n   3. 再点本页「启动」")
                                append("\n\n · APK 内嵌方式：")
                                append("\n   需要 tools/build-qemu-android.sh 成功后把")
                                append("lib${machine.executableName}.so 打包进 jniLibs。")
                            }
                        )
                    val disk = File(diskPath)
                    _state.update { it.copy(running = true, backend = Backend.EMBEDDED, machine = machine) }
                    runEmbeddedBinary(app, machine, binary, image, disk, cores)
                }
            } catch (t: Throwable) {
                embeddedProcess = null
                termuxBridge = null
                _state.update { it.copy(running = false, error = t.message ?: t.toString()) }
            }
        }
    }

    /**
     * Returns the full Termux shell command that the user must run on-device
     * before pressing "start". Used by the UI to render a copy-paste block.
     *
     * This is intentionally emitted by the engine rather than hardcoded in the
     * view model so the argument list stays in sync with [Machine.qemuArgsTermuxBridge].
     */
    fun termuxCommand(
        machine: Machine,
        kernelPath: String,
        diskPath: String,
        cores: Int,
    ): String {
        val qemuBinary = TermuxDiscovery.qemuBinaryPath(machine)
            ?: return "# Termux 中尚未安装 ${machine.executableName}，先执行：\n# pkg install qemu-system-${machine.executableName.removePrefix("qemu-system-")}-headless"
        return TermuxDiscovery.buildTermuxCommand(
            machine = machine,
            kernelPath = kernelPath,
            diskPath = diskPath,
            memoryMb = GUEST_MEMORY_MB,
            cores = cores,
            port = TermuxDiscovery.SERIAL_PORT,
            qemuBinary = qemuBinary,
        )
    }

    fun stop() {
        val proc = embeddedProcess
        if (proc != null) {
            embeddedProcess = null
            proc.destroy()
            scope.launch(Dispatchers.IO) {
                if (!proc.waitFor(1, TimeUnit.SECONDS)) proc.destroyForcibly()
            }
        }

        termuxBridge?.close()
        termuxBridge = null

        val t = socketThread
        socketThread = null
        t?.interrupt()

        _state.update { it.copy(running = false) }
    }

    /**
     * Writes one line to the guest UART. Both backends funnel through here so
     * the Compose InputRow has a single [send] call.
     */
    fun send(line: String) {
        val text = line + "\r"
        // Termux bridge → Socket output stream
        val bridge = termuxBridge
        if (bridge != null) {
            val s = bridge.socket() ?: return
            try {
                s.outputStream.write(text.toByteArray(Charsets.UTF_8))
                s.outputStream.flush()
            } catch (_: IOException) {
                // Termux QEMU closed; the socket reader thread will surface it.
            }
            return
        }
        // Embedded process → child output stream
        val child = embeddedProcess ?: return
        try {
            child.outputStream.write(text.toByteArray(Charsets.UTF_8))
            child.outputStream.flush()
        } catch (_: IOException) {
            // Process teardown closes the pipe.
        }
    }

    fun clearConsole() {
        synchronized(consoleLock) {
            console.setLength(0)
            consoleDirty = false
        }
        _state.update { it.copy(console = "") }
    }

    // ------ Embedded binary backend ------------------------------------------

    private suspend fun runEmbeddedBinary(
        app: Context,
        machine: Machine,
        binary: File,
        image: File,
        disk: File,
        cores: Int,
    ) = withContext(Dispatchers.IO) {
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

        embeddedProcess = child
        readProcessConsole(child)
        val exit = child.waitFor()
        embeddedProcess = null
        _state.update { it.copy(running = false, exitCode = exit) }
    }

    // ------ Termux bridge backend --------------------------------------------

    /**
     * Connect our TCP client to the Termux-hosted QEMU serial server and stream
     * its byte content into the console. Returns when the socket drops
     * (Termux closed QEMU or network path broke).
     */
    private suspend fun runTermuxBridge(machine: Machine) {
        val bridge = TermuxBridge()
        termuxBridge = bridge
        try {
            val socket = bridge.connect()
            val thread = Thread({ readSocketConsole(socket) }, "qemu-termux-bridge")
            socketThread = thread
            thread.isDaemon = true
            thread.start()

            // Wait until the reader thread exits (either by socket close or by
            // explicit interrupt from [stop]).
            withContext(Dispatchers.IO) { thread.join() }
        } finally {
            bridge.close()
            termuxBridge = null
            socketThread = null
            // Termux started QEMU in its own process; we cannot SIGTERM it from
            // here. Tell the user via the error message if the disconnect looked
            // abnormal (QEMU exited vs. we were interrupted).
            _state.update { it.copy(running = false, exitCode = null) }
        }
    }

    // ------ Console reader threads --------------------------------------------

    private fun readProcessConsole(child: Process) {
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
            } catch (_: IOException) {
                // Process teardown closes the pipe.
            }
        }, "qemu-console").apply {
            isDaemon = true
            start()
        }
    }

    private fun readSocketConsole(socket: Socket) {
        val buffer = ByteArray(4096)
        try {
            socket.inputStream.use { input ->
                while (!Thread.interrupted()) {
                    val read = input.read(buffer)
                    if (read < 0) break
                    appendConsole(String(buffer, 0, read, Charsets.UTF_8))
                }
            }
        } catch (io: IOException) {
            // Termux-side QEMU closed the TCP stream.
        } catch (_: InterruptedException) {
            // [stop] interrupted us; expected.
        }
    }

    // ------ Console buffer ----------------------------------------------------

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
