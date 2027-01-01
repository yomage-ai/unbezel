package com.yomage.unbezel

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import com.yomage.unbezel.ui.UnbezelApp
import com.yomage.unbezel.ui.UnbezelTheme

class MainActivity : AppCompatActivity() {
    companion object {
        const val ACTION_OPEN_REMOTE = "com.yomage.unbezel.OPEN_REMOTE"
        const val EXTRA_OPEN_TAB = "open_tab"
        const val EXTRA_TABLE_CIRCLE = "table_circle"
        const val EXTRA_OPEN_REMOTE_TARGET = "open_remote_target"
        const val REMOTE_TARGET_RECENT = "__recent__"
        const val TAB_DEVICES = 0
        const val TAB_TABLE = 1
        const val TAB_TRANSFERS = 2

        const val PREFS_NAME = "unbezel_prefs"
        const val KEY_CONTROL_ROLE = "control_role"
        const val KEY_ALLOW_AGENT = "allow_agent"
        const val KEY_ALLOW_FILE_ACCESS = "allow_file_access"
        const val KEY_ENHANCED_MODE = "enhanced_mode"
        const val KEY_ALLOW_COMMAND_EXEC = "allow_command_exec"
        const val KEY_AUTO_UNMUTE_HEADPHONES = "auto_unmute_headphones"
        const val KEY_AWAY_DESKTOP_NOTIFICATIONS = "away_desktop_notifications"
    }

    private var initialLaunchTab by mutableIntStateOf(TAB_DEVICES)
    private var navRequestTab by mutableIntStateOf(-1)
    private var navRequestSeq by mutableIntStateOf(0)
    private var requestedCircle by mutableStateOf<String?>(null)
    private var requestedRemoteTarget by mutableStateOf<String?>(null)
    private var remoteRequestSeq by mutableIntStateOf(0)

    private val notifPermLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    override fun onCreate(savedInstanceState: Bundle?) {
        val bars = SystemBarStyle.light(Color.TRANSPARENT, Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = bars, navigationBarStyle = bars)
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) {
            val extraTab = intent?.getIntExtra(EXTRA_OPEN_TAB, TAB_DEVICES) ?: TAB_DEVICES
            initialLaunchTab = if (extraTab in TAB_DEVICES..TAB_TRANSFERS) extraTab else TAB_DEVICES
            requestedCircle = intent?.getStringExtra(EXTRA_TABLE_CIRCLE)
            intent?.getStringExtra(EXTRA_OPEN_REMOTE_TARGET)?.takeIf { it.isNotBlank() }?.let { target ->
                requestedRemoteTarget = target
                remoteRequestSeq += 1
            }
        }
        AppUpdater.cleanupStaleApks(this)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }

        setContent {
            UnbezelTheme {
                UnbezelApp(
                    initialTab = initialLaunchTab,
                    navRequestTab = navRequestTab,
                    navRequestSeq = navRequestSeq,
                    requestedCircle = requestedCircle,
                    onCircleOpened = { requestedCircle = null },
                    requestedRemoteTarget = requestedRemoteTarget,
                    remoteRequestSeq = remoteRequestSeq,
                    onRemoteTargetHandled = { requestedRemoteTarget = null },
                    onSendServiceAction = { action, extras -> startUnbezelService(action, extras) },
                )
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        val remoteTarget = intent.getStringExtra(EXTRA_OPEN_REMOTE_TARGET)?.takeIf { it.isNotBlank() }
        if (remoteTarget != null) {
            requestedRemoteTarget = remoteTarget
            remoteRequestSeq += 1
            return
        }
        val tab = intent.getIntExtra(EXTRA_OPEN_TAB, -1)
        if (tab in TAB_DEVICES..TAB_TRANSFERS) {
            navRequestTab = tab
            navRequestSeq += 1
            requestedCircle = intent.getStringExtra(EXTRA_TABLE_CIRCLE)
        }
    }

    override fun onStart() {
        super.onStart()
        UnbezelState.appVisible = true
        MobileActions.setAppForeground(true)
        startUnbezelService(UnbezelService.ACTION_RESUME)
    }

    override fun onStop() {
        UnbezelState.appVisible = false
        MobileActions.setAppForeground(false)
        super.onStop()
    }
}
