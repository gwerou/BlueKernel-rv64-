package com.blueos.bluekernel.qemu

import java.io.BufferedInputStream
import java.io.File
import java.io.IOException
import java.io.OutputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.security.SecureRandom
import kotlin.concurrent.thread

/**
 * Tiny loopback HTTP server used to hand the kernel (and optional FAT image)
 * to Termux without requesting shared-storage access.
 *
 * Termux and this app share the same network namespace, so 127.0.0.1 works in
 * both. A random token prefix keeps other apps from fetching the kernel.
 */
class FileServer(
    private val files: Map<String, File>,
) {
    private val token: String = SecureRandom().let { r ->
        ByteArray(12).also(r::nextBytes).joinToString("") { "%02x".format(it) }
    }
    private val server: ServerSocket = ServerSocket(0, 8, InetAddress.getByName("127.0.0.1"))

    val port: Int get() = server.localPort
    val baseUrl: String get() = "http://127.0.0.1:$port/$token"

    @Volatile
    private var running = true

    init {
        thread(name = "bk-file-server", isDaemon = true) { acceptLoop() }
    }

    fun url(name: String): String = "$baseUrl/$name"

    fun close() {
        running = false
        runCatching { server.close() }
    }

    private fun acceptLoop() {
        while (running) {
            val socket = try {
                server.accept()
            } catch (_: IOException) {
                break
            }
            thread(name = "bk-http-client", isDaemon = true) {
                try {
                    handle(socket)
                } catch (_: IOException) {
                    // client went away mid-transfer
                } finally {
                    runCatching { socket.close() }
                }
            }
        }
    }

    private fun handle(socket: Socket) {
        socket.soTimeout = 10_000
        val input = BufferedInputStream(socket.getInputStream())
        val request = readLine(input) ?: return
        val headers = generateSequence { readLine(input) }.takeWhile { it.isNotEmpty() }.toList()
        if (!request.startsWith("GET ") && !request.startsWith("HEAD ")) {
            writeText(socket.getOutputStream(), 405, "Method Not Allowed")
            return
        }
        val parts = request.split(' ')
        if (parts.size < 2) {
            writeText(socket.getOutputStream(), 400, "Bad Request")
            return
        }
        val path = parts[1].substringBefore('?').trimStart('/')
        val prefix = "$token/"
        if (!path.startsWith(prefix)) {
            writeText(socket.getOutputStream(), 404, "Not Found")
            return
        }
        val name = path.removePrefix(prefix)
        val file = files[name]
        if (file == null || !file.isFile) {
            writeText(socket.getOutputStream(), 404, "Not Found: $name")
            return
        }

        val out = socket.getOutputStream()
        val head = parts[0] == "HEAD"
        out.write(
            ("HTTP/1.1 200 OK\r\n" +
                "Content-Type: application/octet-stream\r\n" +
                "Content-Length: ${file.length()}\r\n" +
                "Connection: close\r\n\r\n").toByteArray()
        )
        out.flush()
        if (!head) {
            file.inputStream().use { fis ->
                val buffer = ByteArray(64 * 1024)
                while (true) {
                    val n = fis.read(buffer)
                    if (n < 0) break
                    out.write(buffer, 0, n)
                }
            }
            out.flush()
        }
    }

    private fun readLine(input: BufferedInputStream): String? {
        val bytes = ArrayList<Byte>(128)
        while (true) {
            val b = input.read()
            if (b < 0) return if (bytes.isEmpty()) null else bytes.toByteArray().toString(Charsets.ISO_8859_1)
            if (b == '\n'.code) {
                val raw = bytes.toByteArray()
                val len = raw.size - if (raw.isNotEmpty() && raw.last() == '\r'.code.toByte()) 1 else 0
                return raw.copyOf(len).toString(Charsets.ISO_8859_1)
            }
            bytes.add(b.toByte())
            if (bytes.size > 16_384) return null
        }
    }

    private fun writeText(out: OutputStream, code: Int, text: String) {
        val body = text.toByteArray()
        val reason = if (code == 404) "Not Found" else if (code == 400) "Bad Request" else "Error"
        out.write(
            ("HTTP/1.1 $code $reason\r\nContent-Length: ${body.size}\r\n" +
                "Connection: close\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n")
                .toByteArray()
        )
        out.write(body)
        out.flush()
    }
}
