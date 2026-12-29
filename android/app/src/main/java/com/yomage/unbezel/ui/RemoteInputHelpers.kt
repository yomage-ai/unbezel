package com.yomage.unbezel.ui

import android.view.KeyEvent
import com.yomage.unbezel.RemoteScreenshotFrame

/** Pure helpers for low-latency remote trackpad, hardware keyboard, and escape chord handling. */
internal object RemoteInputHelpers {
    const val DOUBLE_ESCAPE_WINDOW_MS = 400L

    /**
     * Enforces DESIGN.md frame-gated remote control: interactive input stays locked until the
     * current target route has delivered a confirmed frame for the active session (live USP or
     * PNG fallback) and is neither connecting nor waking.
     */
    fun canControlRemote(
        activeRoute: String?,
        viewOnly: Boolean,
        interactive: Boolean,
        streamConnecting: Boolean,
        streamWaking: Boolean,
        streamSessionId: Long,
        frame: RemoteScreenshotFrame?,
        remoteFrameSeq: Long,
    ): Boolean {
        if (activeRoute == null || viewOnly || !interactive || streamConnecting || streamWaking) {
            return false
        }
        if (frame == null || frame.route != activeRoute || remoteFrameSeq <= 0L) {
            return false
        }
        return if (frame.isUspLive) {
            streamSessionId == 0L || frame.sessionId == 0L || frame.sessionId == streamSessionId
        } else {
            frame.frameSeq == remoteFrameSeq
        }
    }

    /**
     * Applies relative touch drag deltas in viewport pixels to normalized `(0..1)` remote cursor
     * coordinates with mild pointer acceleration so fine adjustments stay accurate while fast swipes
     * traverse wide desktop monitors smoothly.
     */
    fun applyTrackpadDelta(
        cursorX: Float,
        cursorY: Float,
        dxPx: Float,
        dyPx: Float,
        viewportWidthPx: Float,
        viewportHeightPx: Float,
        sensitivity: Float = 1.35f,
    ): Pair<Float, Float> {
        val w = viewportWidthPx.coerceAtLeast(1f)
        val h = viewportHeightPx.coerceAtLeast(1f)
        val speed = kotlin.math.hypot(dxPx.toDouble(), dyPx.toDouble()).toFloat()
        val gain = sensitivity * when {
            speed < 4f -> 0.72f
            speed > 28f -> 1.35f
            else -> 1.0f
        }
        val nx = (cursorX + (dxPx * gain) / w).coerceIn(0f, 1f)
        val ny = (cursorY + (dyPx * gain) / h).coerceIn(0f, 1f)
        return nx to ny
    }

    /** Tracks consecutive Escape presses within [windowMs] (`Esc × 2` release/exit). */
    class DoubleEscapeDetector(private val windowMs: Long = DOUBLE_ESCAPE_WINDOW_MS) {
        private var lastEscapeAtMs: Long = -1L

        fun onEscapePressed(nowMs: Long): Boolean {
            val triggered = lastEscapeAtMs >= 0L && (nowMs - lastEscapeAtMs) in 0L..windowMs
            lastEscapeAtMs = if (triggered) -1L else nowMs
            return triggered
        }

        fun reset() {
            lastEscapeAtMs = -1L
        }
    }

    /** Maps an Android hardware [KeyEvent] keyCode to canonical Rust `unbezel_core::KeyCode` name. */
    fun mapAndroidKeyCodeToCanonical(keyCode: Int): String? = when (keyCode) {
        KeyEvent.KEYCODE_A -> "KeyA"
        KeyEvent.KEYCODE_B -> "KeyB"
        KeyEvent.KEYCODE_C -> "KeyC"
        KeyEvent.KEYCODE_D -> "KeyD"
        KeyEvent.KEYCODE_E -> "KeyE"
        KeyEvent.KEYCODE_F -> "KeyF"
        KeyEvent.KEYCODE_G -> "KeyG"
        KeyEvent.KEYCODE_H -> "KeyH"
        KeyEvent.KEYCODE_I -> "KeyI"
        KeyEvent.KEYCODE_J -> "KeyJ"
        KeyEvent.KEYCODE_K -> "KeyK"
        KeyEvent.KEYCODE_L -> "KeyL"
        KeyEvent.KEYCODE_M -> "KeyM"
        KeyEvent.KEYCODE_N -> "KeyN"
        KeyEvent.KEYCODE_O -> "KeyO"
        KeyEvent.KEYCODE_P -> "KeyP"
        KeyEvent.KEYCODE_Q -> "KeyQ"
        KeyEvent.KEYCODE_R -> "KeyR"
        KeyEvent.KEYCODE_S -> "KeyS"
        KeyEvent.KEYCODE_T -> "KeyT"
        KeyEvent.KEYCODE_U -> "KeyU"
        KeyEvent.KEYCODE_V -> "KeyV"
        KeyEvent.KEYCODE_W -> "KeyW"
        KeyEvent.KEYCODE_X -> "KeyX"
        KeyEvent.KEYCODE_Y -> "KeyY"
        KeyEvent.KEYCODE_Z -> "KeyZ"
        KeyEvent.KEYCODE_0 -> "Digit0"
        KeyEvent.KEYCODE_1 -> "Digit1"
        KeyEvent.KEYCODE_2 -> "Digit2"
        KeyEvent.KEYCODE_3 -> "Digit3"
        KeyEvent.KEYCODE_4 -> "Digit4"
        KeyEvent.KEYCODE_5 -> "Digit5"
        KeyEvent.KEYCODE_6 -> "Digit6"
        KeyEvent.KEYCODE_7 -> "Digit7"
        KeyEvent.KEYCODE_8 -> "Digit8"
        KeyEvent.KEYCODE_9 -> "Digit9"
        KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> "Enter"
        KeyEvent.KEYCODE_ESCAPE -> "Escape"
        KeyEvent.KEYCODE_DEL -> "Backspace"
        KeyEvent.KEYCODE_FORWARD_DEL -> "Delete"
        KeyEvent.KEYCODE_TAB -> "Tab"
        KeyEvent.KEYCODE_SPACE -> "Space"
        KeyEvent.KEYCODE_MINUS, KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> "Minus"
        KeyEvent.KEYCODE_EQUALS, KeyEvent.KEYCODE_NUMPAD_EQUALS -> "Equal"
        KeyEvent.KEYCODE_LEFT_BRACKET -> "BracketLeft"
        KeyEvent.KEYCODE_RIGHT_BRACKET -> "BracketRight"
        KeyEvent.KEYCODE_BACKSLASH -> "Backslash"
        KeyEvent.KEYCODE_SEMICOLON -> "Semicolon"
        KeyEvent.KEYCODE_APOSTROPHE -> "Quote"
        KeyEvent.KEYCODE_GRAVE -> "Grave"
        KeyEvent.KEYCODE_COMMA, KeyEvent.KEYCODE_NUMPAD_COMMA -> "Comma"
        KeyEvent.KEYCODE_PERIOD, KeyEvent.KEYCODE_NUMPAD_DOT -> "Period"
        KeyEvent.KEYCODE_SLASH, KeyEvent.KEYCODE_NUMPAD_DIVIDE -> "Slash"
        KeyEvent.KEYCODE_CAPS_LOCK -> "CapsLock"
        KeyEvent.KEYCODE_DPAD_UP -> "ArrowUp"
        KeyEvent.KEYCODE_DPAD_DOWN -> "ArrowDown"
        KeyEvent.KEYCODE_DPAD_LEFT -> "ArrowLeft"
        KeyEvent.KEYCODE_DPAD_RIGHT -> "ArrowRight"
        KeyEvent.KEYCODE_MOVE_HOME -> "Home"
        KeyEvent.KEYCODE_MOVE_END -> "End"
        KeyEvent.KEYCODE_PAGE_UP -> "PageUp"
        KeyEvent.KEYCODE_PAGE_DOWN -> "PageDown"
        KeyEvent.KEYCODE_INSERT -> "Insert"
        KeyEvent.KEYCODE_CTRL_LEFT -> "ControlLeft"
        KeyEvent.KEYCODE_CTRL_RIGHT -> "ControlRight"
        KeyEvent.KEYCODE_ALT_LEFT -> "AltLeft"
        KeyEvent.KEYCODE_ALT_RIGHT -> "AltRight"
        KeyEvent.KEYCODE_SHIFT_LEFT -> "ShiftLeft"
        KeyEvent.KEYCODE_SHIFT_RIGHT -> "ShiftRight"
        KeyEvent.KEYCODE_META_LEFT -> "MetaLeft"
        KeyEvent.KEYCODE_META_RIGHT -> "MetaRight"
        KeyEvent.KEYCODE_F1 -> "F1"
        KeyEvent.KEYCODE_F2 -> "F2"
        KeyEvent.KEYCODE_F3 -> "F3"
        KeyEvent.KEYCODE_F4 -> "F4"
        KeyEvent.KEYCODE_F5 -> "F5"
        KeyEvent.KEYCODE_F6 -> "F6"
        KeyEvent.KEYCODE_F7 -> "F7"
        KeyEvent.KEYCODE_F8 -> "F8"
        KeyEvent.KEYCODE_F9 -> "F9"
        KeyEvent.KEYCODE_F10 -> "F10"
        KeyEvent.KEYCODE_F11 -> "F11"
        KeyEvent.KEYCODE_F12 -> "F12"
        else -> null
    }
}
