package com.yomage.unbezel

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.Context
import android.content.Intent
import android.graphics.Path
import android.graphics.Rect
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.view.accessibility.AccessibilityNodeInfo
import org.json.JSONArray
import org.json.JSONObject
import org.xmlpull.v1.XmlPullParser
import org.xmlpull.v1.XmlPullParserFactory
import java.io.StringReader
import java.util.concurrent.atomic.AtomicInteger

/**
 * Pure & Accessibility-backed helpers for Default Mode semantic UI tree inspection and actions
 * (plus XML parser for built-in Enhanced Mode `uiautomator dump` fallback when active).
 */
object AndroidUiAutomation {
    private const val MAX_TREE_NODES = 600
    private const val MAX_TEXT_CHARS = 512

    data class NodeSelector(
        val viewId: String?,
        val text: String?,
        val contentDesc: String?,
        val index: Int,
    ) {
        fun isEmpty(): Boolean =
            viewId.isNullOrBlank() && text.isNullOrBlank() && contentDesc.isNullOrBlank()
    }

    internal fun matchesSelector(
        viewId: String?,
        text: String?,
        contentDesc: String?,
        selector: NodeSelector,
    ): Boolean {
        if (selector.isEmpty()) return false
        if (!selector.viewId.isNullOrBlank()) {
            val wanted = selector.viewId.trim()
            val actual = viewId.orEmpty()
            val matched = actual.equals(wanted, ignoreCase = true) ||
                actual.endsWith(":id/$wanted", ignoreCase = true) ||
                actual.endsWith("/$wanted", ignoreCase = true)
            if (!matched) return false
        }
        if (!selector.text.isNullOrBlank()) {
            val wanted = selector.text.trim()
            val actual = text.orEmpty()
            if (!actual.contains(wanted, ignoreCase = true)) return false
        }
        if (!selector.contentDesc.isNullOrBlank()) {
            val wanted = selector.contentDesc.trim()
            val actual = contentDesc.orEmpty()
            if (!actual.contains(wanted, ignoreCase = true)) return false
        }
        return true
    }

    fun dumpAccessibilityTreeJson(
        service: AccessibilityService,
        displayWidth: Int,
        displayHeight: Int,
        maxDepth: Int,
        includeInvisible: Boolean,
    ): String {
        val clampedDepth = maxDepth.coerceIn(1, 32)
        val counter = AtomicInteger(0)
        val nodesArray = JSONArray()
        var foregroundPkg: String? = null

        val roots = collectActiveRoots(service)
        try {
            for (root in roots) {
                if (foregroundPkg == null) {
                    val pkg = root.packageName?.toString()?.takeIf { it.isNotBlank() }
                    if (pkg != null && pkg != "com.android.systemui") {
                        foregroundPkg = pkg
                    }
                }
                val serialized = serializeNode(
                    node = root,
                    depth = 0,
                    maxDepth = clampedDepth,
                    includeInvisible = includeInvisible,
                    counter = counter,
                )
                if (serialized != null) {
                    nodesArray.put(serialized)
                }
                if (counter.get() >= MAX_TREE_NODES) break
            }
            if (foregroundPkg == null) {
                foregroundPkg = roots.firstOrNull()?.packageName?.toString()?.takeIf { it.isNotBlank() }
            }
        } finally {
            for (root in roots) {
                runCatching { root.recycle() }
            }
        }

        return JSONObject().apply {
            put("request_id", 0)
            put("ok", true)
            if (foregroundPkg != null) put("foreground_package", foregroundPkg)
            put("display_width", displayWidth.coerceAtLeast(1))
            put("display_height", displayHeight.coerceAtLeast(1))
            put("nodes", nodesArray)
        }.toString()
    }

    private fun collectActiveRoots(service: AccessibilityService): List<AccessibilityNodeInfo> {
        val result = mutableListOf<AccessibilityNodeInfo>()
        val wins = runCatching { service.windows }.getOrNull().orEmpty()
        for (win in wins) {
            val root = runCatching { win.root }.getOrNull() ?: continue
            result.add(root)
        }
        if (result.isEmpty()) {
            service.rootInActiveWindow?.let { result.add(it) }
        }
        return result
    }

    private fun serializeNode(
        node: AccessibilityNodeInfo,
        depth: Int,
        maxDepth: Int,
        includeInvisible: Boolean,
        counter: AtomicInteger,
    ): JSONObject? {
        if (depth > maxDepth || counter.get() >= MAX_TREE_NODES) return null
        val visible = runCatching { node.isVisibleToUser }.getOrDefault(true)
        if (!includeInvisible && !visible) return null

        val id = counter.incrementAndGet()
        val rect = Rect()
        node.getBoundsInScreen(rect)
        val children = JSONArray()
        if (depth < maxDepth && counter.get() < MAX_TREE_NODES) {
            val childCount = node.childCount
            for (i in 0 until childCount) {
                if (counter.get() >= MAX_TREE_NODES) break
                val child = node.getChild(i) ?: continue
                try {
                    val childJson = serializeNode(
                        node = child,
                        depth = depth + 1,
                        maxDepth = maxDepth,
                        includeInvisible = includeInvisible,
                        counter = counter,
                    )
                    if (childJson != null) children.put(childJson)
                } finally {
                    runCatching { child.recycle() }
                }
            }
        }

        return JSONObject().apply {
            put("id", id)
            put("class_name", node.className?.toString().orEmpty())
            node.packageName?.toString()?.takeIf { it.isNotBlank() }?.let { put("package_name", it) }
            node.viewIdResourceName?.takeIf { it.isNotBlank() }?.let { put("view_id", it) }
            node.text?.toString()?.takeIf { it.isNotEmpty() }?.let { put("text", it.take(MAX_TEXT_CHARS)) }
            node.contentDescription?.toString()?.takeIf { it.isNotEmpty() }?.let {
                put("content_desc", it.take(MAX_TEXT_CHARS))
            }
            put("bounds", JSONArray().apply {
                put(rect.left)
                put(rect.top)
                put(rect.right)
                put(rect.bottom)
            })
            put("clickable", node.isClickable)
            put("editable", node.isEditable)
            put("scrollable", node.isScrollable)
            put("checkable", node.isCheckable)
            put("checked", node.isChecked)
            put("enabled", node.isEnabled)
            put("focused", node.isFocused)
            put("selected", node.isSelected)
            put("visible", visible)
            if (children.length() > 0) {
                put("children", children)
            }
        }
    }

    /**
     * Parses `uiautomator dump` XML output into the exact JSON schema expected by Rust `UiTreeResponse`.
     * Used in built-in Enhanced Mode when AccessibilityService is disabled.
     */
    fun parseUiautomatorXmlToTreeJson(
        xml: String,
        displayWidth: Int,
        displayHeight: Int,
        maxDepth: Int,
    ): String {
        val trimmed = xml.substringAfter("<?xml", missingDelimiterValue = "").let {
            if (it.isEmpty()) xml.trim() else "<?xml$it"
        }
        val factory = XmlPullParserFactory.newInstance()
        val parser = factory.newPullParser()
        parser.setInput(StringReader(trimmed))

        val clampedDepth = maxDepth.coerceIn(1, 32)
        val counter = AtomicInteger(0)
        val rootNodes = JSONArray()
        val stack = ArrayDeque<Pair<Int, JSONObject>>()
        var foregroundPkg: String? = null

        var event = parser.eventType
        while (event != XmlPullParser.END_DOCUMENT) {
            when (event) {
                XmlPullParser.START_TAG -> if (parser.name == "node") {
                    val depth = stack.size
                    if (depth <= clampedDepth && counter.get() < MAX_TREE_NODES) {
                        val pkg = parser.getAttributeValue(null, "package").orEmpty()
                        if (foregroundPkg == null && pkg.isNotBlank() && pkg != "com.android.systemui") {
                            foregroundPkg = pkg
                        }
                        val bounds = parseBoundsString(parser.getAttributeValue(null, "bounds").orEmpty())
                        val obj = JSONObject().apply {
                            put("id", counter.incrementAndGet())
                            put("class_name", parser.getAttributeValue(null, "class").orEmpty())
                            if (pkg.isNotBlank()) put("package_name", pkg)
                            parser.getAttributeValue(null, "resource-id")?.takeIf { it.isNotBlank() }
                                ?.let { put("view_id", it) }
                            parser.getAttributeValue(null, "text")?.takeIf { it.isNotEmpty() }
                                ?.let { put("text", it.take(MAX_TEXT_CHARS)) }
                            parser.getAttributeValue(null, "content-desc")?.takeIf { it.isNotEmpty() }
                                ?.let { put("content_desc", it.take(MAX_TEXT_CHARS)) }
                            put("bounds", JSONArray().apply {
                                put(bounds[0]); put(bounds[1]); put(bounds[2]); put(bounds[3])
                            })
                            put("clickable", parser.getAttributeValue(null, "clickable") == "true")
                            put(
                                "editable",
                                parser.getAttributeValue(null, "class")?.contains("EditText") == true
                            )
                            put("scrollable", parser.getAttributeValue(null, "scrollable") == "true")
                            put("checkable", parser.getAttributeValue(null, "checkable") == "true")
                            put("checked", parser.getAttributeValue(null, "checked") == "true")
                            put("enabled", parser.getAttributeValue(null, "enabled") != "false")
                            put("focused", parser.getAttributeValue(null, "focused") == "true")
                            put("selected", parser.getAttributeValue(null, "selected") == "true")
                            put("visible", true)
                        }
                        if (stack.isEmpty()) {
                            rootNodes.put(obj)
                        } else {
                            val parent = stack.last().second
                            val arr = parent.optJSONArray("children") ?: JSONArray().also {
                                parent.put("children", it)
                            }
                            arr.put(obj)
                        }
                        stack.addLast(depth to obj)
                    } else {
                        stack.addLast(depth to JSONObject())
                    }
                }
                XmlPullParser.END_TAG -> if (parser.name == "node" && stack.isNotEmpty()) {
                    stack.removeLast()
                }
            }
            event = parser.next()
        }

        return JSONObject().apply {
            put("request_id", 0)
            put("ok", true)
            if (foregroundPkg != null) put("foreground_package", foregroundPkg)
            put("display_width", displayWidth.coerceAtLeast(1))
            put("display_height", displayHeight.coerceAtLeast(1))
            put("nodes", rootNodes)
        }.toString()
    }

    internal fun parseBoundsString(raw: String): IntArray {
        val m = Regex("""\[(-?\d+),(-?\d+)]\[(-?\d+),(-?\d+)]""").find(raw)
            ?: return intArrayOf(0, 0, 0, 0)
        return intArrayOf(
            m.groupValues[1].toIntOrNull() ?: 0,
            m.groupValues[2].toIntOrNull() ?: 0,
            m.groupValues[3].toIntOrNull() ?: 0,
            m.groupValues[4].toIntOrNull() ?: 0,
        )
    }

    fun executeActionWithAccessibility(
        service: AccessibilityService,
        actionJson: String,
        displayWidth: Int,
        displayHeight: Int,
        onTapFallback: (Float, Float) -> Unit,
        onComplete: (Boolean, String) -> Unit,
    ) {
        val obj = runCatching { JSONObject(actionJson) }.getOrNull()
        if (obj == null) {
            onComplete(false, "invalid ui action json")
            return
        }
        when (obj.optString("kind")) {
            "click_node" -> {
                val sel = parseSelector(obj)
                if (sel.isEmpty()) {
                    onComplete(false, "click_node requires at least one of view_id, text, or content_desc")
                    return
                }
                val match = findMatchingNode(service, sel)
                if (match == null) {
                    onComplete(false, "no matching UI node found for selector")
                    return
                }
                try {
                    val clicked = performClickOnSelfOrParent(match)
                    if (!clicked) {
                        val rect = Rect()
                        match.getBoundsInScreen(rect)
                        if (!rect.isEmpty) {
                            onTapFallback(rect.exactCenterX(), rect.exactCenterY())
                            onComplete(true, "")
                        } else {
                            onComplete(false, "matched node is not clickable and has empty bounds")
                        }
                    } else {
                        onComplete(true, "")
                    }
                } finally {
                    runCatching { match.recycle() }
                }
            }
            "set_text" -> {
                val sel = parseSelector(obj)
                val value = obj.optString("value", "")
                val target = if (sel.isEmpty()) {
                    service.rootInActiveWindow?.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
                } else {
                    findMatchingNode(service, sel)
                }
                if (target == null) {
                    onComplete(false, "no matching or focused editable UI node found")
                    return
                }
                try {
                    target.performAction(AccessibilityNodeInfo.ACTION_FOCUS)
                    val args = Bundle().apply {
                        putCharSequence(
                            AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                            value,
                        )
                    }
                    val ok = target.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
                    onComplete(ok, if (ok) "" else "ACTION_SET_TEXT rejected by target node")
                } finally {
                    runCatching { target.recycle() }
                }
            }
            "scroll_node" -> {
                val sel = parseSelector(obj)
                val direction = obj.optString("direction", "forward")
                val actionId = if (direction == "backward") {
                    AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD
                } else {
                    AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
                }
                val target = if (sel.isEmpty()) {
                    findFirstScrollable(service)
                } else {
                    findMatchingNode(service, sel)
                }
                if (target == null) {
                    onComplete(false, "no scrollable UI node found")
                    return
                }
                try {
                    val ok = performScrollOnSelfOrParent(target, actionId)
                    onComplete(ok, if (ok) "" else "scroll action rejected by target node")
                } finally {
                    runCatching { target.recycle() }
                }
            }
            "global_action" -> {
                val act = obj.optString("action")
                val code = when (act) {
                    "back" -> AccessibilityService.GLOBAL_ACTION_BACK
                    "home" -> AccessibilityService.GLOBAL_ACTION_HOME
                    "recents" -> AccessibilityService.GLOBAL_ACTION_RECENTS
                    "notifications" -> AccessibilityService.GLOBAL_ACTION_NOTIFICATIONS
                    "quick_settings" -> AccessibilityService.GLOBAL_ACTION_QUICK_SETTINGS
                    "power_dialog" -> AccessibilityService.GLOBAL_ACTION_POWER_DIALOG
                    "lock_screen" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                        AccessibilityService.GLOBAL_ACTION_LOCK_SCREEN
                    } else {
                        onComplete(false, "lock_screen requires Android 9+ (API 28)")
                        return
                    }
                    "wake_screen" -> {
                        onComplete(false, "wake_screen requires Android Enhanced Mode")
                        return
                    }
                    else -> {
                        onComplete(false, "unknown global_action `$act`")
                        return
                    }
                }
                val ok = service.performGlobalAction(code)
                onComplete(ok, if (ok) "" else "performGlobalAction($act) returned false")
            }
            "open_app" -> {
                val pkg = obj.optString("package").trim()
                val err = launchAppByPackage(service, pkg)
                onComplete(err == null, err.orEmpty())
            }
            "open_url" -> {
                val url = obj.optString("url").trim()
                val err = openUrlIntent(service, url)
                onComplete(err == null, err.orEmpty())
            }
            "pinch" -> {
                val cx = obj.optDouble("center_x_px", displayWidth * 0.5).toFloat()
                val cy = obj.optDouble("center_y_px", displayHeight * 0.5).toFloat()
                val startDist = obj.optDouble("start_distance_px", 160.0).toFloat().coerceAtLeast(20f)
                val endDist = obj.optDouble("end_distance_px", 420.0).toFloat().coerceAtLeast(20f)
                val durationMs = obj.optLong("duration_ms", 300L).coerceIn(60L, 4_000L)
                dispatchPinchGesture(service, cx, cy, startDist, endDist, durationMs, displayWidth, displayHeight, onComplete)
            }
            else -> onComplete(false, "unsupported ui action kind `${obj.optString("kind")}`")
        }
    }

    fun launchAppByPackage(context: Context, pkg: String): String? {
        if (pkg.isBlank()) return "package name must not be empty"
        val launch = context.packageManager.getLaunchIntentForPackage(pkg)
            ?: return "cannot find launchable activity for package `$pkg`"
        launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        return runCatching {
            context.startActivity(launch)
            null
        }.getOrElse { "launch `$pkg` failed: ${it.message}" }
    }

    fun openUrlIntent(context: Context, url: String): String? {
        if (url.isBlank()) return "url must not be empty"
        val intent = Intent(Intent.ACTION_VIEW, Uri.parse(url)).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return runCatching {
            context.startActivity(intent)
            null
        }.getOrElse { "open url failed: ${it.message}" }
    }

    private fun parseSelector(obj: JSONObject): NodeSelector = NodeSelector(
        viewId = obj.optString("view_id").takeIf { !obj.isNull("view_id") && it.isNotBlank() },
        text = obj.optString("text").takeIf { !obj.isNull("text") && it.isNotBlank() },
        contentDesc = obj.optString("content_desc").takeIf { !obj.isNull("content_desc") && it.isNotBlank() },
        index = obj.optInt("index", 0).coerceAtLeast(0),
    )

    private fun findMatchingNode(
        service: AccessibilityService,
        selector: NodeSelector,
    ): AccessibilityNodeInfo? {
        val roots = collectActiveRoots(service)
        var seen = 0
        var matched: AccessibilityNodeInfo? = null
        try {
            fun walk(node: AccessibilityNodeInfo): Boolean {
                if (matchesSelector(
                        viewId = node.viewIdResourceName,
                        text = node.text?.toString(),
                        contentDesc = node.contentDescription?.toString(),
                        selector = selector,
                    )
                ) {
                    if (seen == selector.index) {
                        matched = AccessibilityNodeInfo.obtain(node)
                        return true
                    }
                    seen++
                }
                val count = node.childCount
                for (i in 0 until count) {
                    val child = node.getChild(i) ?: continue
                    try {
                        if (walk(child)) return true
                    } finally {
                        runCatching { child.recycle() }
                    }
                }
                return false
            }
            for (root in roots) {
                if (walk(root)) break
            }
        } finally {
            for (root in roots) {
                runCatching { root.recycle() }
            }
        }
        return matched
    }

    private fun findFirstScrollable(service: AccessibilityService): AccessibilityNodeInfo? {
        val roots = collectActiveRoots(service)
        var found: AccessibilityNodeInfo? = null
        try {
            fun walk(node: AccessibilityNodeInfo): Boolean {
                if (node.isScrollable && runCatching { node.isVisibleToUser }.getOrDefault(true)) {
                    found = AccessibilityNodeInfo.obtain(node)
                    return true
                }
                for (i in 0 until node.childCount) {
                    val child = node.getChild(i) ?: continue
                    try {
                        if (walk(child)) return true
                    } finally {
                        runCatching { child.recycle() }
                    }
                }
                return false
            }
            for (root in roots) {
                if (walk(root)) break
            }
        } finally {
            for (root in roots) {
                runCatching { root.recycle() }
            }
        }
        return found
    }

    private fun performClickOnSelfOrParent(node: AccessibilityNodeInfo): Boolean {
        if (node.isClickable && node.performAction(AccessibilityNodeInfo.ACTION_CLICK)) {
            return true
        }
        var parent = node.parent
        var hops = 0
        while (parent != null && hops < 6) {
            val next = parent.parent
            try {
                if (parent.isClickable && parent.performAction(AccessibilityNodeInfo.ACTION_CLICK)) {
                    next?.let { runCatching { it.recycle() } }
                    return true
                }
            } finally {
                runCatching { parent.recycle() }
            }
            parent = next
            hops++
        }
        parent?.let { runCatching { it.recycle() } }
        return false
    }

    private fun performScrollOnSelfOrParent(node: AccessibilityNodeInfo, actionId: Int): Boolean {
        if (node.isScrollable && node.performAction(actionId)) {
            return true
        }
        var parent = node.parent
        var hops = 0
        while (parent != null && hops < 6) {
            val next = parent.parent
            try {
                if (parent.isScrollable && parent.performAction(actionId)) {
                    next?.let { runCatching { it.recycle() } }
                    return true
                }
            } finally {
                runCatching { parent.recycle() }
            }
            parent = next
            hops++
        }
        parent?.let { runCatching { it.recycle() } }
        return false
    }

    private fun dispatchPinchGesture(
        service: AccessibilityService,
        cx: Float,
        cy: Float,
        startDist: Float,
        endDist: Float,
        durationMs: Long,
        displayWidth: Int,
        displayHeight: Int,
        onComplete: (Boolean, String) -> Unit,
    ) {
        val maxX = (displayWidth - 1).coerceAtLeast(1).toFloat()
        val maxY = (displayHeight - 1).coerceAtLeast(1).toFloat()
        val halfStart = startDist * 0.5f
        val halfEnd = endDist * 0.5f

        val p1StartX = (cx - halfStart).coerceIn(1f, maxX - 1f)
        val p1EndX = (cx - halfEnd).coerceIn(1f, maxX - 1f)
        val p2StartX = (cx + halfStart).coerceIn(1f, maxX - 1f)
        val p2EndX = (cx + halfEnd).coerceIn(1f, maxX - 1f)
        val safeY = cy.coerceIn(1f, maxY - 1f)

        val path1 = Path().apply {
            moveTo(p1StartX, safeY)
            lineTo(p1EndX, safeY)
        }
        val path2 = Path().apply {
            moveTo(p2StartX, safeY)
            lineTo(p2EndX, safeY)
        }
        val gesture = GestureDescription.Builder()
            .addStroke(GestureDescription.StrokeDescription(path1, 0L, durationMs))
            .addStroke(GestureDescription.StrokeDescription(path2, 0L, durationMs))
            .build()

        val dispatched = service.dispatchGesture(
            gesture,
            object : AccessibilityService.GestureResultCallback() {
                override fun onCompleted(gestureDescription: GestureDescription?) {
                    onComplete(true, "")
                }

                override fun onCancelled(gestureDescription: GestureDescription?) {
                    onComplete(false, "pinch gesture cancelled by system")
                }
            },
            null,
        )
        if (!dispatched) {
            onComplete(false, "dispatchGesture rejected pinch gesture")
        }
    }
}
