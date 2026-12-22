package com.yomage.unbezel

import android.content.ContentResolver
import android.content.Context
import android.graphics.Bitmap
import android.net.Uri
import android.provider.OpenableColumns
import android.util.Base64
import java.io.File
import java.nio.ByteBuffer
import java.util.UUID
import kotlin.concurrent.thread

/** Copies picked or shared content into private staging and publishes it as one table card. */
object TableUploads {
    private const val THUMB_SIDE = 176

    /**
     * Only accept content another app provides. A `file:` URI or our own FileProvider could point
     * at this app's private files, such as the device identity.
     */
    internal fun isForeignContent(uri: Uri, packageName: String): Boolean =
        uri.scheme == ContentResolver.SCHEME_CONTENT &&
            uri.authority.orEmpty().substringAfterLast('@').let {
                it.isNotEmpty() && it != "$packageName.fileprovider"
            }

    /** Keeps names valid on every platform and unique within one card, ignoring case. */
    internal fun uniqueName(raw: String?, taken: MutableSet<String>): String {
        val clean = raw.orEmpty()
            .replace(Regex("""[\\/:*?"<>|\p{Cntrl}]"""), "_")
            .trim()
            .trimEnd('.')
            .ifEmpty { "file" }
        val stem = clean.substringBeforeLast('.', clean)
        val ext = clean.substringAfterLast('.', "").let { if (it.isEmpty()) "" else ".$it" }
        var name = clean
        var n = 1
        while (!taken.add(name.lowercase())) name = "$stem (${n++})$ext"
        return name
    }

    /** [onFinished] runs on a worker thread once the sources are no longer needed. */
    fun start(context: Context, uris: List<Uri>, circle: String, onFinished: (Boolean) -> Unit = {}) {
        if (uris.isEmpty() || circle.isBlank()) return onFinished(false)
        val app = context.applicationContext
        // Callers may hold short-lived read grants, so copy through their own resolver.
        val resolver = context.contentResolver
        thread(name = "unbezel-table-upload") {
            val requestId = UUID.randomUUID().toString()
            val dir = File(File(app.cacheDir, "UnbezelTable"), requestId)
            val posted = runCatching {
                val taken = mutableSetOf<String>()
                val names = uris.map { uniqueName(displayName(resolver, it), taken) }
                MobileActions.tableUploadStart(circle, requestId, names.first(), names.size)
                check(dir.mkdirs())
                val files = uris.zip(names).map { (uri, name) ->
                    File(dir, name).also { copy ->
                        requireNotNull(resolver.openInputStream(uri)).use { input ->
                            copy.outputStream().use { input.copyTo(it) }
                        }
                    }
                }
                val thumb = files.firstOrNull(ImageFiles::isImage)
                    ?.let { ImageFiles.decode(it, THUMB_SIDE) }
                MobileActions.tablePostFiles(
                    circle = circle,
                    paths = files.map { it.path },
                    requestId = requestId,
                    width = thumb?.width,
                    height = thumb?.height,
                    rgba = thumb?.let(::rgba),
                )
            }.onFailure {
                UnbezelState.appendLog("error", "读取要放入茶几的内容失败: ${it.message}")
                MobileActions.tableUploadFail(requestId, "读取文件失败，请重新选择")
            }.getOrDefault(false)
            if (!posted) dir.deleteRecursively()
            onFinished(posted)
        }
    }

    private fun displayName(resolver: ContentResolver, uri: Uri): String? = runCatching {
        resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { if (it.moveToFirst()) it.getString(0) else null }
    }.getOrNull()

    private fun rgba(bitmap: Bitmap): String {
        val pixels = ByteBuffer.allocate(bitmap.width * bitmap.height * 4)
        val source = if (bitmap.config == Bitmap.Config.ARGB_8888) bitmap
        else bitmap.copy(Bitmap.Config.ARGB_8888, false)
        source.copyPixelsToBuffer(pixels)
        return Base64.encodeToString(pixels.array(), Base64.NO_WRAP)
    }
}
