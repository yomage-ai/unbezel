package com.yomage.unbezel

import android.content.Intent
import android.content.pm.PackageInstaller
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34])
class AppUpdaterInstallTest {
    @Test
    fun installApkViaSessionCreatesAndCommitsSession() {
        val app = RuntimeEnvironment.getApplication()
        val apk = File.createTempFile("unbezel-test-", ".apk", app.cacheDir)
        try {
            val payload = ByteArray(1024) { (it and 0xFF).toByte() }
            apk.writeBytes(payload)

            val sessionId = AppUpdater.installApkViaSession(app, apk)
            val installer = app.packageManager.packageInstaller
            val sessionInfo = installer.getSessionInfo(sessionId)
            assertNotNull("SessionInfo should be registered for committed session", sessionInfo)
            assertEquals(app.packageName, sessionInfo?.appPackageName)
            assertTrue(
                "Committed session should be visible in allSessions",
                installer.allSessions.any { it.sessionId == sessionId },
            )
            assertTrue("Session id should be positive", sessionId > 0)
        } finally {
            apk.delete()
        }
    }

    @Test
    fun installResultReceiverStartsConfirmationActivityOnPendingUserAction() {
        val app = RuntimeEnvironment.getApplication()
        val confirm = Intent("android.content.pm.action.CONFIRM_INSTALL")
        val callback = Intent(AppUpdater.ACTION_INSTALL_RESULT).apply {
            putExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_PENDING_USER_ACTION)
            putExtra(Intent.EXTRA_INTENT, confirm)
        }

        AppInstallResultReceiver().onReceive(app, callback)

        val started = shadowOf(app).nextStartedActivity
        assertNotNull("Confirmation activity should be started", started)
        assertEquals("android.content.pm.action.CONFIRM_INSTALL", started.action)
        assertTrue(
            "Confirmation intent must include FLAG_ACTIVITY_NEW_TASK",
            (started.flags and Intent.FLAG_ACTIVITY_NEW_TASK) != 0,
        )
    }

    @Test
    fun installResultReceiverIgnoresUnrelatedAction() {
        val app = RuntimeEnvironment.getApplication()
        val unrelated = Intent("com.example.UNRELATED").apply {
            putExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_PENDING_USER_ACTION)
            putExtra(Intent.EXTRA_INTENT, Intent("android.content.pm.action.CONFIRM_INSTALL"))
        }

        AppInstallResultReceiver().onReceive(app, unrelated)
        assertNull(shadowOf(app).nextStartedActivity)
    }

    @Test
    fun installResultReceiverFormatsFailuresClearly() {
        assertEquals(
            "安装包签名或版本冲突，请先卸载旧版本后再安装（INSTALL_FAILED_UPDATE_INCOMPATIBLE）",
            AppInstallResultReceiver.formatInstallFailure(
                PackageInstaller.STATUS_FAILURE_CONFLICT,
                "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
            ),
        )
        assertEquals(
            "设备存储空间不足，无法安装更新",
            AppInstallResultReceiver.formatInstallFailure(
                PackageInstaller.STATUS_FAILURE_STORAGE,
                "",
            ),
        )
    }

    @Test
    fun manifestExportsAccessibilityServiceAndKeepsInstallReceiverPrivate() {
        val manifest = locateManifestFile()
        val doc = DocumentBuilderFactory.newInstance().apply { isNamespaceAware = true }
            .newDocumentBuilder()
            .parse(manifest)
        val androidNs = "http://schemas.android.com/apk/res/android"

        val services = doc.getElementsByTagName("service")
        var accExported: String? = null
        var accPerm: String? = null
        for (i in 0 until services.length) {
            val el = services.item(i) as org.w3c.dom.Element
            if (el.getAttributeNS(androidNs, "name") == ".UnbezelAccessibilityService") {
                accExported = el.getAttributeNS(androidNs, "exported")
                accPerm = el.getAttributeNS(androidNs, "permission")
            }
        }
        assertEquals("true", accExported)
        assertEquals("android.permission.BIND_ACCESSIBILITY_SERVICE", accPerm)

        val receivers = doc.getElementsByTagName("receiver")
        var recvExported: String? = null
        for (i in 0 until receivers.length) {
            val el = receivers.item(i) as org.w3c.dom.Element
            if (el.getAttributeNS(androidNs, "name") == ".AppInstallResultReceiver") {
                recvExported = el.getAttributeNS(androidNs, "exported")
            }
        }
        assertEquals("false", recvExported)
    }

    private fun locateManifestFile(): File {
        val candidates = listOf(
            File("src/main/AndroidManifest.xml"),
            File("app/src/main/AndroidManifest.xml"),
            File("android/app/src/main/AndroidManifest.xml"),
        )
        return candidates.firstOrNull { it.isFile }
            ?: error("AndroidManifest.xml not found from ${File(".").absolutePath}")
    }
}
