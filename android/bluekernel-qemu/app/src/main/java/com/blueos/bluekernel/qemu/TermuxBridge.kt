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

import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Socket client that connects to a Termux-hosted QEMU serial bridge.
 *
 * Termux starts QEMU with `-serial tcp:0.0.0.0:PORT,server,nowait` and listens
 * on that port for clients. We open a plain TCP socket to 127.0.0.1:PORT and
 * treat the byte stream as the guest UART — same contract as the embedded
 * binary's stdio pipe but over localhost.
 */
class TermuxBridge(
    private val host: String = "127.0.0.1",
    private val port: Int = TermuxDiscovery.SERIAL_PORT,
    private val connectTimeoutMs: Int = 30_000,
) {
    private var socket: Socket? = null

    /**
     * Blocking connect with linear backoff up to [connectTimeoutMs]. QEMU's
     * `-serial tcp:...server,nowait` listens immediately after process start,
     * but the guest boot has a brief gap before any bytes flow. We retry to
     * cover the case where Termux hasn't even launched QEMU yet.
     */
    suspend fun connect(): Socket = withContext(Dispatchers.IO) {
        val deadline = System.currentTimeMillis() + connectTimeoutMs
        var lastErr: Throwable? = null
        while (System.currentTimeMillis() < deadline) {
            try {
                val s = Socket()
                s.connect(InetSocketAddress(host, port), 2_000)
                socket = s
                return@withContext s
            } catch (io: IOException) {
                lastErr = io
                runCatching { socket?.close() }
                Thread.sleep(400)
            }
        }
        throw lastErr ?: IOException("连接 ${host}:${port} 失败（超时）。请先在 Termux 中执行启动命令。")
    }

    fun close() {
        runCatching { socket?.shutdownInput() }
        runCatching { socket?.shutdownOutput() }
        runCatching { socket?.close() }
        socket = null
    }

    /**
     * Returns the raw socket. [QemuEngine] owns the read/write loop so we only
     * hand out the handle — this avoids duplicating threading code between the
     * two backends.
     */
    fun socket(): Socket? = socket
}
