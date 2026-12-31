package com.yomage.unbezel

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import androidx.core.content.IntentCompat

/**
 * Receives completion and confirmation callbacks for session-based APK updates committed by
 * [AppUpdater]. Declared non-exported and targeted only by an explicit [PendingIntent].
 */
class AppInstallResultReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        if (intent == null || intent.action != AppUpdater.ACTION_INSTALL_RESULT) return
        handleInstallResult(context, intent)
    }

    internal companion object {
        fun handleInstallResult(context: Context, intent: Intent) {
            val status = intent.getIntExtra(
                PackageInstaller.EXTRA_STATUS,
                PackageInstaller.STATUS_FAILURE,
            )
            val detail = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)?.trim().orEmpty()

            when (status) {
                PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                    val confirmIntent = IntentCompat.getParcelableExtra(
                        intent,
                        Intent.EXTRA_INTENT,
                        Intent::class.java,
                    )
                    if (confirmIntent == null) {
                        val msg = "系统未返回更新确认界面，请重试安装"
                        UnbezelState.appendLog("warn", msg)
                        UnbezelState.emitNotice("error", msg)
                        return
                    }
                    confirmIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    runCatching { context.startActivity(confirmIntent) }
                        .onFailure { err ->
                            val msg = "无法打开系统更新确认界面：${err.message ?: "请重试"}"
                            UnbezelState.appendLog("warn", msg)
                            UnbezelState.emitNotice("error", msg)
                        }
                }
                PackageInstaller.STATUS_SUCCESS -> {
                    UnbezelState.appendLog("ok", "应用更新安装完成")
                }
                PackageInstaller.STATUS_FAILURE_ABORTED -> {
                    UnbezelState.appendLog("info", "已取消安装更新")
                }
                else -> {
                    val msg = formatInstallFailure(status, detail)
                    UnbezelState.appendLog("error", msg)
                    UnbezelState.emitNotice("error", msg)
                }
            }
        }

        fun formatInstallFailure(status: Int, detail: String): String {
            val base = when (status) {
                PackageInstaller.STATUS_FAILURE_BLOCKED -> "安装被系统拦截，请检查未知来源安装权限"
                PackageInstaller.STATUS_FAILURE_CONFLICT -> "安装包签名或版本冲突，请先卸载旧版本后再安装"
                PackageInstaller.STATUS_FAILURE_INCOMPATIBLE -> "安装包与当前设备不兼容"
                PackageInstaller.STATUS_FAILURE_INVALID -> "安装包无效或已损坏，请重新下载"
                PackageInstaller.STATUS_FAILURE_STORAGE -> "设备存储空间不足，无法安装更新"
                else -> "安装更新失败"
            }
            return if (detail.isNotEmpty()) "$base（$detail）" else base
        }
    }
}
