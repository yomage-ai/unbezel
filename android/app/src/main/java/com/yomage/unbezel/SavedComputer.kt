package com.yomage.unbezel

import android.content.SharedPreferences
import org.json.JSONObject

/** Only authenticated outbound connections selected for permanent trust may be saved. */
data class SavedComputer(
    val id: String,
    val name: String,
    val address: String,
    val pin: String,
    val automatic: Boolean = true,
    val paused: Boolean = false,
    val identityChanged: Boolean = false
) {
    val code get() = pin.take(12).uppercase().chunked(4).joinToString("-")
    val canRetry get() = automatic && !paused && !identityChanged

    fun save(prefs: SharedPreferences) {
        val json = JSONObject().put("id", id).put("name", name).put("address", address)
            .put("pin", pin).put("automatic", automatic).put("paused", paused)
            .put("identityChanged", identityChanged)
        prefs.edit().putString(KEY, json.toString()).apply()
    }

    companion object {
        const val KEY = "saved_computer"
        fun load(prefs: SharedPreferences): SavedComputer? = runCatching {
            val json = JSONObject(prefs.getString(KEY, null) ?: return null)
            SavedComputer(json.getString("id"), json.getString("name"), json.getString("address"),
                json.getString("pin"), json.getBoolean("automatic"), json.getBoolean("paused"),
                json.getBoolean("identityChanged"))
                .takeIf { it.id.isNotBlank() && it.pin.matches(Regex("[0-9a-fA-F]{64}")) }
        }.getOrNull()
    }
}
