package com.yomage.unbezel

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import com.yomage.unbezel.ui.UnbezelApp
import com.yomage.unbezel.ui.UnbezelTheme

class MainActivity : AppCompatActivity() {
    companion object {
        const val EXTRA_OPEN_TAB = "open_tab"
        const val TAB_CONNECT = 0
        const val TAB_TABLE = 1
        const val TAB_WORKSPACE = 2
        const val TAB_REMOTE = 3

        const val PREFS_NAME = "unbezel_prefs"
        const val KEY_CONTROL_ROLE = "control_role"
        const val KEY_ALLOW_AGENT = "allow_agent"
    }

    private var initialLaunchTab by mutableIntStateOf(TAB_CONNECT)
    private var navRequestTab by mutableIntStateOf(-1)
    private var navRequestSeq by mutableIntStateOf(0)

    private val notifPermLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) {
            val extraTab = intent?.getIntExtra(EXTRA_OPEN_TAB, TAB_CONNECT) ?: TAB_CONNECT
            initialLaunchTab = if (extraTab in TAB_CONNECT..TAB_REMOTE) extraTab else TAB_CONNECT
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
                    onSendServiceAction = ::sendServiceAction,
                )
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        val tab = intent.getIntExtra(EXTRA_OPEN_TAB, -1)
        if (tab in TAB_CONNECT..TAB_REMOTE) {
            navRequestTab = tab
            navRequestSeq += 1
        }
    }

    override fun onStart() {
        super.onStart()
        sendServiceAction(UnbezelService.ACTION_RESUME, null)
    }

    private fun sendServiceAction(action: String?, extraBlock: (Intent.() -> Unit)?) {
        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val role = if (prefs.getBoolean(KEY_CONTROL_ROLE, true)) "control" else "pocket"
        val allowAgent = prefs.getBoolean(KEY_ALLOW_AGENT, false)
        val intent = Intent(this, UnbezelService::class.java).apply {
            this.action = action
            putExtra(UnbezelService.EXTRA_ROLE, role)
            putExtra(UnbezelService.EXTRA_ALLOW_AGENT, allowAgent)
            extraBlock?.invoke(this)
        }
        ContextCompat.startForegroundService(this, intent)
    }
}
