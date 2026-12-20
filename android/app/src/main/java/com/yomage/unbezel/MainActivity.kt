package com.yomage.unbezel

import android.Manifest
import android.annotation.SuppressLint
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
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import com.google.android.material.bottomnavigation.BottomNavigationView
import com.google.android.material.button.MaterialButton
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
        private const val KEY_CONTROL_ROLE = "control_role"
        private const val KEY_ALLOW_AGENT = "allow_agent"
        private const val STATE_ACTIVE_TAB = "active_tab"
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
    private lateinit var cardAccessibilityWarning: View
    private lateinit var btnEnableAccessibility: MaterialButton
    private lateinit var tvNearbyRescan: TextView
    private lateinit var llNearbyScanning: View
    private lateinit var llPeerList: LinearLayout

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
    private var lastShownNoticeSeq = 0L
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
        cardAccessibilityWarning = findViewById(R.id.cardAccessibilityWarning)
        btnEnableAccessibility = findViewById(R.id.btnEnableAccessibility)
        tvNearbyRescan = findViewById(R.id.tvNearbyRescan)
        llNearbyScanning = findViewById(R.id.llNearbyScanning)
        llPeerList = findViewById(R.id.llPeerList)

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
        btnEnableAccessibility.setOnClickListener {
            startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        }
        tvNearbyRescan.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_REFRESH_DISCOVERY)
            showFeedback("正在重新扫描局域网设备…", false)
        }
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
        outState.putInt(STATE_ACTIVE_TAB, activeTab)
        outState.putString(STATE_FILE_RECIPIENT, fileRecipient)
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
        updateHelper.dismiss()
        super.onDestroy()
    }

    private fun sendServiceAction(action: String?, extraBlock: (Intent.() -> Unit)? = null) {
        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val role = if (prefs.getBoolean(KEY_CONTROL_ROLE, true)) "control" else "pocket"
        val allowAgent = prefs.getBoolean(KEY_ALLOW_AGENT, false)
        val intent = Intent(this, UnbezelService::class.java).apply {
            this.action = action
            putExtra(UnbezelService.EXTRA_ROUTE, if (action == UnbezelService.ACTION_SEND_FILE) fileRecipient else PersonalDevices.viewTarget)
            putExtra(UnbezelService.EXTRA_ROLE, role)
            putExtra(UnbezelService.EXTRA_ALLOW_AGENT, allowAgent)
            extraBlock?.invoke(this)
        }
        ContextCompat.startForegroundService(this, intent)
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
        val pending = PersonalDevices.pending?.token
        if (pending != null && pending != lastInvitation) selectTab(TAB_CONNECT, syncNav = true)
        lastInvitation = pending
        personalCard.render()
        val control = getSharedPreferences(PREFS_NAME, MODE_PRIVATE).getBoolean(KEY_CONTROL_ROLE, true)
        cardAccessibilityWarning.visibility = if (control && !UnbezelState.accessibilityConnected) View.VISIBLE else View.GONE
        renderPeers()
        tablePanel.render()
        renderWorkspaceTab()
        renderRemoteTab()
    }

    private fun renderPeers() {
        llPeerList.removeAllViews()
        val peers = UnbezelState.snapshotPeers().filterNot { peer ->
            PersonalDevices.members.any { it.code.equals(peer.fingerprint, ignoreCase = true) }
        }
        if (peers.isEmpty()) {
            llPeerList.visibility = View.GONE
            llNearbyScanning.visibility = View.VISIBLE
            return
        }

        llNearbyScanning.visibility = View.GONE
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
            val subText = if (duplicateName) "$plat · ${p.addr}" else plat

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
                    personalCard.confirm(p)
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
        btnPullClipboard.isEnabled = connected && PersonalDevices.clipboard != null && PersonalDevices.clipboardCanPullText

        if (UnbezelState.lastRemoteClipboard.isNotEmpty()) {
            llLastClipboardBox.visibility = View.VISIBLE
            tvLastClipboardText.text = UnbezelState.lastRemoteClipboard
        } else {
            llLastClipboardBox.visibility = View.GONE
        }

        personalCard.target(tvSendFileTarget, PersonalDevices.fileTarget, "选择接收设备") { PersonalDevices.fileTarget = it }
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
        personalCard.target(tvRemoteTarget, PersonalDevices.viewTarget, "选择查看设备") { PersonalDevices.viewTarget = it }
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
