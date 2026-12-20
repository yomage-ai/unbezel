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
    var preview: Bitmap? = null
    var slot: Int? = null
    var revision = 0L
    var position: Pair<Float, Float>? = null
    var fraction: Double? = null
    var rate = 0L
    var failed = false
    var files = emptyList<File>()
}

// The service posts native events to the main looper. No card survives a peer change.
internal object MobileBoard {
    var gateway = false
    var circles = emptyList<Pair<String,String>>()
    var cards = emptyList<MobileCard>()
    var message = ""
    var version = 0L
    var changed: (() -> Unit)? = null

    fun clear() {
        gateway = false
        circles = emptyList()
        cards = emptyList()
        message = ""
        version++
        changed?.invoke()
    }

    fun applyEvent(data: JSONObject) {
        val event = data.optString("event")
        when (event) {
            "catalog" -> {
                gateway = data.optBoolean("gateway")
                val pairs = data.getJSONArray("circles")
                circles = (0 until pairs.length()).map {
                    val c = pairs.getJSONArray(it)
                    c.getString(0) to c.getString(1)
                }
                val old = cards.associateBy { it.key }
                val rows = data.getJSONArray("cards")
                cards = (0 until rows.length()).map {
                    val row = rows.getJSONObject(it)
                    old[row.getString("key")]?.takeIf { c -> c.circle == row.getString("circle") } ?: MobileCard(row)
                }
            }
            "message" -> message = data.optString("message")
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
                    }
                    "saved" -> {
                        card.fraction = null
                        val paths = data.getJSONArray("paths")
                        card.files = (0 until paths.length()).map { File(paths.getString(it)) }
                        message = "已接收，可打开文件或另存到本机"
                    }
                }
            }
        }
        version++
        changed?.invoke()
    }
}
