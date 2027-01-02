package com.yomage.unbezel

import android.app.PendingIntent
import android.content.Intent
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/**
 * Android Quick Settings Tile ("一键远控桌面") allowing the user to pull down the system
 * notification shade and jump directly into the most recent personal desktop's remote screen.
 */
class RemoteQuickTileService : TileService() {

    override fun onStartListening() {
        super.onStartListening()
        refreshTileState()
    }

    override fun onClick() {
        super.onClick()
        val last = WorkspaceShortcuts.getLastRemoteTarget(this)
        val liveDesktop = UnbezelState.snapshot.value.personal.members
            .firstOrNull { !it.paused && it.platformKind != "mobile" && it.reachable }
        val target = last?.first
            ?: liveDesktop?.fingerprint
            ?: MainActivity.REMOTE_TARGET_RECENT

        val launchIntent = Intent(this, MainActivity::class.java)
            .setAction(MainActivity.ACTION_OPEN_REMOTE)
            .putExtra(MainActivity.EXTRA_OPEN_TAB, MainActivity.TAB_DEVICES)
            .putExtra(MainActivity.EXTRA_OPEN_REMOTE_TARGET, target)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val pending = PendingIntent.getActivity(
                this,
                3001,
                launchIntent,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )
            startActivityAndCollapse(pending)
        } else {
            @Suppress("DEPRECATION")
            startActivityAndCollapse(launchIntent)
        }
    }

    private fun refreshTileState() {
        val tile = qsTile ?: return
        val members = UnbezelState.snapshot.value.personal.members
        val saved = WorkspaceShortcuts.getLastRemoteTarget(this)
        val savedMember = saved?.let { (fp, _) ->
            members.firstOrNull { it.fingerprint.equals(fp, ignoreCase = true) }
        }
        val activeMember = savedMember
            ?: members.firstOrNull { !it.paused && it.platformKind != "mobile" && it.reachable }
            ?: members.firstOrNull { !it.paused && it.platformKind != "mobile" }

        val targetName = activeMember?.displayName ?: saved?.second
        tile.label = if (targetName != null) "远控 $targetName" else getString(R.string.quick_tile_label)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            tile.subtitle = when {
                activeMember == null && saved == null -> "进入个人工作空间"
                activeMember?.streaming == true -> "画面中 · 点击返回"
                activeMember?.screenOff == true -> "已息屏 · 点击唤醒"
                activeMember?.online == true -> "在线 · 一键进入"
                activeMember?.wanReachable == true -> "跨网待机 · 按需接通"
                else -> "一键启动远控"
            }
        }
        tile.state = when {
            activeMember?.streaming == true || activeMember?.online == true -> Tile.STATE_ACTIVE
            activeMember?.wanReachable == true || saved != null -> Tile.STATE_INACTIVE
            else -> Tile.STATE_INACTIVE
        }
        tile.updateTile()
    }
}
