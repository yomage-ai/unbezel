package com.yomage.unbezel.ui

import android.app.Activity
import android.content.Context
import android.graphics.Color as AndroidColor
import android.graphics.PixelFormat
import android.graphics.SurfaceTexture
import android.hardware.display.DisplayManager
import android.os.Handler
import android.os.Looper
import android.view.Choreographer
import android.view.Display
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.yomage.unbezel.UnbezelNative
import com.yomage.unbezel.UnbezelState
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.roundToLong

/**
 * Synchronous zero-copy Android `SurfaceView` + `SurfaceTexture` (`samplerExternalOES`) lifecycle
 * controller enforcing `MobileLifecycle.tla::NoGpuSubmitAfterDetach`.
 *
 * - On `surfaceCreated` / `surfaceChanged`, attaches/resizes the `ANativeWindow` via JNI.
 * - Optionally manages an attached `SurfaceTexture` (`updateTexImage()` + `getTransformMatrix(mtx)`
 *   -> `UnbezelNative.nativeSetAndroidOesTransform(mtx)`), uploading an identity matrix on attach.
 * - On `surfaceDestroyed`, `ON_PAUSE`, `ON_STOP`, or `onDispose`, synchronously executes
 *   [onReleaseAllInput] followed by [UnbezelNative.nativeDetachVideoSurface] so zero GPU submits
 *   can race a torn-down `BufferQueue`.
 */
internal class AndroidVideoSurfaceController(
    private val densityProvider: () -> Float,
    private val onReleaseAllInput: () -> Unit,
    private val onSurfaceReadyChanged: (Boolean) -> Unit = {},
) : SurfaceHolder.Callback {

    companion object {
        private val IDENTITY_MAT4 = floatArrayOf(
            1f, 0f, 0f, 0f,
            0f, 1f, 0f, 0f,
            0f, 0f, 1f, 0f,
            0f, 0f, 0f, 1f,
        )
    }

    private val attached = AtomicBoolean(false)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val oesMatrix = FloatArray(16)
    private var oesSurfaceTexture: SurfaceTexture? = null
    private var externalTexId: Int = 0
    @Volatile private var currentHolder: SurfaceHolder? = null
    @Volatile private var lastWidth: Int = 0
    @Volatile private var lastHeight: Int = 0
    @Volatile private var lifecyclePaused: Boolean = false

    fun attachExternalSurfaceTexture(texId: Int) {
        releaseSurfaceTexture()
        externalTexId = texId.coerceAtLeast(0)
        if (externalTexId <= 0) {
            pushOesTransform(IDENTITY_MAT4)
            return
        }
        runCatching {
            val st = SurfaceTexture(externalTexId)
            st.setOnFrameAvailableListener({ texture ->
                if (!attached.get()) return@setOnFrameAvailableListener
                runCatching {
                    texture.updateTexImage()
                    texture.getTransformMatrix(oesMatrix)
                    UnbezelNative.nativeSetAndroidOesTransform(oesMatrix)
                }
            }, mainHandler)
            oesSurfaceTexture = st
            st.getTransformMatrix(oesMatrix)
            pushOesTransform(oesMatrix)
        }.onFailure {
            externalTexId = 0
            pushOesTransform(IDENTITY_MAT4)
        }
    }

    private fun pushOesTransform(matrix: FloatArray) {
        runCatching { UnbezelNative.nativeSetAndroidOesTransform(matrix) }
    }

    private fun releaseSurfaceTexture() {
        val st = oesSurfaceTexture
        oesSurfaceTexture = null
        if (st != null) {
            runCatching {
                st.setOnFrameAvailableListener(null)
                st.release()
            }
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        currentHolder = holder
        if (lifecyclePaused) return
        val frame = holder.surfaceFrame
        val w = frame?.width() ?: 0
        val h = frame?.height() ?: 0
        if (w > 0 && h > 0) {
            attachSurfaceLocked(holder.surface, w, h)
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        currentHolder = holder
        lastWidth = width.coerceAtLeast(1)
        lastHeight = height.coerceAtLeast(1)
        if (lifecyclePaused) return
        val scale = densityProvider().coerceAtLeast(1f)
        if (!attached.get()) {
            attachSurfaceLocked(holder.surface, lastWidth, lastHeight)
        } else {
            runCatching { UnbezelNative.nativeResizeVideoSurface(lastWidth, lastHeight, scale) }
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        if (currentHolder === holder) {
            currentHolder = null
        }
        detachSync()
    }

    fun onLifecyclePause() {
        lifecyclePaused = true
        detachSync()
    }

    fun onLifecycleResume() {
        lifecyclePaused = false
        val holder = currentHolder ?: return
        val surface = holder.surface
        if (surface != null && surface.isValid && !attached.get()) {
            val frame = holder.surfaceFrame
            val w = (frame?.width()?.takeIf { it > 0 } ?: lastWidth).coerceAtLeast(1)
            val h = (frame?.height()?.takeIf { it > 0 } ?: lastHeight).coerceAtLeast(1)
            attachSurfaceLocked(surface, w, h)
        }
    }

    /**
     * Synchronously releases every held remote input and drains/detaches the GPU surface BEFORE
     * returning (`MobileLifecycle.tla::NoGpuSubmitAfterDetach`). Idempotent across repeated calls.
     */
    fun detachSync() {
        onReleaseAllInput()
        releaseSurfaceTexture()
        val wasAttached = attached.getAndSet(false)
        if (wasAttached || UnbezelState.videoSurfaceAttached.value) {
            runCatching { UnbezelNative.nativeDetachVideoSurface() }
            UnbezelState.setVideoSurfaceAttached(false)
            onSurfaceReadyChanged(false)
        }
    }

    private fun attachSurfaceLocked(surface: Surface?, width: Int, height: Int) {
        if (surface == null || !surface.isValid) return
        lastWidth = width.coerceAtLeast(1)
        lastHeight = height.coerceAtLeast(1)
        val scale = densityProvider().coerceAtLeast(1f)
        val ok = runCatching {
            UnbezelNative.nativeAttachVideoSurface(
                surface = surface,
                width = lastWidth,
                height = lastHeight,
                scale = scale,
                externalTexId = externalTexId,
            )
        }.getOrDefault(false)
        attached.set(ok)
        UnbezelState.setVideoSurfaceAttached(ok)
        if (ok) {
            pushOesTransform(if (oesSurfaceTexture != null) oesMatrix else IDENTITY_MAT4)
        }
        onSurfaceReadyChanged(ok)
    }
}

/**
 * Full-screen zero-copy `SurfaceView` composable bound directly to Rust `AndroidGlesPresenter`
 * and driven by a 60/120 Hz `Choreographer.FrameCallback` VBlank PLL feed.
 */
@Composable
internal fun ZeroCopyRemoteVideoSurface(
    modifier: Modifier = Modifier,
    viewport: ViewportTransformState,
    onReleaseAllInput: () -> Unit,
    onSurfaceReadyChanged: (Boolean) -> Unit = {},
) {
    val context = LocalContext.current
    val density = LocalDensity.current.density
    val lifecycleOwner = LocalLifecycleOwner.current
    val latestRelease = rememberUpdatedState(onReleaseAllInput)
    val latestSurfaceChanged = rememberUpdatedState(onSurfaceReadyChanged)
    val latestDensity = rememberUpdatedState(density)

    val controller = remember {
        AndroidVideoSurfaceController(
            densityProvider = { latestDensity.value },
            onReleaseAllInput = { latestRelease.value.invoke() },
            onSurfaceReadyChanged = { latestSurfaceChanged.value.invoke(it) },
        )
    }

    // Push viewport transform (1.0x-4.0x zoom/pan + 2.2x GPU loupe) to GLES3 presenter immediately.
    val clamped = viewport.clamped()
    DisposableEffect(
        clamped.zoom,
        clamped.panX,
        clamped.panY,
        clamped.magnifierActive,
        clamped.magnifierX,
        clamped.magnifierY,
        clamped.magnifierZoom,
    ) {
        UnbezelState.setViewportTransform(
            zoom = clamped.zoom,
            panX = clamped.panX,
            panY = clamped.panY,
            magnifierActive = clamped.magnifierActive,
            magnifierX = clamped.magnifierX,
            magnifierY = clamped.magnifierY,
            magnifierZoom = clamped.magnifierZoom,
        )
        onDispose {}
    }

    // Choreographer 60/120Hz hardware VBlank reporter for closed-loop Rust VsyncPll pacing.
    DisposableEffect(lifecycleOwner, context) {
        val choreographer = Choreographer.getInstance()
        val running = AtomicBoolean(true)
        val resolvePeriodUs: () -> Long = {
            val hz = runCatching {
                val dm = context.getSystemService(DisplayManager::class.java)
                val display = dm?.getDisplay(Display.DEFAULT_DISPLAY)
                display?.refreshRate?.takeIf { it in 24f..240f }
            }.getOrNull() ?: 60f
            (1_000_000.0 / hz.toDouble()).roundToLong().coerceIn(4_000L, 42_000L)
        }
        val frameCallback = object : Choreographer.FrameCallback {
            override fun doFrame(frameTimeNanos: Long) {
                if (!running.get()) return
                val tsUs = (frameTimeNanos / 1_000L).coerceAtLeast(0L)
                UnbezelState.reportVblank(tsUs, resolvePeriodUs())
                choreographer.postFrameCallback(this)
            }
        }
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> {
                    controller.onLifecycleResume()
                    if (running.compareAndSet(false, true)) {
                        choreographer.postFrameCallback(frameCallback)
                    }
                }
                Lifecycle.Event.ON_PAUSE, Lifecycle.Event.ON_STOP -> {
                    running.set(false)
                    choreographer.removeFrameCallback(frameCallback)
                    controller.onLifecyclePause()
                }
                else -> Unit
            }
        }
        choreographer.postFrameCallback(frameCallback)
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            running.set(false)
            choreographer.removeFrameCallback(frameCallback)
            lifecycleOwner.lifecycle.removeObserver(observer)
            controller.detachSync()
        }
    }

    AndroidView(
        modifier = modifier.fillMaxSize(),
        factory = { ctx ->
            SurfaceView(ctx).apply {
                setZOrderMediaOverlay(false)
                holder.setFormat(PixelFormat.RGBA_8888)
                setBackgroundColor(AndroidColor.parseColor("#0F131C"))
                holder.addCallback(controller)
            }
        },
        onRelease = { sv ->
            sv.holder.removeCallback(controller)
            controller.detachSync()
        },
    )
}

/**
 * Manages full-screen immersive edge-to-edge system bars (hiding status + navigation bars on
 * portrait and landscape) and `FLAG_KEEP_SCREEN_ON` while viewing a remote desktop, restoring
 * both unconditionally on exit or background (`ON_PAUSE` / `ON_STOP` / `onDispose`).
 */
@Composable
internal fun RemoteWindowImmersionEffect() {
    val view = LocalView.current
    val lifecycleOwner = LocalLifecycleOwner.current

    DisposableEffect(view, lifecycleOwner) {
        val window = (view.context as? Activity)?.window
        val applyImmersion: () -> Unit = {
            if (window != null) {
                window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                WindowCompat.getInsetsController(window, view).apply {
                    isAppearanceLightStatusBars = false
                    isAppearanceLightNavigationBars = false
                    systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                    hide(WindowInsetsCompat.Type.systemBars())
                }
            }
        }
        val restoreWindow: () -> Unit = {
            if (window != null) {
                window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                WindowCompat.getInsetsController(window, view).apply {
                    show(WindowInsetsCompat.Type.systemBars())
                    isAppearanceLightStatusBars = true
                    isAppearanceLightNavigationBars = true
                }
            }
        }

        applyImmersion()
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> applyImmersion()
                Lifecycle.Event.ON_PAUSE, Lifecycle.Event.ON_STOP -> {
                    window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                }
                else -> Unit
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            restoreWindow()
        }
    }
}

/** Returns the active display refresh rate in Hz (for diagnostics / pacing). */
internal fun resolveDisplayRefreshRateHz(context: Context): Float = runCatching {
    context.getSystemService(DisplayManager::class.java)
        ?.getDisplay(Display.DEFAULT_DISPLAY)
        ?.refreshRate
        ?.takeIf { it in 24f..240f }
}.getOrNull() ?: 60f
