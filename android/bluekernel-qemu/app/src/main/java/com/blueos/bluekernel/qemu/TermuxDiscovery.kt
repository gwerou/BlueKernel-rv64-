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
import android.content.pm.PackageManager
import java.io.File

/**
 * Detects Termux and the Termux-installed QEMU binaries so we can bridge into
 * them instead of cross-compiling QEMU ourselves.
 *
 * Termux ships pre-built QEMU packages (qemu-system-*-headless) that link
 * against Termux's glibc. Our app runs on bionic and cannot exec() a glibc
 * binary, so we cannot fork Termux's QEMU directly. Instead Termux starts
 * QEMU with `-serial tcp:0.0.0.0:PORT,server` and we connect to that port.
 */
object TermuxDiscovery {

    const val TERMUX_PACKAGE = "com.termux"

    /** Default serial port QEMU listens on when started via Termux bridge. */
    const val SERIAL_PORT = 12345

    /** Termux's prefix — where all binaries live. */
    private const val PREFIX = "/data/data/$TERMUX_PACKAGE/files/usr"

    private fun prefix() = File(PREFIX)

    fun isTermuxInstalled(context: Context): Boolean {
        return try {
            context.packageManager.getPackageInfo(TERMUX_PACKAGE, 0)
            true
        } catch (_: PackageManager.NameNotFoundException) {
            false
        }
    }

    /** Path of the qemu-system-riscv64 binary inside Termux, if present. */
    fun qemuBinaryPath(machine: Machine): File? {
        val bin = File(prefix(), "bin/${machine.executableName}")
        return if (bin.isFile) bin else null
    }

    fun hasQemuForMachine(machine: Machine): Boolean = qemuBinaryPath(machine) != null

    /**
     * True if Termux is installed AND has QEMU for every known machine. We
     * treat this as "Termux bridge is usable" — the App can connect to a
     * Termux-started QEMU via TCP.
     */
    fun isReady(context: Context, machine: Machine): Boolean {
        return isTermuxInstalled(context) && hasQemuForMachine(machine)
    }

    /**
     * A human-readable label describing the bridge state, used by the UI.
     */
    fun describe(context: Context, machine: Machine): String = when {
        !isTermuxInstalled(context) -> "未安装 Termux"
        else -> when (qemuBinaryPath(machine)) {
            null -> "Termux 已安装，但缺少 ${machine.executableName}"
            else -> "Termux QEMU 就绪（${machine.executableName}）"
        }
    }

    /**
     * Build the full Termux shell command that boots [kernelPath] on [machine]
     * against our disk image, listening on [port]. The user copies this into
     * Termux and runs it; our App then connects to 127.0.0.1:[port].
     *
     * The serial is piped through `-serial tcp:0.0.0.0:PORT,server,nowait` —
     * QEMU keeps listening even before a client connects, so Termux can boot
     * immediately and we connect later. stdio on the Termux side shows
     * QEMU's boot logs; actual guest I/O goes over the TCP socket.
     */
    fun buildTermuxCommand(
        machine: Machine,
        kernelPath: String,
        diskPath: String,
        memoryMb: Int,
        cores: Int,
        port: Int = SERIAL_PORT,
        qemuBinary: File,
    ): String {
        val args = machine.qemuArgsTermuxBridge(kernelPath, diskPath, memoryMb, cores, port)
        return listOf(qemuBinary.absolutePath, *args.toTypedArray())
            .joinToString(" ") { it.shellQuote() }
    }

    private fun String.shellQuote(): String {
        // Best-effort POSIX shell quoting for filenames / paths from the UI.
        // Our own paths never contain spaces, but guard defensively.
        val special = " \t\n\"'\\$*?[];|&<>(){}#`"
        return if (this.any { it in special }) "'" + replace("'", "'\\''") + "'" else this
    }
}
