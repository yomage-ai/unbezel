package com.yomage.unbezel

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.appcompat.app.AppCompatActivity
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.IntentCompat
import com.yomage.unbezel.ui.ShareToTableSheet
import com.yomage.unbezel.ui.UnbezelTheme
import java.util.UUID

/** System share target: pick a table, then hand the shared files, text, or link to it. */
class ShareToTableActivity : AppCompatActivity() {
    private var copying by mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val uris = sharedUris()
        val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()?.trim().orEmpty()
        if (uris.isEmpty() && text.isEmpty()) {
            finishWith("没有可以放到茶几的内容")
            return
        }
        startUnbezelService(UnbezelService.ACTION_RESUME)

        setContent {
            UnbezelTheme {
                val snapshot by UnbezelState.snapshot.collectAsState()
                BackHandler(enabled = copying) {}
                ShareToTableSheet(
                    table = snapshot.table,
                    summary = if (uris.isEmpty()) text else "${uris.size} 个文件",
                    copying = copying,
                    onDismiss = { if (!copying) finish() },
                    onOpenApp = {
                        startActivity(
                            Intent(this, MainActivity::class.java)
                                .putExtra(MainActivity.EXTRA_OPEN_TAB, MainActivity.TAB_TABLE),
                        )
                        finish()
                    },
                    onShare = { circle -> share(circle, uris, text) },
                )
            }
        }
    }

    private fun share(circle: TableCircleUi, uris: List<Uri>, text: String) {
        if (copying) return
        if (uris.isEmpty()) {
            val ok = MobileActions.tablePostNote(circle.id, text, UUID.randomUUID().toString())
            finishWith(if (ok) "正在放到「${circle.title}」" else "未能放到茶几，请重试")
            return
        }
        // The read grants end with this activity, so stay until every file is copied.
        copying = true
        TableUploads.start(this, uris, circle.id) { ok ->
            runOnUiThread {
                finishWith(if (ok) "正在放到「${circle.title}」" else "读取文件失败，请重新分享")
            }
        }
    }

    private fun sharedUris(): List<Uri> {
        val shared = when (intent.action) {
            Intent.ACTION_SEND ->
                listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            Intent.ACTION_SEND_MULTIPLE ->
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
            else -> emptyList()
        }
        return shared.filter { TableUploads.isForeignContent(it, packageName) }
    }

    private fun finishWith(message: String) {
        Toast.makeText(applicationContext, message, Toast.LENGTH_SHORT).show()
        finish()
    }
}
