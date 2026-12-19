package com.yomage.unbezel

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.provider.Settings
import android.view.Gravity
import android.view.View
import android.view.inputmethod.EditorInfo
import android.webkit.MimeTypeMap
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import com.google.android.material.button.MaterialButton
import com.google.android.material.card.MaterialCardView
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import com.google.android.material.materialswitch.MaterialSwitch
import com.google.android.material.progressindicator.LinearProgressIndicator
import com.google.android.material.snackbar.Snackbar
import com.google.android.material.textfield.TextInputEditText
import java.io.File
import java.util.Locale

class MainActivity : AppCompatActivity() {
    companion object {
        private const val PREFS_NAME = "unbezel_prefs"
        private const val KEY_LAST_TARGET = "last_target"
        private const val KEY_CONTROL_ROLE = "control_role"
        private const val KEY_ALLOW_AGENT = "allow_agent"
        private const val KEY_TRUSTED_FPS = "trusted_fingerprints"
        private const val STATE_INTENT_CONSUMED = "intent_consumed"
        private const val STATE_PAIR_PEER_ID = "pair_peer_id"
        private const val STATE_PAIR_PLATFORM = "pair_platform"
        private const val STATE_PAIR_ADDR = "pair_addr"
        private const val STATE_PAIR_FP = "pair_fp"
        private const val STATE_FILE_RECIPIENT = "file_recipient"
    }

    private lateinit var rootCoordinator: View
    private lateinit var tvDeviceMeta: TextView
    private lateinit var tvStatusPill: TextView
    private lateinit var cardPendingInbound: MaterialCardView
    private lateinit var tvPendingInboundDetail: TextView
    private lateinit var cardActiveBanner: MaterialCardView
    private lateinit var tvActiveDetail: TextView
    private lateinit var tvAccessibilityStatus: TextView
    private lateinit var btnAccSettingsMini: MaterialButton
    private lateinit var llAccExpanded: LinearLayout
    private lateinit var swControlRole: MaterialSwitch
    private lateinit var swAllowAgent: MaterialSwitch
    private lateinit var btnListen: MaterialButton
    private lateinit var btnStop: MaterialButton
    private lateinit var etTargetAddr: TextInputEditText
    private lateinit var llPeerList: LinearLayout
    private lateinit var tvShareHint: TextView
    private lateinit var btnPushClipboard: MaterialButton
    private lateinit var btnPullClipboard: MaterialButton
    private lateinit var btnSendFile: MaterialButton
    private lateinit var llParkedFiles: LinearLayout
    private lateinit var llReceivedFilesSection: LinearLayout
    private lateinit var llReceivedFiles: LinearLayout
    private lateinit var tvLogsToggle: TextView
    private lateinit var tvLogs: TextView
    private lateinit var tvAppVersion: TextView
    private lateinit var tvUpdateStatus: TextView
    private lateinit var btnUpdateAction: MaterialButton

    private var logsExpanded = false
    private var suppressSwitchCallbacks = false
    private var lastShownNoticeSeq = 0L
    private var intentConsumed = false
    private var pendingPairPeerId: String? = null
    private var pendingPairPlatform: String? = null
    private var pendingPairAddr: String? = null
    private var pendingPairFp: String? = null
    private var pairDialog: AlertDialog? = null
    private var updateDialog: AlertDialog? = null
    private var updateDownloadProgressBar: LinearProgressIndicator? = null
    private var updateDownloadProgressText: TextView? = null
    private var pendingInstallApk: File? = null
    private var autoUpdateCheckedThisProcess = false

    private val stateListener: () -> Unit = { render() }
    private val updateListener: (AppUpdateState) -> Unit = { state -> renderUpdateState(state) }
    private val noticeListener: (UiNotice) -> Unit = { notice ->
        if (notice.seq > lastShownNoticeSeq) {
            lastShownNoticeSeq = notice.seq
            showFeedback(notice.message, notice.level == "error")
        }
    }

    private val notifPermLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    private val unknownSourcesLauncher =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) {
            val pending = pendingInstallApk ?: return@registerForActivityResult
            if (packageManager.canRequestPackageInstalls()) {
                pendingInstallApk = null
                launchApkInstaller(pending)
            } else {
                showFeedback("尚未授予「安装未知应用」权限，请开启后重试安装", true)
            }
        }

    private var fileRecipient: String? = null
    private val filePickerLauncher =
        registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri: Uri? ->
            uri ?: return@registerForActivityResult
            if (UnbezelState.mode != "connected" || fileRecipient.isNullOrBlank() || fileRecipient != UnbezelState.peerId) {
                showFeedback("接收设备已变更，文件未发送", true)
                return@registerForActivityResult
            }
            val staged = copyUriToCache(uri) ?: return@registerForActivityResult
            sendServiceAction(UnbezelService.ACTION_SEND_FILE) {
                putExtra(UnbezelService.EXTRA_FILE_PATH, staged.absolutePath)
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
        fileRecipient = savedInstanceState?.getString(STATE_FILE_RECIPIENT)

        rootCoordinator = findViewById(R.id.rootCoordinator)
        tvDeviceMeta = findViewById(R.id.tvDeviceMeta)
        tvStatusPill = findViewById(R.id.tvStatusPill)
        cardPendingInbound = findViewById(R.id.cardPendingInbound)
        tvPendingInboundDetail = findViewById(R.id.tvPendingInboundDetail)
        cardActiveBanner = findViewById(R.id.cardActiveBanner)
        findViewById<MaterialButton>(R.id.btnControlSettings).setOnClickListener {
            val panel = findViewById<View>(R.id.llControlSettings)
            panel.visibility = if (panel.visibility == View.VISIBLE) View.GONE else View.VISIBLE
            renderControlSummary()
        }
        findViewById<TextView>(R.id.tvManualToggle).setOnClickListener { header ->
            val content = findViewById<View>(R.id.llManual)
            val expanded = content.visibility != View.VISIBLE
            content.visibility = if (expanded) View.VISIBLE else View.GONE
            (header as TextView).text = if (expanded) "其他连接方式  ⌄" else "其他连接方式  ›"
        }
        findViewById<View>(R.id.btnRetry).setOnClickListener {
            sendServiceAction(if (UnbezelState.recovering) UnbezelService.ACTION_STOP else UnbezelService.ACTION_RETRY)
        }
        findViewById<View>(R.id.swAutoConnect).setOnClickListener { sendServiceAction(UnbezelService.ACTION_AUTO) }
        findViewById<View>(R.id.btnForget).setOnClickListener {
            val computer = UnbezelState.computer ?: return@setOnClickListener
            MaterialAlertDialogBuilder(this)
                .setTitle("取消与「${computer.name}」的配对？")
                .setMessage("会断开连接并移除手机上保存的信任记录。下次连接需要重新核对配对码。")
                .setNegativeButton("保留", null)
                .setPositiveButton("取消配对") { _, _ ->
                    if (UnbezelState.computer?.pin == computer.pin) {
                        etTargetAddr.text?.clear()
                        sendServiceAction(UnbezelService.ACTION_FORGET)
                    }
                }.show()
        }
        tvActiveDetail = findViewById(R.id.tvActiveDetail)
        tvAccessibilityStatus = findViewById(R.id.tvAccessibilityStatus)
        btnAccSettingsMini = findViewById(R.id.btnAccSettingsMini)
        llAccExpanded = findViewById(R.id.llAccExpanded)
        swControlRole = findViewById(R.id.swControlRole)
        swAllowAgent = findViewById(R.id.swAllowAgent)
        btnListen = findViewById(R.id.btnListen)
        btnStop = findViewById(R.id.btnStop)
        etTargetAddr = findViewById(R.id.etTargetAddr)
        llPeerList = findViewById(R.id.llPeerList)
        findViewById<MaterialButton>(R.id.btnCoffeeTable).setOnClickListener {
            startActivity(Intent(this, CoffeeTableActivity::class.java))
        }
        for (id in listOf(R.id.tvNearbyTitle, R.id.tvNearbyToggle)) {
            findViewById<TextView>(id).setOnClickListener {
                nearbyExpanded = !nearbyExpanded
                renderPeers()
            }
        }
        tvShareHint = findViewById(R.id.tvShareHint)
        btnPushClipboard = findViewById(R.id.btnPushClipboard)
        btnPullClipboard = findViewById(R.id.btnPullClipboard)
        btnSendFile = findViewById(R.id.btnSendFile)
        llParkedFiles = findViewById(R.id.llParkedFiles)
        llReceivedFilesSection = findViewById(R.id.llReceivedFilesSection)
        llReceivedFiles = findViewById(R.id.llReceivedFiles)
        tvLogsToggle = findViewById(R.id.tvLogsToggle)
        tvLogs = findViewById(R.id.tvLogs)
        tvAppVersion = findViewById(R.id.tvAppVersion)
        tvUpdateStatus = findViewById(R.id.tvUpdateStatus)
        btnUpdateAction = findViewById(R.id.btnUpdateAction)

        tvAppVersion.text = "Unbezel v${AppUpdater.currentAppVersion(this)}"
        btnUpdateAction.setOnClickListener { handleUpdateActionClick() }
        AppUpdater.cleanupStaleApks(this)

        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val savedTarget = prefs.getString(KEY_LAST_TARGET, "") ?: ""
        if (savedTarget.isNotEmpty()) etTargetAddr.setText(savedTarget)

        suppressSwitchCallbacks = true
        swControlRole.isChecked = prefs.getBoolean(KEY_CONTROL_ROLE, true)
        swAllowAgent.isChecked = prefs.getBoolean(KEY_ALLOW_AGENT, false)
        suppressSwitchCallbacks = false

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }

        val openAcc = View.OnClickListener {
            startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        }
        findViewById<MaterialButton>(R.id.btnOpenAccessibility).setOnClickListener(openAcc)
        btnAccSettingsMini.setOnClickListener(openAcc)

        findViewById<MaterialButton>(R.id.btnBatterySettings).setOnClickListener {
            openBatteryOptimizationSettings()
        }

        swControlRole.setOnCheckedChangeListener { _, checked ->
            if (suppressSwitchCallbacks) return@setOnCheckedChangeListener
            renderControlSummary()
            prefs.edit().putBoolean(KEY_CONTROL_ROLE, checked).apply()
            if (UnbezelState.mode == "idle") {
                sendServiceAction(null)
                showFeedback(
                    if (checked) "已开启跨屏鼠标控制" else "已关闭跨屏鼠标控制",
                    false
                )
            } else {
                showFeedback("已保存，重新连接后生效", false)
            }
        }

        swAllowAgent.setOnCheckedChangeListener { _, checked ->
            if (suppressSwitchCallbacks) return@setOnCheckedChangeListener
            renderControlSummary()
            prefs.edit().putBoolean(KEY_ALLOW_AGENT, checked).apply()
            sendServiceAction(UnbezelService.ACTION_SET_ALLOW_AGENT)
            showFeedback(
                if (checked) "已实时开启远端 AI 截屏与操控" else "已实时关闭远端 AI 截屏与操控",
                false
            )
        }

        findViewById<MaterialButton>(R.id.btnInboundApproveTrust).setOnClickListener {
            respondPendingInbound(approve = true, remember = true)
        }
        findViewById<MaterialButton>(R.id.btnInboundApproveOnce).setOnClickListener {
            respondPendingInbound(approve = true, remember = false)
        }
        findViewById<MaterialButton>(R.id.btnInboundReject).setOnClickListener {
            respondPendingInbound(approve = false, remember = false)
        }

        btnListen.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_START_LISTEN)
        }
        val stopListener = View.OnClickListener {
            sendServiceAction(UnbezelService.ACTION_STOP)
        }
        btnStop.setOnClickListener(stopListener)
        findViewById<MaterialButton>(R.id.btnBannerStop).setOnClickListener(stopListener)

        findViewById<MaterialButton>(R.id.btnConnect).setOnClickListener {
            connectFromInput()
        }
        etTargetAddr.setOnEditorActionListener { _, actionId, _ ->
            if (actionId == EditorInfo.IME_ACTION_GO || actionId == EditorInfo.IME_ACTION_DONE) {
                connectFromInput()
                true
            } else {
                false
            }
        }

        btnPushClipboard.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_PUSH_CLIPBOARD)
        }
        btnPullClipboard.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_PULL_CLIPBOARD)
        }
        btnSendFile.setOnClickListener {
            fileRecipient = UnbezelState.peerId
            filePickerLauncher.launch(arrayOf("*/*"))
        }

        findViewById<View>(R.id.llLogsHeader).setOnClickListener {
            logsExpanded = !logsExpanded
            tvLogs.visibility = if (logsExpanded) View.VISIBLE else View.GONE
            tvLogsToggle.text = if (logsExpanded) "收起" else "展开"
        }

        intentConsumed = savedInstanceState?.getBoolean(STATE_INTENT_CONSUMED, false) ?: false
        if (!intentConsumed) {
            handleIncomingIntent(intent)
        } else {
            val pId = savedInstanceState?.getString(STATE_PAIR_PEER_ID)
            val pPlatform = savedInstanceState?.getString(STATE_PAIR_PLATFORM)
            val pAddr = savedInstanceState?.getString(STATE_PAIR_ADDR)
            val pFp = savedInstanceState?.getString(STATE_PAIR_FP)
            if (!pId.isNullOrEmpty() && !pAddr.isNullOrEmpty() && !pFp.isNullOrEmpty()) {
                promptPairingAndConnect(pId, pPlatform ?: "桌面设备", pAddr, pFp)
            }
        }

        if (!autoUpdateCheckedThisProcess && AppUpdater.state is AppUpdateState.Idle) {
            autoUpdateCheckedThisProcess = true
            rootCoordinator.postDelayed({
                if (!isFinishing && !isDestroyed) {
                    AppUpdater.checkForUpdates(this, manual = false) { result ->
                        if (isFinishing || isDestroyed) return@checkForUpdates
                        val release = when (result) {
                            is AppUpdateState.Available -> result.release
                            is AppUpdateState.ReadyToInstall -> result.release
                            else -> null
                        }
                        if (release != null && !AppUpdater.isVersionSkipped(this, release.version)) {
                            Snackbar.make(
                                rootCoordinator,
                                "发现新版本 v${release.version}",
                                Snackbar.LENGTH_LONG
                            ).setAction("查看更新") {
                                showUpdateDialog(release)
                            }.show()
                        }
                    }
                }
            }, 1500L)
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(STATE_INTENT_CONSUMED, intentConsumed)
        outState.putString(STATE_PAIR_PEER_ID, pendingPairPeerId)
        outState.putString(STATE_PAIR_PLATFORM, pendingPairPlatform)
        outState.putString(STATE_PAIR_ADDR, pendingPairAddr)
        outState.putString(STATE_PAIR_FP, pendingPairFp)
        outState.putString(STATE_FILE_RECIPIENT, fileRecipient)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        intentConsumed = false
        handleIncomingIntent(intent)
    }

    private fun consumeIntent() {
        intentConsumed = true
        setIntent(Intent(this, MainActivity::class.java))
    }

    private fun respondPendingInbound(approve: Boolean, remember: Boolean) {
        val req = UnbezelState.pendingInbound ?: return
        sendServiceAction(UnbezelService.ACTION_RESPOND_INBOUND) {
            putExtra(UnbezelService.EXTRA_REQ_ID, req.reqId)
            putExtra(UnbezelService.EXTRA_APPROVE, approve)
            putExtra(UnbezelService.EXTRA_REMEMBER_TRUST, remember)
        }
    }

    private fun buildPinnedUri(addr: String, peerId: String, fp: String): String {
        val encodedId = Uri.encode(peerId.take(18))
        val encodedFp = Uri.encode(fp.trim())
        return "unbezel://$addr?id=$encodedId&fp=$encodedFp"
    }

    private fun handleIncomingIntent(intent: Intent?) {
        val dataUri = intent?.data
        if (dataUri != null && dataUri.scheme.equals("unbezel", ignoreCase = true)) {
            consumeIntent()
            val host = dataUri.host.orEmpty()
            val port = dataUri.port
            val fp = dataUri.getQueryParameter("fp")?.trim().orEmpty()
            if (host.isEmpty() || port <= 0 || fp.isEmpty()) {
                showFeedback("配对链接缺少有效地址或配对码，请重新扫码", true)
                return
            }
            val addr = "$host:$port"
            val peerId = dataUri.getQueryParameter("id")?.trim().orEmpty().ifEmpty { host }
            etTargetAddr.setText(buildPinnedUri(addr, peerId, fp))
            promptPairingAndConnect(peerId, "桌面设备", addr, fp)
            return
        }

        val actionCmd = intent?.getStringExtra("action")?.lowercase(Locale.US) ?: return
        consumeIntent()
        when (actionCmd) {
            "listen" -> sendServiceAction(UnbezelService.ACTION_START_LISTEN)
            "stop" -> sendServiceAction(UnbezelService.ACTION_STOP)
            "connect" -> {
                val target = intent.getStringExtra("target")?.trim().orEmpty()
                if (target.isNotEmpty()) {
                    performConnect(target, target, null, false)
                }
            }
        }
    }

    private fun connectFromInput() {
        val raw = etTargetAddr.text?.toString()?.trim().orEmpty()
        if (raw.isEmpty()) {
            showFeedback("请输入电脑端的 IP:端口，或扫码打开链接", true)
            return
        }
        if (raw.startsWith("unbezel://", ignoreCase = true)) {
            val uri = Uri.parse(raw)
            val host = uri.host.orEmpty()
            val port = uri.port
            val fp = uri.getQueryParameter("fp")?.trim().orEmpty()
            if (host.isEmpty() || port <= 0 || fp.isEmpty()) {
                showFeedback("配对链接必须包含有效的地址和配对码", true)
                return
            }
            val addr = "$host:$port"
            val peerId = uri.getQueryParameter("id")?.trim().orEmpty().ifEmpty { host }
            promptPairingAndConnect(peerId, "桌面设备", addr, fp)
            return
        }
        performConnect(raw, raw, null, false)
    }

    private fun isFingerprintTrusted(fp: String): Boolean {
        val clean = fp.trim().uppercase(Locale.US)
        if (clean.isEmpty()) return false
        val set = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
            .getStringSet(KEY_TRUSTED_FPS, emptySet()) ?: emptySet()
        return set.any { it.equals(clean, ignoreCase = true) }
    }

    private fun clearPendingPairState() {
        pendingPairPeerId = null
        pendingPairPlatform = null
        pendingPairAddr = null
        pendingPairFp = null
    }

    private fun promptPairingAndConnect(
        peerId: String,
        platform: String,
        addr: String,
        fp: String
    ) {
        val cleanFp = fp.trim()
        if (cleanFp.isEmpty()) {
            showFeedback("该设备未提供有效配对码，无法通过配对流程验证", true)
            return
        }
        val displayPinned = buildPinnedUri(addr, peerId, cleanFp)
        if (isFingerprintTrusted(cleanFp)) {
            performConnect(addr, displayPinned, cleanFp, false)
            return
        }
        pendingPairPeerId = peerId
        pendingPairPlatform = platform
        pendingPairAddr = addr
        pendingPairFp = cleanFp

        pairDialog?.dismiss()
        pairDialog = MaterialAlertDialogBuilder(this)
            .setTitle("核对配对码并连接")
            .setMessage("即将连接到「$peerId」（$platform）\n地址：$addr\n\n请核对电脑上的配对码\n$cleanFp")
            .setNegativeButton("取消") { _, _ -> clearPendingPairState() }
            .setOnCancelListener { clearPendingPairState() }
            .setNeutralButton("仅本次连接") { _, _ ->
                clearPendingPairState()
                performConnect(addr, displayPinned, cleanFp, false)
            }
            .setPositiveButton("信任并连接") { _, _ ->
                clearPendingPairState()
                // Trust is persisted by UnbezelService ONLY after authenticated QUIC handshake verifies fp.
                performConnect(addr, displayPinned, cleanFp, true)
            }
            .show()
    }

    private fun performConnect(
        addr: String,
        displayTarget: String,
        expectedFp: String?,
        rememberTrust: Boolean
    ) {
        // Keep full pinned unbezel:// URI in input/prefs so pressing Connect again retains pin verification.
        etTargetAddr.setText(displayTarget)
        getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
            .edit()
            .putString(KEY_LAST_TARGET, displayTarget)
            .apply()
        sendServiceAction(UnbezelService.ACTION_CONNECT) {
            putExtra(UnbezelService.EXTRA_TARGET, addr)
            if (!expectedFp.isNullOrEmpty()) {
                putExtra(UnbezelService.EXTRA_EXPECTED_FP, expectedFp)
            }
            putExtra(UnbezelService.EXTRA_REMEMBER_TRUST, rememberTrust)
        }
    }

    private fun openBatteryOptimizationSettings() {
        try {
            startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
        } catch (_: Throwable) {
            val fallback = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS).apply {
                data = Uri.fromParts("package", packageName, null)
            }
            startActivity(fallback)
        }
    }

    override fun onDestroy() {
        pairDialog?.dismiss()
        pairDialog = null
        updateDialog?.dismiss()
        updateDialog = null
        updateDownloadProgressBar = null
        updateDownloadProgressText = null
        super.onDestroy()
    }

    override fun onStart() {
        super.onStart()
        sendServiceAction(UnbezelService.ACTION_RESUME)
        UnbezelState.addListener(stateListener)
        UnbezelState.addNoticeListener(noticeListener)
        AppUpdater.addListener(updateListener)
        render()
    }

    override fun onStop() {
        UnbezelState.removeListener(stateListener)
        UnbezelState.removeNoticeListener(noticeListener)
        AppUpdater.removeListener(updateListener)
        super.onStop()
    }

    private fun currentRole(): String = if (swControlRole.isChecked) "control" else "pocket"

    private fun sendServiceAction(action: String?, extraBlock: (Intent.() -> Unit)? = null) {
        val intent = Intent(this, UnbezelService::class.java).apply {
            this.action = action
            putExtra(UnbezelService.EXTRA_ROLE, currentRole())
            putExtra(UnbezelService.EXTRA_ALLOW_AGENT, swAllowAgent.isChecked)
            extraBlock?.invoke(this)
        }
        ContextCompat.startForegroundService(this, intent)
    }

    private fun showFeedback(message: String, isError: Boolean) {
        val sb = Snackbar.make(
            rootCoordinator,
            message,
            if (isError) Snackbar.LENGTH_LONG else Snackbar.LENGTH_SHORT
        )
        sb.show()
    }

    private fun renderControlSummary() {
        val expanded = findViewById<View>(R.id.llControlSettings).visibility == View.VISIBLE
        val status = buildList {
            if (swControlRole.isChecked) add(if (UnbezelState.accessibilityConnected) "允许跨屏" else "跨屏需授权")
            if (swAllowAgent.isChecked) add("允许 AI 操作")
        }
        val label = (listOf("跨屏控制与权限") + status).joinToString(" · ")
        findViewById<MaterialButton>(R.id.btnControlSettings).text = label + if (expanded) "  ⌄" else "  ›"
    }

    private fun render() {
        renderControlSummary()
        val fp = UnbezelState.fingerprint.ifEmpty { "..." }
        tvDeviceMeta.text = "${Build.MODEL} · 配对码 $fp"

        // Pending Inbound Approval Card
        val pendingIn = UnbezelState.pendingInbound
        if (pendingIn != null) {
            cardPendingInbound.visibility = View.VISIBLE
            tvPendingInboundDetail.text =
                "设备「${pendingIn.deviceId}」（${pendingIn.platform} · ${pendingIn.remoteAddr}）\n请核对电脑端配对码：${pendingIn.fingerprint}"
        } else {
            cardPendingInbound.visibility = View.GONE
        }

        // Collapsible Accessibility Card
        val accOn = UnbezelState.accessibilityConnected
        tvAccessibilityStatus.text = if (accOn) "已开启" else "未开启"
        tvAccessibilityStatus.setTextColor(
            ContextCompat.getColor(this, if (accOn) R.color.unbezel_ok_text else R.color.unbezel_warn_text)
        )
        llAccExpanded.visibility = if (accOn) View.GONE else View.VISIBLE
        btnAccSettingsMini.visibility = if (accOn) View.VISIBLE else View.GONE

        // Dynamic rounded status pill + active detail strip
        val mode = UnbezelState.mode
        val recovering = mode == "connecting" && UnbezelState.recovering
        val pillBgColor: Int
        val pillTextColor: Int
        when (mode) {
            "connected" -> {
                tvStatusPill.text = "已连接"
                pillBgColor = R.color.unbezel_ok_soft
                pillTextColor = R.color.unbezel_ok_text
                tvActiveDetail.text = UnbezelState.peerLabel
                cardActiveBanner.visibility = View.VISIBLE
            }
            "listening" -> {
                tvStatusPill.text = "等待连接"
                pillBgColor = R.color.unbezel_blue_soft
                pillTextColor = R.color.unbezel_blue
                tvActiveDetail.text = "电脑可连接 ${UnbezelState.listenAddr}"
                cardActiveBanner.visibility = View.VISIBLE
            }
            "connecting" -> {
                tvStatusPill.text = if (recovering) "等待电脑上线" else "连接中"
                pillBgColor = R.color.unbezel_warn_soft
                pillTextColor = R.color.unbezel_warn_text
                tvActiveDetail.text = "正在与桌面设备建立加密连接..."
                cardActiveBanner.visibility = if (recovering) View.GONE else View.VISIBLE
            }
            else -> {
                tvStatusPill.text = "未连接"
                pillBgColor = R.color.unbezel_idle_soft
                pillTextColor = R.color.unbezel_muted
                cardActiveBanner.visibility = View.GONE
            }
        }
        val pillDrawable = (tvStatusPill.background.mutate() as? GradientDrawable)
            ?: GradientDrawable().apply { cornerRadius = 999f }
        pillDrawable.setColor(ContextCompat.getColor(this, pillBgColor))
        tvStatusPill.background = pillDrawable
        tvStatusPill.setTextColor(ContextCompat.getColor(this, pillTextColor))

        val saved = UnbezelState.computer
        val showSaved = saved != null && (mode == "idle" || recovering || (mode == "connected" && saved.id == UnbezelState.peerId))
        findViewById<View>(R.id.cardSavedComputer).visibility = if (showSaved) View.VISIBLE else View.GONE
        if (saved != null && showSaved) {
            val status = when {
                recovering -> "正在验证设备身份"
                saved.identityChanged -> "身份已变化，请取消配对后重新核对"
                saved.paused -> "已主动断开"
                !saved.automatic -> "自动连接已关闭"
                else -> "离线，等待电脑上线"
            }
            findViewById<TextView>(R.id.tvSavedComputer).apply {
                visibility = if (mode == "idle" || recovering) View.VISIBLE else View.GONE
                text = "${saved.name} · $status"
            }
            findViewById<MaterialSwitch>(R.id.swAutoConnect).apply {
                isChecked = saved.automatic
                isEnabled = !saved.identityChanged
            }
            findViewById<MaterialButton>(R.id.btnRetry).apply {
                text = if (recovering) "停止" else "重连"
                visibility = if ((mode == "idle" || recovering) && !saved.identityChanged) View.VISIBLE else View.GONE
            }
        }

        // Connection controls
        btnListen.isEnabled = mode == "idle"
        btnListen.text = when (mode) {
            "connected" -> "已连接桌面设备"
            "listening" -> "正在等待电脑连接…"
            "connecting" -> "正在连接..."
            else -> "等待电脑连接"
        }
        btnStop.isEnabled = mode != "idle"

        // Clipboard & File controls enabled only while connected
        val isConnected = mode == "connected"
        btnPushClipboard.isEnabled = isConnected
        btnPullClipboard.isEnabled = isConnected
        btnSendFile.isEnabled = isConnected
        tvShareHint.text = if (isConnected) "已就绪" else "连接后可用"
        tvShareHint.setTextColor(
            ContextCompat.getColor(this, if (isConnected) R.color.unbezel_ok_text else R.color.unbezel_muted)
        )

        renderPeers()
        renderParkedFiles()
        renderReceivedFiles()
        tvLogs.text = UnbezelState.snapshotLogs().ifEmpty { "等待事件..." }
    }

    private var nearbyExpanded = false

    private fun renderPeers() {
        llPeerList.removeAllViews()
        val connected = UnbezelState.mode == "connected"
        if (!connected) nearbyExpanded = false
        val peers = UnbezelState.snapshotPeers().filterNot { connected && it.id == UnbezelState.peerId }
        val expanded = !connected || nearbyExpanded
        val toggle = findViewById<TextView>(R.id.tvNearbyToggle)
        toggle.text = when {
            !connected -> "自动查找"
            expanded -> "收起  ▴"
            else -> "展开  ▾"
        }
        toggle.isClickable = connected
        findViewById<TextView>(R.id.tvNearbyTitle).apply {
            text = if (connected) "附近设备（${peers.size}）" else "附近设备"
            isClickable = connected
        }
        llPeerList.visibility = if (expanded) View.VISIBLE else View.GONE
        if (!expanded) return
        if (peers.isEmpty()) {
            val empty = TextView(this).apply {
                text = if (connected) "暂未发现其他设备" else "暂未发现附近电脑，请在电脑上打开 Unbezel，并连接同一网络"
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
                textSize = 12f
                setPadding(0, 6, 0, 4)
            }
            llPeerList.addView(empty)
            return
        }

        val dp = resources.displayMetrics.density
        for (p in peers) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding((12 * dp).toInt(), (10 * dp).toInt(), (12 * dp).toInt(), (10 * dp).toInt())
                setBackgroundResource(R.drawable.bg_peer_item)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = (8 * dp).toInt() }
            }
            val trustedTag = if (isFingerprintTrusted(p.fingerprint)) " · 已信任" else ""
            val info = TextView(this).apply {
                val platform = if (p.platform.equals("macos", ignoreCase = true)) "macOS" else p.platform
                text = "${peerTitle(p.name.ifBlank { p.id })} ($platform)$trustedTag"
                textSize = 12.5f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            }
            val btn = MaterialButton(this).apply {
                text = if (connected) "需先断开" else "连接"
                isEnabled = !connected
                setOnClickListener {
                    promptPairingAndConnect(p.id, p.platform, p.addr, p.fingerprint)
                }
            }
            row.addView(info)
            row.addView(btn)
            llPeerList.addView(row)
        }
    }

    private fun renderParkedFiles() {
        val parked = UnbezelState.snapshotParkedShelf()
        llParkedFiles.removeAllViews()
        if (parked.isEmpty()) {
            llParkedFiles.visibility = View.GONE
            return
        }
        llParkedFiles.visibility = View.VISIBLE
        val dp = resources.displayMetrics.density
        for (item in parked) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding((12 * dp).toInt(), (10 * dp).toInt(), (12 * dp).toInt(), (10 * dp).toInt())
                setBackgroundResource(R.drawable.bg_incoming_item)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = (8 * dp).toInt() }
            }
            val progressTag = if (item.fileCount > 1 && item.receivedCount > 0) {
                " · 已完成 ${item.receivedCount}/${item.fileCount}"
            } else {
                ""
            }
            val errLine = if (!item.error.isNullOrEmpty()) "\n${item.error}" else ""
            val info = TextView(this).apply {
                text = "${item.summary}\n来自 ${item.source} · ${formatBytes(item.totalBytes)}$progressTag$errLine"
                textSize = 12.5f
                setTextColor(
                    ContextCompat.getColor(
                        context,
                        if (!item.error.isNullOrEmpty() || item.expired) R.color.unbezel_err else R.color.unbezel_ink
                    )
                )
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            }
            val btn = MaterialButton(this).apply {
                text = when {
                    item.receiving -> "接收中..."
                    item.expired -> "清除"
                    !item.error.isNullOrEmpty() -> "重试"
                    else -> "接收"
                }
                isEnabled = !item.receiving
                setOnClickListener {
                    if (item.expired) {
                        sendServiceAction(UnbezelService.ACTION_DISMISS_SHELF) {
                            putExtra(UnbezelService.EXTRA_PAYLOAD_ID, item.payloadId)
                        }
                    } else {
                        sendServiceAction(UnbezelService.ACTION_TAKE_SHELF) {
                            putExtra(UnbezelService.EXTRA_PAYLOAD_ID, item.payloadId)
                        }
                    }
                }
            }
            row.addView(info)
            row.addView(btn)
            llParkedFiles.addView(row)
        }
    }

    private fun renderReceivedFiles() {
        val files = UnbezelState.snapshotReceivedFiles()
        llReceivedFiles.removeAllViews()
        if (files.isEmpty()) {
            llReceivedFilesSection.visibility = View.GONE
            return
        }
        llReceivedFilesSection.visibility = View.VISIBLE
        val dp = resources.displayMetrics.density
        for (f in files) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding((12 * dp).toInt(), (9 * dp).toInt(), (12 * dp).toInt(), (9 * dp).toInt())
                setBackgroundResource(R.drawable.bg_peer_item)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = (6 * dp).toInt() }
                setOnClickListener { openReceivedFile(f) }
            }
            val info = TextView(this).apply {
                text = "${f.name}\n${formatBytes(f.bytes)} · ${f.timeText}"
                textSize = 12.5f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            }
            val openLabel = TextView(this).apply {
                text = "打开"
                textSize = 12.5f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_blue))
                setPadding((10 * dp).toInt(), 0, 0, 0)
            }
            row.addView(info)
            row.addView(openLabel)
            llReceivedFiles.addView(row)
        }
    }

    private fun openReceivedFile(item: ReceivedFileItem) {
        val file = File(item.savedPath)
        if (!file.exists()) {
            showFeedback("文件不存在或已被移除", true)
            return
        }
        try {
            val uri = FileProvider.getUriForFile(this, "$packageName.fileprovider", file)
            val ext = file.extension.lowercase(Locale.US)
            val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "*/*"
            val viewIntent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, mime)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            startActivity(Intent.createChooser(viewIntent, "打开 ${item.name}"))
        } catch (t: Throwable) {
            showFeedback("无法打开文件：${t.message}", true)
        }
    }

    private fun handleUpdateActionClick() {
        when (val st = AppUpdater.state) {
            is AppUpdateState.Checking -> return
            is AppUpdateState.Available -> showUpdateDialog(st.release)
            is AppUpdateState.Downloading -> showDownloadProgressDialog(st.release, st.downloadedBytes, st.totalBytes)
            is AppUpdateState.ReadyToInstall -> requestInstallApk(st.apkFile)
            is AppUpdateState.Failed -> {
                if (st.release != null) {
                    showUpdateDialog(st.release)
                } else {
                    triggerManualUpdateCheck()
                }
            }
            is AppUpdateState.Idle,
            is AppUpdateState.UpToDate -> triggerManualUpdateCheck()
        }
    }

    private fun triggerManualUpdateCheck() {
        AppUpdater.checkForUpdates(this, manual = true) { result ->
            if (isFinishing || isDestroyed) return@checkForUpdates
            when (result) {
                is AppUpdateState.Available -> showUpdateDialog(result.release)
                is AppUpdateState.ReadyToInstall -> showUpdateDialog(result.release)
                is AppUpdateState.UpToDate -> showFeedback("当前已是最新版本 (v${result.currentVersion})", false)
                is AppUpdateState.Failed -> showFeedback("检查更新失败：${result.message}", true)
                else -> {}
            }
        }
    }

    private fun renderUpdateState(state: AppUpdateState) {
        when (state) {
            is AppUpdateState.Idle -> {
                tvUpdateStatus.text = "应用内更新"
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
                tvUpdateStatus.text = "已是最新版本"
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
                } else {
                    -1
                }
                val summary = if (pct >= 0) {
                    "正在下载 v${state.release.version}（$pct%）"
                } else {
                    "正在下载 v${state.release.version}（${formatBytes(state.downloadedBytes)}）"
                }
                tvUpdateStatus.text = summary
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_blue))
                btnUpdateAction.text = if (pct >= 0) "下载 $pct%" else "下载中"
                btnUpdateAction.isEnabled = true

                updateDownloadProgressBar?.let { bar ->
                    if (pct >= 0) {
                        bar.isIndeterminate = false
                        bar.setProgressCompat(pct, true)
                    } else {
                        bar.isIndeterminate = true
                    }
                }
                updateDownloadProgressText?.text = if (state.totalBytes > 0L) {
                    "${formatBytes(state.downloadedBytes)} / ${formatBytes(state.totalBytes)}（$pct%）"
                } else {
                    "已下载 ${formatBytes(state.downloadedBytes)}..."
                }
            }
            is AppUpdateState.ReadyToInstall -> {
                tvUpdateStatus.text = "v${state.release.version} 已就绪（校验通过）"
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_ok_text))
                btnUpdateAction.text = "立即安装"
                btnUpdateAction.isEnabled = true
            }
            is AppUpdateState.Failed -> {
                tvUpdateStatus.text = state.message
                tvUpdateStatus.setTextColor(ContextCompat.getColor(this, R.color.unbezel_err))
                btnUpdateAction.text = if (state.release != null) "重试更新" else "重试"
                btnUpdateAction.isEnabled = true
                if (updateDownloadProgressBar != null) {
                    updateDialog?.dismiss()
                    updateDialog = null
                    updateDownloadProgressBar = null
                    updateDownloadProgressText = null
                    showFeedback("下载更新失败：${state.message}", true)
                }
            }
        }
    }

    private fun showUpdateDialog(release: AndroidReleaseInfo) {
        if (isFinishing || isDestroyed) return
        updateDialog?.dismiss()
        updateDownloadProgressBar = null
        updateDownloadProgressText = null

        val currentState = AppUpdater.state
        val readyApk = (currentState as? AppUpdateState.ReadyToInstall)
            ?.takeIf { it.release.version == release.version && it.apkFile.isFile }
            ?.apkFile

        val currentVer = AppUpdater.currentAppVersion(this)
        val sizeLine = if (release.size > 0L) "安装包大小：${formatBytes(release.size)}（下载后自动校验 SHA-256）" else "下载后将自动校验 SHA-256"
        val notesText = release.notes.ifBlank { "包含稳定性改进与功能更新。" }
        val message = "当前版本：v$currentVer → 最新版本：v${release.version}\n$sizeLine\n\n更新内容：\n$notesText"

        val dp = resources.displayMetrics.density
        val contentScroll = ScrollView(this).apply {
            val tv = TextView(context).apply {
                text = message
                textSize = 13.5f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
                setPadding((22 * dp).toInt(), (12 * dp).toInt(), (22 * dp).toInt(), (4 * dp).toInt())
                setLineSpacing(4 * dp, 1f)
            }
            addView(tv)
        }

        val builder = MaterialAlertDialogBuilder(this)
            .setTitle("发现新版本 v${release.version}")
            .setView(contentScroll)
            .setNegativeButton("稍后", null)
            .setNeutralButton("跳过此版本") { _, _ ->
                AppUpdater.skipVersion(this, release.version)
                showFeedback("已跳过 v${release.version}，可随时点击底部手动检查", false)
            }

        if (readyApk != null) {
            builder.setPositiveButton("立即安装") { _, _ ->
                requestInstallApk(readyApk)
            }
        } else {
            builder.setPositiveButton("下载并安装") { _, _ ->
                startUpdateDownload(release)
            }
        }
        updateDialog = builder.show()
    }

    private fun startUpdateDownload(release: AndroidReleaseInfo) {
        showDownloadProgressDialog(release, 0L, release.size)
        AppUpdater.startDownload(this, release) { apkFile ->
            if (isFinishing || isDestroyed) return@startDownload
            updateDialog?.dismiss()
            updateDialog = null
            updateDownloadProgressBar = null
            updateDownloadProgressText = null
            requestInstallApk(apkFile)
        }
    }

    private fun showDownloadProgressDialog(
        release: AndroidReleaseInfo,
        downloadedBytes: Long,
        totalBytes: Long
    ) {
        if (isFinishing || isDestroyed) return
        updateDialog?.dismiss()

        val dp = resources.displayMetrics.density
        val container = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding((22 * dp).toInt(), (16 * dp).toInt(), (22 * dp).toInt(), (8 * dp).toInt())
        }
        val progressBar = LinearProgressIndicator(this).apply {
            max = 100
            isIndeterminate = totalBytes <= 0L
            if (totalBytes > 0L) {
                val pct = ((downloadedBytes * 100L) / totalBytes).coerceIn(0L, 100L).toInt()
                setProgressCompat(pct, false)
            }
        }
        val statusText = TextView(this).apply {
            textSize = 13f
            setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
            setPadding(0, (10 * dp).toInt(), 0, 0)
            text = if (totalBytes > 0L) {
                val pct = ((downloadedBytes * 100L) / totalBytes).coerceIn(0L, 100L).toInt()
                "${formatBytes(downloadedBytes)} / ${formatBytes(totalBytes)}（$pct%）"
            } else {
                "正在连接下载服务器..."
            }
        }
        container.addView(progressBar)
        container.addView(statusText)

        updateDownloadProgressBar = progressBar
        updateDownloadProgressText = statusText

        updateDialog = MaterialAlertDialogBuilder(this)
            .setTitle("正在下载 v${release.version}")
            .setView(container)
            .setCancelable(true)
            .setNegativeButton("取消下载") { _, _ ->
                AppUpdater.cancelDownload()
                updateDownloadProgressBar = null
                updateDownloadProgressText = null
            }
            .setPositiveButton("后台下载") { _, _ ->
                updateDownloadProgressBar = null
                updateDownloadProgressText = null
            }
            .setOnDismissListener {
                updateDownloadProgressBar = null
                updateDownloadProgressText = null
            }
            .show()
    }

    private fun requestInstallApk(apkFile: File) {
        if (!apkFile.isFile) {
            showFeedback("安装包已被清理，请重新下载", true)
            return
        }
        if (!packageManager.canRequestPackageInstalls()) {
            pendingInstallApk = apkFile
            updateDialog?.dismiss()
            updateDialog = MaterialAlertDialogBuilder(this)
                .setTitle("需要开启应用安装权限")
                .setMessage("请在系统设置中允许 Unbezel「安装未知应用」，返回后将自动启动安装程序。")
                .setNegativeButton("取消") { _, _ -> pendingInstallApk = null }
                .setPositiveButton("前往开启") { _, _ ->
                    val permIntent = Intent(
                        Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                        Uri.parse("package:$packageName")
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
            val installIntent = AppUpdater.buildInstallIntent(this, apkFile)
            startActivity(installIntent)
        } catch (t: Throwable) {
            showFeedback("无法拉起系统安装程序：${t.message}", true)
        }
    }

    private fun formatBytes(bytes: Long): String {
        val b = bytes.toDouble()
        return when {
            b >= 1_073_741_824.0 -> String.format(Locale.US, "%.2f GB", b / 1_073_741_824.0)
            b >= 1_048_576.0 -> String.format(Locale.US, "%.1f MB", b / 1_048_576.0)
            b >= 1_024.0 -> String.format(Locale.US, "%.1f KB", b / 1_024.0)
            else -> "$bytes B"
        }
    }

    private fun copyUriToCache(uri: Uri): File? {
        return try {
            var displayName = "shared_file.bin"
            contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { cursor ->
                    if (cursor.moveToFirst()) {
                        val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                        if (idx >= 0) displayName = cursor.getString(idx) ?: displayName
                    }
                }
            val safeName = displayName.replace(Regex("[^a-zA-Z0-9._\\-\\u4e00-\\u9fa5]"), "_")
            val dst = File(cacheDir, safeName)
            contentResolver.openInputStream(uri)?.use { input ->
                dst.outputStream().use { output -> input.copyTo(output) }
            }
            dst
        } catch (t: Throwable) {
            UnbezelState.appendLog("error", "读取所选文件失败: ${t.message}")
            showFeedback("读取文件失败：${t.message}", true)
            null
        }
    }
}
