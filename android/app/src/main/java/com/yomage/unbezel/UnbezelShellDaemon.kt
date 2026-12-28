package com.yomage.unbezel

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.os.Process
import android.util.Base64
import org.json.JSONObject
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.InputStream
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.security.MessageDigest
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.max
import kotlin.system.exitProcess

/**
 * Self-contained privileged helper daemon launched via `app_process` in Android `shell` (UID 2000)
 * or `root` (UID 0).
 *
 * Listens strictly on loopback TCP (`127.0.0.1:<port>`) — avoiding Android SELinux `neverallow`
 * blocks on `untrusted_app -> shell:unix_stream_socket connectto` — and authenticates every
 * connection with a per-launch random 192-bit hex token stored only in Unbezel's private storage.
 */
object UnbezelShellDaemon {
    private const val MAX_CAPTURE_BYTES = 512 * 1024
    private const val DEFAULT_TIMEOUT_MS = 30_000L
    private const val MAX_TIMEOUT_MS = 300_000L

    private val running = AtomicBoolean(true)
    private val pool = Executors.newCachedThreadPool { r ->
        Thread(r, "unbezel-daemon-worker").apply { isDaemon = true }
    }

    @JvmStatic
    fun main(args: Array<String>) {
        var listenPort = 0
        var token = ""
        var i = 0
        while (i < args.size) {
            when (args[i]) {
                "--port" -> {
                    listenPort = args.getOrNull(i + 1)?.toIntOrNull() ?: 0
                    i += 2
                }
                "--socket" -> {
                    val raw = args.getOrNull(i + 1).orEmpty()
                    listenPort = raw.substringAfterLast(':').toIntOrNull() ?: listenPort
                    i += 2
                }
                "--token" -> {
                    token = args.getOrNull(i + 1).orEmpty()
                    i += 2
                }
                else -> i++
            }
        }
        if (listenPort !in 1..65535 || token.length < 16) {
            System.err.println("UnbezelShellDaemon: missing valid --port or --token")
            exitProcess(2)
        }

        // Prepare Looper + ActivityThread so Android 12–16 DisplayManager/MediaCodec work cleanly.
        DaemonProcessBootstrap.prepareMainLooperAndActivityThread()

        val server = try {
            ServerSocket().apply {
                reuseAddress = true
                bind(InetSocketAddress(InetAddress.getByName("127.0.0.1"), listenPort), 16)
            }
        } catch (t: Throwable) {
            System.err.println("UnbezelShellDaemon: bind 127.0.0.1:$listenPort failed: ${t.message}")
            exitProcess(3)
        }
        System.err.println("UnbezelShellDaemon: listening on 127.0.0.1:$listenPort (uid=${Process.myUid()}, pid=${Process.myPid()})")

        val tokenBytes = token.toByteArray(Charsets.UTF_8)
        val acceptThread = Thread({
            while (running.get()) {
                val client = try {
                    server.accept()
                } catch (_: Throwable) {
                    if (!running.get()) break
                    continue
                }
                runCatching { client.tcpNoDelay = true }
                pool.execute {
                    handleClient(client, tokenBytes, server)
                }
            }
            runCatching { server.close() }
            runCatching { android.os.Looper.getMainLooper()?.quitSafely() }
        }, "unbezel-daemon-accept").apply {
            isDaemon = false
            start()
        }

        if (android.os.Looper.myLooper() != null) {
            runCatching { android.os.Looper.loop() }
        } else {
            runCatching { acceptThread.join() }
        }
        runCatching { server.close() }
        exitProcess(0)
    }

    private fun handleClient(
        client: Socket,
        expectedToken: ByteArray,
        server: ServerSocket,
    ) {
        try {
            client.soTimeout = 310_000
            val reader = BufferedReader(InputStreamReader(client.inputStream, Charsets.UTF_8))
            val writer = BufferedWriter(OutputStreamWriter(client.outputStream, Charsets.UTF_8))
            val line = reader.readLine() ?: return
            val req = runCatching { JSONObject(line) }.getOrNull() ?: return
            val supplied = req.optString("token", "").toByteArray(Charsets.UTF_8)
            if (!MessageDigest.isEqual(supplied, expectedToken)) {
                writer.write(JSONObject().apply {
                    put("ok", false)
                    put("error", "unauthorized")
                }.toString())
                writer.newLine()
                writer.flush()
                return
            }

            when (req.optString("op")) {
                "stream_video" -> {
                    DaemonVideoStreamer.handleStreamRequest(client, req, writer)
                    return
                }
                "input_session" -> {
                    DaemonInputInjector.handleInputSession(client, reader, writer)
                    return
                }
            }

            val resp = when (req.optString("op")) {
                "ping" -> JSONObject().apply {
                    put("ok", true)
                    put("uid", Process.myUid())
                    put("pid", Process.myPid())
                    put("version", BuildConfig.VERSION_CODE)
                    put("daemon_protocol", 2)
                    put("video_stream", true)
                    put("input_session", true)
                }
                "exec" -> {
                    val reqObj = req.optJSONObject("request")
                    if (reqObj == null) {
                        JSONObject().apply {
                            put("ok", false)
                            put("error", "missing request object")
                        }
                    } else {
                        JSONObject().apply {
                            put("ok", true)
                            put("result", JSONObject(execCommandJson(reqObj)))
                        }
                    }
                }
                "screencap" -> {
                    val maxWidth = req.optInt("max_width", 1080)
                    captureScreenResponse(maxWidth)
                }
                "shutdown" -> {
                    running.set(false)
                    runCatching { server.close() }
                    JSONObject().apply { put("ok", true) }
                }
                else -> JSONObject().apply {
                    put("ok", false)
                    put("error", "unknown op")
                }
            }
            writer.write(resp.toString())
            writer.newLine()
            writer.flush()
        } catch (_: Throwable) {
        } finally {
            runCatching { client.close() }
        }
    }

    internal fun execCommandJson(req: JSONObject): String {
        val startedNs = System.nanoTime()
        val uid = Process.myUid()
        val account = when (uid) {
            0 -> "root"
            2000 -> "shell"
            else -> "uid-$uid"
        }
        val requestId = req.optLong("request_id", 0L)
        val command = req.optString("command", "")
        val useShell = req.optBoolean("use_shell", true)
        val cwd = req.optString("cwd", "").takeIf { !req.isNull("cwd") && it.isNotBlank() }
        val rawTimeout = req.optLong("timeout_ms", DEFAULT_TIMEOUT_MS)
        val timeoutMs = if (rawTimeout <= 0L) DEFAULT_TIMEOUT_MS else rawTimeout.coerceAtMost(MAX_TIMEOUT_MS)

        val argv = mutableListOf<String>()
        if (useShell) {
            argv.add("/system/bin/sh")
            argv.add("-c")
            argv.add(command)
        } else {
            argv.add(command)
            val argsArr = req.optJSONArray("args")
            if (argsArr != null) {
                for (i in 0 until argsArr.length()) {
                    argv.add(argsArr.optString(i, ""))
                }
            }
        }

        val pb = ProcessBuilder(argv)
        if (cwd != null) {
            pb.directory(File(cwd))
        }

        val process = try {
            pb.start()
        } catch (t: Throwable) {
            return buildResultJson(
                requestId = requestId,
                account = account,
                outcome = "failed_to_start",
                exitCode = null,
                stdout = "",
                stderr = "",
                durationMs = elapsedMs(startedNs),
                error = "failed to spawn command: ${t.message}",
            )
        }

        var stdoutText = ""
        var stderrText = ""
        val outThread = Thread {
            stdoutText = readBoundedStream(process.inputStream)
        }.apply { isDaemon = true; start() }
        val errThread = Thread {
            stderrText = readBoundedStream(process.errorStream)
        }.apply { isDaemon = true; start() }

        val finished = try {
            process.waitFor(timeoutMs, TimeUnit.MILLISECONDS)
        } catch (_: InterruptedException) {
            process.destroyForcibly()
            return buildResultJson(
                requestId = requestId,
                account = account,
                outcome = "cancelled",
                exitCode = null,
                stdout = stdoutText,
                stderr = stderrText,
                durationMs = elapsedMs(startedNs),
                error = "command interrupted",
            )
        }

        if (!finished) {
            process.destroyForcibly()
            runCatching { outThread.join(500) }
            runCatching { errThread.join(500) }
            return buildResultJson(
                requestId = requestId,
                account = account,
                outcome = "timed_out",
                exitCode = null,
                stdout = stdoutText,
                stderr = stderrText,
                durationMs = elapsedMs(startedNs),
                error = "command timed out after ${timeoutMs}ms",
            )
        }

        runCatching { outThread.join(2_000) }
        runCatching { errThread.join(2_000) }
        return buildResultJson(
            requestId = requestId,
            account = account,
            outcome = "completed",
            exitCode = process.exitValue(),
            stdout = stdoutText,
            stderr = stderrText,
            durationMs = elapsedMs(startedNs),
            error = null,
        )
    }

    private fun captureScreenResponse(maxWidth: Int): JSONObject {
        val process = runCatching {
            ProcessBuilder("/system/bin/screencap", "-p").start()
        }.getOrNull() ?: return JSONObject().apply {
            put("ok", false)
            put("error", "spawn screencap failed")
        }

        val rawOut = ByteArrayOutputStream(128 * 1024)
        val reader = Thread {
            runCatching { process.inputStream.use { it.copyTo(rawOut) } }
        }.apply { isDaemon = true; start() }

        val finished = runCatching { process.waitFor(6, TimeUnit.SECONDS) }.getOrDefault(false)
        if (!finished) {
            process.destroyForcibly()
            return JSONObject().apply {
                put("ok", false)
                put("error", "screencap timed out")
            }
        }
        runCatching { reader.join(1_000) }
        if (process.exitValue() != 0) {
            return JSONObject().apply {
                put("ok", false)
                put("error", "screencap exited ${process.exitValue()}")
            }
        }
        val pngBytes = rawOut.toByteArray()
        if (pngBytes.isEmpty()) {
            return JSONObject().apply {
                put("ok", false)
                put("error", "empty screencap output")
            }
        }

        val boundsOpts = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(pngBytes, 0, pngBytes.size, boundsOpts)
        var finalBytes = pngBytes
        var outW = boundsOpts.outWidth.coerceAtLeast(1)
        var outH = boundsOpts.outHeight.coerceAtLeast(1)

        if (maxWidth > 0 && outW > maxWidth) {
            val src = BitmapFactory.decodeByteArray(pngBytes, 0, pngBytes.size)
            if (src != null) {
                val targetH = max(1, (src.height.toLong() * maxWidth / src.width).toInt())
                val scaled = Bitmap.createScaledBitmap(src, maxWidth, targetH, true)
                src.recycle()
                val encoded = ByteArrayOutputStream(64 * 1024)
                scaled.compress(Bitmap.CompressFormat.PNG, 90, encoded)
                outW = scaled.width
                outH = scaled.height
                scaled.recycle()
                finalBytes = encoded.toByteArray()
            }
        }

        return JSONObject().apply {
            put("ok", true)
            put("width", outW)
            put("height", outH)
            put("png_base64", Base64.encodeToString(finalBytes, Base64.NO_WRAP))
        }
    }

    private fun readBoundedStream(input: InputStream): String {
        val out = ByteArrayOutputStream(4096)
        val buf = ByteArray(4096)
        var truncated = false
        try {
            input.use { stream ->
                while (true) {
                    val n = stream.read(buf)
                    if (n <= 0) break
                    val remaining = MAX_CAPTURE_BYTES - out.size()
                    if (remaining > 0) {
                        val take = minOf(remaining, n)
                        out.write(buf, 0, take)
                        if (take < n) truncated = true
                    } else {
                        truncated = true
                    }
                }
            }
        } catch (_: Throwable) {
        }
        val text = out.toString(Charsets.UTF_8.name())
        return if (truncated) "$text\n...[output truncated at 512 KiB]" else text
    }

    private fun elapsedMs(startedNs: Long): Long =
        ((System.nanoTime() - startedNs) / 1_000_000L).coerceAtLeast(0L)

    private fun buildResultJson(
        requestId: Long,
        account: String,
        outcome: String,
        exitCode: Int?,
        stdout: String,
        stderr: String,
        durationMs: Long,
        error: String?,
    ): String = JSONObject().apply {
        put("request_id", requestId)
        put("target_device", "")
        put("transport", "native_quic_android_daemon")
        put("execution_account", account)
        put("outcome", outcome)
        if (exitCode != null) put("exit_code", exitCode) else put("exit_code", JSONObject.NULL)
        put("stdout", stdout)
        put("stderr", stderr)
        put("duration_ms", durationMs)
        put("denial_reason", JSONObject.NULL)
        if (error != null) put("error", error) else put("error", JSONObject.NULL)
    }.toString()
}
