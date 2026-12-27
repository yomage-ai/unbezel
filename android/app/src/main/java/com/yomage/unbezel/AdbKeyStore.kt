package com.yomage.unbezel

import android.content.Context
import android.util.Base64
import java.io.File
import java.math.BigInteger
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.interfaces.RSAPrivateCrtKey
import java.security.spec.PKCS8EncodedKeySpec

/**
 * Generates and persists Unbezel's RSA-2048 identity for self-contained Android 11+ Wireless
 * Debugging pairing and mTLS connection (zero external Shizuku dependency).
 */
object AdbKeyStore {
    private const val RSA_BITS = 2048
    private const val MODULUS_BYTES = RSA_BITS / 8
    private const val MODULUS_WORDS = MODULUS_BYTES / 4
    private const val KEY_FILE = "unbezel-adb-key.pk8"
    private const val CERT_FILE = "unbezel-adb-cert.der"
    private const val PUB_FILE = "unbezel-adb-key.pub"

    data class KeyMaterial(
        val pkcs8Der: ByteArray,
        val certDer: ByteArray,
        val adbPubKey: String,
    )

    @Synchronized
    fun loadOrCreate(context: Context): KeyMaterial {
        val dir = File(context.filesDir, "adb_identity").apply { mkdirs() }
        val keyFile = File(dir, KEY_FILE)
        val certFile = File(dir, CERT_FILE)
        val pubFile = File(dir, PUB_FILE)

        if (keyFile.isFile && certFile.isFile && pubFile.isFile) {
            val key = keyFile.readBytes()
            val cert = certFile.readBytes()
            val pub = pubFile.readText(Charsets.UTF_8).trim()
            if (key.isNotEmpty() && cert.isNotEmpty() && pub.isNotEmpty()) {
                return KeyMaterial(key, cert, pub)
            }
        }

        val kpg = KeyPairGenerator.getInstance("RSA")
        kpg.initialize(RSA_BITS)
        val kp = kpg.generateKeyPair()
        val pkcs8 = kp.private.encoded
        val rsaKey = kp.private as? RSAPrivateCrtKey
            ?: (KeyFactory.getInstance("RSA").generatePrivate(PKCS8EncodedKeySpec(pkcs8)) as RSAPrivateCrtKey)

        val adbPubKey = encodeAdbRsaPublicKey(
            modulus = rsaKey.modulus,
            publicExponent = rsaKey.publicExponent,
            comment = "unbezel@android",
        )
        val certDer = UnbezelNative.nativeAdbGenerateCert(pkcs8)
            ?: throw IllegalStateException("生成本地无线调试 X.509 证书失败")

        keyFile.writeBytes(pkcs8)
        certFile.writeBytes(certDer)
        pubFile.writeText(adbPubKey, Charsets.UTF_8)
        return KeyMaterial(pkcs8, certDer, adbPubKey)
    }

    /**
     * Encodes an RSA-2048 public key into AOSP's 524-byte `RSAPublicKey` binary layout
     * (`libcrypto_utils/android_pubkey.cpp`), Base64-encoded with trailing comment.
     */
    internal fun encodeAdbRsaPublicKey(
        modulus: BigInteger,
        publicExponent: BigInteger,
        comment: String = "unbezel@android",
    ): String {
        val raw = encodeAdbRsaPublicKeyBytes(modulus, publicExponent)
        val b64 = Base64.encodeToString(raw, Base64.NO_WRAP)
        return "$b64 $comment"
    }

    internal fun encodeAdbRsaPublicKeyBytes(
        modulus: BigInteger,
        publicExponent: BigInteger,
    ): ByteArray {
        val r32 = BigInteger.ONE.shiftLeft(32)
        val n0 = modulus.and(r32.subtract(BigInteger.ONE))
        val n0Inv = r32.subtract(n0.modInverse(r32)).and(r32.subtract(BigInteger.ONE))
        val rr = BigInteger.valueOf(2L).modPow(BigInteger.valueOf(RSA_BITS.toLong() * 2L), modulus)

        val buf = ByteBuffer.allocate(4 + 4 + MODULUS_BYTES + MODULUS_BYTES + 4)
            .order(ByteOrder.LITTLE_ENDIAN)
        buf.putInt(MODULUS_WORDS)
        buf.putInt(n0Inv.toInt())
        buf.put(toUnsignedLittleEndian(modulus, MODULUS_BYTES))
        buf.put(toUnsignedLittleEndian(rr, MODULUS_BYTES))
        buf.putInt(publicExponent.toInt())
        return buf.array()
    }

    private fun toUnsignedLittleEndian(value: BigInteger, size: Int): ByteArray {
        val be = value.toByteArray()
        val out = ByteArray(size)
        // Strip optional leading sign byte (0x00) if present.
        val start = if (be.size > size) be.size - size else 0
        val len = (be.size - start).coerceAtMost(size)
        for (i in 0 until len) {
            out[i] = be[be.size - 1 - i]
        }
        return out
    }
}
