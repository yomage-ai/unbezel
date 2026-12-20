package com.yomage.unbezel

import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.text.TextUtils
import android.util.Base64
import android.view.Gravity
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.View
import android.view.ViewGroup
import android.webkit.MimeTypeMap
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Space
import android.widget.TextView
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import com.google.android.material.button.MaterialButton
import com.google.android.material.button.MaterialButtonToggleGroup
import com.google.android.material.card.MaterialCardView
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import com.google.android.material.progressindicator.LinearProgressIndicator
import org.json.JSONObject
import java.io.File
import java.nio.ByteBuffer
import java.util.Locale
import java.util.UUID
import kotlin.concurrent.thread
import kotlin.math.roundToInt

/**
 * Embedded Shared Coffee Table controller for Tab 2 inside MainActivity,
 * aligned 1:1 with iOS CoffeeTableView (grid & spatial views, multi-select,
 * preview sheet, save-to-gallery, share, and upload photos/files/notes).
 */
class CoffeeTablePanel(
    private val activity: AppCompatActivity,
    private val root: View,
    private val btnTopRefresh: ImageButton,
    private val btnTopSelect: TextView,
    private val btnTopAdd: ImageButton
) {
    private val llControls: View = root.findViewById(R.id.llTableControls)
    private val tvCircle: TextView = root.findViewById(R.id.tvTableCircle)
    private val toggleMode: MaterialButtonToggleGroup = root.findViewById(R.id.toggleTableMode)
    private val llMessage: View = root.findViewById(R.id.llTableMessage)
    private val tvMessage: TextView = root.findViewById(R.id.tvTableMessage)
    private val btnDismissMessage: View = root.findViewById(R.id.btnTableMessageDismiss)
    private val body: FrameLayout = root.findViewById(R.id.flTableBody)
    private val btnBatchDownload: MaterialButton = root.findViewById(R.id.btnTableBatchDownload)
    private val tvFooterHint: TextView = root.findViewById(R.id.tvTableFooterHint)

    private var circle = ""
    private var targetCircle = ""
    private var targetPeer = ""
    private var spatial = false
    private var selecting = false
    private var zoom = 1f
    private var exportFile: File? = null
    private val selected = mutableSetOf<String>()
    private var pageKey = ""
    private var activeTabVisible = false
    private var mountedKind = ""
    private var lastBodySignature = ""
    private var verticalScroll: ScrollView? = null
    private var horizontalScroll: HorizontalScrollView? = null
    private var spatialCanvas: FrameLayout? = null
    private var gridContainer: LinearLayout? = null
    private var spatialItems: List<Triple<View, Float, Float>> = emptyList()

    private val dp get() = activity.resources.displayMetrics.density
    private fun px(n: Int) = (n * dp).roundToInt()
    private val board get() = MobileBoard.current
    private val local get() = MobileBoard.usesLocal
    private val tablePeer get() = if (local) "local-table" else UnbezelState.peerId
    private val members get() = board.members.filter { it.circle == circle }
    private var inviteDialog: androidx.appcompat.app.AlertDialog? = null
    private var inviteToken: String? = null
    private var draftDialog: androidx.appcompat.app.AlertDialog? = null
    private var previewDialog: androidx.appcompat.app.AlertDialog? = null
    private var previewKey: String? = null
    private val rows get() = board.cards.filter { it.circle == circle }

    private val picker = activity.registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) upload(uri, targetCircle, targetPeer)
    }

    private val saver = activity.registerForActivityResult(ActivityResultContracts.CreateDocument("*/*")) { uri ->
        val file = exportFile ?: return@registerForActivityResult
        if (uri != null) {
            thread {
                val ok = runCatching {
                    requireNotNull(activity.contentResolver.openOutputStream(uri)).use { out ->
                        file.inputStream().use { it.copyTo(out) }
                    }
                }.isSuccess
                activity.runOnUiThread { toast(if (ok) "已另存" else "保存失败") }
            }
        }
    }

    private val pinch by lazy {
        ScaleGestureDetector(activity, object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(d: ScaleGestureDetector): Boolean {
                val next = (zoom * d.scaleFactor).coerceIn(0.45f, 2.5f)
                if (next != zoom) {
                    zoom = next
                    applySpatialZoom()
                }
                return true
            }
        })
    }

    private val repaint = Runnable { render() }

    init {
        btnTopRefresh.setOnClickListener { refresh() }
        btnTopSelect.setOnClickListener {
            selecting = !selecting
            selected.clear()
            render()
        }
        btnTopAdd.setOnClickListener { if (local) tableOptions() else addItem() }

        tvCircle.setOnClickListener {
            val circles = board.circles
            if (circles.size <= 1) return@setOnClickListener
            options("选择茶几", circles.map { it.second }) { idx ->
                switchTo(circles[idx].first)
                render()
            }
        }

        toggleMode.addOnButtonCheckedListener { _, checkedId, isChecked ->
            if (!isChecked) return@addOnButtonCheckedListener
            val wantSpatial = checkedId == R.id.btnTableSpatial
            if (spatial != wantSpatial) {
                spatial = wantSpatial
                render()
            }
        }

        btnDismissMessage.setOnClickListener {
            board.message = ""
            render()
        }

        btnBatchDownload.setOnClickListener {
            rows.filter { it.key in selected && it.files.isEmpty() }.forEach { take(it) }
            selected.clear()
            selecting = false
            render()
        }
    }

    fun setTabVisible(visible: Boolean) {
        activeTabVisible = visible
        render()
    }

    fun onStart() {
        MobileBoard.changed = { scheduleRender() }
        refresh()
        render()
    }

    fun onStop() {
        MobileBoard.changed = null
        root.removeCallbacks(repaint)
    }

    fun handleTouchEvent(ev: MotionEvent): Boolean {
        if (activeTabVisible && spatial && rows.isNotEmpty()) {
            pinch.onTouchEvent(ev)
            if (ev.pointerCount > 1) return true
        }
        return false
    }

    private fun scheduleRender() {
        root.removeCallbacks(repaint)
        root.postOnAnimation(repaint)
    }

    private fun post(body: JSONObject) {
        if (local) localPost(body) else UnbezelNative.nativeMobileTable(body.toString())
    }

    private fun refresh() = post(JSONObject().put("action", "refresh"))

    private fun toast(text: String) = Toast.makeText(activity, text, Toast.LENGTH_SHORT).show()

    private fun options(title: String, entries: List<String>, onPick: (Int) -> Unit) {
        MaterialAlertDialogBuilder(activity)
            .setTitle(title)
            .setItems(entries.toTypedArray()) { _, index -> onPick(index) }
            .show()
    }

    private fun switchTo(id: String) {
        if (circle == id) return
        if (board.messageCircle != id) board.message = ""
        circle = id
        selecting = false
        selected.clear()
        targetPeer = ""
        targetCircle = ""
        draftDialog?.dismiss()
        previewDialog?.dismiss()
    }

    fun render() {
        showInvitation()
        val circles = board.circles
        board.created?.let { switchTo(it); board.created = null }
        if (circles.none { it.first == circle }) switchTo(circles.firstOrNull()?.first.orEmpty())
        if (rows.none { it.key == previewKey }) previewDialog?.dismiss()
        val ready = circle.isNotEmpty()
        val hasFiles = rows.any { it.text.isEmpty() && it.online }

        // Sync top bar actions for Tab 2
        btnTopRefresh.visibility = if (activeTabVisible && ready) View.VISIBLE else View.GONE
        btnTopSelect.visibility = if (activeTabVisible && ready && hasFiles) View.VISIBLE else View.GONE
        btnTopSelect.text = if (selecting) "取消" else "选择"
        btnTopAdd.visibility = if (activeTabVisible && (local || ready && board.gateway) && !selecting) View.VISIBLE else View.GONE

        // Controls row
        llControls.visibility = if (ready) View.VISIBLE else View.GONE
        val circleTitle = circles.find { it.first == circle }?.second.orEmpty().ifEmpty { "共享茶几" }
        tvCircle.text = if (circles.size > 1) "$circleTitle  ▾" else circleTitle
        tvCircle.setTextColor(
            ContextCompat.getColor(
                activity,
                if (circles.size > 1) R.color.unbezel_blue else R.color.unbezel_ink
            )
        )

        // Feedback message banner
        if (board.message.isNotEmpty() && (board.messageCircle == null || board.messageCircle == circle)) {
            llMessage.visibility = View.VISIBLE
            tvMessage.text = board.message
        } else {
            llMessage.visibility = View.GONE
        }

        selected.retainAll(rows.map { it.key }.toSet())
        if (!hasFiles && selecting) selecting = false

        // Bottom bar: batch download or temporary storage note
        if (selecting) {
            btnBatchDownload.visibility = View.VISIBLE
            btnBatchDownload.text = "下载所选文件（${selected.size}）"
            btnBatchDownload.isEnabled = selected.isNotEmpty()
            tvFooterHint.visibility = View.GONE
        } else {
            btnBatchDownload.visibility = View.GONE
            if (ready) {
                tvFooterHint.visibility = View.VISIBLE
                tvFooterHint.text = if (local) {
                    "茶几成员可见 · 原件由发布设备提供"
                } else if (board.gateway) {
                    "手机上传的内容由电脑临时保管，退出电脑端后清除"
                } else {
                    "当前仅显示直连电脑的内容，更新电脑端可使用完整茶几"
                }
            } else {
                tvFooterHint.visibility = View.GONE
            }
        }

        val pageChanged = pageKey != "$circle:$spatial"
        if (pageChanged) {
            pageKey = "$circle:$spatial"
        }

        val currentRows = rows
        val bodySignature = buildString {
            append(local).append('|').append(ready).append('|')
            append(circle).append('|').append(spatial).append('|')
            append(selecting).append('|').append(board.version).append('|')
            append(selected.sorted().joinToString(","))
        }
        if (!pageChanged && bodySignature == lastBodySignature && mountedKind.isNotEmpty()) {
            return
        }
        lastBodySignature = bodySignature

        if (!ready || currentRows.isEmpty()) {
            resetBodyContainers()
            body.addView(buildEmptyState(ready))
            mountedKind = "empty"
            return
        }

        if (spatial) {
            val canvas = ensureSpatialContainer()
            val ordered = currentRows.sortedBy { it.revision }
            val positioned = ordered.mapIndexed { index, card ->
                val slot = card.slot ?: index
                val x = (card.position?.first ?: (slot % 3) / 2f) * 478f + 16f
                val y = (card.position?.second?.times(256f) ?: (slot / 3) * 174f) + 16f
                Triple(buildCard(card), x, y)
            }
            spatialItems = positioned
            updateSpatialCanvasSize(canvas, positioned)
            canvas.removeAllViews()
            val cardScale = 0.86f * zoom
            val cardW = px(166)
            for ((cell, x, y) in positioned) {
                cell.pivotX = 0f
                cell.pivotY = 0f
                cell.scaleX = cardScale
                cell.scaleY = cardScale
                canvas.addView(
                    cell,
                    FrameLayout.LayoutParams(cardW, FrameLayout.LayoutParams.WRAP_CONTENT).apply {
                        leftMargin = px((x * zoom).roundToInt())
                        topMargin = px((y * zoom).roundToInt())
                    }
                )
            }
            if (pageChanged) {
                horizontalScroll?.scrollTo(0, 0)
                verticalScroll?.scrollTo(0, 0)
            }
        } else {
            val grid = ensureGridContainer()
            grid.removeAllViews()
            val cols = if (activity.resources.configuration.smallestScreenWidthDp >= 600) 3 else 2
            currentRows.chunked(cols).forEach { chunk ->
                val line = LinearLayout(activity).apply { orientation = LinearLayout.HORIZONTAL }
                repeat(cols) { i ->
                    val item = chunk.getOrNull(i)
                    val view = item?.let { buildCard(it) } ?: Space(activity)
                    line.addView(
                        view,
                        LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                            setMargins(px(5), px(5), px(5), px(5))
                        }
                    )
                }
                grid.addView(line)
            }
            if (pageChanged) {
                verticalScroll?.scrollTo(0, 0)
            }
        }
    }

    private fun resetBodyContainers() {
        body.removeAllViews()
        verticalScroll = null
        horizontalScroll = null
        spatialCanvas = null
        gridContainer = null
        spatialItems = emptyList()
        mountedKind = ""
    }

    private fun ensureSpatialContainer(): FrameLayout {
        val existing = spatialCanvas
        if (mountedKind == "spatial" && existing != null && horizontalScroll != null && verticalScroll != null) {
            return existing
        }
        resetBodyContainers()
        val vertical = ScrollView(activity).apply {
            clipToPadding = false
            descendantFocusability = ViewGroup.FOCUS_BLOCK_DESCENDANTS
        }
        val horizontal = HorizontalScrollView(activity).apply {
            descendantFocusability = ViewGroup.FOCUS_BLOCK_DESCENDANTS
        }
        val canvas = FrameLayout(activity).apply {
            clipChildren = false
            clipToPadding = false
            setPadding(0, 0, px(24), px(48))
        }
        horizontal.addView(
            canvas,
            FrameLayout.LayoutParams(px((650 * zoom).roundToInt()), FrameLayout.LayoutParams.WRAP_CONTENT)
        )
        vertical.addView(
            horizontal,
            FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT)
        )
        body.addView(
            vertical,
            FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
        )
        verticalScroll = vertical
        horizontalScroll = horizontal
        spatialCanvas = canvas
        mountedKind = "spatial"
        return canvas
    }

    private fun ensureGridContainer(): LinearLayout {
        val existing = gridContainer
        if (mountedKind == "grid" && existing != null && verticalScroll != null) {
            return existing
        }
        resetBodyContainers()
        val vertical = ScrollView(activity).apply {
            clipToPadding = false
            descendantFocusability = ViewGroup.FOCUS_BLOCK_DESCENDANTS
        }
        val grid = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(px(12), px(4), px(12), px(20))
        }
        vertical.addView(
            grid,
            FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT)
        )
        body.addView(
            vertical,
            FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
        )
        verticalScroll = vertical
        gridContainer = grid
        mountedKind = "grid"
        return grid
    }

    private fun updateSpatialCanvasSize(canvas: FrameLayout, items: List<Triple<View, Float, Float>>) {
        val scaledCardW = 166f * 0.86f * zoom
        val scaledCardH = 210f * 0.86f * zoom
        val maxRightDp = items.maxOfOrNull { (_, x, _) -> x * zoom + scaledCardW } ?: 0f
        val maxBottomDp = items.maxOfOrNull { (_, _, y) -> y * zoom + scaledCardH } ?: 0f
        val targetW = px(maxOf(650f * zoom, maxRightDp + 24f).roundToInt())
        val targetH = px((maxBottomDp + 48f).roundToInt())
        val lp = (canvas.layoutParams as? FrameLayout.LayoutParams)
            ?: FrameLayout.LayoutParams(targetW, FrameLayout.LayoutParams.WRAP_CONTENT)
        if (lp.width != targetW) {
            lp.width = targetW
            canvas.layoutParams = lp
        }
        canvas.minimumWidth = targetW
        canvas.minimumHeight = targetH
    }

    private fun applySpatialZoom() {
        val canvas = spatialCanvas ?: return
        if (mountedKind != "spatial") return
        val items = spatialItems
        updateSpatialCanvasSize(canvas, items)
        val cardScale = 0.86f * zoom
        for ((cell, x, y) in items) {
            cell.scaleX = cardScale
            cell.scaleY = cardScale
            val lp = cell.layoutParams as? FrameLayout.LayoutParams ?: continue
            val nx = px((x * zoom).roundToInt())
            val ny = px((y * zoom).roundToInt())
            if (lp.leftMargin != nx || lp.topMargin != ny) {
                lp.leftMargin = nx
                lp.topMargin = ny
                cell.layoutParams = lp
            }
        }
    }

    private fun buildEmptyState(ready: Boolean): View {
        val box = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setPadding(px(32), px(32), px(32), px(32))
        }
        box.addView(ImageView(activity).apply {
            setImageResource(R.drawable.ic_tab_table)
            imageTintList = ContextCompat.getColorStateList(activity, R.color.unbezel_blue)
            layoutParams = LinearLayout.LayoutParams(px(40), px(40))
        })
        box.addView(TextView(activity).apply {
            text = when {
                !ready -> "暂无茶几"
                else -> "茶几上还没有内容"
            }
            textSize = 17f
            setTypeface(null, Typeface.BOLD)
            setTextColor(ContextCompat.getColor(activity, R.color.unbezel_ink))
            gravity = Gravity.CENTER
            setPadding(0, px(12), 0, px(6))
        })
        box.addView(TextView(activity).apply {
            text = when {
                !ready && local -> "点右上角加号新建茶几，或接受附近的邀请"
                !ready -> "请在电脑上创建茶几并允许这台设备使用"
                board.gateway -> "点击右上角的加号，放一张照片或一份文件"
                else -> "等待电脑分享文件"
            }
            textSize = 14f
            setTextColor(ContextCompat.getColor(activity, R.color.unbezel_muted))
            gravity = Gravity.CENTER
        })
        return box
    }

    private fun buildCard(card: MobileCard): View {
        val isSelected = card.key in selected
        val tile = MaterialCardView(activity).apply {
            radius = px(16).toFloat()
            cardElevation = 0f
            strokeWidth = if (isSelected) px(2) else 0
            strokeColor = ContextCompat.getColor(activity, R.color.unbezel_blue)
            setCardBackgroundColor(ContextCompat.getColor(activity, R.color.unbezel_surface))
        }
        val stack = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(px(10), px(10), px(10), px(10))
        }

        // 90dp rounded preview surface (matches iOS CoffeeTableView)
        val previewBox = FrameLayout(activity).apply {
            setBackgroundResource(R.drawable.bg_icon_badge)
            clipToOutline = true
        }
        val image = card.preview
        if (image != null) {
            previewBox.addView(
                ImageView(activity).apply {
                    scaleType = ImageView.ScaleType.FIT_CENTER
                    setImageBitmap(image)
                },
                FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
            )
        } else if (card.text.isNotEmpty()) {
            previewBox.addView(
                TextView(activity).apply {
                    text = card.text
                    textSize = 13f
                    maxLines = 4
                    ellipsize = TextUtils.TruncateAt.END
                    setTextColor(ContextCompat.getColor(activity, R.color.unbezel_ink))
                    setPadding(px(8), px(8), px(8), px(8))
                },
                FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
            )
        } else {
            previewBox.addView(
                ImageView(activity).apply {
                    setImageResource(if (card.count > 1) R.drawable.ic_folder else R.drawable.ic_doc)
                    imageTintList = ContextCompat.getColorStateList(activity, R.color.unbezel_blue)
                },
                FrameLayout.LayoutParams(px(34), px(34), Gravity.CENTER)
            )
        }
        stack.addView(previewBox, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, px(90)))

        // File / Note title
        stack.addView(TextView(activity).apply {
            text = card.name
            textSize = 14f
            setTypeface(null, Typeface.BOLD)
            setTextColor(ContextCompat.getColor(activity, R.color.unbezel_ink))
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.MIDDLE
            setPadding(0, px(8), 0, px(2))
        })

        // Owner · Count · Size metadata line
        val metaParts = buildList {
            if (card.owner.isNotEmpty()) add(card.owner)
            if (card.count > 1) add("${card.count} 个文件")
            if (card.text.isEmpty() && card.size > 0) add(formatByteSize(card.size))
        }.joinToString(" · ")
        stack.addView(TextView(activity).apply {
            text = metaParts
            textSize = 11.5f
            setTextColor(ContextCompat.getColor(activity, R.color.unbezel_muted))
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
        })

        // Action / Progress footer (28dp height)
        val frac = card.fraction
        if (!selecting && frac != null) {
            val progBox = LinearLayout(activity).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(0, px(6), 0, 0)
            }
            progBox.addView(LinearProgressIndicator(activity).apply {
                max = 100
                setProgressCompat((frac * 100).toInt().coerceIn(0, 100), false)
            })
            val rateStr = if (card.rate > 0) "${formatByteSize(card.rate)}/s" else "正在接收"
            progBox.addView(TextView(activity).apply {
                text = "${(frac * 100).toInt()}%  $rateStr"
                textSize = 11f
                typeface = Typeface.MONOSPACE
                setTextColor(ContextCompat.getColor(activity, R.color.unbezel_muted))
                setPadding(0, px(2), 0, 0)
            })
            stack.addView(progBox)
        } else {
            val statusLabel = when {
                card.offline -> "来源设备离线"
                selecting -> if (card.text.isNotEmpty()) "便签" else if (isSelected) "✓ 已选择" else "○ 选择"
                card.text.isNotEmpty() -> "复制"
                card.failed -> "重试"
                card.files.isNotEmpty() -> "已下载 · 打开"
                else -> "↓ 下载"
            }
            stack.addView(TextView(activity).apply {
                text = statusLabel
                textSize = 13f
                setTypeface(null, Typeface.BOLD)
                setTextColor(
                    ContextCompat.getColor(
                        activity,
                        if (card.offline || selecting && card.text.isNotEmpty()) R.color.unbezel_muted else R.color.unbezel_blue
                    )
                )
                gravity = Gravity.CENTER_VERTICAL
                maxLines = 1
                setPadding(0, px(6), 0, 0)
                if (!selecting && !card.offline) setOnClickListener { take(card) }
            })
        }

        tile.addView(stack)
        tile.setOnClickListener {
            when {
                selecting -> if (card.text.isEmpty() && card.online) {
                    if (!selected.add(card.key)) selected.remove(card.key)
                    render()
                }
                image != null || card.text.isNotEmpty() || card.files.isNotEmpty() -> showPreviewDialog(card)
                else -> take(card)
            }
        }
        tile.setOnLongClickListener {
            val actions = mutableListOf<Pair<String, () -> Unit>>()
            actions.add((if (card.text.isEmpty()) "复制文件名" else "复制便签") to { copy(card.text.ifBlank { card.name }) })
            if (card.mine) actions.add("撤回" to {
                MaterialAlertDialogBuilder(activity).setTitle("撤回这条内容？")
                    .setNegativeButton("取消", null)
                    .setPositiveButton("撤回") { _, _ -> localPost(JSONObject().put("action", "recall")
                        .put("circle", card.circle).put("key", card.key)) }.show()
            })
            if (card.text.isEmpty() && card.online) {
                actions.add("多选" to {
                    selecting = true
                    selected.add(card.key)
                    render()
                })
            }
            if (card.files.isNotEmpty()) {
                actions.add("分享" to { shareFiles(card) })
                actions.add("另存到本机" to { chooseFile(card) { f -> exportFile = f; saver.launch(f.name) } })
                if (Build.VERSION.SDK_INT >= 29 && card.files.size == 1 && card.preview != null) {
                    actions.add("保存到相册" to { savePhoto(card.files.first()) })
                }
            } else if (card.text.isEmpty() && card.online) {
                actions.add("下载" to { take(card) })
            }
            options(card.name, actions.map { it.first }) { idx -> actions[idx].second() }
            true
        }
        return tile
    }

    private fun showPreviewDialog(card: MobileCard) {
        val container = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(px(20), px(12), px(20), px(8))
        }
        val downloadedBmp = card.files.firstOrNull()?.let { f ->
            if (f.isFile) BitmapFactory.decodeFile(f.path) else null
        }
        val previewBmp = downloadedBmp ?: card.preview
        if (previewBmp != null) {
            container.addView(
                ImageView(activity).apply {
                    adjustViewBounds = true
                    scaleType = ImageView.ScaleType.FIT_CENTER
                    setImageBitmap(previewBmp)
                },
                LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, px(240))
            )
        }
        if (card.text.isNotEmpty()) {
            container.addView(TextView(activity).apply {
                text = card.text
                textSize = 14.5f
                setTextIsSelectable(true)
                setTextColor(ContextCompat.getColor(activity, R.color.unbezel_ink))
                setPadding(0, px(10), 0, 0)
            })
        }
        if (card.note.isNotEmpty()) {
            container.addView(TextView(activity).apply {
                text = card.note
                textSize = 13f
                setTextColor(ContextCompat.getColor(activity, R.color.unbezel_muted))
                setPadding(0, px(8), 0, 0)
            })
        }

        val primaryLabel = when {
            card.text.isNotEmpty() -> "复制"
            card.files.isNotEmpty() -> "打开"
            card.failed -> "重试"
            else -> "下载"
        }
        val builder = MaterialAlertDialogBuilder(activity)
            .setTitle(card.name)
            .setView(ScrollView(activity).apply { addView(container) })
            .setPositiveButton(primaryLabel) { _, _ -> take(card) }
            .setNegativeButton("完成", null)
        if (card.files.isNotEmpty()) {
            if (Build.VERSION.SDK_INT >= 29 && card.files.size == 1 && previewBmp != null) {
                builder.setNeutralButton("保存到相册") { _, _ -> savePhoto(card.files.first()) }
            } else {
                builder.setNeutralButton("分享") { _, _ -> shareFiles(card) }
            }
        }
        if (card.offline) builder.setMessage("来源设备离线").setPositiveButton(null, null)
        previewKey = card.key
        previewDialog = builder.show()
    }

    private fun shareFiles(card: MobileCard) {
        chooseFile(card) { file ->
            runCatching {
                val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.fileprovider", file)
                val mime = MimeTypeMap.getSingleton()
                    .getMimeTypeFromExtension(file.extension.lowercase(Locale.US)) ?: "*/*"
                val intent = Intent(Intent.ACTION_SEND).apply {
                    type = mime
                    putExtra(Intent.EXTRA_STREAM, uri)
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                }
                activity.startActivity(Intent.createChooser(intent, "分享 ${file.name}"))
            }.onFailure { toast("无法分享文件") }
        }
    }

    private fun savePhoto(file: File) = thread {
        val ok = runCatching {
            val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase(Locale.US))
            require(mime != null && mime.startsWith("image/"))
            val values = ContentValues().apply {
                put(MediaStore.Images.Media.DISPLAY_NAME, file.name)
                put(MediaStore.Images.Media.MIME_TYPE, mime)
                put(MediaStore.Images.Media.RELATIVE_PATH, "Pictures/Unbezel")
                put(MediaStore.Images.Media.IS_PENDING, 1)
            }
            val dest = requireNotNull(
                activity.contentResolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values)
            )
            try {
                requireNotNull(activity.contentResolver.openOutputStream(dest)).use { out ->
                    file.inputStream().use { it.copyTo(out) }
                }
                val ready = ContentValues().apply { put(MediaStore.Images.Media.IS_PENDING, 0) }
                require(activity.contentResolver.update(dest, ready, null, null) > 0)
            } catch (e: Exception) {
                activity.contentResolver.delete(dest, null, null)
                throw e
            }
        }.isSuccess
        activity.runOnUiThread { toast(if (ok) "已保存到相册" else "保存失败，请尝试另存到本机") }
    }

    private fun chooseFile(card: MobileCard, use: (File) -> Unit) {
        if (card.files.size == 1) use(card.files.first())
        else options("选择文件", card.files.map { it.name }) { use(card.files[it]) }
    }

    private fun copy(value: String) {
        val cm = activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText("共享茶几", value))
        board.message = "已复制"
        render()
    }

    private fun take(card: MobileCard) {
        if (card.circle != circle || card.offline || card !in rows) return
        if (card.text.isNotEmpty()) {
            copy(card.text)
            return
        }
        if (card.files.isNotEmpty()) {
            chooseFile(card) { file ->
                runCatching {
                    val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.fileprovider", file)
                    val mime = activity.contentResolver.getType(uri) ?: "*/*"
                    activity.startActivity(
                        Intent(Intent.ACTION_VIEW)
                            .setDataAndType(uri, mime)
                            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    )
                }.onFailure { toast("无法打开，可长按另存或分享") }
            }
        } else if (card.fraction == null) {
            post(JSONObject().put("action", "take").put("key", card.key).put("circle", card.circle))
        }
    }

    private fun localPost(body: JSONObject) {
        if (body.optString("action") == "post" && !body.has("request_id")) body.put("request_id", UUID.randomUUID().toString())
        PersonalDevices.command("table", "request" to body)
    }

    private fun showInvitation() {
        val invite = MobileBoard.local.invitation
        val token = invite?.optString("token")
        if (token == inviteToken) return
        inviteDialog?.dismiss()
        inviteToken = token
        if (invite == null || token == null) return
        fun reply(accept: Boolean) {
            localPost(JSONObject().put("action", "respond").put("token", token).put("accept", accept))
        }
        inviteDialog = MaterialAlertDialogBuilder(activity)
            .setTitle("加入「${invite.getString("title")}」？")
            .setMessage("${peerTitle(invite.getString("name"))} · ${invite.getString("code")}\n你的个人设备都可访问这张茶几。对方无法使用你的剪贴板、文件直传或设备控制。")
            .setNegativeButton("拒绝") { _, _ -> reply(false) }
            .setPositiveButton("加入茶几") { _, _ -> reply(true) }
            .setOnCancelListener { reply(false) }.show()
    }

    private fun createTable() {
        val name = EditText(activity).apply {
            hint = "茶几名称"
            setSingleLine()
            setPadding(px(20), px(12), px(20), px(12))
        }
        MaterialAlertDialogBuilder(activity).setTitle("新建茶几").setView(name)
            .setMessage("先在自己的设备间共享，之后可邀请其他人。")
            .setNegativeButton("取消", null)
            .setPositiveButton("创建") { _, _ ->
                if (name.text.isNotBlank()) localPost(JSONObject().put("action", "create").put("name", name.text.toString()))
            }.show()
    }

    private fun inviteNearby(id: String) {
        val members = MobileBoard.local.memberCodes[id].orEmpty()
        val nearby = UnbezelState.snapshotPeers().filter { peer ->
            peer.supportsTables && peer.fingerprint.isNotBlank() && peer.fingerprint != "unknown" &&
                peer.fingerprint.uppercase() !in members &&
                PersonalDevices.members.none { it.code.equals(peer.fingerprint, ignoreCase = true) }
        }
        if (nearby.isEmpty()) return toast("附近没有可邀请的设备")
        options("邀请附近的人", nearby.map { "${peerTitle(it.name)} · ${it.fingerprint}" }) { index ->
            val peer = nearby[index]
            if (id == circle && local) localPost(JSONObject().put("action", "invite").put("circle", id)
                .put("addr", peer.addr).put("code", peer.fingerprint))
        }
    }

    private fun tableOptions() {
        if (circle.isEmpty()) return createTable()
        val id = circle
        val parties = members
        val manages = parties.any { it.mine && it.id == id }
        val actions = mutableListOf<Pair<String, () -> Unit>>()
        listOf("照片", "文件", "便签").forEachIndexed { index, label -> actions.add(label to { addItem(index) }) }
        if (manages) actions.add("邀请附近的人" to { inviteNearby(id) })
        actions.add("茶几成员" to {
            options("茶几成员", parties.map { if (it.mine) "我的设备" else if (manages) "移出 ${it.label}" else it.label }) { index ->
                val member = parties[index]
                if (!member.mine && manages) removeParty(member, "移出「${member.label}」")
            }
        })
        actions.add("新建茶几" to { createTable() })
        parties.firstOrNull { it.mine }?.let { mine ->
            val title = if (manages) "解散茶几" else "退出茶几"
            actions.add(title to { removeParty(mine, title) })
        }
        options(board.circles.first { it.first == id }.second, actions.map { it.first }) { index ->
            if (id == circle && local) actions[index].second()
        }
    }

    private fun removeParty(member: TableParty, title: String) {
        MaterialAlertDialogBuilder(activity).setTitle(title)
            .setMessage(if (member.id == member.circle) "所有成员将失去访问权。已下载的文件会保留。" else "这会影响该成员的所有个人设备。已下载的文件会保留。")
            .setNegativeButton("取消", null)
            .setPositiveButton("确认") { _, _ -> localPost(JSONObject().put("action", "leave")
                .put("circle", member.circle).put("party", member.id)) }.show()
    }

    private fun addItem(index: Int? = null) {
        targetCircle = circle
        targetPeer = tablePeer
        fun pick(idx: Int) {
            if (idx < 2) {
                picker.launch(arrayOf(if (idx == 0) "image/*" else "*/*"))
            } else {
                val field = EditText(activity).apply {
                    hint = "输入或粘贴文字、链接"
                    setPadding(px(16), px(12), px(16), px(12))
                }
                draftDialog = MaterialAlertDialogBuilder(activity)
                    .setTitle("放便签")
                    .setView(field)
                    .setNegativeButton("取消", null)
                    .setPositiveButton("放到茶几") { _, _ ->
                        val text = field.text.toString()
                        if (text.isNotBlank() && targetPeer == tablePeer && circle == targetCircle) {
                            post(JSONObject().put("action", "post").put("circle", targetCircle).put("text", text))
                        }
                    }
                    .show()
            }
        }
        if (index == null) options("放到共享茶几", listOf("照片", "文件", "便签"), ::pick) else pick(index)
    }

    private fun upload(uri: Uri, destination: String, source: String) = thread {
        val request = runCatching {
            val name = activity.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { if (it.moveToFirst()) it.getString(0) else null } ?: "file"
            require(name.isNotBlank() && name !in listOf(".", "..") && !name.contains('/') && !name.contains('\\'))
            val file = File(
                File(File(activity.cacheDir, "UnbezelTable"), UUID.randomUUID().toString()).also { it.mkdirs() },
                name
            )
            requireNotNull(activity.contentResolver.openInputStream(uri)).use { input ->
                file.outputStream().use { input.copyTo(it) }
            }
            val body = JSONObject().put("action", "post").put("circle", destination).put("path", file.path)
            val opt = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeFile(file.path, opt)
            if (opt.outWidth > 0 && opt.outHeight > 0) {
                opt.inJustDecodeBounds = false
                while (maxOf(opt.outWidth, opt.outHeight) / opt.inSampleSize.coerceAtLeast(1) > 352) {
                    opt.inSampleSize = opt.inSampleSize.coerceAtLeast(1) * 2
                }
                BitmapFactory.decodeFile(file.path, opt)?.let { bmp ->
                    val scale = minOf(1f, 176f / maxOf(bmp.width, bmp.height))
                    val w = (bmp.width * scale).roundToInt().coerceAtLeast(1)
                    val h = (bmp.height * scale).roundToInt().coerceAtLeast(1)
                    val small = Bitmap.createScaledBitmap(bmp, w, h, true)
                    val bytes = ByteBuffer.allocate(w * h * 4)
                    small.copy(Bitmap.Config.ARGB_8888, false).copyPixelsToBuffer(bytes)
                    body.put("width", w).put("height", h)
                        .put("rgba", Base64.encodeToString(bytes.array(), Base64.NO_WRAP))
                }
            }
            body
        }
        activity.runOnUiThread {
            if (source == tablePeer && destination == circle) {
                request.fold({ post(it) }, { toast("读取文件失败") })
            }
        }
    }
}
