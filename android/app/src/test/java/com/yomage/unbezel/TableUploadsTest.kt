package com.yomage.unbezel

import android.net.Uri
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34])
class TableUploadsTest {
    private fun accepts(uri: String) = TableUploads.isForeignContent(Uri.parse(uri), "com.yomage.unbezel")

    @Test
    fun sharedUrisCannotReachThisAppsPrivateFiles() {
        assertTrue(accepts("content://media/external/images/1"))
        assertFalse(accepts("file:///data/data/com.yomage.unbezel/files/unbezel-identity.json"))
        assertFalse(accepts("content://com.yomage.unbezel.fileprovider/internal_files/unbezel-identity.json"))
        assertFalse(accepts("content://0@com.yomage.unbezel.fileprovider/internal_files/unbezel-identity.json"))
    }

    @Test
    fun namesInOneCardStayUniqueIgnoringCase() {
        val taken = mutableSetOf<String>()
        val names = listOf("IMG.jpg", "img.JPG", "a/b:c.txt", "..", null).map { TableUploads.uniqueName(it, taken) }
        assertEquals(listOf("IMG.jpg", "img (1).JPG", "a_b_c.txt", "file", "file (1)"), names)
    }
}
