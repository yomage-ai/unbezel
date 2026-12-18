package com.yomage.unbezel

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.provider.Settings
import android.view.Gravity
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.button.MaterialButton
import com.google.android.material.materialswitch.MaterialSwitch
import java.io.File

class MainActivity : AppCompatActivity() {
    private lateinit var tvDeviceMeta: TextView
    private lateinit var tvStatusPill: TextView
    private lateinit var tvAccessibilityStatus: TextView
    private lateinit var swControlRole: MaterialSwitch
    private lateinit var swAllowAgent: MaterialSwitch
    private lateinit var btnListen: MaterialButton
    private lateinit var btnStop: MaterialButton
    private lateinit var etTargetAddr: EditText
    private lateinit var llPeerList: LinearLayout
    private lateinit var tvLogs: TextView

    private val stateListener: () -> Unit = { render() }

    private val notifPermLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    private val filePickerLauncher =
        registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri: Uri? ->
            uri ?: return@registerForActivityResult
            val staged = copyUriToCache(uri) ?: return@registerForActivityResult
            sendServiceAction(UnbezelService.ACTION_SEND_FILE) {
                putExtra(UnbezelService.EXTRA_FILE_PATH, staged.absolutePath)
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        tvDeviceMeta = findViewById(R.id.tvDeviceMeta)
        tvStatusPill = findViewById(R.id.tvStatusPill)
        tvAccessibilityStatus = findViewById(R.id.tvAccessibilityStatus)
        swControlRole = findViewById(R.id.swControlRole)
        swAllowAgent = findViewById(R.id.swAllowAgent)
        btnListen = findViewById(R.id.btnListen)
        btnStop = findViewById(R.id.btnStop)
        etTargetAddr = findViewById(R.id.etTargetAddr)
        llPeerList = findViewById(R.id.llPeerList)
        tvLogs = findViewById(R.id.tvLogs)

        val prefs = getSharedPreferences("unbezel_prefs", MODE_PRIVATE)
        val savedTarget = prefs.getString("last_target", "") ?: ""
        if (savedTarget.isNotEmpty()) {
            etTargetAddr.setText(savedTarget)
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }

        findViewById<MaterialButton>(R.id.btnOpenAccessibility).setOnClickListener {
            startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        }

        btnListen.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_START_LISTEN)
        }
        btnStop.setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_STOP)
        }
        findViewById<MaterialButton>(R.id.btnConnect).setOnClickListener {
            val target = etTargetAddr.text.toString().trim()
            if (target.isNotEmpty()) {
                getSharedPreferences("unbezel_prefs", MODE_PRIVATE)
                    .edit()
                    .putString("last_target", target)
                    .apply()
                sendServiceAction(UnbezelService.ACTION_CONNECT) {
                    putExtra(UnbezelService.EXTRA_TARGET, target)
                }
            }
        }
        findViewById<MaterialButton>(R.id.btnPushClipboard).setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_PUSH_CLIPBOARD)
        }
        findViewById<MaterialButton>(R.id.btnPullClipboard).setOnClickListener {
            sendServiceAction(UnbezelService.ACTION_PULL_CLIPBOARD)
        }
        findViewById<MaterialButton>(R.id.btnSendFile).setOnClickListener {
            filePickerLauncher.launch(arrayOf("*/*"))
        }

        // Start foreground service to initialize Rust core & LAN mDNS discovery.
        sendServiceAction(null)
        handleAutomationIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleAutomationIntent(intent)
    }

    private fun handleAutomationIntent(intent: Intent?) {
        val actionCmd = intent?.getStringExtra("action")?.lowercase() ?: return
        when (actionCmd) {
            "listen" -> sendServiceAction(UnbezelService.ACTION_START_LISTEN)
            "stop" -> sendServiceAction(UnbezelService.ACTION_STOP)
            "connect" -> {
                val target = intent.getStringExtra("target")?.trim().orEmpty()
                if (target.isNotEmpty()) {
                    etTargetAddr.setText(target)
                    getSharedPreferences("unbezel_prefs", MODE_PRIVATE)
                        .edit()
                        .putString("last_target", target)
                        .apply()
                    sendServiceAction(UnbezelService.ACTION_CONNECT) {
                        putExtra(UnbezelService.EXTRA_TARGET, target)
                    }
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        UnbezelState.addListener(stateListener)
        render()
    }

    override fun onStop() {
        UnbezelState.removeListener(stateListener)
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

    private fun render() {
        val dm = resources.displayMetrics
        val fp = UnbezelState.fingerprint.ifEmpty { "..." }
        tvDeviceMeta.text = "${Build.MODEL} · ${dm.widthPixels}×${dm.heightPixels} · FP $fp"

        val accOn = UnbezelState.accessibilityConnected
        tvAccessibilityStatus.text = if (accOn) "✓ 已开启" else "⚠ 未开启"
        tvAccessibilityStatus.setTextColor(
            Color.parseColor(if (accOn) "#12B76A" else "#F79009")
        )

        val mode = UnbezelState.mode
        tvStatusPill.text = when (mode) {
            "listening" -> "监听中 ${UnbezelState.listenAddr}"
            "connecting" -> "连接中..."
            "connected" -> {
                val rtt = UnbezelState.rttMs?.let { String.format(" %.1fms", it) } ?: ""
                "已连接 ${UnbezelState.peerLabel}$rtt"
            }
            else -> "未连接"
        }
        // Prevent accidental taps on "启动常驻监听" while connected from tearing down an active link.
        btnListen.isEnabled = mode == "idle"
        btnListen.text = when (mode) {
            "connected" -> "已连接（点右侧停止）"
            "listening" -> "常驻监听中..."
            "connecting" -> "连接中..."
            else -> "启动常驻监听"
        }
        btnStop.isEnabled = mode != "idle"

        renderPeers()
        tvLogs.text = UnbezelState.snapshotLogs().ifEmpty { "等待事件..." }
    }

    private fun renderPeers() {
        llPeerList.removeAllViews()
        val peers = UnbezelState.snapshotPeers()
        if (peers.isEmpty()) {
            val empty = TextView(this).apply {
                text = "暂未发现桌面设备，请在 Mac/Windows 打开 Unbezel 启动监听"
                setTextColor(Color.parseColor("#667085"))
                textSize = 12f
                setPadding(0, 8, 0, 8)
            }
            llPeerList.addView(empty)
            return
        }

        for (p in peers) {
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(16, 14, 16, 14)
                setBackgroundColor(Color.parseColor("#F5F7FB"))
                val lp = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                )
                lp.bottomMargin = 10
                layoutParams = lp
            }
            val info = TextView(this).apply {
                text = "${p.id} (${p.platform})\n${p.addr} · FP ${p.fingerprint}"
                textSize = 12.5f
                setTextColor(Color.parseColor("#14161C"))
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            }
            val alreadyLinked = UnbezelState.mode == "connected" &&
                UnbezelState.peerLabel.startsWith(p.id)
            val btn = MaterialButton(this).apply {
                text = if (alreadyLinked) "已连接" else "连接"
                isEnabled = !alreadyLinked
                setOnClickListener {
                    etTargetAddr.setText(p.addr)
                    getSharedPreferences("unbezel_prefs", MODE_PRIVATE)
                        .edit()
                        .putString("last_target", p.addr)
                        .apply()
                    sendServiceAction(UnbezelService.ACTION_CONNECT) {
                        putExtra(UnbezelService.EXTRA_TARGET, p.addr)
                    }
                }
            }
            row.addView(info)
            row.addView(btn)
            llPeerList.addView(row)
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
            null
        }
    }
}
