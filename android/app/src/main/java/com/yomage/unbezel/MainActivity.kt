package com.yomage.unbezel

import android.Manifest
import android.annotation.SuppressLint
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Matrix
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.provider.Settings
import android.text.TextUtils
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.webkit.MimeTypeMap
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.PopupMenu
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import com.google.android.material.bottomnavigation.BottomNavigationView
import com.google.android.material.button.MaterialButton
import com.google.android.material.card.MaterialCardView
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import com.google.android.material.materialswitch.MaterialSwitch
import com.google.android.material.snackbar.Snackbar
import com.google.android.material.textfield.TextInputEditText
import java.io.File
import java.util.Locale

class MainActivity : AppCompatActivity() {
    companion object {
        const val EXTRA_OPEN_TAB = "open_tab"
        const val TAB_CONNECT = 0
        const val TAB_TABLE = 1
        const val TAB_WORKSPACE = 2
        const val TAB_REMOTE = 3

        private const val PREFS_NAME = "unbezel_prefs"
        private const val KEY_LAST_TARGET = "last_target"
        private const val KEY_CONTROL_ROLE = "control_role"
        private const val KEY_ALLOW_AGENT = "allow_agent"
        private const val KEY_TRUSTED_FPS = "trusted_fingerprints"
        private const val STATE_INTENT_CONSUMED = "intent_consumed"
        private const val STATE_ACTIVE_TAB = "active_tab"
        private const val STATE_PAIR_PEER_ID = "pair_peer_id"
        private const val STATE_PAIR_PLATFORM = "pair_platform"
        private const val STATE_PAIR_ADDR = "pair_addr"
        private const val STATE_PAIR_FP = "pair_fp"
        private const val STATE_FILE_RECIPIENT = "file_recipient"
    }

    // Shell views
    private lateinit var rootCoordinator: View
    private lateinit var tvTopTitle: TextView
    private lateinit var btnTopSettings: View
    private lateinit var viewUpdateBadge: View
    private lateinit var llTableTopActions: View
    private lateinit var panelConnect: View
    private lateinit var panelTable: View
    private lateinit var panelWorkspace: View
    private lateinit var panelRemote: View
    private lateinit var bottomNav: BottomNavigationView

    // Tab 1: Connect views (aligned 1:1 with iOS ConnectTabView)
    private lateinit var cardPendingInbound: MaterialCardView
    private lateinit var tvPendingInboundDetail: TextView
    private lateinit var viewStatusDot: View
    private lateinit var tvConnectionTitle: TextView
    private lateinit var tvHeroBadge: TextView
    private lateinit var llConnectedPeerCard: View
    private lateinit var ivConnectedPeerIcon: ImageView
    private lateinit var tvConnectedPeerName: TextView
    private lateinit var tvConnectedPeerMeta: TextView
    private lateinit var llSavedComputerCard: View
    private lateinit var ivSavedComputerIcon: ImageView
    private lateinit var tvSavedComputerName: TextView
    private lateinit var tvSavedComputerStatus: TextView
    private lateinit var btnRetrySaved: MaterialButton
    private lateinit var llListeningCard: View
    private lateinit var tvListeningSubtitle: TextView
    private lateinit var tvListenAddr: TextView
    private lateinit var btnCopyListenAddr: MaterialButton
    private lateinit var cardAccessibilityWarning: View
    private lateinit var btnEnableAccessibility: MaterialButton
    private lateinit var llSavedOptionsRow: View
    private lateinit var swAutoConnect: MaterialSwitch
    private lateinit var btnSavedMore: ImageButton
    private lateinit var tvConnectionHint: TextView
    private lateinit var llPairingCodeRow: View
    private lateinit var tvFingerprint: TextView
    private lateinit var llNearbyHeader: View
    private lateinit var tvNearbyCount: TextView
    private lateinit var tvNearbyRescan: TextView
    private lateinit var tvNearbyChevron: TextView
    private lateinit var tvNearbySwitchHint: TextView
    private lateinit var llNearbyScanning: View
    private lateinit var tvNearbyEmptyConnected: TextView
    private lateinit var llPeerList: LinearLayout
    private lateinit var llManualContent: View
    private lateinit var tvManualChevron: TextView
    private lateinit var etTargetAddr: TextInputEditText
    private lateinit var btnDirectConnect: MaterialButton
    private lateinit var btnStartListen: MaterialButton

    // Tab 2: Coffee Table panel
    private lateinit var tablePanel: CoffeeTablePanel

    // Tab 3: Clipboard & Files views (aligned 1:1 with iOS WorkspaceTabView)
    private lateinit var tvClipboardStatus: TextView
    private lateinit var btnPushClipboard: MaterialButton
    private lateinit var btnPullClipboard: MaterialButton
    private lateinit var llLastClipboardBox: View
    private lateinit var tvLastClipboardText: TextView
    private lateinit var tvSendFileTarget: TextView
    private lateinit var btnSendFile: MaterialButton
    private lateinit var cardParkedFiles: View
    private lateinit var llParkedFiles: LinearLayout
    private lateinit var tvReceivedEmpty: TextView
    private lateinit var tvReceivedFolderHint: TextView
    private lateinit var llReceivedFiles: LinearLayout

    // Tab 4: Remote Desktop Preview views (aligned 1:1 with iOS RemotePreviewTabView)
    private lateinit var tvRemoteTarget: TextView
    private lateinit var btnRefreshScreenshot: MaterialButton
    private lateinit var swRemoteRightClick: MaterialSwitch
    private lateinit var tvRemoteError: TextView
    private lateinit var ivRemoteScreenshot: ImageView
    private lateinit var llRemotePlaceholder: View
    private lateinit var btnRemoteScrollUp: MaterialButton
    private lateinit var btnRemoteScrollDown: MaterialButton
    private lateinit var etRemoteText: TextInputEditText
    private lateinit var btnRemoteSendText: MaterialButton

    private lateinit var updateHelper: UpdateDialogHelper

    private var activeTab = TAB_CONNECT
    private var nearbyExpanded = false
    private var manualExpanded = false
    private var lastMode = ""
    private var lastShownNoticeSeq = 0L
    private var intentConsumed = false
    private var pendingPairPeerId: String? = null
    private var pendingPairPlatform: String? = null
    private var pendingPairAddr: String? = null
    private var pendingPairFp: String? = null
    private var pairDialog: AlertDialog? = null
    private var autoUpdateCheckedThisProcess = false
    private var fileRecipient: String? = null
    private val personalCard by lazy { PersonalDevicesCard(findViewById(R.id.personalDevices)) }
    private var lastInvitation: Long? = null
    private var lastViewTarget: String? = null

    private val stateListener: () -> Unit = { render() }
    private val updateListener: (AppUpdateState) -> Unit = { st ->
        renderUpdateBadge(st)
        updateHelper.onUpdateStateChanged(st)
    }
    private val noticeListener: (UiNotice) -> Unit = { notice ->
        if (notice.seq > lastShownNoticeSeq) {
            lastShownNoticeSeq = notice.seq
            showFeedback(notice.message, notice.level == "error")
        }
    }

    private val notifPermLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    private val filePickerLauncher =
        registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri: Uri? ->
            uri ?: return@registerForActivityResult
            if (fileRecipient.isNullOrBlank() || fileRecipient != PersonalDevices.recipient) {
                showFeedback("接收设备已变更，文件未发送", true)
                return@registerForActivityResult
            }
            val staged = copyUriToCache(uri) ?: return@registerForActivityResult
            sendServiceAction(UnbezelService.ACTION_SEND_FILE) {
                putExtra(UnbezelService.EXTRA_FILE_PATH, staged.absolutePath)
            }
        }

    @SuppressLint("ClickableViewAccessibility")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        fileRecipient = savedInstanceState?.getString(STATE_FILE_RECIPIENT)
        activeTab = savedInstanceState?.getInt(STATE_ACTIVE_TAB, TAB_CONNECT) ?: TAB_CONNECT

        bindViews()
        updateHelper = UpdateDialogHelper(this) { rootCoordinator }
        tablePanel = CoffeeTablePanel(
            activity = this,
            root = panelTable,
            btnTopRefresh = findViewById(R.id.btnTableRefresh),
            btnTopSelect = findViewById(R.id.btnTableSelect),
            btnTopAdd = findViewById(R.id.btnTableAdd)
        )
        AppUpdater.cleanupStaleApks(this)

        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val savedTarget = prefs.getString(KEY_LAST_TARGET, "").orEmpty()
        if (savedTarget.isNotEmpty()) etTargetAddr.setText(savedTarget)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }

        wireNavigation()
        wireConnectTab()
        wireWorkspaceTab()
        wireRemoteTab()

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

        selectTab(activeTab, syncNav = true)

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
                                updateHelper.showUpdateDialog(release)
                            }.show()
                        }
                    }
                }
            }, 1500L)
        }
    }

    private fun bindViews() {
        rootCoordinator = findViewById(R.id.rootCoordinator)
        tvTopTitle = findViewById(R.id.tvTopTitle)
        btnTopSettings = findViewById(R.id.btnTopSettings)
        viewUpdateBadge = findViewById(R.id.viewUpdateBadge)
        llTableTopActions = findViewById(R.id.llTableTopActions)
        panelConnect = findViewById(R.id.panelConnect)
        panelTable = findViewById(R.id.panelTable)
        panelWorkspace = findViewById(R.id.panelWorkspace)
        panelRemote = findViewById(R.id.panelRemote)
        bottomNav = findViewById(R.id.bottomNav)

        // Connect tab
        cardPendingInbound = findViewById(R.id.cardPendingInbound)
        tvPendingInboundDetail = findViewById(R.id.tvPendingInboundDetail)
        viewStatusDot = findViewById(R.id.viewStatusDot)
        tvConnectionTitle = findViewById(R.id.tvConnectionTitle)
        tvHeroBadge = findViewById(R.id.tvHeroBadge)
        llConnectedPeerCard = findViewById(R.id.llConnectedPeerCard)
        ivConnectedPeerIcon = findViewById(R.id.ivConnectedPeerIcon)
        tvConnectedPeerName = findViewById(R.id.tvConnectedPeerName)
        tvConnectedPeerMeta = findViewById(R.id.tvConnectedPeerMeta)
        llSavedComputerCard = findViewById(R.id.llSavedComputerCard)
        ivSavedComputerIcon = findViewById(R.id.ivSavedComputerIcon)
        tvSavedComputerName = findViewById(R.id.tvSavedComputerName)
        tvSavedComputerStatus = findViewById(R.id.tvSavedComputerStatus)
        btnRetrySaved = findViewById(R.id.btnRetrySaved)
        llListeningCard = findViewById(R.id.llListeningCard)
        tvListeningSubtitle = findViewById(R.id.tvListeningSubtitle)
        tvListenAddr = findViewById(R.id.tvListenAddr)
        btnCopyListenAddr = findViewById(R.id.btnCopyListenAddr)
        cardAccessibilityWarning = findViewById(R.id.cardAccessibilityWarning)
        btnEnableAccessibility = findViewById(R.id.btnEnableAccessibility)
        llSavedOptionsRow = findViewById(R.id.llSavedOptionsRow)
        swAutoConnect = findViewById(R.id.swAutoConnect)
        btnSavedMore = findViewById(R.id.btnSavedMore)
        tvConnectionHint = findViewById(R.id.tvConnectionHint)
        llPairingCodeRow = findViewById(R.id.llPairingCodeRow)
        tvFingerprint = findViewById(R.id.tvFingerprint)
        llNearbyHeader = findViewById(R.id.llNearbyHeader)
        tvNearbyCount = findViewById(R.id.tvNearbyCount)
        tvNearbyRescan = findViewById(R.id.tvNearbyRescan)
        tvNearbyChevron = findViewById(R.id.tvNearbyChevron)
        tvNearbySwitchHint = findViewById(R.id.tvNearbySwitchHint)
        llNearbyScanning = findViewById(R.id.llNearbyScanning)
        tvNearbyEmptyConnected = findViewById(R.id.tvNearbyEmptyConnected)
        llPeerList = findViewById(R.id.llPeerList)
        llManualContent = findViewById(R.id.llManualContent)
        tvManualChevron = findViewById(R.id.tvManualChevron)
        etTargetAddr = findViewById(R.id.etTargetAddr)
        btnDirectConnect = findViewById(R.id.btnDirectConnect)
        btnStartListen = findViewById(R.id.btnStartListen)

        // Workspace tab
        tvClipboardStatus = findViewById(R.id.tvClipboardStatus)
        btnPushClipboard = findViewById(R.id.btnPushClipboard)
        btnPullClipboard = findViewById(R.id.btnPullClipboard)
        llLastClipboardBox = findViewById(R.id.llLastClipboardBox)
        tvLastClipboardText = findViewById(R.id.tvLastClipboardText)
        tvSendFileTarget = findViewById(R.id.tvSendFileTarget)
        btnSendFile = findViewById(R.id.btnSendFile)
        cardParkedFiles = findViewById(R.id.cardParkedFiles)
        llParkedFiles = findViewById(R.id.llParkedFiles)
        tvReceivedEmpty = findViewById(R.id.tvReceivedEmpty)
        tvReceivedFolderHint = findViewById(R.id.tvReceivedFolderHint)
        llReceivedFiles = findViewById(R.id.llReceivedFiles)

        // Remote tab
        tvRemoteTarget = findViewById(R.id.tvRemoteTarget)
        btnRefreshScreenshot = findViewById(R.id.btnRefreshScreenshot)
        swRemoteRightClick = findViewById(R.id.swRemoteRightClick)
        tvRemoteError = findViewById(R.id.tvRemoteError)
        ivRemoteScreenshot = findViewById(R.id.ivRemoteScreenshot)
        llRemotePlaceholder = findViewById(R.id.llRemotePlaceholder)
        btnRemoteScrollUp = findViewById(R.id.btnRemoteScrollUp)
        btnRemoteScrollDown = findViewById(R.id.btnRemoteScrollDown)
        etRemoteText = findViewById(R.id.etRemoteText)
        btnRemoteSendText = findViewById(R.id.btnRemoteSendText)
    }

    private fun wireNavigation() {
        btnTopSettings.setOnClickListener {
            startActivity(Intent(this, SettingsActivity::class.java))
        }
        bottomNav.setOnItemSelectedListener { item ->
            val target = when (item.itemId) {
                R.id.nav_connect -> TAB_CONNECT
                R.id.nav_table -> TAB_TABLE
                R.id.nav_workspace -> TAB_WORKSPACE
                R.id.nav_remote -> TAB_REMOTE
                else -> TAB_CONNECT
            }
            selectTab(target, syncNav = false)
            true
        }
    }

    private fun selectTab(tab: Int, syncNav: Boolean) {
        activeTab = tab
        panelConnect.visibility = if (tab == TAB_CONNECT) View.VISIBLE else View.GONE
        panelTable.visibility = if (tab == TAB_TABLE) View.VISIBLE else View.GONE
        panelWorkspace.visibility = if (tab == TAB_WORKSPACE) View.VISIBLE else View.GONE
        panelRemote.visibility = if (tab == TAB_REMOTE) View.VISIBLE else View.GONE

        tvTopTitle.text = when (tab) {
            TAB_CONNECT -> "Unbezel"
            TAB_TABLE -> "共享茶几"
            TAB_WORKSPACE -> "剪贴板与文件"
            TAB_REMOTE -> "设备画面"
            else -> "Unbezel"
        }
        btnTopSettings.visibility = if (tab == TAB_CONNECT) View.VISIBLE else View.GONE
        llTableTopActions.visibility = if (tab == TAB_TABLE) View.VISIBLE else View.GONE
        tablePanel.setTabVisible(tab == TAB_TABLE)

        if (syncNav) {
            val id = when (tab) {
                TAB_TABLE -> R.id.nav_table
                TAB_WORKSPACE -> R.id.nav_workspace
                TAB_REMOTE -> R.id.nav_remote
                else -> R.id.nav_connect
            }
            if (bottomNav.selectedItemId != id) bottomNav.selectedItemId = id
        }
    }

    private fun wireConnectTab() {
        findViewById<MaterialButton>(R.id.btnInboundApproveTrust).setOnClickListener {
            respondPendingInbound(approve = true, remember = true)
        }
        findViewById<MaterialButton>(R.id.btnInboundApproveOnce).setOnClickListener {
            respondPendingInbound(approve = true, remember = false)
        }
        findViewById<MaterialButton>(R.id.btnInboundReject).setOnClickListener {
            respondPendingInbound(approve = false, remember = false)
        }

        val stopAction = View.OnClickListener { sendServiceAction(UnbezelService.ACTION_STOP) }
        findViewById<MaterialButton>(R.id.btnDisconnect).setOnClickListener(stopAction)
        findViewById<MaterialButton>(R.id.btnStopSession).setOnClickListener(stopAction)

        btnRetrySaved.setOnClickListener {
            sendServiceAction(if (UnbezelState.mode == "connecting") UnbezelService.ACTION_STOP else UnbezelService.ACTION_RETRY)
        }
        btnEnableAccessibility.setOnClickListener {
            startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        }
        swAutoConnect.setOnClickListener { sendServiceAction(UnbezelService.ACTION_AUTO) }

        btnSavedMore.setOnClickListener { anchor ->
            val computer = UnbezelState.computer ?: return@setOnClickListener
            PopupMenu(this, anchor).apply {
                menu.add(0, 1, 0, "取消配对")
                setOnMenuItemClickListener {
                    confirmForgetComputer(computer)
                    true
                }
                show()
            }
        }

        btnCopyListenAddr.setOnClickListener {
            val addr = UnbezelState.listenAddr
            if (addr.isNotEmpty()) {
                copyText("Unbezel 地址", addr)
                btnCopyListenAddr.text = "已复制"
                btnCopyListenAddr.postDelayed({ btnCopyListenAddr.text = "复制" }, 1500L)
            }
        }

        llPairingCodeRow.setOnClickListener {
            val fp = UnbezelState.fingerprint
            if (fp.isNotEmpty()) {
                copyText("Unbezel 配对码", fp)
                showFeedback("已复制本机配对码", false)
            }
        }

        llNearbyHeader.setOnClickListener {
            if (UnbezelState.mode == "connected") {
                nearbyExpanded = !nearbyExpanded
                renderPeers()
            }
        }
        tvNearbyRescan.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_REFRESH_DISCOVERY)
            showFeedback("正在重新扫描局域网设备…", false)
        }

        findViewById<View>(R.id.llManualHeader).setOnClickListener {
            manualExpanded = !manualExpanded
            llManualContent.visibility = if (manualExpanded) View.VISIBLE else View.GONE
            tvManualChevron.text = if (manualExpanded) "⌄" else "›"
        }

        btnDirectConnect.setOnClickListener { connectFromInput() }
        etTargetAddr.setOnEditorActionListener { _, actionId, _ ->
            if (actionId == EditorInfo.IME_ACTION_GO || actionId == EditorInfo.IME_ACTION_DONE) {
                connectFromInput()
                true
            } else {
                false
            }
        }
        btnStartListen.setOnClickListener { sendServiceAction(UnbezelService.ACTION_START_LISTEN) }
    }

    private fun wireWorkspaceTab() {
        btnPushClipboard.setOnClickListener { sendServiceAction(UnbezelService.ACTION_PUSH_CLIPBOARD) }
        btnPullClipboard.setOnClickListener { sendServiceAction(UnbezelService.ACTION_PULL_CLIPBOARD) }
        btnSendFile.setOnClickListener {
            fileRecipient = PersonalDevices.recipient
            filePickerLauncher.launch(arrayOf("*/*"))
        }
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun wireRemoteTab() {
        btnRefreshScreenshot.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_REQUEST_REMOTE_SCREENSHOT) {
                putExtra(UnbezelService.EXTRA_MAX_WIDTH, 1280)
            }
        }
        btnRemoteScrollUp.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_REMOTE_SCROLL) {
                putExtra(UnbezelService.EXTRA_REMOTE_DX, 0f)
                putExtra(UnbezelService.EXTRA_REMOTE_DY, 5f)
            }
        }
        btnRemoteScrollDown.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_REMOTE_SCROLL) {
                putExtra(UnbezelService.EXTRA_REMOTE_DX, 0f)
                putExtra(UnbezelService.EXTRA_REMOTE_DY, -5f)
            }
        }
        val sendText = {
            val text = etRemoteText.text?.toString().orEmpty()
            if (text.isNotEmpty() && PersonalDevices.preview && UnbezelState.remoteScreenshot != null) {
                etRemoteText.text?.clear()
                sendServiceAction(UnbezelService.ACTION_REMOTE_TYPE_TEXT) {
                    putExtra(UnbezelService.EXTRA_REMOTE_TEXT, text)
                }
            }
        }
        btnRemoteSendText.setOnClickListener { sendText() }
        etRemoteText.setOnEditorActionListener { _, actionId, _ ->
            if (actionId == EditorInfo.IME_ACTION_SEND || actionId == EditorInfo.IME_ACTION_DONE) {
                sendText()
                true
            } else {
                false
            }
        }

        // Map touch coordinates onto the fitted screenshot bounds and dispatch normalized remote click
        ivRemoteScreenshot.setOnTouchListener { view, event ->
            if (event.action == MotionEvent.ACTION_UP && !PersonalDevices.viewOnly && PersonalDevices.preview) {
                val img = view as ImageView
                val drawable = img.drawable ?: return@setOnTouchListener false
                val lw = UnbezelState.remoteLogicalWidth
                val lh = UnbezelState.remoteLogicalHeight
                if (lw <= 0f || lh <= 0f) return@setOnTouchListener false

                val inverse = Matrix()
                if (img.imageMatrix.invert(inverse)) {
                    val pts = floatArrayOf(event.x - img.paddingLeft, event.y - img.paddingTop)
                    inverse.mapPoints(pts)
                    val nx = (pts[0] / drawable.intrinsicWidth.coerceAtLeast(1)).coerceIn(0f, 1f)
                    val ny = (pts[1] / drawable.intrinsicHeight.coerceAtLeast(1)).coerceIn(0f, 1f)
                    val btn = if (swRemoteRightClick.isChecked) 1 else 0
                    sendServiceAction(UnbezelService.ACTION_REMOTE_CLICK) {
                        putExtra(UnbezelService.EXTRA_REMOTE_X, nx * lw)
                        putExtra(UnbezelService.EXTRA_REMOTE_Y, ny * lh)
                        putExtra(UnbezelService.EXTRA_REMOTE_BUTTON, btn)
                        putExtra(UnbezelService.EXTRA_REMOTE_COUNT, 1)
                    }
                }
                true
            } else {
                event.action == MotionEvent.ACTION_DOWN
            }
        }
    }

    override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
        if (tablePanel.handleTouchEvent(ev)) return true
        return super.dispatchTouchEvent(ev)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(STATE_INTENT_CONSUMED, intentConsumed)
        outState.putInt(STATE_ACTIVE_TAB, activeTab)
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

    override fun onStart() {
        super.onStart()
        sendServiceAction(UnbezelService.ACTION_RESUME)
        UnbezelState.addListener(stateListener)
        UnbezelState.addNoticeListener(noticeListener)
        AppUpdater.addListener(updateListener)
        tablePanel.onStart()
        render()
    }

    override fun onStop() {
        tablePanel.onStop()
        UnbezelState.removeListener(stateListener)
        UnbezelState.removeNoticeListener(noticeListener)
        AppUpdater.removeListener(updateListener)
        super.onStop()
    }

    override fun onDestroy() {
        pairDialog?.dismiss()
        pairDialog = null
        updateHelper.dismiss()
        super.onDestroy()
    }

    private fun consumeIntent() {
        intentConsumed = true
        setIntent(Intent(this, MainActivity::class.java))
    }

    private fun handleIncomingIntent(intent: Intent?) {
        val openTab = intent?.getIntExtra(EXTRA_OPEN_TAB, -1) ?: -1
        if (openTab in TAB_CONNECT..TAB_REMOTE) {
            selectTab(openTab, syncNav = true)
        }

        val dataUri = intent?.data
        if (dataUri != null && dataUri.scheme.equals("unbezel", ignoreCase = true)) {
            consumeIntent()
            selectTab(TAB_CONNECT, syncNav = true)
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
                if (target.isNotEmpty()) performConnect(target, target, null, false)
            }
        }
    }

    private fun confirmForgetComputer(computer: SavedComputer) {
        MaterialAlertDialogBuilder(this)
            .setTitle("取消与“${peerTitle(computer.name)}”的配对？")
            .setMessage("将删除本机保存的设备身份和连接地址。再次连接时需要重新配对。")
            .setNegativeButton("取消", null)
            .setPositiveButton("断开并取消配对") { _, _ ->
                if (UnbezelState.computer?.pin == computer.pin) {
                    etTargetAddr.text?.clear()
                    sendServiceAction(UnbezelService.ACTION_FORGET)
                }
            }
            .show()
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

    private fun promptPairingAndConnect(peerId: String, platform: String, addr: String, fp: String) {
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
            .setMessage("即将连接到「${peerTitle(peerId)}」（${platformDisplayName(platform)}）\n地址：$addr\n\n请核对电脑上的配对码\n$cleanFp")
            .setNegativeButton("取消") { _, _ -> clearPendingPairState() }
            .setOnCancelListener { clearPendingPairState() }
            .setNeutralButton("仅本次连接") { _, _ ->
                clearPendingPairState()
                performConnect(addr, displayPinned, cleanFp, false)
            }
            .setPositiveButton("信任并连接") { _, _ ->
                clearPendingPairState()
                performConnect(addr, displayPinned, cleanFp, true)
            }
            .show()
    }

    private fun performConnect(addr: String, displayTarget: String, expectedFp: String?, rememberTrust: Boolean) {
        etTargetAddr.setText(displayTarget)
        getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
            .edit()
            .putString(KEY_LAST_TARGET, displayTarget)
            .apply()
        sendServiceAction(UnbezelService.ACTION_CONNECT) {
            putExtra(UnbezelService.EXTRA_TARGET, addr)
            if (!expectedFp.isNullOrEmpty()) putExtra(UnbezelService.EXTRA_EXPECTED_FP, expectedFp)
            putExtra(UnbezelService.EXTRA_REMEMBER_TRUST, rememberTrust)
        }
    }

    private fun sendServiceAction(action: String?, extraBlock: (Intent.() -> Unit)? = null) {
        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val role = if (prefs.getBoolean(KEY_CONTROL_ROLE, true)) "control" else "pocket"
        val allowAgent = prefs.getBoolean(KEY_ALLOW_AGENT, false)
        val intent = Intent(this, UnbezelService::class.java).apply {
            this.action = action
            if (PersonalDevices.history) {
                putExtra(UnbezelService.EXTRA_ROUTE, if (action == UnbezelService.ACTION_SEND_FILE) fileRecipient else PersonalDevices.viewTarget)
            }
            putExtra(UnbezelService.EXTRA_ROLE, role)
            putExtra(UnbezelService.EXTRA_ALLOW_AGENT, allowAgent)
            extraBlock?.invoke(this)
        }
        ContextCompat.startForegroundService(this, intent)
    }

    private fun copyText(label: String, value: String) {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText(label, value))
    }

    private fun showFeedback(message: String, isError: Boolean) {
        Snackbar.make(
            rootCoordinator,
            message,
            if (isError) Snackbar.LENGTH_LONG else Snackbar.LENGTH_SHORT
        ).show()
    }

    private fun renderUpdateBadge(state: AppUpdateState) {
        val release = when (state) {
            is AppUpdateState.Available -> state.release
            is AppUpdateState.ReadyToInstall -> state.release
            else -> null
        }
        val showDot = release != null && !AppUpdater.isVersionSkipped(this, release.version)
        viewUpdateBadge.visibility = if (showDot) View.VISIBLE else View.GONE
    }

    private fun render() {
        val mode = UnbezelState.mode
        if (mode != lastMode) {
            nearbyExpanded = false
            if (mode == "connected") {
                manualExpanded = false
                llManualContent.visibility = View.GONE
                tvManualChevron.text = "›"
            }
            lastMode = mode
        }

        val pending = PersonalDevices.pending?.token
        if (pending != null && pending != lastInvitation) selectTab(TAB_CONNECT, syncNav = true)
        lastInvitation = pending
        personalCard.render()
        val control = getSharedPreferences(PREFS_NAME, MODE_PRIVATE).getBoolean(KEY_CONTROL_ROLE, true)
        cardAccessibilityWarning.visibility = if (control && !UnbezelState.accessibilityConnected) View.VISIBLE else View.GONE
        findViewById<View>(R.id.legacyStatus).visibility =
            if (!PersonalDevices.history && (mode != "idle" || UnbezelState.computer != null)) View.VISIBLE else View.GONE
        findViewById<View>(R.id.legacyManual).visibility = if (PersonalDevices.history || PersonalDevices.pairing || pending != null) View.GONE else View.VISIBLE
        if (PersonalDevices.history) {
            cardPendingInbound.visibility = View.GONE
            renderPeers()
        } else renderConnectTab()
        tablePanel.render()
        renderWorkspaceTab()
        renderRemoteTab()
    }

    private fun renderConnectTab() {
        val mode = UnbezelState.mode
        val recovering = mode == "connecting" && UnbezelState.recovering
        val saved = UnbezelState.computer
        val showsComputer = saved != null && (mode == "idle" || recovering || (mode == "connected" && saved.id == UnbezelState.peerId))

        // Pending Inbound Approval Card
        val pendingIn = UnbezelState.pendingInbound
        if (pendingIn != null) {
            cardPendingInbound.visibility = View.VISIBLE
            tvPendingInboundDetail.text =
                "设备「${pendingIn.deviceId}」（${platformDisplayName(pendingIn.platform)} · ${pendingIn.remoteAddr}）\n请核对电脑端配对码：${pendingIn.fingerprint}"
        } else {
            cardPendingInbound.visibility = View.GONE
        }

        // Status Dot & Title (matches iOS connectionTitle)
        val dotColor = when (mode) {
            "connected" -> R.color.unbezel_ok
            "listening" -> R.color.unbezel_blue
            "connecting" -> R.color.unbezel_warn
            else -> R.color.unbezel_muted
        }
        viewStatusDot.backgroundTintList = ContextCompat.getColorStateList(this, dotColor)
        tvConnectionTitle.text = when {
            recovering -> "等待电脑上线"
            mode == "idle" && saved != null -> when {
                saved.identityChanged -> "请重新配对"
                saved.paused -> "已断开"
                else -> "设备离线"
            }
            mode == "connected" -> "已连接"
            mode == "listening" -> "等待电脑连接"
            mode == "connecting" -> "正在连接..."
            else -> "未连接"
        }

        // Subtle Hero capability badge (matches iOS "允许截屏" + Android "可跨屏")
        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val controlRoleEnabled = prefs.getBoolean(KEY_CONTROL_ROLE, true)
        val badges = buildList {
            if (controlRoleEnabled && UnbezelState.accessibilityConnected) add("可跨屏")
            if (prefs.getBoolean(KEY_ALLOW_AGENT, false)) add("允许截屏")
        }
        if (badges.isNotEmpty()) {
            tvHeroBadge.visibility = View.VISIBLE
            tvHeroBadge.text = badges.joinToString(" · ")
        } else {
            tvHeroBadge.visibility = View.GONE
        }

        // Hero Inner Sub-cards (Connected vs Saved Offline vs Listening/Connecting)
        if (mode == "connected" && UnbezelState.peerName.isNotEmpty()) {
            llConnectedPeerCard.visibility = View.VISIBLE
            llSavedComputerCard.visibility = View.GONE
            llListeningCard.visibility = View.GONE
            ivConnectedPeerIcon.setImageResource(platformIconRes(UnbezelState.peerPlatform))
            tvConnectedPeerName.text = UnbezelState.peerName
            tvConnectedPeerMeta.text = platformDisplayName(UnbezelState.peerPlatform)
        } else if (showsComputer) {
            llConnectedPeerCard.visibility = View.GONE
            llSavedComputerCard.visibility = View.VISIBLE
            llListeningCard.visibility = View.GONE
            ivSavedComputerIcon.setImageResource(platformIconRes(saved.platform))
            tvSavedComputerName.text = peerTitle(saved.name)
            tvSavedComputerStatus.text = when {
                mode == "connecting" -> "正在验证设备身份"
                saved.identityChanged -> "请核对设备身份"
                saved.paused -> "已暂停自动连接"
                saved.automatic -> "等待设备上线后自动连接"
                else -> "自动连接已关闭"
            }
            btnRetrySaved.visibility = if (saved.identityChanged && mode != "connecting") View.GONE else View.VISIBLE
            btnRetrySaved.text = if (mode == "connecting") "停止" else "立即重试"
        } else if (mode == "listening" || mode == "connecting") {
            llConnectedPeerCard.visibility = View.GONE
            llSavedComputerCard.visibility = View.GONE
            llListeningCard.visibility = View.VISIBLE
            tvListeningSubtitle.text = if (mode == "listening") "电脑可连接以下地址" else "正在连接电脑…"
            val hasAddr = UnbezelState.listenAddr.isNotEmpty()
            tvListenAddr.visibility = if (hasAddr) View.VISIBLE else View.GONE
            tvListenAddr.text = UnbezelState.listenAddr
            btnCopyListenAddr.visibility = if (hasAddr) View.VISIBLE else View.GONE
        } else {
            llConnectedPeerCard.visibility = View.GONE
            llSavedComputerCard.visibility = View.GONE
            llListeningCard.visibility = View.GONE
        }

        // Saved Auto-Connect + Overflow Menu Row
        if (showsComputer) {
            llSavedOptionsRow.visibility = View.VISIBLE
            swAutoConnect.isChecked = saved.automatic
            swAutoConnect.isEnabled = !saved.identityChanged
        } else {
            llSavedOptionsRow.visibility = View.GONE
        }

        // Connection Hint
        val hint = UnbezelState.connectionHint
        if (hint.isNotEmpty()) {
            tvConnectionHint.visibility = View.VISIBLE
            tvConnectionHint.text = hint
        } else {
            tvConnectionHint.visibility = View.GONE
        }

        // Pairing Code Row (shown when disconnected, matches iOS)
        llPairingCodeRow.visibility = View.GONE
        tvFingerprint.text = UnbezelState.fingerprint.ifEmpty { "生成中…" }

        // Manual & Listen card controls
        val busyOrConnected = mode != "idle"
        etTargetAddr.isEnabled = !busyOrConnected
        btnDirectConnect.isEnabled = !busyOrConnected
        btnStartListen.isEnabled = !busyOrConnected
        btnStartListen.text = if (mode == "connected") "已连接（如需切换请先断开）" else "等待电脑连接"

        renderPeers()
    }

    private fun renderPeers() {
        llPeerList.removeAllViews()
        val connected = UnbezelState.mode == "connected"
        val busyOrConnected = UnbezelState.mode != "idle"
        val peers = UnbezelState.snapshotPeers().filterNot { peer ->
            PersonalDevices.members.any { it.code.equals(peer.fingerprint, ignoreCase = true) }
        }
        val expanded = !connected || nearbyExpanded

        tvNearbyCount.visibility = if (connected) View.VISIBLE else View.GONE
        tvNearbyCount.text = peers.size.toString()
        tvNearbyChevron.visibility = if (connected) View.VISIBLE else View.GONE
        tvNearbyChevron.text = if (expanded) "▴" else "▾"
        tvNearbyRescan.visibility = if (expanded) View.VISIBLE else View.GONE
        tvNearbySwitchHint.visibility = if (expanded && connected && peers.isNotEmpty()) View.VISIBLE else View.GONE

        if (!expanded) {
            llNearbyScanning.visibility = View.GONE
            tvNearbyEmptyConnected.visibility = View.GONE
            llPeerList.visibility = View.GONE
            return
        }

        if (peers.isEmpty()) {
            llPeerList.visibility = View.GONE
            tvNearbyEmptyConnected.visibility = if (connected) View.VISIBLE else View.GONE
            llNearbyScanning.visibility = if (!connected) View.VISIBLE else View.GONE
            return
        }

        llNearbyScanning.visibility = View.GONE
        tvNearbyEmptyConnected.visibility = View.GONE
        llPeerList.visibility = View.VISIBLE

        val dp = resources.displayMetrics.density
        for (p in peers) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding((10 * dp).toInt(), (10 * dp).toInt(), (10 * dp).toInt(), (10 * dp).toInt())
                setBackgroundResource(R.drawable.bg_card_inner)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = (8 * dp).toInt() }
            }

            // 36dp soft-cobalt platform icon (matches iOS)
            val iconBox = FrameLayout(this).apply {
                setBackgroundResource(R.drawable.bg_icon_badge)
                layoutParams = LinearLayout.LayoutParams((36 * dp).toInt(), (36 * dp).toInt())
            }
            iconBox.addView(
                ImageView(this).apply {
                    setImageResource(platformIconRes(p.platform))
                    imageTintList = ContextCompat.getColorStateList(context, R.color.unbezel_blue)
                },
                FrameLayout.LayoutParams((20 * dp).toInt(), (20 * dp).toInt(), Gravity.CENTER)
            )

            val title = peerTitle(p.name.ifBlank { p.id })
            val duplicateName = peers.any { it.id != p.id && peerTitle(it.name.ifBlank { it.id }) == title }
            val plat = platformDisplayName(p.platform)
            val trustedTag = if (isFingerprintTrusted(p.fingerprint)) " · 已信任" else ""
            val subText = if (duplicateName) "$plat · ${p.addr}$trustedTag" else "$plat$trustedTag"

            val textCol = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginStart = (12 * dp).toInt()
                    marginEnd = (8 * dp).toInt()
                }
            }
            textCol.addView(TextView(this).apply {
                text = title
                textSize = 14.5f
                setTypeface(null, Typeface.BOLD)
                maxLines = 2
                ellipsize = TextUtils.TruncateAt.END
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
            })
            textCol.addView(TextView(this).apply {
                text = subText
                textSize = 12f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
            })

            val btn = MaterialButton(this).apply {
                text = "加入我的设备"
                textSize = 13f
                isEnabled = !PersonalDevices.pairing && PersonalDevices.pending == null && !PersonalDevices.blocked &&
                    p.fingerprint.isNotBlank() && p.fingerprint != "unknown"
                cornerRadius = (10 * dp).toInt()
                insetTop = 0
                insetBottom = 0
                minWidth = 0
                minimumWidth = 0
                setPadding((14 * dp).toInt(), 0, (14 * dp).toInt(), 0)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    (48 * dp).toInt()
                )
                setOnClickListener {
                    personalCard.confirm(p, if (busyOrConnected) null else {
                        { promptPairingAndConnect(p.id, p.platform, p.addr, p.fingerprint) }
                    })
                }
            }

            row.addView(iconBox)
            row.addView(textCol)
            row.addView(btn)
            llPeerList.addView(row)
        }
    }

    private fun renderWorkspaceTab() {
        val connected = PersonalDevices.connected
        tvClipboardStatus.text = UnbezelState.clipboardStatus
        btnPushClipboard.isEnabled = connected
        btnPullClipboard.isEnabled = connected && (!PersonalDevices.history || PersonalDevices.clipboard != null)

        if (UnbezelState.lastRemoteClipboard.isNotEmpty()) {
            llLastClipboardBox.visibility = View.VISIBLE
            tvLastClipboardText.text = UnbezelState.lastRemoteClipboard
        } else {
            llLastClipboardBox.visibility = View.GONE
        }

        tvSendFileTarget.text = if (connected && UnbezelState.peerName.isNotEmpty()) {
            "发送给「${UnbezelState.peerName}」"
        } else {
            "请先在「连接」页连接电脑。"
        }
        if (PersonalDevices.history) {
            personalCard.target(tvSendFileTarget, PersonalDevices.fileTarget, "选择接收设备") { PersonalDevices.fileTarget = it }
        }
        btnSendFile.isEnabled = !PersonalDevices.recipient.isNullOrBlank()

        // Parked incoming files
        val parked = UnbezelState.snapshotParkedShelf()
        llParkedFiles.removeAllViews()
        cardParkedFiles.visibility = if (parked.isEmpty()) View.GONE else View.VISIBLE
        val dp = resources.displayMetrics.density
        for (item in parked) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding((12 * dp).toInt(), (10 * dp).toInt(), (12 * dp).toInt(), (10 * dp).toInt())
                setBackgroundResource(R.drawable.bg_card_inner)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = (8 * dp).toInt() }
            }
            val progressTag = if (item.fileCount > 1 && item.receivedCount > 0) {
                " · 已完成 ${item.receivedCount}/${item.fileCount}"
            } else ""
            val errLine = if (!item.error.isNullOrEmpty()) "\n${item.error}" else ""
            val info = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = (8 * dp).toInt()
                }
            }
            info.addView(TextView(this).apply {
                text = item.summary
                textSize = 14f
                setTypeface(null, Typeface.BOLD)
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
            })
            info.addView(TextView(this).apply {
                text = "来自 ${item.source} · ${formatByteSize(item.totalBytes)}$progressTag$errLine"
                textSize = 12f
                setTextColor(
                    ContextCompat.getColor(
                        context,
                        if (!item.error.isNullOrEmpty() || item.expired) R.color.unbezel_err else R.color.unbezel_muted
                    )
                )
            })
            val btn = MaterialButton(this).apply {
                text = when {
                    item.receiving -> "接收中..."
                    item.expired -> "清除"
                    !item.error.isNullOrEmpty() -> "重试"
                    else -> "接收"
                }
                isEnabled = !item.receiving
                cornerRadius = (10 * dp).toInt()
                insetTop = 0
                insetBottom = 0
                minWidth = 0
                minimumWidth = 0
                setPadding((14 * dp).toInt(), 0, (14 * dp).toInt(), 0)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    (36 * dp).toInt()
                )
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

        // Received files
        val received = UnbezelState.snapshotReceivedFiles()
        llReceivedFiles.removeAllViews()
        tvReceivedEmpty.visibility = if (received.isEmpty()) View.VISIBLE else View.GONE
        tvReceivedFolderHint.visibility = if (received.isEmpty()) View.GONE else View.VISIBLE
        for (f in received) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding((12 * dp).toInt(), (10 * dp).toInt(), (10 * dp).toInt(), (10 * dp).toInt())
                setBackgroundResource(R.drawable.bg_card_inner)
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = (8 * dp).toInt() }
                setOnClickListener { openReceivedFile(f) }
            }
            val info = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = (8 * dp).toInt()
                }
            }
            info.addView(TextView(this).apply {
                text = f.name
                textSize = 14f
                setTypeface(null, Typeface.BOLD)
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.MIDDLE
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
            })
            info.addView(TextView(this).apply {
                text = "${formatByteSize(f.bytes)} · ${f.timeText}"
                textSize = 11.5f
                typeface = Typeface.MONOSPACE
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
            })
            val shareBtn = ImageButton(this).apply {
                setImageResource(R.drawable.ic_share)
                imageTintList = ContextCompat.getColorStateList(context, R.color.unbezel_blue)
                setBackgroundResource(android.R.color.transparent)
                contentDescription = "分享 ${f.name}"
                layoutParams = LinearLayout.LayoutParams((38 * dp).toInt(), (38 * dp).toInt())
                setOnClickListener { shareReceivedFile(f) }
            }
            row.addView(info)
            row.addView(shareBtn)
            llReceivedFiles.addView(row)
        }
    }

    private fun renderRemoteTab() {
        val connected = PersonalDevices.preview
        if (lastViewTarget != PersonalDevices.viewTarget) {
            etRemoteText.text?.clear()
            lastViewTarget = PersonalDevices.viewTarget
        }
        tvRemoteTarget.text = if (connected && UnbezelState.peerName.isNotEmpty()) {
            "目标：${UnbezelState.peerName} (${platformDisplayName(UnbezelState.peerPlatform)})"
        } else {
            "尚未连接电脑"
        }

        if (PersonalDevices.history) {
            personalCard.target(tvRemoteTarget, PersonalDevices.viewTarget, "选择查看设备") { PersonalDevices.viewTarget = it }
        }
        val interactive = connected && !PersonalDevices.viewOnly && UnbezelState.remoteScreenshot != null
        findViewById<TextView>(R.id.remoteAccessHint).text = if (PersonalDevices.viewOnly) {
            "此设备仅支持查看画面。"
        } else "对方允许远端操控后，可轻点画面进行操作。"
        btnRefreshScreenshot.isEnabled = connected && !UnbezelState.isLoadingScreenshot
        btnRefreshScreenshot.text = if (UnbezelState.isLoadingScreenshot) "刷新中…" else "刷新画面"
        btnRemoteScrollUp.isEnabled = interactive
        btnRemoteScrollDown.isEnabled = interactive
        etRemoteText.isEnabled = interactive
        btnRemoteSendText.isEnabled = interactive

        val err = UnbezelState.remoteError
        if (!err.isNullOrBlank()) {
            tvRemoteError.visibility = View.VISIBLE
            tvRemoteError.text = "⚠ $err"
        } else {
            tvRemoteError.visibility = View.GONE
        }

        val shot = UnbezelState.remoteScreenshot
        if (shot != null) {
            ivRemoteScreenshot.visibility = View.VISIBLE
            llRemotePlaceholder.visibility = View.GONE
            ivRemoteScreenshot.setImageBitmap(shot)
        } else {
            ivRemoteScreenshot.visibility = View.GONE
            llRemotePlaceholder.visibility = View.VISIBLE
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
            val mime = MimeTypeMap.getSingleton()
                .getMimeTypeFromExtension(file.extension.lowercase(Locale.US)) ?: "*/*"
            val viewIntent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, mime)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            startActivity(Intent.createChooser(viewIntent, "打开 ${item.name}"))
        } catch (t: Throwable) {
            showFeedback("无法打开文件：${t.message}", true)
        }
    }

    private fun shareReceivedFile(item: ReceivedFileItem) {
        val file = File(item.savedPath)
        if (!file.exists()) {
            showFeedback("文件不存在或已被移除", true)
            return
        }
        try {
            val uri = FileProvider.getUriForFile(this, "$packageName.fileprovider", file)
            val mime = MimeTypeMap.getSingleton()
                .getMimeTypeFromExtension(file.extension.lowercase(Locale.US)) ?: "*/*"
            val intent = Intent(Intent.ACTION_SEND).apply {
                type = mime
                putExtra(Intent.EXTRA_STREAM, uri)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            startActivity(Intent.createChooser(intent, "分享 ${item.name}"))
        } catch (t: Throwable) {
            showFeedback("无法分享文件：${t.message}", true)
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
            val dir = File(cacheDir, java.util.UUID.randomUUID().toString()).apply { mkdirs() }
            val dst = File(dir, safeName)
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
