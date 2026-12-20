package com.yomage.unbezel

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Typeface
import android.os.Bundle
import android.view.View
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.card.MaterialCardView
import java.util.Locale

class LogsActivity : AppCompatActivity() {
    private lateinit var llLogsList: LinearLayout
    private lateinit var btnCopyLogs: TextView
    private val stateListener: () -> Unit = { renderLogs() }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_logs)

        llLogsList = findViewById(R.id.llLogsList)
        btnCopyLogs = findViewById(R.id.btnCopyLogs)

        findViewById<ImageButton>(R.id.btnLogsBack).setOnClickListener { finish() }
        btnCopyLogs.setOnClickListener {
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            cm.setPrimaryClip(ClipData.newPlainText("Unbezel Logs", UnbezelState.exportLogsText()))
            btnCopyLogs.text = "已复制"
            btnCopyLogs.postDelayed({ btnCopyLogs.text = "复制日志" }, 1500L)
        }
    }

    override fun onStart() {
        super.onStart()
        UnbezelState.addListener(stateListener)
        renderLogs()
    }

    override fun onStop() {
        UnbezelState.removeListener(stateListener)
        super.onStop()
    }

    private fun renderLogs() {
        llLogsList.removeAllViews()
        val entries = UnbezelState.snapshotLogEntries()
        val dp = resources.displayMetrics.density
        if (entries.isEmpty()) {
            llLogsList.addView(TextView(this).apply {
                text = "暂无运行日志"
                textSize = 14f
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
                setPadding(0, (24 * dp).toInt(), 0, 0)
            })
            return
        }

        val card = MaterialCardView(this).apply {
            radius = 16 * dp
            cardElevation = 0f
            strokeWidth = 0
            setCardBackgroundColor(ContextCompat.getColor(context, R.color.unbezel_surface))
        }
        val stack = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding((14 * dp).toInt(), (6 * dp).toInt(), (14 * dp).toInt(), (6 * dp).toInt())
        }
        entries.forEachIndexed { idx, entry ->
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(0, (10 * dp).toInt(), 0, (10 * dp).toInt())
            }
            val meta = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
            meta.addView(TextView(this).apply {
                text = entry.timestamp
                textSize = 11.5f
                typeface = Typeface.MONOSPACE
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_muted))
            })
            meta.addView(TextView(this).apply {
                text = "  ${entry.level.uppercase(Locale.US)}"
                textSize = 11.5f
                setTypeface(null, Typeface.BOLD)
                val colorRes = when (entry.level.lowercase(Locale.US)) {
                    "ok" -> R.color.unbezel_ok_text
                    "warn" -> R.color.unbezel_warn_text
                    "error" -> R.color.unbezel_err
                    else -> R.color.unbezel_blue
                }
                setTextColor(ContextCompat.getColor(context, colorRes))
            })
            row.addView(meta)
            row.addView(TextView(this).apply {
                text = entry.message
                textSize = 13f
                setTextIsSelectable(true)
                setTextColor(ContextCompat.getColor(context, R.color.unbezel_ink))
                setPadding(0, (3 * dp).toInt(), 0, 0)
            })
            stack.addView(row)
            if (idx < entries.lastIndex) {
                stack.addView(View(this).apply {
                    setBackgroundColor(ContextCompat.getColor(context, R.color.unbezel_border))
                    layoutParams = LinearLayout.LayoutParams(
                        LinearLayout.LayoutParams.MATCH_PARENT,
                        (1 * dp).toInt().coerceAtLeast(1)
                    )
                })
            }
        }
        card.addView(stack)
        llLogsList.addView(card)
    }
}
