package com.yomage.unbezel

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.service.quicksettings.TileService
import androidx.core.content.edit
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat

/**
 * Publishes Android Dynamic App Shortcuts (up to 2 most recent personal desktop computers) and
 * keeps the Quick Settings [RemoteQuickTileService] synchronized with the latest workspace target.
 */
object WorkspaceShortcuts {
    private const val MAX_DYNAMIC_SHORTCUTS = 2
    private const val KEY_RECENT_TARGET_FP = "recent_remote_target_fp"
    private const val KEY_RECENT_TARGET_NAME = "recent_remote_target_name"
    private const val KEY_RECENT_HISTORY_FPS = "recent_remote_history_fps"

    /** Records that the user entered remote control for [fingerprint] / [displayName]. */
    fun recordRecentDesktop(context: Context, fingerprint: String, displayName: String) {
        val fp = fingerprint.trim()
        if (fp.isEmpty()) return
        val prefs = context.getSharedPreferences(MainActivity.PREFS_NAME, Context.MODE_PRIVATE)
        val existing = prefs.getString(KEY_RECENT_HISTORY_FPS, "")
            .orEmpty()
            .split(',')
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.equals(fp, ignoreCase = true) }
        val updated = (listOf(fp) + existing).take(4)
        prefs.edit {
            putString(KEY_RECENT_TARGET_FP, fp)
            putString(KEY_RECENT_TARGET_NAME, displayName.ifBlank { "个人桌面" })
            putString(KEY_RECENT_HISTORY_FPS, updated.joinToString(","))
        }
        refreshDynamicShortcuts(context, UnbezelState.snapshot.value.personal.members)
    }

    fun getLastRemoteTarget(context: Context): Pair<String, String>? {
        val prefs = context.getSharedPreferences(MainActivity.PREFS_NAME, Context.MODE_PRIVATE)
        val fp = prefs.getString(KEY_RECENT_TARGET_FP, null)?.trim().orEmpty()
        if (fp.isEmpty()) return null
        val name = prefs.getString(KEY_RECENT_TARGET_NAME, null)?.trim().orEmpty().ifBlank { "个人桌面" }
        return fp to name
    }

    /**
     * Picks up to 2 desktop personal members prioritized by recent remote control usage, online
     * reachability, and roster order. Pure helper so Robolectric / JVM unit tests can assert order.
     */
    internal fun selectShortcutDesktops(
        members: List<PersonalMemberUi>,
        recentFingerprints: List<String>,
        limit: Int = MAX_DYNAMIC_SHORTCUTS,
    ): List<PersonalMemberUi> {
        val desktops = members.filter { !it.paused && it.platformKind != "mobile" }
        if (desktops.isEmpty()) return emptyList()
        val recentRank = recentFingerprints
            .map { it.lowercase() }
            .withIndex()
            .associate { it.value to it.index }
        return desktops
            .sortedWith(
                compareBy<PersonalMemberUi>(
                    { recentRank[it.fingerprint.lowercase()] ?: Int.MAX_VALUE },
                    { if (it.reachable) 0 else 1 },
                    { if (it.online) 0 else 1 },
                ),
            )
            .take(limit)
    }

    fun refreshDynamicShortcuts(context: Context, members: List<PersonalMemberUi>) {
        val prefs = context.getSharedPreferences(MainActivity.PREFS_NAME, Context.MODE_PRIVATE)
        val history = prefs.getString(KEY_RECENT_HISTORY_FPS, "")
            .orEmpty()
            .split(',')
            .map { it.trim() }
            .filter { it.isNotEmpty() }
        val chosen = selectShortcutDesktops(members, history, MAX_DYNAMIC_SHORTCUTS)

        val shortcuts = chosen.map { member ->
            val targetKey = member.fingerprint
            val label = member.displayName.ifBlank { member.name }.take(24)
            val intent = Intent(context, MainActivity::class.java)
                .setAction(MainActivity.ACTION_OPEN_REMOTE)
                .putExtra(MainActivity.EXTRA_OPEN_TAB, MainActivity.TAB_DEVICES)
                .putExtra(MainActivity.EXTRA_OPEN_REMOTE_TARGET, targetKey)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)

            ShortcutInfoCompat.Builder(context, "remote_${member.fingerprint.lowercase()}")
                .setShortLabel(label)
                .setLongLabel("远控 $label")
                .setIcon(IconCompat.createWithResource(context, R.mipmap.unbezel))
                .setIntent(intent)
                .build()
        }

        runCatching {
            ShortcutManagerCompat.setDynamicShortcuts(context, shortcuts)
        }
        // Keep last saved target name synced if the member was renamed or updated.
        val firstDesktop = chosen.firstOrNull()
        if (firstDesktop != null && getLastRemoteTarget(context) == null) {
            prefs.edit {
                putString(KEY_RECENT_TARGET_FP, firstDesktop.fingerprint)
                putString(KEY_RECENT_TARGET_NAME, firstDesktop.displayName)
            }
        }
        runCatching {
            TileService.requestListeningState(
                context,
                ComponentName(context, RemoteQuickTileService::class.java),
            )
        }
    }
}
