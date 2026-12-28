package com.yomage.unbezel

import android.annotation.SuppressLint
import android.content.ClipData
import android.graphics.Rect
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.view.Display
import android.view.InputDevice
import android.view.InputEvent
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import org.json.JSONObject
import java.io.BufferedOutputStream
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.EOFException
import java.io.InputStream
import java.io.InputStreamReader
import java.io.OutputStream
import java.io.OutputStreamWriter
import java.lang.reflect.Method
import java.net.Socket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Privileged Android framework reflection helpers running inside [UnbezelShellDaemon] (`shell` UID
 * 2000 or `root` UID 0 via `app_process`), providing:
 * 1. Zero-popup hardware screen mirroring + `MediaCodec` H.264/HEVC Annex-B 60fps streaming.
 * 2. Persistent sub-millisecond `InputManager` touch, scroll, keyboard, and global-key injection.
 */
internal object DaemonProcessBootstrap {
    private val prepared = AtomicBoolean(false)

    @SuppressLint("PrivateApi", "DiscouragedPrivateApi")
    fun prepareMainLooperAndActivityThread() {
        if (!prepared.compareAndSet(false, true)) return
        runCatching {
            if (Looper.getMainLooper() == null) {
                @Suppress("DEPRECATION")
                Looper.prepareMainLooper()
            }
        }
        // Android 14/15/16 DisplayManager/ConfigurationController may read ActivityThread.currentActivityThread().
        runCatching {
            val atClass = Class.forName("android.app.ActivityThread")
            val current = runCatching {
                atClass.getMethod("currentActivityThread").invoke(null)
            }.getOrNull()
            if (current == null) {
                runCatching {
                    atClass.getMethod("systemMain").invoke(null)
                }
            }
        }
    }
}

internal data class DaemonDisplayInfo(
    val width: Int,
    val height: Int,
    val rotation: Int,
    val layerStack: Int,
)

internal object DaemonDisplayMirror {
    interface MirrorHandle : AutoCloseable {
        val backendName: String
        override fun close()
    }

    @SuppressLint("PrivateApi", "DiscouragedPrivateApi")
    fun queryDisplayInfo(displayId: Int = Display.DEFAULT_DISPLAY): DaemonDisplayInfo? {
        runCatching {
            val dmgClass = Class.forName("android.hardware.display.DisplayManagerGlobal")
            val dmg = dmgClass.getMethod("getInstance").invoke(null)
            val info = dmgClass.getMethod("getDisplayInfo", Int::class.javaPrimitiveType)
                .invoke(dmg, displayId)
            if (info != null) {
                val cls = info.javaClass
                val w = readIntField(cls, info, "logicalWidth")
                val h = readIntField(cls, info, "logicalHeight")
                val rot = readIntField(cls, info, "rotation")
                val stack = readIntField(cls, info, "layerStack")
                if (w > 0 && h > 0) {
                    return DaemonDisplayInfo(w, h, rot, stack)
                }
            }
        }
        return null
    }

    private fun readIntField(cls: Class<*>, obj: Any, name: String): Int =
        runCatching { cls.getField(name).getInt(obj) }
            .recoverCatching {
                cls.getDeclaredField(name).apply { isAccessible = true }.getInt(obj)
            }
            .getOrDefault(0)

    /**
     * Aligns target capture dimensions down to multiples of 16 while matching the current display
     * orientation and staying within [maxLongEdge] (e.g. `1080×2400` -> `864×1920`).
     */
    internal fun computeEncodedDimensions(
        logicalW: Int,
        logicalH: Int,
        requestedW: Int,
        requestedH: Int,
    ): Pair<Int, Int> {
        val lw = logicalW.coerceAtLeast(64)
        val lh = logicalH.coerceAtLeast(64)
        val capLong = maxOf(requestedW, requestedH).coerceIn(640, 1920)
        val maxSide = maxOf(lw, lh)
        val scale = if (maxSide > capLong) capLong.toDouble() / maxSide.toDouble() else 1.0
        val w = ((lw * scale).toInt() and 15.inv()).coerceIn(64, 3840)
        val h = ((lh * scale).toInt() and 15.inv()).coerceIn(64, 2160)
        return w to h
    }

    /**
     * Creates a zero-popup mirrored display bound to [surface], cascading cleanly from Android 12–16
     * `DisplayManager.createVirtualDisplay(String, int, int, int, Surface)` to Android 8–13
     * `SurfaceControl.createDisplay`.
     */
    @SuppressLint("PrivateApi", "DiscouragedPrivateApi")
    fun createMirror(
        width: Int,
        height: Int,
        logicalW: Int,
        logicalH: Int,
        layerStack: Int,
        surface: Surface,
    ): MirrorHandle {
        val errors = mutableListOf<String>()

        // Tier 1 (Android 12–16 / API 31+): hidden static DisplayManager.createVirtualDisplay(name, w, h, displayIdToMirror, surface)
        try {
            val createMethod = DisplayManager::class.java.getMethod(
                "createVirtualDisplay",
                String::class.java,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Surface::class.java,
            )
            val vd = createMethod.invoke(
                null,
                "unbezel-mirror",
                width,
                height,
                Display.DEFAULT_DISPLAY,
                surface,
            ) as? VirtualDisplay
            if (vd != null) {
                return object : MirrorHandle {
                    override val backendName: String = "display_manager"
                    override fun close() {
                        runCatching { vd.release() }
                    }
                }
            }
            errors.add("DisplayManager.createVirtualDisplay returned null")
        } catch (t: Throwable) {
            errors.add("DisplayManager.createVirtualDisplay: ${unwrapCause(t)}")
        }

        // Tier 2 (Android 8–13): SurfaceControl.createDisplay + transaction projection
        try {
            val scClass = Class.forName("android.view.SurfaceControl")
            val createDisplay = scClass.getMethod(
                "createDisplay",
                String::class.java,
                Boolean::class.javaPrimitiveType,
            )
            val secureFirst = Build.VERSION.SDK_INT < Build.VERSION_CODES.R
            val displayToken = try {
                createDisplay.invoke(null, "unbezel-mirror", secureFirst) as IBinder
            } catch (_: Throwable) {
                createDisplay.invoke(null, "unbezel-mirror", !secureFirst) as IBinder
            }

            val openTx = scClass.getMethod("openTransaction")
            val closeTx = scClass.getMethod("closeTransaction")
            val setSurface = scClass.getMethod(
                "setDisplaySurface",
                IBinder::class.java,
                Surface::class.java,
            )
            val setProjection = scClass.getMethod(
                "setDisplayProjection",
                IBinder::class.java,
                Int::class.javaPrimitiveType,
                Rect::class.java,
                Rect::class.java,
            )
            val setLayerStack = scClass.getMethod(
                "setDisplayLayerStack",
                IBinder::class.java,
                Int::class.javaPrimitiveType,
            )
            val destroyDisplay = scClass.getMethod("destroyDisplay", IBinder::class.java)

            openTx.invoke(null)
            try {
                setSurface.invoke(null, displayToken, surface)
                setProjection.invoke(
                    null,
                    displayToken,
                    0,
                    Rect(0, 0, logicalW, logicalH),
                    Rect(0, 0, width, height),
                )
                setLayerStack.invoke(null, displayToken, layerStack)
            } finally {
                closeTx.invoke(null)
            }

            return object : MirrorHandle {
                override val backendName: String = "surface_control"
                override fun close() {
                    runCatching { destroyDisplay.invoke(null, displayToken) }
                }
            }
        } catch (t: Throwable) {
            errors.add("SurfaceControl.createDisplay: ${unwrapCause(t)}")
        }

        throw IllegalStateException("failed to create mirror display: ${errors.joinToString("; ")}")
    }

    private fun unwrapCause(t: Throwable): String {
        val cause = t.cause ?: t
        return "${cause.javaClass.simpleName}: ${cause.message}"
    }
}

/**
 * Hardware `MediaCodec` H.264/HEVC low-latency video streamer speaking the exact 24-byte LE binary
 * wire protocol consumed by Rust `crates/unbezel-android/src/daemon_stream.rs`.
 */
internal object DaemonVideoStreamer {
    internal const val FRAME_HEADER_LEN = 24
    internal const val FLAG_KEYFRAME = 1 shl 0
    internal const val FLAG_ORIENTATION_CHANGED = 1 shl 2

    internal const val CMD_REQUEST_KEYFRAME = 0x01
    internal const val CMD_SET_BITRATE = 0x02
    internal const val CMD_STOP = 0xFF

    internal fun encodeFrameHeader(
        payloadLen: Int,
        flags: Int,
        width: Int,
        height: Int,
        ptsUs: Long,
    ): ByteArray {
        val buf = ByteBuffer.allocate(FRAME_HEADER_LEN).order(ByteOrder.LITTLE_ENDIAN)
        buf.putInt(payloadLen)
        buf.putInt(flags)
        buf.putInt(width)
        buf.putInt(height)
        buf.putLong(ptsUs)
        return buf.array()
    }

    /**
     * Prepends cached Annex-B SPS/PPS (or VPS/SPS/PPS) [codecConfig] before an IDR keyframe payload
     * when not already present, ensuring every USP IDR frame is self-contained for VideoToolbox /
     * Media Foundation hardware decoders.
     */
    internal fun prependConfigIfNeeded(codecConfig: ByteArray?, payload: ByteArray): ByteArray {
        if (codecConfig == null || codecConfig.isEmpty()) return payload
        if (payload.size >= codecConfig.size) {
            var alreadyPrefixed = true
            for (i in codecConfig.indices) {
                if (payload[i] != codecConfig[i]) {
                    alreadyPrefixed = false
                    break
                }
            }
            if (alreadyPrefixed) return payload
        }
        val combined = ByteArray(codecConfig.size + payload.size)
        System.arraycopy(codecConfig, 0, combined, 0, codecConfig.size)
        System.arraycopy(payload, 0, combined, codecConfig.size, payload.size)
        return combined
    }

    fun handleStreamRequest(
        client: Socket,
        req: JSONObject,
        writer: BufferedWriter,
    ) {
        val reqCodec = req.optString("codec", "h264").lowercase()
        val reqW = req.optInt("width", 1080)
        val reqH = req.optInt("height", 1920)
        val fps = req.optInt("fps", 60).coerceIn(15, 60)
        val bitrateBps = req.optInt("bitrate_bps", 6_000_000).coerceIn(800_000, 16_000_000)

        val displayInfo = DaemonDisplayMirror.queryDisplayInfo()
        val logicalW = displayInfo?.width ?: reqW.coerceAtLeast(64)
        val logicalH = displayInfo?.height ?: reqH.coerceAtLeast(64)
        val layerStack = displayInfo?.layerStack ?: 0
        val (encW, encH) = DaemonDisplayMirror.computeEncodedDimensions(logicalW, logicalH, reqW, reqH)

        var activeCodecName = if (reqCodec == "hevc" || reqCodec == "h265") "hevc" else "h264"
        var encoderComponentName = ""
        var lowLatencyActive = false
        var codecSetupMs = 0L
        var mirrorSetupMs = 0L
        var codec: MediaCodec? = null
        var inputSurface: Surface? = null
        var mirror: DaemonDisplayMirror.MirrorHandle? = null

        try {
            val codecStartMs = SystemClock.elapsedRealtime()
            val configured = configureEncoderWithFallback(activeCodecName, encW, encH, fps, bitrateBps)
            codec = configured.codec
            activeCodecName = configured.shortName
            encoderComponentName = configured.componentName
            lowLatencyActive = configured.lowLatencyActive
            inputSurface = codec.createInputSurface()
            codecSetupMs = (SystemClock.elapsedRealtime() - codecStartMs).coerceAtLeast(0L)

            val mirrorStartMs = SystemClock.elapsedRealtime()
            mirror = DaemonDisplayMirror.createMirror(encW, encH, logicalW, logicalH, layerStack, inputSurface)
            mirrorSetupMs = (SystemClock.elapsedRealtime() - mirrorStartMs).coerceAtLeast(0L)

            val startBeginMs = SystemClock.elapsedRealtime()
            codec.start()
            codecSetupMs += (SystemClock.elapsedRealtime() - startBeginMs).coerceAtLeast(0L)
        } catch (t: Throwable) {
            runCatching { mirror?.close() }
            runCatching { inputSurface?.release() }
            runCatching { codec?.release() }
            runCatching {
                writer.write(JSONObject().apply {
                    put("ok", false)
                    put("error", "video encoder setup failed: ${t.message}")
                }.toString())
                writer.newLine()
                writer.flush()
            }
            return
        }

        val activeCodec = codec
        val stopFlag = AtomicBoolean(false)
        // Disable 5-minute RPC timeout so long-running Phone Drawer sessions never drop on idle.
        runCatching { client.soTimeout = 0 }
        val out = BufferedOutputStream(client.outputStream, 64 * 1024)

        try {
            // 1. Send JSON handshake acknowledgment line, then switch socket to raw binary mode.
            val ack = JSONObject().apply {
                put("ok", true)
                put("codec", activeCodecName)
                put("width", encW)
                put("height", encH)
                put("logical_width", logicalW)
                put("logical_height", logicalH)
                put("encoder_name", encoderComponentName)
                put("mirror_backend", mirror?.backendName ?: "unknown")
                put("low_latency", lowLatencyActive)
                put("codec_setup_ms", codecSetupMs)
                put("mirror_setup_ms", mirrorSetupMs)
            }.toString()
            out.write((ack + "\n").toByteArray(Charsets.UTF_8))
            out.flush()

            // 2. Spawn lightweight control reader thread handling IDR requests, bitrate changes, stop.
            val ctrlThread = Thread({
                readControlLoop(client.inputStream, activeCodec, stopFlag)
            }, "unbezel-video-ctrl").apply {
                isDaemon = true
                start()
            }

            // 3. Drain MediaCodec Annex-B output buffers directly to the Unix domain socket.
            val bufferInfo = MediaCodec.BufferInfo()
            var codecConfig: ByteArray? = null
            var lastOrientCheckMs = SystemClock.elapsedRealtime()

            while (!stopFlag.get()) {
                val nowMs = SystemClock.elapsedRealtime()
                if (nowMs - lastOrientCheckMs >= 400L) {
                    lastOrientCheckMs = nowMs
                    val cur = DaemonDisplayMirror.queryDisplayInfo()
                    if (cur != null && (cur.width != logicalW || cur.height != logicalH)) {
                        val (newW, newH) = DaemonDisplayMirror.computeEncodedDimensions(
                            cur.width,
                            cur.height,
                            reqW,
                            reqH,
                        )
                        val hdr = encodeFrameHeader(
                            payloadLen = 0,
                            flags = FLAG_ORIENTATION_CHANGED,
                            width = newW,
                            height = newH,
                            ptsUs = System.nanoTime() / 1_000L,
                        )
                        out.write(hdr)
                        out.flush()
                        break
                    }
                }

                val outIndex = try {
                    activeCodec.dequeueOutputBuffer(bufferInfo, 25_000L)
                } catch (_: Throwable) {
                    break
                }
                if (outIndex == MediaCodec.INFO_TRY_AGAIN_LATER ||
                    outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED ||
                    outIndex < 0
                ) {
                    continue
                }

                try {
                    val buf = activeCodec.getOutputBuffer(outIndex)
                    if (buf != null && bufferInfo.size > 0) {
                        buf.position(bufferInfo.offset)
                        buf.limit(bufferInfo.offset + bufferInfo.size)
                        val bytes = ByteArray(bufferInfo.size)
                        buf.get(bytes)

                        val isConfig = (bufferInfo.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                        if (isConfig) {
                            codecConfig = bytes
                        } else {
                            val isKey = (bufferInfo.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                            val framePayload = if (isKey) {
                                prependConfigIfNeeded(codecConfig, bytes)
                            } else {
                                bytes
                            }
                            val ptsUs = if (bufferInfo.presentationTimeUs > 0L) {
                                bufferInfo.presentationTimeUs
                            } else {
                                System.nanoTime() / 1_000L
                            }
                            val hdr = encodeFrameHeader(
                                payloadLen = framePayload.size,
                                flags = if (isKey) FLAG_KEYFRAME else 0,
                                width = encW,
                                height = encH,
                                ptsUs = ptsUs,
                            )
                            out.write(hdr)
                            out.write(framePayload)
                            out.flush()
                        }
                    }
                } finally {
                    runCatching { activeCodec.releaseOutputBuffer(outIndex, false) }
                }
            }

            stopFlag.set(true)
            runCatching { ctrlThread.interrupt() }
        } catch (_: Throwable) {
        } finally {
            stopFlag.set(true)
            runCatching { mirror?.close() }
            runCatching { activeCodec.stop() }
            runCatching { activeCodec.release() }
            runCatching { inputSurface?.release() }
        }
    }

    private fun readControlLoop(
        input: InputStream,
        codec: MediaCodec,
        stopFlag: AtomicBoolean,
    ) {
        val lenBuf = ByteArray(4)
        try {
            while (!stopFlag.get()) {
                val cmd = input.read()
                if (cmd < 0 || cmd == CMD_STOP) {
                    stopFlag.set(true)
                    break
                }
                when (cmd) {
                    CMD_REQUEST_KEYFRAME -> {
                        val b = Bundle().apply {
                            putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
                        }
                        runCatching { codec.setParameters(b) }
                    }
                    CMD_SET_BITRATE -> {
                        readFully(input, lenBuf)
                        val bps = ByteBuffer.wrap(lenBuf).order(ByteOrder.LITTLE_ENDIAN).int
                            .coerceIn(500_000, 20_000_000)
                        val b = Bundle().apply {
                            putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, bps)
                        }
                        runCatching { codec.setParameters(b) }
                    }
                }
            }
        } catch (_: Throwable) {
            stopFlag.set(true)
        }
    }

    private fun readFully(input: InputStream, dst: ByteArray) {
        var off = 0
        while (off < dst.size) {
            val n = input.read(dst, off, dst.size - off)
            if (n <= 0) throw EOFException("control stream closed")
            off += n
        }
    }

    private data class ConfiguredEncoder(
        val codec: MediaCodec,
        val shortName: String,
        val componentName: String,
        val lowLatencyActive: Boolean,
    )

    internal data class EncoderLatencyProfile(
        val name: String,
        val lowLatency: Boolean,
        val setLatencyZero: Boolean,
        val setOperatingRate: Boolean,
        val setPriorityZero: Boolean,
        val setMaxBFramesZero: Boolean,
    )

    /**
     * Progressive low-latency `MediaFormat` profiles: tries full low-latency + max operating rate
     * first, then drops `KEY_LATENCY=0` / `KEY_OPERATING_RATE` (which Qualcomm/MediaTek encoders
     * sometimes reject) while preserving `KEY_LOW_LATENCY=1` + `KEY_PRIORITY=0` + `KEY_MAX_B_FRAMES=0`.
     */
    internal val ENCODER_LATENCY_PROFILES: List<EncoderLatencyProfile> = listOf(
        EncoderLatencyProfile(
            name = "full_ll_op",
            lowLatency = true,
            setLatencyZero = true,
            setOperatingRate = true,
            setPriorityZero = true,
            setMaxBFramesZero = true,
        ),
        EncoderLatencyProfile(
            name = "ll_no_latency_zero",
            lowLatency = true,
            setLatencyZero = false,
            setOperatingRate = false,
            setPriorityZero = true,
            setMaxBFramesZero = true,
        ),
        EncoderLatencyProfile(
            name = "priority_no_b",
            lowLatency = false,
            setLatencyZero = false,
            setOperatingRate = false,
            setPriorityZero = true,
            setMaxBFramesZero = true,
        ),
        EncoderLatencyProfile(
            name = "baseline",
            lowLatency = false,
            setLatencyZero = false,
            setOperatingRate = false,
            setPriorityZero = false,
            setMaxBFramesZero = false,
        ),
    )

    private fun configureEncoderWithFallback(
        requestedCodec: String,
        width: Int,
        height: Int,
        fps: Int,
        bitrateBps: Int,
    ): ConfiguredEncoder {
        val candidates = if (requestedCodec == "hevc") {
            listOf("hevc" to MediaFormat.MIMETYPE_VIDEO_HEVC, "h264" to MediaFormat.MIMETYPE_VIDEO_AVC)
        } else {
            listOf("h264" to MediaFormat.MIMETYPE_VIDEO_AVC)
        }

        var lastError: Throwable? = null
        for ((shortName, mime) in candidates) {
            for (profile in ENCODER_LATENCY_PROFILES) {
                val mc = createPreferredEncoder(mime) ?: continue
                try {
                    val format = MediaFormat.createVideoFormat(mime, width, height).apply {
                        setInteger(
                            MediaFormat.KEY_COLOR_FORMAT,
                            MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface,
                        )
                        setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
                        setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                        setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                        setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000L)
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                            setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, fps.toFloat())
                        }
                        if (profile.setPriorityZero) {
                            setInteger(MediaFormat.KEY_PRIORITY, 0)
                        }
                        if (profile.setMaxBFramesZero && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                            setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                        }
                        if (profile.setOperatingRate) {
                            setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
                        }
                        if (profile.setLatencyZero) {
                            setInteger(MediaFormat.KEY_LATENCY, 0)
                        }
                        if (profile.lowLatency && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                            setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                        }
                    }
                    mc.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                    val compName = runCatching { mc.name }.getOrDefault(mime)
                    val llApplied = profile.lowLatency && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R
                    return ConfiguredEncoder(mc, shortName, "$compName(${profile.name})", llApplied)
                } catch (t: Throwable) {
                    lastError = t
                    runCatching { mc.release() }
                }
            }
        }
        throw IllegalStateException("no working MediaCodec encoder: ${lastError?.message}")
    }

    private fun createPreferredEncoder(mime: String): MediaCodec? {
        runCatching {
            val list = MediaCodecList(MediaCodecList.REGULAR_CODECS)
            for (info in list.codecInfos) {
                if (!info.isEncoder) continue
                if (!info.supportedTypes.any { it.equals(mime, ignoreCase = true) }) continue
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && info.isSoftwareOnly) continue
                return MediaCodec.createByCodecName(info.name)
            }
        }
        return runCatching { MediaCodec.createEncoderByType(mime) }.getOrNull()
    }
}

/**
 * Persistent sub-millisecond `InputManager` event injector supporting Android 8–16
 * (`InputManagerGlobal` on API 34+, `InputManager` on API 26–33).
 */
internal object DaemonInputInjector {
    private const val INJECT_MODE_ASYNC = 0

    @Volatile
    private var inputManagerObj: Any? = null

    @Volatile
    private var injectMethod: Method? = null

    @Volatile
    private var setDisplayIdMethod: Method? = null

    @Volatile
    private var initAttempted = false

    @SuppressLint("PrivateApi", "DiscouragedPrivateApi")
    private fun ensureInitialized(): Boolean {
        if (initAttempted) return inputManagerObj != null && injectMethod != null
        synchronized(this) {
            if (initAttempted) return inputManagerObj != null && injectMethod != null
            initAttempted = true
            val candidates = listOf(
                "android.hardware.input.InputManagerGlobal",
                "android.hardware.input.InputManager",
            )
            for (className in candidates) {
                runCatching {
                    val cls = Class.forName(className)
                    val instance = cls.getDeclaredMethod("getInstance").apply {
                        isAccessible = true
                    }.invoke(null)
                    val inject = cls.getMethod(
                        "injectInputEvent",
                        InputEvent::class.java,
                        Int::class.javaPrimitiveType,
                    )
                    if (instance != null) {
                        inputManagerObj = instance
                        injectMethod = inject
                    }
                }
                if (inputManagerObj != null && injectMethod != null) break
            }
            setDisplayIdMethod = runCatching {
                InputEvent::class.java.getMethod("setDisplayId", Int::class.javaPrimitiveType)
            }.getOrNull()
            return inputManagerObj != null && injectMethod != null
        }
    }

    private fun inject(event: InputEvent): Boolean {
        if (!ensureInitialized()) return false
        return runCatching {
            setDisplayIdMethod?.invoke(event, Display.DEFAULT_DISPLAY)
            injectMethod?.invoke(inputManagerObj, event, INJECT_MODE_ASYNC) as? Boolean ?: true
        }.getOrDefault(false)
    }

    fun handleInputSession(
        client: Socket,
        reader: BufferedReader,
        writer: BufferedWriter,
    ) {
        if (!ensureInitialized()) {
            writer.write(JSONObject().apply {
                put("ok", false)
                put("error", "InputManager.injectInputEvent unavailable")
            }.toString())
            writer.newLine()
            writer.flush()
            return
        }

        // Disable idle read timeout for the persistent input control channel.
        runCatching { client.soTimeout = 0 }
        writer.write(JSONObject().apply { put("ok", true) }.toString())
        writer.newLine()
        writer.flush()

        var touchDown = false
        var touchDownTime = 0L
        var lastX = 0f
        var lastY = 0f
        var keyDownTime = 0L
        val keyCharMap = runCatching {
            KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD)
        }.getOrNull()

        try {
            while (true) {
                val line = reader.readLine() ?: break
                if (line.isBlank()) continue
                val cmd = runCatching { JSONObject(line) }.getOrNull() ?: continue
                when (cmd.optString("t")) {
                    "touch" -> {
                        val actionName = cmd.optString("a")
                        val x = cmd.optDouble("x", lastX.toDouble()).toFloat()
                        val y = cmd.optDouble("y", lastY.toDouble()).toFloat()
                        lastX = x
                        lastY = y
                        val now = SystemClock.uptimeMillis()
                        val action = when (actionName) {
                            "down" -> {
                                touchDown = true
                                touchDownTime = now
                                MotionEvent.ACTION_DOWN
                            }
                            "move" -> {
                                if (!touchDown) continue
                                MotionEvent.ACTION_MOVE
                            }
                            "up" -> {
                                if (!touchDown) continue
                                touchDown = false
                                MotionEvent.ACTION_UP
                            }
                            "cancel" -> {
                                if (!touchDown) continue
                                touchDown = false
                                MotionEvent.ACTION_CANCEL
                            }
                            else -> continue
                        }
                        injectTouchEvent(touchDownTime, now, action, x, y)
                    }
                    "scroll" -> {
                        val x = cmd.optDouble("x", lastX.toDouble()).toFloat()
                        val y = cmd.optDouble("y", lastY.toDouble()).toFloat()
                        val dx = cmd.optDouble("dx", 0.0).toFloat()
                        val dy = cmd.optDouble("dy", 0.0).toFloat()
                        injectScrollEvent(x, y, dx, dy)
                    }
                    "key" -> {
                        val code = cmd.optInt("code", 0)
                        if (code <= 0) continue
                        val down = cmd.optBoolean("down", true)
                        val meta = cmd.optInt("meta", 0)
                        val now = SystemClock.uptimeMillis()
                        if (down) keyDownTime = now
                        val action = if (down) KeyEvent.ACTION_DOWN else KeyEvent.ACTION_UP
                        val event = KeyEvent(
                            if (keyDownTime > 0L) keyDownTime else now,
                            now,
                            action,
                            code,
                            0,
                            meta,
                            KeyCharacterMap.VIRTUAL_KEYBOARD,
                            0,
                            0,
                            InputDevice.SOURCE_KEYBOARD,
                        )
                        inject(event)
                    }
                    "keycode" -> {
                        val code = cmd.optInt("code", 0)
                        if (code <= 0) continue
                        val longPress = cmd.optBoolean("long", false)
                        injectKeyClick(code, longPress)
                    }
                    "text" -> {
                        val text = cmd.optString("s", "")
                        if (text.isNotEmpty()) {
                            injectText(text, keyCharMap)
                        }
                    }
                    "cancel_all" -> {
                        if (touchDown) {
                            touchDown = false
                            injectTouchEvent(
                                touchDownTime,
                                SystemClock.uptimeMillis(),
                                MotionEvent.ACTION_CANCEL,
                                lastX,
                                lastY,
                            )
                        }
                    }
                }
            }
        } catch (_: Throwable) {
        } finally {
            if (touchDown) {
                injectTouchEvent(
                    touchDownTime,
                    SystemClock.uptimeMillis(),
                    MotionEvent.ACTION_CANCEL,
                    lastX,
                    lastY,
                )
            }
        }
    }

    private fun injectTouchEvent(
        downTime: Long,
        eventTime: Long,
        action: Int,
        x: Float,
        y: Float,
    ) {
        val props = arrayOf(
            MotionEvent.PointerProperties().apply {
                id = 0
                toolType = MotionEvent.TOOL_TYPE_FINGER
            },
        )
        val coords = arrayOf(
            MotionEvent.PointerCoords().apply {
                this.x = x
                this.y = y
                pressure = if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) 0f else 1f
                size = 1f
            },
        )
        val ev = MotionEvent.obtain(
            downTime,
            eventTime,
            action,
            1,
            props,
            coords,
            0,
            0,
            1f,
            1f,
            0,
            0,
            InputDevice.SOURCE_TOUCHSCREEN,
            0,
        )
        try {
            inject(ev)
        } finally {
            ev.recycle()
        }
    }

    private fun injectScrollEvent(x: Float, y: Float, dx: Float, dy: Float) {
        val now = SystemClock.uptimeMillis()
        val props = arrayOf(
            MotionEvent.PointerProperties().apply {
                id = 0
                toolType = MotionEvent.TOOL_TYPE_MOUSE
            },
        )
        val coords = arrayOf(
            MotionEvent.PointerCoords().apply {
                this.x = x
                this.y = y
                setAxisValue(MotionEvent.AXIS_HSCROLL, dx)
                setAxisValue(MotionEvent.AXIS_VSCROLL, dy)
            },
        )
        val ev = MotionEvent.obtain(
            now,
            now,
            MotionEvent.ACTION_SCROLL,
            1,
            props,
            coords,
            0,
            0,
            1f,
            1f,
            0,
            0,
            InputDevice.SOURCE_MOUSE,
            0,
        )
        try {
            inject(ev)
        } finally {
            ev.recycle()
        }
    }

    private fun injectKeyClick(keyCode: Int, longPress: Boolean) {
        val now = SystemClock.uptimeMillis()
        val down = KeyEvent(
            now,
            now,
            KeyEvent.ACTION_DOWN,
            keyCode,
            0,
            0,
            KeyCharacterMap.VIRTUAL_KEYBOARD,
            0,
            0,
            InputDevice.SOURCE_KEYBOARD,
        )
        inject(down)
        if (longPress) {
            SystemClock.sleep(550L)
            val rep = KeyEvent(
                now,
                SystemClock.uptimeMillis(),
                KeyEvent.ACTION_DOWN,
                keyCode,
                1,
                0,
                KeyCharacterMap.VIRTUAL_KEYBOARD,
                0,
                KeyEvent.FLAG_LONG_PRESS,
                InputDevice.SOURCE_KEYBOARD,
            )
            inject(rep)
        }
        val up = KeyEvent(
            now,
            SystemClock.uptimeMillis(),
            KeyEvent.ACTION_UP,
            keyCode,
            0,
            0,
            KeyCharacterMap.VIRTUAL_KEYBOARD,
            0,
            0,
            InputDevice.SOURCE_KEYBOARD,
        )
        inject(up)
    }

    private fun injectText(text: String, keyCharMap: KeyCharacterMap?) {
        val isPureAscii = text.all { it.code in 0x20..0x7E }
        if (isPureAscii && keyCharMap != null) {
            val events = keyCharMap.getEvents(text.toCharArray())
            if (events != null && events.isNotEmpty()) {
                for (ev in events) {
                    inject(ev)
                }
                return
            }
        }
        // Unicode / Chinese / emoji: write system clipboard from UID 2000 `shell` and inject KEYCODE_PASTE.
        if (setSystemClipboardViaShell(text)) {
            injectKeyClick(KeyEvent.KEYCODE_PASTE, longPress = false)
        } else {
            // App-side UnbezelService may already have populated clipboard with buildOwnClip.
            injectKeyClick(KeyEvent.KEYCODE_PASTE, longPress = false)
        }
    }

    @SuppressLint("PrivateApi", "DiscouragedPrivateApi")
    private fun setSystemClipboardViaShell(text: String): Boolean = runCatching {
        val smClass = Class.forName("android.os.ServiceManager")
        val binder = smClass.getMethod("getService", String::class.java)
            .invoke(null, "clipboard") as? IBinder ?: return false
        val stubClass = Class.forName("android.content.IClipboard\$Stub")
        val manager = stubClass.getMethod("asInterface", IBinder::class.java).invoke(null, binder)
            ?: return false
        val clip = ClipData.newPlainText("Unbezel", text)
        val pkg = "com.android.shell"
        val cls = manager.javaClass
        // Signature varies across Android 11–16 (userId, deviceId, attributionTag).
        val invoked = runCatching {
            cls.getMethod(
                "setPrimaryClip",
                ClipData::class.java,
                String::class.java,
                String::class.java,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            ).invoke(manager, clip, pkg, null, 0, 0)
            true
        }.recoverCatching {
            cls.getMethod(
                "setPrimaryClip",
                ClipData::class.java,
                String::class.java,
                String::class.java,
                Int::class.javaPrimitiveType,
            ).invoke(manager, clip, pkg, null, 0)
            true
        }.recoverCatching {
            cls.getMethod(
                "setPrimaryClip",
                ClipData::class.java,
                String::class.java,
                Int::class.javaPrimitiveType,
            ).invoke(manager, clip, pkg, 0)
            true
        }.getOrDefault(false)
        invoked
    }.getOrDefault(false)
}
