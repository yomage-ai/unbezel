package com.yomage.unbezel

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.view.Gravity
import android.view.View
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.button.MaterialButton
import com.google.android.material.materialswitch.MaterialSwitch
import com.google.android.material.snackbar.Snackbar

class SettingsActivity : AppCompatActivity() {
    companion object {
        private const val PREFS_NAME = "unbezel_prefs"
        private const val KEY_CONTROL_ROLE = "control_role"
        private const val KEY_ALLOW_AGENT = "allow_agent"
    }

    private lateinit var coordinator: View
    private lateinit var swControlRole: MaterialSwitch
    private lateinit var swAllowAgent: MaterialSwitch
    private lateinit var swOtpAutoSync: MaterialSwitch
    private lateinit var tvAccessibilityStatus: TextView
    private lateinit var btnOpenAccessibility: MaterialButton
    private lateinit var tvSmsPermissionStatus: TextView
    private lateinit var btnRequestSmsPermission: MaterialButton
    private lateinit var tvNotifListenerStatus: TextView
    private lateinit var btnOpenNotifListener: MaterialButton
    private lateinit var tvAppVersion: TextView
    private lateinit var tvUpdateStatus: TextView
    private lateinit var btnUpdateAction: MaterialButton
    private lateinit var llDeviceInfoBody: LinearLayout
    private lateinit var tvDeviceInfoChevron: TextView

    private lateinit var updateHelper: UpdateDialogHelper
    private var suppressSwitchCallbacks = false
    private var deviceInfoExpanded = false

    private val stateListener: () -> Unit = { renderState() }
    private val smsPermLauncher =
        registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { results ->
            renderState()
            sendServiceAction(UnbezelService.ACTION_REFRESH_OTP)
            val anyGranted = results[Manifest.permission.RECEIVE_SMS] == true ||
                results[Manifest.permission.READ_SMS] == true ||
                OtpSyncManager.isSmsPermissionGranted(this)
            if (anyGranted) {
                if (OtpSyncManager.isXiaomiRom()) {
                    showFeedback("已授予基础短信权限，小米/澎湃 OS 请再点右侧「权限设置」允许「通知类短信」")
                } else {
                    showFeedback("已获得短信读取权限，收到验证码将自动同步")
                }
            } else {
                showFeedback("未授予短信权限，你也可以开启下方的通知监听作为兜底")
            }
        }
    private val updateListener: (AppUpdateState) -> Unit = { st ->
        renderUpdateState(st)
        updateHelper.onUpdateStateChanged(st)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_settings)

        coordinator = findViewById(R.id.settingsCoordinator)
        swControlRole = findViewById(R.id.swControlRole)
        swAllowAgent = findViewById(R.id.swAllowAgent)
        swOtpAutoSync = findViewById(R.id.swOtpAutoSync)
        tvAccessibilityStatus = findViewById(R.id.tvAccessibilityStatus)
        btnOpenAccessibility = findViewById(R.id.btnOpenAccessibility)
        tvSmsPermissionStatus = findViewById(R.id.tvSmsPermissionStatus)
        btnRequestSmsPermission = findViewById(R.id.btnRequestSmsPermission)
        tvNotifListenerStatus = findViewById(R.id.tvNotifListenerStatus)
        btnOpenNotifListener = findViewById(R.id.btnOpenNotifListener)
        tvAppVersion = findViewById(R.id.tvAppVersion)
        tvUpdateStatus = findViewById(R.id.tvUpdateStatus)
        btnUpdateAction = findViewById(R.id.btnUpdateAction)
        llDeviceInfoBody = findViewById(R.id.llDeviceInfoBody)
        tvDeviceInfoChevron = findViewById(R.id.tvDeviceInfoChevron)

        updateHelper = UpdateDialogHelper(this) { coordinator }

        findViewById<ImageButton>(R.id.btnSettingsBack).setOnClickListener { finish() }
        tvAppVersion.text = "Unbezel v${AppUpdater.currentAppVersion(this)}"
        btnUpdateAction.setOnClickListener { updateHelper.handleActionClick() }

        btnOpenAccessibility.setOnClickListener {
            startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        }
        findViewById<MaterialButton>(R.id.btnBatterySettings).setOnClickListener {
            openBatteryOptimizationSettings()
        }
        btnRequestSmsPermission.setOnClickListener {
            if (OtpSyncManager.isSmsPermissionGranted(this) && OtpSyncManager.isReadSmsPermissionGranted(this)) {
                openSmsPermissionSettings()
            } else {
                smsPermLauncher.launch(
                    arrayOf(Manifest.permission.RECEIVE_SMS, Manifest.permission.READ_SMS)
                )
            }
        }
        btnOpenNotifListener.setOnClickListener {
            runCatching {
                startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
            }.onFailure {
                openAppDetailsSettings()
            }
        }

        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        suppressSwitchCallbacks = true
        swControlRole.isChecked = prefs.getBoolean(KEY_CONTROL_ROLE, true)
        swAllowAgent.isChecked = prefs.getBoolean(KEY_ALLOW_AGENT, false)
        swOtpAutoSync.isChecked = OtpSyncManager.isEnabled(this)
        suppressSwitchCallbacks = false

        swControlRole.setOnCheckedChangeListener { _, checked ->
            if (suppressSwitchCallbacks) return@setOnCheckedChangeListener
            prefs.edit().putBoolean(KEY_CONTROL_ROLE, checked).apply()
            if (!PersonalDevices.pairing && PersonalDevices.pending == null) {
                val reconnecting = PersonalDevices.online.isNotEmpty()
                sendServiceAction(null)
                showFeedback(when {
                    reconnecting -> "跨屏控制已变更，本机正在重新连接"
                    checked -> "已开启跨屏鼠标控制"
                    else -> "已关闭跨屏鼠标控制"
                })
            } else {
                showFeedback("已保存，重新连接后生效")
            }
        }

        swAllowAgent.setOnCheckedChangeListener { _, checked ->
            if (suppressSwitchCallbacks) return@setOnCheckedChangeListener
            prefs.edit().putBoolean(KEY_ALLOW_AGENT, checked).apply()
            sendServiceAction(UnbezelService.ACTION_SET_ALLOW_AGENT)
            showFeedback(if (checked) "已开启远端截屏与操控" else "已关闭远端截屏与操控")
        }

        swOtpAutoSync.setOnCheckedChangeListener { _, checked ->
            if (suppressSwitchCallbacks) return@setOnCheckedChangeListener
            OtpSyncManager.setEnabled(this, checked)
            renderState()
            sendServiceAction(UnbezelService.ACTION_REFRESH_OTP)
            if (checked) {
                if (!OtpSyncManager.isSmsPermissionGranted(this) &&
                    !OtpSyncManager.isNotificationListenerEnabled(this)
                ) {
                    smsPermLauncher.launch(
                        arrayOf(Manifest.permission.RECEIVE_SMS, Manifest.permission.READ_SMS)
                    )
                } else if (OtpSyncManager.isXiaomiRom()) {
                    showFeedback("已开启，小米/澎湃 OS 请确认已允许「通知类短信」权限")
                } else {
                    showFeedback("已开启短信验证码自动同步")
                }
            } else {
                showFeedback("已关闭短信验证码自动同步")
            }
        }

        findViewById<View>(R.id.llDeviceInfoHeader).setOnClickListener {
            deviceInfoExpanded = !deviceInfoExpanded
            llDeviceInfoBody.visibility = if (deviceInfoExpanded) View.VISIBLE else View.GONE
            tvDeviceInfoChevron.text = if (deviceInfoExpanded) "⌄" else "›"
        }

        findViewById<View>(R.id.cardOpenLogs).setOnClickListener {
            startActivity(Intent(this, LogsActivity::class.java))
        }
    }

    override fun onStart() {
        super.onStart()
        UnbezelState.addListener(stateListener)
        AppUpdater.addListener(updateListener)
        renderState()
    }

    override fun onStop() {
        UnbezelState.removeListener(stateListener)
        AppUpdater.removeListener(updateListener)
        super.onStop()
    }

    override fun onDestroy() {
        updateHelper.dismiss()
        super.onDestroy()
    }

    private fun renderState() {
        swControlRole.isEnabled = !PersonalDevices.pairing && PersonalDevices.pending == null
        val accOn = UnbezelState.accessibilityConnected
        tvAccessibilityStatus.text = if (accOn) "已开启 · 可接收电脑鼠标与键盘输入" else "未开启 · 开启后支持电脑跨屏操控"
        tvAccessibilityStatus.setTextColor(
            ContextCompat.getColor(this, if (accOn) R.color.unbezel_ok_text else R.color.unbezel_warn_text)
        )
        btnOpenAccessibility.text = if (accOn) "系统设置" else "去开启"

        val otpOn = OtpSyncManager.isEnabled(this)
        val smsOk = OtpSyncManager.isSmsPermissionGranted(this)
        val readSmsOk = OtpSyncManager.isReadSmsPermissionGranted(this)
        val notifOk = OtpSyncManager.isNotificationListenerEnabled(this)
        val notifBound = UnbezelState.notificationListenerConnected
        val isXiaomi = OtpSyncManager.isXiaomiRom()
        tvSmsPermissionStatus.text = when {
            smsOk && readSmsOk && isXiaomi ->
                "已授权 · 小米/澎湃 OS 需在权限管理中同时允许「通知类短信」"
            smsOk && readSmsOk ->
                "已授权 · 收到短信验证码时自动提取并同步"
            smsOk ->
                "部分授权 · 建议再点右侧授予完整短信权限"
            otpOn && !notifOk ->
                "未授权 · 请授权短信权限或开启下方通知监听"
            else ->
                "未授权 · 开启后支持后台接收短信广播"
        }
        tvSmsPermissionStatus.setTextColor(
            ContextCompat.getColor(
                this,
                when {
                    smsOk && readSmsOk -> R.color.unbezel_ok_text
                    otpOn && !notifOk -> R.color.unbezel_warn_text
                    else -> R.color.unbezel_muted
                }
            )
        )
        btnRequestSmsPermission.text = if (smsOk && readSmsOk) "权限设置" else "去授权"

        tvNotifListenerStatus.text = when {
            notifOk && notifBound -> "已开启且系统已连接 · 兼容国产系统拦截通知类短信的场景"
            notifOk -> "已开启（等待系统连接，如未生效请关闭后重新开启）"
            else -> "未开启 · 国产系统拦截验证码短信时可开启"
        }
        tvNotifListenerStatus.setTextColor(
            ContextCompat.getColor(
                this,
                when {
                    notifOk && notifBound -> R.color.unbezel_ok_text
                    notifOk -> R.color.unbezel_warn_text
                    else -> R.color.unbezel_muted
                }
            )
        )
        btnOpenNotifListener.text = if (notifOk) "系统设置" else "去开启"

        renderDeviceInfo()
    }

    private fun renderDeviceInfo() {
        llDeviceInfoBody.removeAllViews()
        val dp = resources.displayMetrics.density
        val rows = listOf(
            "设备名称" to UnbezelState.localDeviceName.ifBlank { Build.MODEL.orEmpty() },
            "设备 ID" to UnbezelState.localDeviceId.ifBlank { "初始化中…" },
            "本机配对码" to UnbezelState.fingerprint.ifBlank { "生成中…" },
            "局域网 IP" to UnbezelState.lanIp.ifBlank { "未检测到局域网 IP" },
            "屏幕规格" to UnbezelState.displaySummary.ifBlank { "${resources.displayMetrics.widthPixels}×${resources.displayMetrics.heightPixels}px" }
        )
        rows.forEachIndexed { idx, (label, value) ->
            val line = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(0, (6 * dp).toInt(), 0, (6 * dp).toInt())
                if (label == "本机配对码" && UnbezelState.fingerprint.isNotBlank()) {
                    setOnClickListener {
                        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                        cm.setPrimaryClip(ClipData.newPlainText("Unbezel 配对码", value))
                        showFeedback("已复制本机配对码")
                    }
                }
            }
            line.addView(TextView(this).apply {
                text = label
                textSize = 13.5f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            })
            line.addView(TextView(this).apply {
                text = value
                textSize = 13.5f
                if (label == "本机配对码" || label == "局域网 IP") typeface = Typeface.MONOSPACE
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
            })
            llDeviceInfoBody.addView(line)
            if (idx < rows.lastIndex) {
                llDeviceInfoBody.addView(View(this).apply {
                    setBackgroundColor(ContextCompat.getColor(context, R.color.unbezel_border))
                    layoutParams = LinearLayout.LayoutParams(
                        LinearLayout.LayoutParams.MATCH_PARENT,
                        (1 * dp).toInt().coerceAtLeast(1)
                    )
                })
            }
        }
    }

    private fun renderUpdateState(state: AppUpdateState) {
        when (state) {
            is AppUpdateState.Idle -> {
                tvUpdateStatus.text = "检查并下载应用内更新"
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_muted))
                btnUpdateAction.text = "检查更新"
                btnUpdateAction.isEnabled = true
            }
            is AppUpdateState.Checking -> {
                tvUpdateStatus.text = "正在检查新版本..."
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_muted))
                btnUpdateAction.text = "检查中..."
                btnUpdateAction.isEnabled = false
            }
            is AppUpdateState.UpToDate -> {
                tvUpdateStatus.text = "当前已是最新版本"
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_ok_text))
                btnUpdateAction.text = "检查更新"
                btnUpdateAction.isEnabled = true
            }
            is AppUpdateState.Available -> {
                tvUpdateStatus.text = "发现新版本 v${state.release.version}"
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_blue))
                btnUpdateAction.text = "更新 v${state.release.version}"
                btnUpdateAction.isEnabled = true
            }
            is AppUpdateState.Downloading -> {
                val pct = if (state.totalBytes > 0L) {
                    ((state.downloadedBytes * 100L) / state.totalBytes).coerceIn(0L, 100L).toInt()
                } else -1
                tvUpdateStatus.text = if (pct >= 0) {
                    "正在下载 v${state.release.version}（$pct%）"
                } else {
                    "正在下载 v${state.release.version}（${formatByteSize(state.downloadedBytes)}）"
                }
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_blue))
                btnUpdateAction.text = if (pct >= 0) "下载 $pct%" else "下载中"
                btnUpdateAction.isEnabled = true
            }
            is AppUpdateState.ReadyToInstall -> {
                tvUpdateStatus.text = "v${state.release.version} 已就绪（校验通过）"
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_ok_text))
                btnUpdateAction.text = "立即安装"
                btnUpdateAction.isEnabled = true
            }
            is AppUpdateState.Failed -> {
                tvUpdateStatus.text = "检查失败：${state.message}"
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_warn_text))
                btnUpdateAction.text = if (state.release != null) "重试更新" else "重试"
                btnUpdateAction.isEnabled = true
            }
        }
    }

    private fun sendServiceAction(action: String?) {
        val intent = Intent(this, UnbezelService::class.java).apply {
            this.action = action
            putExtra(UnbezelService.EXTRA_ROLE, if (swControlRole.isChecked) "control" else "pocket")
            putExtra(UnbezelService.EXTRA_ALLOW_AGENT, swAllowAgent.isChecked)
        }
        ContextCompat.startForegroundService(this, intent)
    }

    private fun openBatteryOptimizationSettings() {
        try {
            startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
        } catch (_: Throwable) {
            openAppDetailsSettings()
        }
    }

    private fun openSmsPermissionSettings() {
        if (OtpSyncManager.isXiaomiRom()) {
            val miui = Intent("miui.intent.action.APP_PERM_EDITOR").apply {
                putExtra("extra_pkgname", packageName)
            }
            if (runCatching { startActivity(miui) }.isSuccess) return
        }
        openAppDetailsSettings()
    }

    private fun openAppDetailsSettings() {
        val fallback = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS).apply {
            data = Uri.fromParts("package", packageName, null)
        }
        startActivity(fallback)
    }

    private fun showFeedback(msg: String) {
        Snackbar.make(coordinator, msg, Snackbar.LENGTH_SHORT).show()
    }
}
