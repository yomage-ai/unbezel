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
    var history = false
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
    val offers = mutableMapOf<Long, String>()
    val online get() = members.filter { it.route != null }
    val count get() = "共 ${members.size + 1} 台，${online.size + 1} 台在线"
    val connected get() = if (history) online.isNotEmpty() else UnbezelState.mode == "connected"
    val recipient get() = if (history) fileTarget else UnbezelState.peerId.takeIf { connected }
    val viewOnly get() = history && viewTarget != null && online.none { it.route == viewTarget && it.input }
    val preview get() = if (history) viewTarget != null else connected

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
        if (obj.optString("type") != "personal") return !history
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
        history = obj.getBoolean("history")
        blocked = obj.getBoolean("blocked")
        remaining = obj.getInt("remaining")
        updates = obj.optJSONObject("updates")
        pairing = obj.getBoolean("pairing")
        pending = obj.optJSONObject("pending")?.let {
            PersonalInvitation(it.getLong("token"), it.getString("name"), it.getString("code"))
        }
        if (!history) return
        val active = members.mapNotNull { it.route }.toSet()
        if (fileTarget !in active) fileTarget = null
        if (viewTarget !in active) viewTarget = null
        offers.entries.removeAll { (token, route) ->
            if (route !in active) UnbezelState.removeParkedShelf(token)
            route !in active
        }
        val token = if (obj.isNull("clipboard")) null else obj.getString("clipboard")
        if (previous != connected || clipboard != token) {
            UnbezelState.clipboardStatus = when {
                !connected -> "等待设备上线"
                token == null -> "可同步到在线的个人设备"
                else -> "有新的剪贴板内容，可复制到本机"
            }
        }
        clipboard = token
    }

    fun stop() {
        updates = null
        fileTarget = null
        viewTarget = null
        members = emptyList()
        pending = null
        clipboard = null
        offers.clear()
        UnbezelState.clearParkedShelf()
        UnbezelState.clearRemotePreview()
    }
}
