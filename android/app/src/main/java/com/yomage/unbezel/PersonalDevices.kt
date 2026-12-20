package com.yomage.unbezel

import org.json.JSONArray
import org.json.JSONObject

data class PersonalMember(
    val fingerprint: String, val name: String, val code: String, val paused: Boolean, val input: Boolean, val route: String?
) {
    val state get() = if (paused) "已暂停" else if (route == null) "离线" else "在线"
    val label get() = "$name · ${code.takeLast(4)}"
}

data class PersonalInvitation(val token: Long, val name: String, val code: String)

/** Updated on the main thread. A route belongs to one authenticated connection. */
object PersonalDevices {
    var joined = false
    var pairing = false
    var blocked = false
    var updates: JSONObject? = null
    var remaining = 0
    var pending: PersonalInvitation? = null
    var members = emptyList<PersonalMember>()
    var fileTarget: String? = null
    var viewTarget: String? = null
        set(value) {
            if (field != value) {
                ++screenRequest
                UnbezelState.clearRemotePreview()
                field = value
            }
        }
    var screenRequest = 0L
    var clipboard: String? = null
    var clipboardAuto = false
    var clipboardMaterialized = false
    var clipboardCanPullText = false
    val offers = mutableMapOf<Long, String>()
    val online get() = members.filter { it.route != null }
    val count get() = "共 ${members.size + 1} 台，${online.size + 1} 台在线"
    val connected get() = online.isNotEmpty()
    val recipient get() = fileTarget
    val viewOnly get() = viewTarget != null && online.none { it.route == viewTarget && it.input }
    val preview get() = viewTarget != null

    fun command(action: String, vararg fields: Pair<String, Any>): Boolean {
        val request = JSONObject().put("action", action)
        for ((key, value) in fields) request.put(key, value)
        val result = JSONObject(UnbezelNative.nativePersonal(request.toString()))
        if (result.optBoolean("ok")) return true
        UnbezelState.emitNotice("error", result.optString("error", "操作失败"))
        return false
    }

    fun nearby(peers: List<DiscoveredDesktopPeer>) {
        val values = JSONArray()
        for (peer in peers) {
            if (peer.fingerprint.isNotBlank() && peer.fingerprint != "unknown") {
                values.put(JSONObject().put("code", peer.fingerprint).put("addr", peer.addr))
            }
        }
        command("nearby", "peers" to values)
    }

    fun isCurrentScreen(obj: JSONObject): Boolean {
        if (obj.optString("type") != "personal") return false
        return obj.optString("route") == viewTarget && obj.optLong("request_id") == screenRequest
    }

    fun applyRoster(obj: JSONObject) {
        val previous = connected
        val list = obj.getJSONArray("members")
        members = List(list.length()) { index ->
            val entry = list.getJSONObject(index)
            PersonalMember(entry.getString("fingerprint"), entry.getString("name"), entry.getString("code"),
                entry.getBoolean("paused"), entry.getBoolean("input"), if (entry.isNull("route")) null else entry.getString("route"))
        }
        joined = obj.getBoolean("joined")
        blocked = obj.getBoolean("blocked")
        remaining = obj.getInt("remaining")
        updates = obj.optJSONObject("updates")
        pairing = obj.getBoolean("pairing")
        pending = obj.optJSONObject("pending")?.let {
            PersonalInvitation(it.getLong("token"), it.getString("name"), it.getString("code"))
        }
        val active = members.mapNotNull { it.route }.toSet()
        if (fileTarget !in active) fileTarget = null
        if (viewTarget !in active) viewTarget = null
        offers.entries.removeAll { (token, route) ->
            if (route !in active) UnbezelState.removeParkedShelf(token)
            route !in active
        }
        val token = if (obj.isNull("clipboard")) null else obj.getString("clipboard")
        val autoSync = obj.optBoolean("clipboard_auto", false)
        val materialized = obj.optBoolean("clipboard_materialized", false)
        val mimesJson = obj.optJSONArray("clipboard_mimes")
        val hasPlainText = if (mimesJson == null) {
            token != null
        } else {
            (0 until mimesJson.length()).any { mimesJson.optString(it) == "text/plain" }
        }
        val canPullText = token != null && hasPlainText
        val changed = previous != connected
            || clipboard != token
            || clipboardAuto != autoSync
            || clipboardMaterialized != materialized
            || clipboardCanPullText != canPullText
        if (changed) {
            UnbezelState.clipboardStatus = when {
                !connected -> "等待设备上线"
                token == null -> "已连接，自动同步在线个人设备剪贴板"
                materialized && autoSync -> "已自动同步到本机剪贴板"
                materialized -> "已复制到本机剪贴板"
                autoSync -> "已收到新剪贴板，正自动同步到本机"
                canPullText -> "远端文本较大，可手动拉取到本机"
                else -> "远端复制了非文本内容（暂不支持自动同步到手机）"
            }
        }
        clipboard = token
        clipboardAuto = autoSync
        clipboardMaterialized = materialized
        clipboardCanPullText = canPullText
    }

    fun stop() {
        updates = null
        fileTarget = null
        viewTarget = null
        members = emptyList()
        pending = null
        clipboard = null
        clipboardAuto = false
        clipboardMaterialized = false
        clipboardCanPullText = false
        offers.clear()
        UnbezelState.clearParkedShelf()
        UnbezelState.clearRemotePreview()
    }
}
