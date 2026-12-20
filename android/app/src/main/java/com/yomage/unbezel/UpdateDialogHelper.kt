package com.yomage.unbezel

import android.content.Intent
import android.net.Uri
import android.provider.Settings
import android.view.View
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import com.google.android.material.progressindicator.LinearProgressIndicator
import com.google.android.material.snackbar.Snackbar
import java.io.File
import java.util.Locale

internal fun formatByteSize(bytes: Long): String {
    val b = bytes.toDouble()
    return when {
        b >= 1_073_741_824.0 -> String.format(Locale.US, "%.2f GB", b / 1_073_741_824.0)
        b >= 1_048_576.0 -> String.format(Locale.US, "%.1f MB", b / 1_048_576.0)
        b >= 1_024.0 -> String.format(Locale.US, "%.1f KB", b / 1_024.0)
        else -> "$bytes B"
    }
}

internal fun platformDisplayName(raw: String): String =
    if (raw.equals("macos", ignoreCase = true)) "macOS" else raw

internal fun platformIconRes(platform: String): Int {
    val lower = platform.lowercase(Locale.US)
    return when {
        lower.contains("win") -> R.drawable.ic_tab_remote
        lower.contains("mac") -> R.drawable.ic_laptop
        lower.contains("android") || lower.contains("ios") -> R.drawable.ic_phone
        else -> R.drawable.ic_laptop
    }
}

/**
 * Reusable Android APK update dialog / download / install controller shared by
 * MainActivity (background notice) and SettingsActivity (manual check & install).
 */
class UpdateDialogHelper(
    private val activity: AppCompatActivity,
    private val anchorProvider: () -> View
) {
    private var updateDialog: AlertDialog? = null
    private var progressBar: LinearProgressIndicator? = null
    private var progressText: TextView? = null
    private var pendingInstallApk: File? = null

    private val unknownSourcesLauncher: ActivityResultLauncher<Intent> =
        activity.registerForActivityResult(ActivityResultContracts.StartActivityForResult()) {
            val pending = pendingInstallApk ?: return@registerForActivityResult
            if (activity.packageManager.canRequestPackageInstalls()) {
                pendingInstallApk = null
                launchApkInstaller(pending)
            } else {
                showToast("尚未授予「安装未知应用」权限，请开启后重试安装", true)
            }
        }

    fun handleActionClick() {
        when (val st = AppUpdater.state) {
            is AppUpdateState.Checking -> return
            is AppUpdateState.Available -> showUpdateDialog(st.release)
            is AppUpdateState.Downloading -> showDownloadProgressDialog(st.release, st.downloadedBytes, st.totalBytes)
            is AppUpdateState.ReadyToInstall -> requestInstallApk(st.apkFile)
            is AppUpdateState.Failed -> {
                if (st.release != null) showUpdateDialog(st.release) else triggerManualCheck()
            }
            is AppUpdateState.Idle,
            is AppUpdateState.UpToDate -> triggerManualCheck()
        }
    }

    fun triggerManualCheck() {
        AppUpdater.checkForUpdates(activity, manual = true) { result ->
            if (activity.isFinishing || activity.isDestroyed) return@checkForUpdates
            when (result) {
                is AppUpdateState.Available -> showUpdateDialog(result.release)
                is AppUpdateState.ReadyToInstall -> showUpdateDialog(result.release)
                is AppUpdateState.UpToDate -> showToast("当前已是最新版本 (v${result.currentVersion})", false)
                is AppUpdateState.Failed -> showToast("检查更新失败：${result.message}", true)
                else -> {}
            }
        }
    }

    fun onUpdateStateChanged(state: AppUpdateState) {
        when (state) {
            is AppUpdateState.Downloading -> {
                val pct = if (state.totalBytes > 0L) {
                    ((state.downloadedBytes * 100L) / state.totalBytes).coerceIn(0L, 100L).toInt()
                } else {
                    -1
                }
                progressBar?.let { bar ->
                    if (pct >= 0) {
                        bar.isIndeterminate = false
                        bar.setProgressCompat(pct, true)
                    } else {
                        bar.isIndeterminate = true
                    }
                }
                progressText?.text = if (state.totalBytes > 0L) {
                    "${formatByteSize(state.downloadedBytes)} / ${formatByteSize(state.totalBytes)}（$pct%）"
                } else {
                    "已下载 ${formatByteSize(state.downloadedBytes)}..."
                }
            }
            is AppUpdateState.Failed -> {
                if (progressBar != null) {
                    dismiss()
                    showToast("下载更新失败：${state.message}", true)
                }
            }
            else -> {}
        }
    }

    fun showUpdateDialog(release: AndroidReleaseInfo) {
        if (activity.isFinishing || activity.isDestroyed) return
        dismiss()

        val readyApk = (AppUpdater.state as? AppUpdateState.ReadyToInstall)
            ?.takeIf { it.release.version == release.version && it.apkFile.isFile }
            ?.apkFile

        val currentVer = AppUpdater.currentAppVersion(activity)
        val sizeLine = if (release.size > 0L) {
            "安装包大小：${formatByteSize(release.size)}（下载后自动校验 SHA-256）"
        } else {
            "下载后将自动校验 SHA-256"
        }
        val notesText = release.notes.ifBlank { "包含稳定性改进与功能更新。" }
        val message = "当前版本：v$currentVer → 最新版本：v${release.version}\n$sizeLine\n\n更新内容：\n$notesText"

        val dp = activity.resources.displayMetrics.density
        val contentScroll = ScrollView(activity).apply {
            val tv = TextView(context).apply {
                text = message
                textSize = 13.5f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
                setPadding((22 * dp).toInt(), (12 * dp).toInt(), (22 * dp).toInt(), (4 * dp).toInt())
                setLineSpacing(4 * dp, 1f)
            }
            addView(tv)
        }

        val builder = MaterialAlertDialogBuilder(activity)
            .setTitle("发现新版本 v${release.version}")
            .setView(contentScroll)
            .setNegativeButton("稍后", null)
            .setNeutralButton("跳过此版本") { _, _ ->
                AppUpdater.skipVersion(activity, release.version)
                showToast("已跳过 v${release.version}，可随时在设置中手动检查", false)
            }

        if (readyApk != null) {
            builder.setPositiveButton("立即安装") { _, _ -> requestInstallApk(readyApk) }
        } else {
            builder.setPositiveButton("下载并安装") { _, _ -> startDownload(release) }
        }
        updateDialog = builder.show()
    }

    private fun startDownload(release: AndroidReleaseInfo) {
        showDownloadProgressDialog(release, 0L, release.size)
        AppUpdater.startDownload(activity, release) { apkFile ->
            if (activity.isFinishing || activity.isDestroyed) return@startDownload
            dismiss()
            requestInstallApk(apkFile)
        }
    }

    private fun showDownloadProgressDialog(
        release: AndroidReleaseInfo,
        downloadedBytes: Long,
        totalBytes: Long
    ) {
        if (activity.isFinishing || activity.isDestroyed) return
        dismiss()

        val dp = activity.resources.displayMetrics.density
        val container = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding((22 * dp).toInt(), (16 * dp).toInt(), (22 * dp).toInt(), (8 * dp).toInt())
        }
        val bar = LinearProgressIndicator(activity).apply {
            max = 100
            isIndeterminate = totalBytes <= 0L
            if (totalBytes > 0L) {
                val pct = ((downloadedBytes * 100L) / totalBytes).coerceIn(0L, 100L).toInt()
                setProgressCompat(pct, false)
            }
        }
        val statusText = TextView(activity).apply {
            textSize = 13f
            setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
            setPadding(0, (10 * dp).toInt(), 0, 0)
            text = if (totalBytes > 0L) {
                val pct = ((downloadedBytes * 100L) / totalBytes).coerceIn(0L, 100L).toInt()
                "${formatByteSize(downloadedBytes)} / ${formatByteSize(totalBytes)}（$pct%）"
            } else {
                "正在连接下载服务器..."
            }
        }
        container.addView(bar)
        container.addView(statusText)

        progressBar = bar
        progressText = statusText

        updateDialog = MaterialAlertDialogBuilder(activity)
            .setTitle("正在下载 v${release.version}")
            .setView(container)
            .setCancelable(true)
            .setNegativeButton("取消下载") { _, _ ->
                AppUpdater.cancelDownload()
                progressBar = null
                progressText = null
            }
            .setPositiveButton("后台下载") { _, _ ->
                progressBar = null
                progressText = null
            }
            .setOnDismissListener {
                progressBar = null
                progressText = null
            }
            .show()
    }

    private fun requestInstallApk(apkFile: File) {
        if (!apkFile.isFile) {
            showToast("安装包已被清理，请重新下载", true)
            return
        }
        if (!activity.packageManager.canRequestPackageInstalls()) {
            pendingInstallApk = apkFile
            dismiss()
            updateDialog = MaterialAlertDialogBuilder(activity)
                .setTitle("需要开启应用安装权限")
                .setMessage("请在系统设置中允许 Unbezel「安装未知应用」，返回后将自动启动安装程序。")
                .setNegativeButton("取消") { _, _ -> pendingInstallApk = null }
                .setPositiveButton("前往开启") { _, _ ->
                    val permIntent = Intent(
                        Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                        Uri.parse("package:${activity.packageName}")
                    )
                    unknownSourcesLauncher.launch(permIntent)
                }
                .show()
            return
        }
        launchApkInstaller(apkFile)
    }

    private fun launchApkInstaller(apkFile: File) {
        try {
            activity.startActivity(AppUpdater.buildInstallIntent(activity, apkFile))
        } catch (t: Throwable) {
            showToast("无法拉起系统安装程序：${t.message}", true)
        }
    }

    private fun showToast(msg: String, isError: Boolean) {
        Snackbar.make(
            anchorProvider(),
            msg,
            if (isError) Snackbar.LENGTH_LONG else Snackbar.LENGTH_SHORT
        ).show()
    }

    fun dismiss() {
        updateDialog?.dismiss()
        updateDialog = null
        progressBar = null
        progressText = null
    }
}
