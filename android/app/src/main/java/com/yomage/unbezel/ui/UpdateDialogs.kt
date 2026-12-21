package com.yomage.unbezel.ui

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.AndroidReleaseInfo
import com.yomage.unbezel.AppUpdateState
import com.yomage.unbezel.AppUpdater
import java.io.File
import java.util.Locale

class UpdateUiController {
    var releaseDialog by mutableStateOf<AndroidReleaseInfo?>(null)
    var showDownloadProgress by mutableStateOf(false)
    var pendingUnknownSourcesApk by mutableStateOf<File?>(null)
    var skippedVersionTick by mutableIntStateOf(0)

    fun handleActionClick(
        context: Context,
        state: AppUpdateState,
        onShowMessage: (String) -> Unit,
        onRequestInstall: (File) -> Unit,
    ) {
        when (state) {
            is AppUpdateState.Checking -> return
            is AppUpdateState.Available -> releaseDialog = state.release
            is AppUpdateState.Downloading -> showDownloadProgress = true
            is AppUpdateState.ReadyToInstall -> onRequestInstall(state.apkFile)
            is AppUpdateState.Failed -> {
                if (state.release != null) releaseDialog = state.release
                else triggerManualCheck(context, onShowMessage)
            }
            is AppUpdateState.Idle,
            is AppUpdateState.UpToDate -> triggerManualCheck(context, onShowMessage)
        }
    }

    fun triggerManualCheck(context: Context, onShowMessage: (String) -> Unit) {
        AppUpdater.checkForUpdates(context, manual = true) { result ->
            when (result) {
                is AppUpdateState.Available -> releaseDialog = result.release
                is AppUpdateState.ReadyToInstall -> releaseDialog = result.release
                is AppUpdateState.UpToDate -> onShowMessage("当前已是最新版本 (v${result.currentVersion})")
                is AppUpdateState.Failed -> onShowMessage("检查更新失败：${result.message}")
                else -> {}
            }
        }
    }
}

@Composable
fun UpdateDialogsHost(
    controller: UpdateUiController,
    updateState: AppUpdateState,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current

    fun launchInstaller(apkFile: File) {
        runCatching { context.startActivity(AppUpdater.buildInstallIntent(context, apkFile)) }
            .onFailure { onShowMessage("无法拉起系统安装程序：${it.message}") }
    }

    val unknownSourcesLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) {
        val pending = controller.pendingUnknownSourcesApk ?: return@rememberLauncherForActivityResult
        if (context.packageManager.canRequestPackageInstalls()) {
            controller.pendingUnknownSourcesApk = null
            launchInstaller(pending)
        } else {
            onShowMessage("尚未授予「安装未知应用」权限，请开启后重试安装")
        }
    }

    fun requestInstall(apkFile: File) {
        if (!apkFile.isFile) {
            onShowMessage("安装包已被清理，请重新下载")
            return
        }
        if (!context.packageManager.canRequestPackageInstalls()) {
            controller.pendingUnknownSourcesApk = apkFile
            return
        }
        launchInstaller(apkFile)
    }

    controller.releaseDialog?.let { release ->
        val readyApk = (updateState as? AppUpdateState.ReadyToInstall)
            ?.takeIf { it.release.version == release.version && it.apkFile.isFile }
            ?.apkFile
        val currentVer = AppUpdater.currentAppVersion(context)
        val sizeLine = if (release.size > 0L) {
            "安装包大小：${formatByteSize(release.size)}（下载后自动校验 SHA-256）"
        } else {
            "下载后将自动校验 SHA-256"
        }
        val notes = release.notes.ifBlank { "包含稳定性改进与功能更新。" }
        val body = "当前版本：v$currentVer → 最新版本：v${release.version}\n$sizeLine\n\n更新内容：\n$notes"

        AlertDialog(
            onDismissRequest = { controller.releaseDialog = null },
            title = { Text("发现新版本 v${release.version}") },
            text = {
                Column(modifier = Modifier.verticalScroll(rememberScrollState())) {
                    Text(body, style = MaterialTheme.typography.bodyMedium, color = UnbezelColors.ink)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        controller.releaseDialog = null
                        if (readyApk != null) {
                            requestInstall(readyApk)
                        } else {
                            controller.showDownloadProgress = true
                            AppUpdater.startDownload(context, release) { apkFile ->
                                controller.showDownloadProgress = false
                                requestInstall(apkFile)
                            }
                        }
                    },
                ) { Text(if (readyApk != null) "立即安装" else "下载并安装") }
            },
            dismissButton = {
                androidx.compose.foundation.layout.Row {
                    TextButton(
                        onClick = {
                            controller.releaseDialog = null
                            AppUpdater.skipVersion(context, release.version)
                            controller.skippedVersionTick += 1
                            onShowMessage("已跳过 v${release.version}，可随时在设置中手动检查")
                        },
                    ) { Text("跳过此版本") }
                    TextButton(onClick = { controller.releaseDialog = null }) { Text("稍后") }
                }
            },
        )
    }

    if (controller.showDownloadProgress && updateState is AppUpdateState.Downloading) {
        val pct = if (updateState.totalBytes > 0L) {
            ((updateState.downloadedBytes * 100L) / updateState.totalBytes).coerceIn(0L, 100L).toInt()
        } else -1
        AlertDialog(
            onDismissRequest = { controller.showDownloadProgress = false },
            title = { Text("正在下载 v${updateState.release.version}") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    if (pct >= 0) {
                        LinearProgressIndicator(progress = { pct / 100f }, modifier = Modifier.fillMaxWidth())
                        Text(
                            "${formatByteSize(updateState.downloadedBytes)} / ${formatByteSize(updateState.totalBytes)}（$pct%）",
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                        )
                    } else {
                        LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                        Text(
                            "已下载 ${formatByteSize(updateState.downloadedBytes)}...",
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                        )
                    }
                }
            },
            confirmButton = {
                TextButton(onClick = { controller.showDownloadProgress = false }) { Text("后台下载") }
            },
            dismissButton = {
                TextButton(
                    onClick = {
                        controller.showDownloadProgress = false
                        AppUpdater.cancelDownload()
                    },
                ) { Text("取消下载") }
            },
        )
    }

    controller.pendingUnknownSourcesApk?.let {
        AlertDialog(
            onDismissRequest = { controller.pendingUnknownSourcesApk = null },
            title = { Text("需要开启应用安装权限") },
            text = { Text("请在系统设置中允许 Unbezel「安装未知应用」，返回后将自动启动安装程序。") },
            confirmButton = {
                Button(
                    onClick = {
                        val permIntent = Intent(
                            Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                            Uri.parse("package:${context.packageName}"),
                        )
                        unknownSourcesLauncher.launch(permIntent)
                    },
                ) { Text("前往开启") }
            },
            dismissButton = {
                TextButton(onClick = { controller.pendingUnknownSourcesApk = null }) { Text("取消") }
            },
        )
    }
}

internal fun formatByteSize(bytes: Long): String {
    val b = bytes.toDouble()
    return when {
        b >= 1_073_741_824.0 -> String.format(Locale.US, "%.2f GB", b / 1_073_741_824.0)
        b >= 1_048_576.0 -> String.format(Locale.US, "%.1f MB", b / 1_048_576.0)
        b >= 1_024.0 -> String.format(Locale.US, "%.1f KB", b / 1_024.0)
        else -> "$bytes B"
    }
}
