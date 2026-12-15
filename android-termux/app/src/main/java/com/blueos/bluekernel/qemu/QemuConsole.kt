package com.blueos.bluekernel.qemu

import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

/**
 * Connection to QEMU's TCP serial chardev. QEMU is started with
 * `-serial tcp:127.0.0.1:PORT,server,nowait`; it listens before a client
 * connects and keeps the guest UART alive while nobody is attached.
 */
class QemuConsole(
    private val port: Int,
    private val onText: (String) -> Unit,
    private val onState: (Boolean, String?) -> Unit,
) {
    private val closed = AtomicBoolean(false)
    @Volatile private var socket: Socket? = null
    @Volatile private var writer: java.io.OutputStream? = null

    fun connect() {
        thread(name = "qemu-console") {
            var lastError: String? = null
            val deadline = System.currentTimeMillis() + 180_000
            var connectedOnce = false

            while (!closed.get() && System.currentTimeMillis() < deadline) {
                try {
                    val s = Socket()
                    s.connect(InetSocketAddress("127.0.0.1", port), 1500)
                    s.tcpNoDelay = true
                    socket = s
                    writer = s.getOutputStream()
                    connectedOnce = true
                    onState(true, null)
                    readLoop(s)
                    if (!closed.get()) lastError = "QEMU 串口连接已断开"
                    break
                } catch (e: IOException) {
                    lastError = e.message
                    runCatching { socket?.close() }
                    socket = null
                    writer = null
                    if (!closed.get()) Thread.sleep(700)
                }
            }

            writer = null
            socket = null
            if (!closed.get()) {
                onState(false, if (connectedOnce) lastError else "等待 QEMU 串口监听超时，请确认 Termux 脚本仍在运行")
            }
        }
    }

    private fun readLoop(s: Socket) {
        val input = s.getInputStream()
        val buffer = ByteArray(8192)
        val pending = StringBuilder()
        while (!closed.get()) {
            val n = try {
                input.read(buffer)
            } catch (_: IOException) {
                break
            }
            if (n < 0) break
            if (n == 0) continue
            pending.append(String(buffer, 0, n, Charsets.UTF_8))
            // Flush in small batches so Compose does not recompose per packet.
            if (pending.length >= 512) {
                onText(pending.toString())
                pending.setLength(0)
            } else {
                onText(pending.toString())
                pending.setLength(0)
            }
        }
        if (pending.isNotEmpty()) onText(pending.toString())
    }

    fun send(line: String) {
        val out = writer ?: return
        runCatching {
            out.write((line + "\r").toByteArray(Charsets.UTF_8))
            out.flush()
        }
    }

    fun sendRaw(text: String) {
        val out = writer ?: return
        runCatching {
            out.write(text.toByteArray(Charsets.UTF_8))
            out.flush()
        }
    }

    fun close() {
        closed.set(true)
        runCatching { socket?.shutdownInput() }
        runCatching { socket?.shutdownOutput() }
        runCatching { socket?.close() }
        socket = null
        writer = null
    }
}

/**
 * Minimal HMP monitor client used for `quit`, `info status` and reset.
 * QEMU is started with `-monitor tcp:127.0.0.1:PORT,server,nowait`.
 */
class QemuMonitor(private val port: Int) {
    fun command(command: String, timeoutMs: Int = 2500): String {
        return runCatching {
            Socket().use { socket ->
                socket.connect(InetSocketAddress("127.0.0.1", port), timeoutMs)
                socket.soTimeout = timeoutMs
                val input = socket.getInputStream()
                val out = socket.getOutputStream()
                // Drain the banner/prompt without blocking for long.
                Thread.sleep(120)
                val banner = ByteArray(input.available().coerceAtLeast(0))
                if (banner.isNotEmpty()) input.read(banner)
                out.write((command + "\n").toByteArray())
                out.flush()
                Thread.sleep(180)
                val response = ByteArray(input.available().coerceAtLeast(0))
                if (response.isNotEmpty()) input.read(response)
                String(response, Charsets.UTF_8)
            }
        }.getOrElse { "监视器不可用: ${it.message}" }
    }

    fun quit() {
        command("quit")
    }
}
