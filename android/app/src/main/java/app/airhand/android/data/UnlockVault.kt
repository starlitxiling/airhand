package app.airhand.android.data

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.util.Base64
import android.util.Log
import kotlinx.coroutines.CancellationException
import org.json.JSONObject
import java.io.File
import java.nio.ByteBuffer
import java.nio.CharBuffer
import java.security.InvalidKeyException
import java.security.KeyStore
import java.security.MessageDigest
import java.security.UnrecoverableKeyException
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * 手机端加密锁屏凭据库：
 * * 使用 AndroidKeyStore 硬件隔离（TEE）AES-256-GCM 密钥加密每个目标设备的解锁密码/PIN；
 * * 密钥关闭 userAuthenticationRequired / StrongBox 强依赖以兼容国产 ROM（MIUI/HyperOS/ColorOS）与后台协程自动解锁；
 * * 密文经 [JsonFile]（AtomicFile）写入 `filesDir/unlock_vault.json`，设备 6 位控制码作为 GCM AAD 绑定防篡改替换；
 * * 明文仅在内存中以 [CharArray] 瞬时存在，用完立即 `fill('\u0000')` / `fill(0)` 清零，绝不落盘、绝不回显。
 */
class UnlockVault(context: Context) {
    private val file = File(context.filesDir, "unlock_vault.json")
    private val failedLocks = HashSet<Pair<String, String>>()

    @Synchronized
    fun has(code: String): Boolean {
        val clean = cleanCode(code) ?: return false
        return readRoot().has(clean)
    }

    @Synchronized
    fun save(code: String, secret: CharArray): Boolean {
        val clean = cleanCode(code) ?: return false
        if (secret.isEmpty()) return false
        var utf8: ByteArray? = null
        return try {
            val key = getOrCreateKey() ?: return false
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, key)
            cipher.updateAAD(clean.toByteArray(Charsets.UTF_8))
            utf8 = charsToUtf8(secret)
            val ct = cipher.doFinal(utf8)
            val iv = cipher.iv
            val entry = JSONObject()
                .put("iv", Base64.encodeToString(iv, Base64.NO_WRAP))
                .put("ct", Base64.encodeToString(ct, Base64.NO_WRAP))
            val root = readRoot()
            root.put(clean, entry)
            JsonFile.write(file, root.toString())
            clearLatchLocked(clean)
            true
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            handleKeystoreError("save", clean, e)
            false
        } finally {
            utf8?.fill(0)
        }
    }

    /**
     * 解密并借出 [CharArray] 给调用方 [block]，返回后立即将明文字符与字节缓冲清零。
     * 未配置或解密失败时返回 null（不调用 [block]）。
     */
    fun <T> withSecret(code: String, block: (secret: CharArray, secretHashHex: String) -> T): T? {
        val decrypted = decrypt(code) ?: return null
        val (chars, hashHex) = decrypted
        return try {
            block(chars, hashHex)
        } finally {
            chars.fill('\u0000')
        }
    }

    @Synchronized
    private fun decrypt(code: String): Pair<CharArray, String>? {
        val clean = cleanCode(code) ?: return null
        val root = readRoot()
        val entry = root.optJSONObject(clean) ?: return null
        val ivB64 = entry.optString("iv")
        val ctB64 = entry.optString("ct")
        if (ivB64.isBlank() || ctB64.isBlank()) return null

        var plainBytes: ByteArray? = null
        return try {
            val key = getOrCreateKey() ?: return null
            val iv = Base64.decode(ivB64, Base64.NO_WRAP)
            val ct = Base64.decode(ctB64, Base64.NO_WRAP)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, iv))
            cipher.updateAAD(clean.toByteArray(Charsets.UTF_8))
            plainBytes = cipher.doFinal(ct)
            val hashHex = sha256Hex(plainBytes)
            val chars = utf8ToChars(plainBytes)
            chars to hashHex
        } catch (e: CancellationException) {
            throw e
        } catch (e: AEADBadTagException) {
            Log.w(TAG, "unlock credential for $clean failed AEAD verification; removing corrupted entry")
            removeEntryLocked(clean)
            null
        } catch (e: Exception) {
            handleKeystoreError("decrypt", clean, e)
            null
        } finally {
            plainBytes?.fill(0)
        }
    }

    @Synchronized
    fun delete(code: String): Boolean {
        val clean = cleanCode(code) ?: return false
        clearLatchLocked(clean)
        return removeEntryLocked(clean)
    }

    @Synchronized
    fun isLatched(code: String, secretHashHex: String): Boolean {
        val clean = cleanCode(code) ?: return false
        return failedLocks.contains(clean to secretHashHex)
    }

    @Synchronized
    fun hasAnyLatch(code: String): Boolean {
        val clean = cleanCode(code) ?: return false
        return failedLocks.any { it.first == clean }
    }

    @Synchronized
    fun latchFailure(code: String, secretHashHex: String) {
        val clean = cleanCode(code) ?: return
        failedLocks.add(clean to secretHashHex)
    }

    @Synchronized
    fun clearLatch(code: String) {
        val clean = cleanCode(code) ?: return
        clearLatchLocked(clean)
    }

    private fun clearLatchLocked(clean: String) {
        failedLocks.removeAll { it.first == clean }
    }

    private fun removeEntryLocked(clean: String): Boolean {
        val root = readRoot()
        if (!root.has(clean)) return false
        root.remove(clean)
        JsonFile.write(file, root.toString())
        return true
    }

    private fun readRoot(): JSONObject =
        JsonFile.read(file)?.let { runCatching { JSONObject(it) }.getOrNull() } ?: JSONObject()

    private fun getOrCreateKey(): SecretKey? {
        val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        val existing = ks.getKey(KEY_ALIAS, null) as? SecretKey
        if (existing != null) return existing
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE_PROVIDER)
        val spec = KeyGenParameterSpec.Builder(
            KEY_ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setRandomizedEncryptionRequired(true)
            .setUserAuthenticationRequired(false)
            .build()
        gen.init(spec)
        return gen.generateKey()
    }

    private fun handleKeystoreError(op: String, clean: String, e: Exception) {
        Log.w(TAG, "UnlockVault.$op($clean) failed: ${e.javaClass.simpleName}: ${e.message}")
        if (e is KeyPermanentlyInvalidatedException || e is UnrecoverableKeyException || e is InvalidKeyException) {
            runCatching {
                val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
                if (ks.containsAlias(KEY_ALIAS)) ks.deleteEntry(KEY_ALIAS)
            }
            runCatching { file.delete() }
            failedLocks.clear()
        }
    }

    companion object {
        private const val TAG = "airhand"
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val KEY_ALIAS = "airhand.unlock.v1"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val GCM_TAG_BITS = 128

        internal fun cleanCode(code: String): String? =
            code.filter(Char::isDigit).takeIf { it.isNotEmpty() }

        internal fun charsToUtf8(chars: CharArray): ByteArray {
            val bb = Charsets.UTF_8.encode(CharBuffer.wrap(chars))
            val out = ByteArray(bb.remaining())
            bb.get(out)
            if (bb.hasArray()) bb.array().fill(0)
            return out
        }

        internal fun utf8ToChars(bytes: ByteArray): CharArray {
            val cb = Charsets.UTF_8.decode(ByteBuffer.wrap(bytes))
            val out = CharArray(cb.remaining())
            cb.get(out)
            if (cb.hasArray()) cb.array().fill('\u0000')
            return out
        }

        internal fun sha256Hex(bytes: ByteArray): String =
            MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }
    }
}
