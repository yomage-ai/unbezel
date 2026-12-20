package com.yomage.unbezel

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.Base64
import org.json.JSONObject
import java.io.File

internal fun peerTitle(raw: String): String {
    val wrapped = Regex("""^Unbezel (?:\((.+)\)|（(.+)）)$|^Unbezel（(.+)）$""").matchEntire(raw.trim())
    return wrapped?.groupValues?.drop(1)?.firstOrNull { it.isNotBlank() }?.trim() ?: raw
}

internal class MobileCard(row: JSONObject) {
    val key = row.getString("key")
    val circle = row.getString("circle")
    val name = row.optString("name")
    val owner = peerTitle(row.optString("owner"))
    val text = row.optString("text")
    val note = if (row.isNull("note")) "" else row.optString("note")
    val size = row.optLong("size")
    val count = row.optInt("count")
    val mine = row.optBoolean("mine")
    var online = true
    val offline get() = text.isEmpty() && !online && files.isEmpty()
    var preview: Bitmap? = null
    var slot: Int? = null
    var revision = 0L
    var position: Pair<Float, Float>? = null
    var fraction: Double? = null
    var rate = 0L
    var failed = false
    var files = emptyList<File>()
}

internal data class TableParty(val id: String, val circle: String, val label: String, val mine: Boolean)

// Legacy events are scoped to one connection. Local replicas survive peer changes.
internal object MobileBoard {
    val local = TableReplica()
    val legacy = TableReplica()
    val usesLocal get() = PersonalDevices.history || UnbezelState.mode != "connected"
    val current get() = if (usesLocal) local else legacy
    var changed: (() -> Unit)? = null
}

internal class TableReplica {
    var members = emptyList<TableParty>()
    var memberCodes = emptyMap<String, Set<String>>()
    var invitation: JSONObject? = null
    var created: String? = null
    var gateway = false
    var circles = emptyList<Pair<String,String>>()
    var cards = emptyList<MobileCard>()
    var messageCircle: String? = null
    var message = ""
        set(value) { field = value; messageCircle = null }
    var version = 0L

    fun clear() {
        gateway = false
        members = emptyList()
        memberCodes = emptyMap()
        circles = emptyList()
        cards = emptyList()
        message = ""
        version++
        MobileBoard.changed?.invoke()
    }

    fun applyEvent(data: JSONObject) {
        val event = data.optString("event")
        when (event) {
            "invitation" -> invitation = data
            "dismiss" -> if (invitation?.optString("token") == data.optString("token")) invitation = null
            "created" -> created = data.getString("circle")
            "catalog" -> {
                members = data.optJSONArray("members")?.let { list ->
                    List(list.length()) { index ->
                        val row = list.getJSONObject(index)
                        TableParty(row.getString("id"), row.getString("circle"), peerTitle(row.getString("label")), row.getBoolean("mine"))
                    }
                }.orEmpty()
                gateway = data.optBoolean("gateway")
                val pairs = data.getJSONArray("circles")
                circles = (0 until pairs.length()).map {
                    val c = pairs.getJSONArray(it)
                    c.getString(0) to c.getString(1)
                }
                val details = data.optJSONObject("details")
                memberCodes = circles.associate { (id, _) ->
                    val codes = details?.optJSONObject(id)?.optJSONArray("codes")
                    id to if (codes == null) emptySet() else
                        (0 until codes.length()).map { codes.getString(it).uppercase() }.toSet()
                }
                val old = cards.associateBy { it.key }
                val rows = data.getJSONArray("cards")
                cards = (0 until rows.length()).map {
                    val row = rows.getJSONObject(it)
                    val card = old[row.getString("key")]?.takeIf { c -> c.circle == row.getString("circle") } ?: MobileCard(row)
                    if (row.has("online")) {
                        card.online = row.getBoolean("online")
                        card.slot = if (row.isNull("slot")) null else row.getInt("slot")
                        card.revision = row.optLong("revision")
                        card.position = row.optJSONArray("position")?.let { xy -> xy.getDouble(0).toFloat() to xy.getDouble(1).toFloat() }
                        if (card.preview == null && !row.isNull("preview")) {
                            val bytes = Base64.decode(row.getString("preview"), Base64.DEFAULT)
                            card.preview = BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                        }
                    }
                    card
                }
            }
            "message" -> {
                message = data.optString("message")
                messageCircle = if (data.isNull("circle")) null else data.getString("circle")
            }
            else -> {
                val card = cards.find { it.key == data.optString("key") } ?: return
                when (event) {
                    "layout" -> {
                        card.slot = data.optInt("slot")
                        card.revision = data.optLong("revision")
                        card.position = data.optJSONArray("position")?.let {
                            it.getDouble(0).toFloat() to it.getDouble(1).toFloat()
                        }
                    }
                    "image" -> {
                        val bytes = Base64.decode(data.getString("image"), Base64.DEFAULT)
                        card.preview = BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                    }
                    "progress" -> {
                        card.failed = false
                        card.fraction = data.optDouble("fraction")
                        card.rate = data.optLong("rate")
                    }
                    "failed" -> {
                        card.fraction = null
                        card.failed = true
                        message = data.optString("message", "接收失败，请重试")
                        messageCircle = card.circle
                    }
                    "saved" -> {
                        card.fraction = null
                        val paths = data.getJSONArray("paths")
                        card.files = (0 until paths.length()).map { File(paths.getString(it)) }
                        message = "已接收，可打开文件或另存到本机"
                        messageCircle = card.circle
                    }
                }
            }
        }
        version++
        MobileBoard.changed?.invoke()
    }
}
