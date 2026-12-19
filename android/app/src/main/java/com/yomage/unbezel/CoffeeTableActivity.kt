package com.yomage.unbezel

import android.content.*
import android.graphics.*
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import android.provider.MediaStore
import android.os.Build
import android.text.TextUtils
import android.text.format.Formatter
import android.util.Base64
import android.view.*
import android.widget.*
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.FileProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import com.google.android.material.button.MaterialButton
import com.google.android.material.card.MaterialCardView
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import org.json.JSONObject
import java.io.File
import java.util.UUID
import kotlin.concurrent.thread
import kotlin.math.roundToInt

class CoffeeTableActivity : AppCompatActivity() {
    private lateinit var root: LinearLayout
    private lateinit var body: FrameLayout
    private lateinit var selector: TextView
    private lateinit var mode: TextView
    private lateinit var multi: TextView
    private lateinit var feedback: TextView
    private lateinit var action: MaterialButton
    private var circle = ""
    private var target = ""
    private var peer = ""
    private var spatial = false
    private var selecting = false
    private var zoom = 1f
    private var export: File? = null
    private val selected = mutableSetOf<String>()
    private val dp get() = resources.displayMetrics.density
    private fun px(n: Int) = (n * dp).roundToInt()
    private val online get() = UnbezelState.mode == "connected"
    private val rows get() = MobileBoard.cards.filter { it.circle == circle }
    private val picker = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) upload(uri, target, peer)
    }
    private val saver = registerForActivityResult(ActivityResultContracts.CreateDocument("*/*")) { uri ->
        val file = export ?: return@registerForActivityResult
        if (uri != null) thread {
            val ok = runCatching {
                requireNotNull(contentResolver.openOutputStream(uri)).use { out -> file.inputStream().use { it.copyTo(out) } }
            }.isSuccess
            runOnUiThread { toast(if (ok) "已另存" else "保存失败") }
        }
    }

    private fun toast(text: String) = Toast.makeText(this, text, Toast.LENGTH_SHORT).show()
    private fun label(value: String, size: Int = 14, color: Int = R.color.unbezel_ink) = TextView(this).apply {
        text = value
        textSize = size.toFloat()
        setTextColor(getColor(color))
        gravity = Gravity.CENTER_VERTICAL
    }
    private fun link(text: String, block: () -> Unit) = label(text, 14, R.color.unbezel_blue).apply {
        setPadding(px(9), 0, px(9), 0)
        minHeight = px(48)
        setOnClickListener { block() }
    }
    private fun post(body: JSONObject) {
        if (online) UnbezelNative.nativeMobileTable(body.toString())
    }
    private fun refresh() = post(JSONObject().put("action", "refresh"))
    private fun options(title: String, entries: List<String>, onPick: (Int) -> Unit) {
        MaterialAlertDialogBuilder(this).setTitle(title)
            .setItems(entries.toTypedArray()) { _, index -> onPick(index) }.show()
    }
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(getColor(R.color.unbezel_fog))
        }
        ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val b = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            v.setPadding(b.left + px(10), b.top, b.right + px(10), b.bottom + px(6))
            insets
        }
        val header = LinearLayout(this).apply { gravity = Gravity.CENTER_VERTICAL }
        header.addView(link("返回") { finish() })
        header.addView(label("共享茶几", 21).apply { setTypeface(null, Typeface.BOLD) }, LinearLayout.LayoutParams(0, -2, 1f))
        multi = link("选择") { selecting = !selecting; selected.clear(); render() }
        header.addView(multi)
        header.addView(link("刷新") { refresh() })
        root.addView(header)
        val controls = LinearLayout(this)
        selector = link("") {
            val circles = MobileBoard.circles
            options("选择茶几", circles.map { it.second }) {
                circle = circles[it].first
                selecting = false
                selected.clear()
                render()
            }
        }.apply { maxLines = 1; ellipsize = TextUtils.TruncateAt.END }
        controls.addView(selector, LinearLayout.LayoutParams(0,-2,1f))
        mode = link("空间视图") { spatial = !spatial; render() }
        controls.addView(mode)
        root.addView(controls)
        feedback = label("", 13, R.color.unbezel_muted).apply { setPadding(px(9),0,px(9),px(6)) }
        root.addView(feedback)
        body = FrameLayout(this)
        root.addView(body, LinearLayout.LayoutParams(-1,0,1f))
        action = MaterialButton(this).apply {
            setOnClickListener {
                if (selecting) {
                    rows.filter { it.key in selected && it.files.isEmpty() }.forEach { take(it) }
                    selected.clear()
                    selecting = false
                    render()
                } else addItem()
            }
        }
        root.addView(action, -1, px(54))
        setContentView(root)
    }

    private val repaint = Runnable { render() }
    override fun onStart() {
        super.onStart()
        startService(android.content.Intent(this, UnbezelService::class.java).apply {
            action = UnbezelService.ACTION_RESUME
        })
        MobileBoard.changed = { root.removeCallbacks(repaint); root.postOnAnimation(repaint) }
        render()
    }
    override fun onStop() {
        MobileBoard.changed = null
        root.removeCallbacks(repaint)
        super.onStop()
    }
    private var scrollX = 0
    private var scrollY = 0
    private var page = ""
    private fun render() {
        val circles = MobileBoard.circles
        if (circles.none { it.first == circle }) circle = circles.firstOrNull()?.first.orEmpty()
        val ready = online && circle.isNotEmpty()
        selector.isEnabled = circles.size > 1
        selector.text = circles.find { it.first == circle }?.second.orEmpty() + if (selector.isEnabled) "  ▾" else ""
        (selector.parent as View).visibility = if (ready) View.VISIBLE else View.GONE
        mode.text = if (spatial) "网格视图" else "空间视图"
        multi.visibility = if (ready && rows.any { it.text.isEmpty() }) View.VISIBLE else View.GONE
        multi.text = if (selecting) "取消" else "选择"
        selected.retainAll(rows.map { it.key }.toSet())
        action.visibility = if (ready && (MobileBoard.gateway || selecting)) View.VISIBLE else View.GONE
        action.text = if (selecting) "下载所选文件（${selected.size}）" else "＋  放到茶几"
        action.isEnabled = !selecting || selected.isNotEmpty()
        feedback.text = MobileBoard.message.ifEmpty {
            when {
                !ready -> ""
                MobileBoard.gateway -> "手机上传由电脑临时保管，退出电脑端后清除"
                else -> "当前仅显示直连电脑的内容，请更新电脑端"
            }
        }
        if (page != "$circle:$spatial") { scrollX = 0; scrollY = 0; page = "$circle:$spatial" }
        body.removeAllViews()
        if (!ready || rows.isEmpty()) {
            val hint = when {
                !online -> "请先返回首页连接电脑"
                !ready -> "暂无茶几\n请确认电脑已授权当前设备使用共享茶几"
                else -> "茶几上还没有内容"
            }
            body.addView(label(hint, 16, R.color.unbezel_muted).apply { gravity = Gravity.CENTER })
            return
        }
        val vertical = ScrollView(this)
        body.addView(vertical)
        if (spatial) {
            val horizontal = HorizontalScrollView(this)
            val canvas = FrameLayout(this).apply { minimumWidth = px((650 * zoom).toInt()) }
            rows.sortedBy { it.revision }.forEachIndexed { index, card ->
                val slot = card.slot ?: index
                val x = (card.position?.first ?: (slot % 3) / 2f) * 466 + 14
                val y = (card.position?.second?.times(256f) ?: (slot / 3) * 174f) + 10
                val cell = cell(card)
                cell.pivotX = 0f
                cell.pivotY = 0f
                cell.scaleX = zoom
                cell.scaleY = zoom
                canvas.addView(cell, FrameLayout.LayoutParams(px(158), px(164)).apply {
                    leftMargin = px((x * zoom).toInt())
                    topMargin = px((y * zoom).toInt())
                    bottomMargin = px((164 * (zoom - 1)).toInt().coerceAtLeast(0))
                })
            }
            horizontal.addView(canvas)
            vertical.addView(horizontal)
            horizontal.setOnScrollChangeListener { _, x, _, _, _ -> scrollX = x }
            horizontal.post { horizontal.scrollTo(scrollX, 0) }
        } else {
            val grid = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
            rows.chunked(2).forEach { pair ->
                val line = LinearLayout(this)
                repeat(2) { i ->
                    line.addView(pair.getOrNull(i)?.let { cell(it) } ?: Space(this),
                        LinearLayout.LayoutParams(0, px(180), 1f).apply { setMargins(px(5),px(5),px(5),px(5)) })
                }
                grid.addView(line)
            }
            vertical.addView(grid)
        }
        vertical.setOnScrollChangeListener { _, _, y, _, _ -> scrollY = y }
        vertical.post { vertical.scrollTo(0,scrollY) }
    }

    private val pinch by lazy {
        ScaleGestureDetector(this, object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(d: ScaleGestureDetector): Boolean {
                zoom = (zoom * d.scaleFactor).coerceIn(0.48f, 2.5f)
                root.removeCallbacks(repaint)
                root.postOnAnimation(repaint)
                return true
            }
        })
    }
    override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
        if (spatial) {
            pinch.onTouchEvent(ev)
            if (ev.pointerCount > 1) return true
        }
        return super.dispatchTouchEvent(ev)
    }

    private fun cell(card: MobileCard): View {
        val tile = MaterialCardView(this).apply {
            radius = px(15).toFloat()
            strokeWidth = px(1)
            strokeColor = getColor(if (card.key in selected) R.color.unbezel_blue else R.color.unbezel_border)
            setCardBackgroundColor(getColor(R.color.unbezel_surface))
            cardElevation = 0f
        }
        val stack = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(px(11),px(10),px(11),px(9))
        }
        val image = card.preview
        val hero = if (image != null) ImageView(this).apply {
            scaleType = ImageView.ScaleType.FIT_CENTER
            setImageBitmap(image)
        } else label(card.text.ifBlank { if (card.count > 1) "${card.count} 个文件" else
            card.name.substringAfterLast('.', "文件").take(8).uppercase() }, 15, R.color.unbezel_blue).apply {
                gravity = Gravity.CENTER
                maxLines = 3
                setBackgroundColor(getColor(R.color.unbezel_blue_soft))
            }
        stack.addView(hero, LinearLayout.LayoutParams(-1,0,1f))
        stack.addView(label(card.name).apply { setTypeface(null,Typeface.BOLD); maxLines = 1; ellipsize = TextUtils.TruncateAt.MIDDLE }, -1, px(25))
        stack.addView(label(card.owner + if (card.text.isEmpty()) " · " + Formatter.formatShortFileSize(this,card.size) else "", 12, R.color.unbezel_muted).apply { maxLines = 1 })
        val status = when {
            selecting -> if (card.text.isNotEmpty()) "便签" else if (card.key in selected) "✓ 已选择" else "选择"
            card.text.isNotEmpty() -> "复制"
            card.failed -> "重试"
            card.fraction != null -> "${(card.fraction!! * 100).toInt()}%  " + if (card.rate > 0) Formatter.formatShortFileSize(this,card.rate) + "/s" else "正在接收"
            card.files.isNotEmpty() -> "已下载 · 打开"
            else -> "↓ 下载"
        }
        stack.addView(label(status,13,R.color.unbezel_blue).apply {
            maxLines = 1
            if (!selecting) setOnClickListener { take(card) }
        },-1,px(32))
        tile.addView(stack)
        tile.setOnClickListener {
            when {
                selecting -> if (card.text.isEmpty()) {
                    if (!selected.add(card.key)) selected.remove(card.key)
                    render()
                }
                image != null || card.text.isNotEmpty() -> {
                    val dialog = MaterialAlertDialogBuilder(this).setTitle(card.name)
                        .setPositiveButton(status) { _,_ -> take(card) }.setNegativeButton("关闭",null)
                    if (image != null) dialog.setView(ImageView(this).apply {
                        adjustViewBounds = true
                        setImageBitmap(image)
                    })
                    if (card.text.isNotEmpty() || card.note.isNotEmpty()) dialog.setMessage(card.text + card.note)
                    dialog.show()
                }
                else -> take(card)
            }
        }
        tile.setOnLongClickListener {
            val menu = mutableListOf(if (card.text.isEmpty()) "复制文件名" else "复制便签")
            if (card.text.isEmpty()) menu.add("多选")
            if (card.files.isNotEmpty()) menu.add("另存到本机")
            if (Build.VERSION.SDK_INT >= 29 && card.files.size == 1 && card.preview != null) menu.add("保存到相册")
            options(card.name,menu) {
                when (it) {
                    0 -> copy(card.text.ifBlank { card.name })
                    1 -> { selecting = true; selected.add(card.key); render() }
                    2 -> chooseFile(card) { file -> export = file; saver.launch(file.name) }
                    3 -> savePhoto(card.files.first())
                }
            }
            true
        }
        return tile
    }

    private fun savePhoto(file: File) = thread {
        val ok = runCatching {
            val mime = android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase())
            require(mime != null && mime.startsWith("image/"))
            val values = ContentValues().apply {
                put(MediaStore.Images.Media.DISPLAY_NAME, file.name)
                put(MediaStore.Images.Media.MIME_TYPE, mime)
                put(MediaStore.Images.Media.RELATIVE_PATH, "Pictures/Unbezel")
                put(MediaStore.Images.Media.IS_PENDING, 1)
            }
            val dest = requireNotNull(contentResolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values))
            try {
                requireNotNull(contentResolver.openOutputStream(dest)).use { out -> file.inputStream().use { it.copyTo(out) } }
                val ready = ContentValues().apply { put(MediaStore.Images.Media.IS_PENDING, 0) }
                require(contentResolver.update(dest, ready, null, null) > 0)
            } catch (e: Exception) {
                contentResolver.delete(dest, null, null)
                throw e
            }
        }.isSuccess
        runOnUiThread { toast(if (ok) "已保存到相册" else "保存失败，请尝试另存到本机") }
    }

    private fun chooseFile(card: MobileCard, use: (File) -> Unit) {
        if (card.files.size == 1) use(card.files.first())
        else options("选择文件",card.files.map { it.name }) { use(card.files[it]) }
    }
    private fun copy(value: String) {
        getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("共享茶几",value))
        toast("已复制")
    }
    private fun take(card: MobileCard) {
        if (card.text.isNotEmpty()) { copy(card.text); return }
        if (card.files.isNotEmpty()) {
            chooseFile(card) { file ->
                runCatching {
                    val uri = FileProvider.getUriForFile(this,"$packageName.fileprovider",file)
                    val mime = contentResolver.getType(uri) ?: "*/*"
                    startActivity(Intent(Intent.ACTION_VIEW).setDataAndType(uri,mime).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
                }.onFailure { toast("无法打开，可长按另存") }
            }
        } else if (card.fraction == null) post(JSONObject().put("action","take").put("key",card.key))
    }
    private fun addItem() {
        target = circle
        peer = UnbezelState.peerId
        options("放到共享茶几", listOf("照片","文件","便签")) {
            if (it < 2) picker.launch(arrayOf(if (it == 0) "image/*" else "*/*"))
            else {
                val field = EditText(this).apply { hint = "输入或粘贴文字、链接" }
                MaterialAlertDialogBuilder(this).setTitle("放便签").setView(field)
                    .setNegativeButton("取消",null).setPositiveButton("放到茶几") { _,_ ->
                        if (peer == UnbezelState.peerId) post(JSONObject().put("action","post").put("circle",target).put("text",field.text.toString()))
                    }.show()
            }
        }
    }

    private fun upload(uri: Uri, destination: String, source: String) = thread {
        val request = runCatching {
            val name = contentResolver.query(uri,arrayOf(OpenableColumns.DISPLAY_NAME),null,null,null)?.use {
                if (it.moveToFirst()) it.getString(0) else null
            } ?: "file"
            require(name.isNotBlank() && name !in listOf(".","..") && !name.contains('/') && !name.contains('\\'))
            val file = File(File(File(cacheDir,"UnbezelTable"),UUID.randomUUID().toString()).also { it.mkdirs() }, name)
            requireNotNull(contentResolver.openInputStream(uri)).use { input -> file.outputStream().use { input.copyTo(it) } }
            val body = JSONObject().put("action","post").put("circle",destination).put("path",file.path)
            val opt = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeFile(file.path,opt)
            if (opt.outWidth > 0 && opt.outHeight > 0) {
                opt.inJustDecodeBounds = false
                while (maxOf(opt.outWidth,opt.outHeight) / opt.inSampleSize.coerceAtLeast(1) > 352)
                    opt.inSampleSize = opt.inSampleSize.coerceAtLeast(1)*2
                BitmapFactory.decodeFile(file.path,opt)?.let { bmp ->
                    val scale = minOf(1f,176f / maxOf(bmp.width,bmp.height))
                    val w = (bmp.width*scale).roundToInt().coerceAtLeast(1)
                    val h = (bmp.height*scale).roundToInt().coerceAtLeast(1)
                    val small = Bitmap.createScaledBitmap(bmp,w,h,true)
                    val bytes = java.nio.ByteBuffer.allocate(w*h*4)
                    small.copy(Bitmap.Config.ARGB_8888,false).copyPixelsToBuffer(bytes)
                    body.put("width",w).put("height",h).put("rgba", Base64.encodeToString(bytes.array(),Base64.NO_WRAP))
                }
            }
            body
        }
        runOnUiThread {
            if (online && source == UnbezelState.peerId) request.fold({ post(it) }, { toast("读取文件失败") })
        }
    }
}
