package com.yomage.unbezel

import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import java.math.BigInteger
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.security.KeyPairGenerator
import java.security.interfaces.RSAPublicKey

@RunWith(RobolectricTestRunner::class)
class AndroidRemoteControlModeTest {

    @Test
    fun selectorMatchesExactSuffixAndTextFilters() {
        val idSel = AndroidUiAutomation.NodeSelector(
            viewId = "login_btn",
            text = null,
            contentDesc = null,
            index = 0,
        )
        assertTrue(
            AndroidUiAutomation.matchesSelector(
                viewId = "com.example.app:id/login_btn",
                text = "Sign in",
                contentDesc = null,
                selector = idSel,
            )
        )
        assertFalse(
            AndroidUiAutomation.matchesSelector(
                viewId = "com.example.app:id/other_btn",
                text = "Sign in",
                contentDesc = null,
                selector = idSel,
            )
        )

        val combined = AndroidUiAutomation.NodeSelector(
            viewId = "submit",
            text = "确认",
            contentDesc = "提交表单",
            index = 0,
        )
        assertTrue(
            AndroidUiAutomation.matchesSelector(
                viewId = "com.demo:id/submit",
                text = "立即确认",
                contentDesc = "点击提交表单",
                selector = combined,
            )
        )
        assertFalse(
            AndroidUiAutomation.matchesSelector(
                viewId = "com.demo:id/submit",
                text = "取消",
                contentDesc = "点击提交表单",
                selector = combined,
            )
        )

        val empty = AndroidUiAutomation.NodeSelector(null, null, null, 0)
        assertFalse(AndroidUiAutomation.matchesSelector("id", "text", "desc", empty))
    }

    @Test
    fun uiautomatorXmlParsesIntoRustCompatibleTreeJson() {
        val xml = """
            <?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
            <hierarchy rotation="0">
              <node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.example.shop" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1080,2400]">
                <node index="0" text="结算" resource-id="com.example.shop:id/checkout" class="android.widget.Button" package="com.example.shop" content-desc="去结算" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[120,2100][960,2240]" />
              </node>
            </hierarchy>
        """.trimIndent()

        val raw = AndroidUiAutomation.parseUiautomatorXmlToTreeJson(
            xml = xml,
            displayWidth = 1080,
            displayHeight = 2400,
            maxDepth = 8,
        )
        val json = JSONObject(raw)
        assertTrue(json.getBoolean("ok"))
        assertEquals("com.example.shop", json.getString("foreground_package"))
        assertEquals(1080, json.getInt("display_width"))
        assertEquals(2400, json.getInt("display_height"))

        val roots = json.getJSONArray("nodes")
        assertEquals(1, roots.length())
        val root = roots.getJSONObject(0)
        val children = root.getJSONArray("children")
        assertEquals(1, children.length())
        val btn = children.getJSONObject(0)
        assertEquals("com.example.shop:id/checkout", btn.getString("view_id"))
        assertEquals("结算", btn.getString("text"))
        assertEquals("去结算", btn.getString("content_desc"))
        assertTrue(btn.getBoolean("clickable"))
        val bounds = btn.getJSONArray("bounds")
        assertEquals(120, bounds.getInt(0))
        assertEquals(2100, bounds.getInt(1))
        assertEquals(960, bounds.getInt(2))
        assertEquals(2240, bounds.getInt(3))
    }

    @Test
    fun parseBoundsHandlesValidAndMalformedInput() {
        assertArrayEquals(
            intArrayOf(10, 20, 300, 400),
            AndroidUiAutomation.parseBoundsString("[10,20][300,400]"),
        )
        assertArrayEquals(
            intArrayOf(0, 0, 0, 0),
            AndroidUiAutomation.parseBoundsString("invalid"),
        )
    }

    @Test
    fun enhancedShellKeyMappingQuotingAndLaunchCommandAreSafe() {
        assertEquals(4, EnhancedShellManager.keyNameToAndroidKeyCode("Escape"))
        assertEquals(3, EnhancedShellManager.keyNameToAndroidKeyCode("Home"))
        assertEquals(66, EnhancedShellManager.keyNameToAndroidKeyCode("Enter"))
        assertEquals(61, EnhancedShellManager.keyNameToAndroidKeyCode("Tab"))
        assertEquals(19, EnhancedShellManager.keyNameToAndroidKeyCode("ArrowUp"))
        assertEquals(29, EnhancedShellManager.keyNameToAndroidKeyCode("KeyA"))
        assertEquals(7, EnhancedShellManager.keyNameToAndroidKeyCode("Digit0"))
        assertEquals(59, EnhancedShellManager.keyNameToAndroidKeyCode("ShiftLeft"))
        assertEquals(113, EnhancedShellManager.keyNameToAndroidKeyCode("ControlLeft"))
        assertEquals(57, EnhancedShellManager.keyNameToAndroidKeyCode("AltLeft"))
        assertEquals(117, EnhancedShellManager.keyNameToAndroidKeyCode("MetaLeft"))
        assertEquals(69, EnhancedShellManager.keyNameToAndroidKeyCode("Minus"))
        assertEquals(56, EnhancedShellManager.keyNameToAndroidKeyCode("Period"))
        assertEquals(76, EnhancedShellManager.keyNameToAndroidKeyCode("Slash"))
        assertEquals(92, EnhancedShellManager.keyNameToAndroidKeyCode("PageUp"))
        assertNull(EnhancedShellManager.keyNameToAndroidKeyCode("UnknownKey"))

        assertEquals("'hello world'", EnhancedShellManager.shellQuote("hello world"))
        assertEquals("'a'\"'\"'b; rm -rf /'", EnhancedShellManager.shellQuote("a'b; rm -rf /"))

        val launch = EnhancedShellManager.buildDaemonLaunchCommand(
            apkPath = "/data/app/unbezel/base.apk",
            endpoint = "tcp://127.0.0.1:41234",
            token = "0123456789abcdef0123456789abcdef",
        )
        assertTrue(launch.contains("CLASSPATH='/data/app/unbezel/base.apk'"))
        assertTrue(launch.contains("com.yomage.unbezel.UnbezelShellDaemon"))
        assertTrue(launch.contains("--port 41234"))
        assertTrue(launch.contains("--token '0123456789abcdef0123456789abcdef'"))
        assertEquals(41234, EnhancedShellManager.parseLoopbackTcpPort("tcp://127.0.0.1:41234"))
        assertEquals(41234, EnhancedShellManager.parseLoopbackTcpPort("127.0.0.1:41234"))
        assertNull(EnhancedShellManager.parseLoopbackTcpPort("unbezel_shell_deadbeef"))
    }

    @Test
    fun enhancedShellStatusReflectsDefaultVsEnhancedModeReadiness() {
        val disabled = EnhancedShellStatus(
            enabledByUser = false,
            stage = EnhancedShellStage.READY,
            uid = 2000,
        )
        assertFalse(disabled.isReady)

        val needPair = EnhancedShellStatus(
            enabledByUser = true,
            paired = false,
            stage = EnhancedShellStage.NEEDS_PAIRING,
            pairingPort = 37891,
        )
        assertFalse(needPair.isReady)
        assertTrue(needPair.summaryText.contains("37891"))

        val waiting = EnhancedShellStatus(
            enabledByUser = true,
            paired = true,
            stage = EnhancedShellStage.WAITING_WIRELESS_DEBUG,
            connectPort = 41234,
        )
        assertFalse(waiting.isReady)
        assertTrue(waiting.summaryText.contains("41234"))

        val shellReady = EnhancedShellStatus(
            enabledByUser = true,
            paired = true,
            stage = EnhancedShellStage.READY,
            uid = 2000,
        )
        assertTrue(shellReady.isReady)
        assertEquals("shell (UID 2000)", shellReady.accountLabel)

        val rootReady = EnhancedShellStatus(
            enabledByUser = true,
            paired = true,
            stage = EnhancedShellStage.READY,
            uid = 0,
        )
        assertTrue(rootReady.isReady)
        assertEquals("root (UID 0)", rootReady.accountLabel)
    }

    @Test
    fun adbRsaPublicKeyEncodingMatchesAosp524ByteFormat() {
        val kpg = KeyPairGenerator.getInstance("RSA")
        kpg.initialize(2048)
        val pub = kpg.generateKeyPair().public as RSAPublicKey

        val raw = AdbKeyStore.encodeAdbRsaPublicKeyBytes(pub.modulus, pub.publicExponent)
        assertEquals(524, raw.size)

        val bb = ByteBuffer.wrap(raw).order(ByteOrder.LITTLE_ENDIAN)
        assertEquals(64, bb.int) // RSANUMWORDS for 2048-bit key
        val n0InvUnsigned = Integer.toUnsignedLong(bb.int)
        val n0Unsigned = pub.modulus.and(BigInteger.ONE.shiftLeft(32).subtract(BigInteger.ONE)).toLong()
        val product = (BigInteger.valueOf(n0Unsigned) * BigInteger.valueOf(n0InvUnsigned) + BigInteger.ONE)
            .and(BigInteger.ONE.shiftLeft(32).subtract(BigInteger.ONE))
        assertEquals(BigInteger.ZERO, product)

        bb.position(520)
        assertEquals(pub.publicExponent.toInt(), bb.int)

        val formatted = AdbKeyStore.encodeAdbRsaPublicKey(pub.modulus, pub.publicExponent, "unbezel@android")
        assertTrue(formatted.endsWith(" unbezel@android"))
    }

    @Test
    fun daemonDisplayMirrorComputes16AlignedDimensions() {
        val portrait = DaemonDisplayMirror.computeEncodedDimensions(1080, 2400, 1920, 1080)
        assertEquals(864 to 1920, portrait)
        assertEquals(0, portrait.first % 16)
        assertEquals(0, portrait.second % 16)

        val landscape = DaemonDisplayMirror.computeEncodedDimensions(2400, 1080, 1920, 1080)
        assertEquals(1920 to 864, landscape)
        assertEquals(0, landscape.first % 16)
        assertEquals(0, landscape.second % 16)

        val compact = DaemonDisplayMirror.computeEncodedDimensions(720, 1600, 1920, 1080)
        assertEquals(720 to 1600, compact)
        assertEquals(0, compact.first % 16)
        assertEquals(0, compact.second % 16)

        val lightPreset = DaemonDisplayMirror.computeEncodedDimensions(1080, 2400, 1600, 900)
        assertEquals(720 to 1600, lightPreset)
        assertEquals(0, lightPreset.first % 16)
        assertEquals(0, lightPreset.second % 16)
    }

    @Test
    fun daemonVideoStreamerFrameHeaderMatchesRustWireLayout() {
        val header = DaemonVideoStreamer.encodeFrameHeader(
            payloadLen = 4096,
            flags = DaemonVideoStreamer.FLAG_KEYFRAME,
            width = 864,
            height = 1920,
            ptsUs = 0x0102030405060708L,
        )
        assertEquals(24, header.size)
        val bb = ByteBuffer.wrap(header).order(ByteOrder.LITTLE_ENDIAN)
        assertEquals(4096, bb.int)
        assertEquals(DaemonVideoStreamer.FLAG_KEYFRAME, bb.int)
        assertEquals(864, bb.int)
        assertEquals(1920, bb.int)
        assertEquals(0x0102030405060708L, bb.long)
    }

    @Test
    fun daemonVideoStreamerPrependsCodecConfigOnlyWhenMissing() {
        val config = byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0x10)
        val idr = byteArrayOf(0, 0, 0, 1, 0x65, 0x11, 0x22)
        val prefixed = DaemonVideoStreamer.prependConfigIfNeeded(config, idr)
        assertEquals(config.size + idr.size, prefixed.size)
        assertArrayEquals(config + idr, prefixed)

        // Calling again must not duplicate SPS/PPS prefix.
        val deduped = DaemonVideoStreamer.prependConfigIfNeeded(config, prefixed)
        assertArrayEquals(prefixed, deduped)

        // Null or empty config passes through untouched.
        assertArrayEquals(idr, DaemonVideoStreamer.prependConfigIfNeeded(null, idr))
    }

    @Test
    fun pairingNotificationReplyParsesCodeOnlyAndPortPlusCodeFormats() {
        assertEquals(37891 to "123456", AdbPairingNotificationReceiver.parsePairingReplyInput("123456", 37891))
        assertNull(AdbPairingNotificationReceiver.parsePairingReplyInput("123456", null))
        assertEquals(37891 to "654321", AdbPairingNotificationReceiver.parsePairingReplyInput("37891 654321", null))
        assertEquals(37891 to "654321", AdbPairingNotificationReceiver.parsePairingReplyInput("37891:654321", null))
        assertEquals(37891 to "654321", AdbPairingNotificationReceiver.parsePairingReplyInput("192.168.2.162:37891 654321", null))
        assertEquals(41234 to "987654", AdbPairingNotificationReceiver.parsePairingReplyInput("41234 987654", 37891))
    }

    @Test
    fun localAdbDiscoveryMatchesIpv4AndIpv6AndPrefersIpv4() {
        val localIps = setOf("127.0.0.1", "::1", "192.168.2.162", "fe80::1234")
        assertEquals(
            "192.168.2.162",
            LocalAdbDiscovery.pickLocalHost(listOf("fe80::1234%wlan0", "192.168.2.162"), localIps),
        )
        assertEquals(
            "fe80::1234",
            LocalAdbDiscovery.pickLocalHost(listOf("fe80::1234%wlan0"), localIps),
        )
        assertNull(LocalAdbDiscovery.pickLocalHost(listOf("192.168.2.99"), localIps))
    }

    @Test
    fun enhancedShellCandidateHostsAndConnectionRefusedErrorAreActionable() {
        val hosts = EnhancedShellManager.buildCandidateHosts("192.168.2.162", "192.168.2.162")
        assertEquals(listOf("192.168.2.162", "127.0.0.1", "::1"), hosts)

        val formatted = EnhancedShellManager.formatWirelessPairError(
            37891,
            "连接无线调试配对端口 127.0.0.1:37891 失败: Connection refused (os error 111)",
        )
        assertTrue(formatted.contains("37891"))
        assertTrue(formatted.contains("通知栏"))

        val withErr = EnhancedShellStatus(
            enabledByUser = true,
            paired = false,
            stage = EnhancedShellStage.NEEDS_PAIRING,
            error = formatted,
        )
        assertEquals(formatted, withErr.summaryText)
    }

    @Test
    fun daemonUpgradeDetectionAndEncoderLatencyFallbackProfilesAreWellOrdered() {
        val oldDaemon = EnhancedShellManager.DaemonPingInfo(uid = 2000, versionCode = 225, daemonProtocol = 0)
        val currentDaemon = EnhancedShellManager.DaemonPingInfo(uid = 2000, versionCode = 230, daemonProtocol = 2)
        val missingVer = EnhancedShellManager.DaemonPingInfo(uid = 2000, versionCode = 0, daemonProtocol = 0)
        assertTrue(EnhancedShellManager.needsDaemonUpgrade(oldDaemon, currentVersionCode = 230))
        assertTrue(EnhancedShellManager.needsDaemonUpgrade(missingVer, currentVersionCode = 230))
        assertFalse(EnhancedShellManager.needsDaemonUpgrade(currentDaemon, currentVersionCode = 230))

        // Verify progressive fallback separates KEY_LATENCY=0 from KEY_LOW_LATENCY=1 + KEY_MAX_B_FRAMES=0.
        val profiles = DaemonVideoStreamer.ENCODER_LATENCY_PROFILES
        assertEquals(4, profiles.size)
        assertTrue(profiles[0].lowLatency && profiles[0].setLatencyZero && profiles[0].setMaxBFramesZero)
        assertTrue(profiles[1].lowLatency && !profiles[1].setLatencyZero && profiles[1].setMaxBFramesZero)
        assertTrue(!profiles[2].lowLatency && profiles[2].setPriorityZero && profiles[2].setMaxBFramesZero)
        assertTrue(!profiles[3].lowLatency && !profiles[3].setPriorityZero && !profiles[3].setMaxBFramesZero)
    }
}
