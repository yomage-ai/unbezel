package com.yomage.unbezel.ui

import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import com.yomage.unbezel.ImageFiles
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.TableCardUi
import com.yomage.unbezel.UnbezelState
import java.io.File
import java.util.Locale
import kotlin.concurrent.thread

internal val TableCardUi.isText get() = kind == "note" || kind == "link"
internal val TableCardUi.localFiles get() = files.map(::File)

private fun mimeOf(file: File): String? =
    MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase(Locale.US))

/** What a table card can do outside the app. Table state itself stays in Rust. */
class TableCardActions(private val context: Context, private val onMessage: (String) -> Unit) {
    val canSaveToGallery = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q

    private fun uriOf(file: File): Uri =
        FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", file)

    fun copy(card: TableCardUi) {
        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        clipboard.setPrimaryClip(ClipData.newPlainText("共享茶几", card.text.ifEmpty { card.name }))
        MobileActions.tableSetMessage(card.circle, "已复制")
    }

    fun openLink(card: TableCardUi) {
        try {
            context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(card.link)))
        } catch (_: ActivityNotFoundException) {
            onMessage("没有可以打开链接的应用")
        }
    }

    fun open(file: File) {
        runCatching {
            context.startActivity(
                Intent(Intent.ACTION_VIEW)
                    .setDataAndType(uriOf(file), mimeOf(file) ?: "*/*")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION),
            )
        }.onFailure { onMessage("没有可以打开它的应用，可以改用分享或另存") }
    }

    fun share(files: List<File>) {
        if (files.isEmpty()) return
        runCatching {
            val uris = ArrayList(files.map(::uriOf))
            val types = files.map { mimeOf(it) ?: "*/*" }.distinct()
            val intent = Intent(if (uris.size == 1) Intent.ACTION_SEND else Intent.ACTION_SEND_MULTIPLE).apply {
                type = types.singleOrNull() ?: "*/*"
                if (uris.size == 1) putExtra(Intent.EXTRA_STREAM, uris.first())
                else putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris)
                // The grant flag covers every URI only when all of them are in the clip data.
                clipData = ClipData.newRawUri(null, uris.first()).also { clip ->
                    uris.drop(1).forEach { clip.addItem(ClipData.Item(it)) }
                }
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            context.startActivity(Intent.createChooser(intent, null))
        }.onFailure { onMessage("无法分享文件") }
    }

    fun saveToGallery(files: List<File>) {
        val images = files.filter(ImageFiles::isImage)
        if (images.isEmpty()) return
        val app = context.applicationContext
        thread {
            val ok = images.all { saveImage(app, it) }
            UnbezelState.emitNotice(
                if (ok) "ok" else "error",
                if (ok) "已保存到相册" else "保存失败，请尝试另存到本机",
            )
        }
    }

    private fun saveImage(app: Context, file: File): Boolean = runCatching {
        val values = ContentValues().apply {
            put(MediaStore.Images.Media.DISPLAY_NAME, file.name)
            put(MediaStore.Images.Media.MIME_TYPE, requireNotNull(mimeOf(file)))
            put(MediaStore.Images.Media.RELATIVE_PATH, "Pictures/Unbezel")
            put(MediaStore.Images.Media.IS_PENDING, 1)
        }
        val resolver = app.contentResolver
        val dest = requireNotNull(resolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values))
        try {
            requireNotNull(resolver.openOutputStream(dest)).use { out ->
                file.inputStream().use { it.copyTo(out) }
            }
            val ready = ContentValues().apply { put(MediaStore.Images.Media.IS_PENDING, 0) }
            require(resolver.update(dest, ready, null, null) > 0)
        } catch (e: Exception) {
            resolver.delete(dest, null, null)
            throw e
        }
    }.isSuccess
}
