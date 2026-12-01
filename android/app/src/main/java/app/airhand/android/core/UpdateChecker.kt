package app.airhand.android.core

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.SocketTimeoutException
import java.net.URI
import java.nio.charset.StandardCharsets
import java.util.Locale

data class ParsedRelease(
    val tagName: String,
    val htmlUrl: String,
    val apkUrl: String?,
)

sealed class UpdateResult {
    data class Available(
        val current: String,
        val latest: String,
        val releaseUrl: String,
        val apkUrl: String?,
    ) : UpdateResult()

    data class UpToDate(
        val current: String,
        val releaseUrl: String,
    ) : UpdateResult()

    data class Failed(
        val detail: String,
        val releaseUrl: String,
    ) : UpdateResult()
}

/**
 * 通过 GitHub Releases API 检查最新版本，并提取适合当前设备的 APK 下载链接。
 *
 * 版本比较语义与桌面端 `client/src-tauri/src/updater.rs` 保持一致：
 * 支持 `v`/`V` 前缀、`major.minor(.patch)`、标准预发布后缀（`-alpha`/`-beta`/`-rc` 等）
 * 以及仓库自定义修订后缀（如 `-custom.1`）。
 */
object UpdateChecker {
    const val RELEASES_API_URL = "https://api.github.com/repos/starlitxiling/airhand/releases/latest"
    const val RELEASES_PAGE_URL = "https://github.com/starlitxiling/airhand/releases/latest"

    private const val CONNECT_TIMEOUT_MS = 8_000
    private const val READ_TIMEOUT_MS = 10_000
    private const val MAX_RESPONSE_BYTES = 512 * 1024
    private const val MAX_ERROR_BYTES = 8 * 1024

    private val PRERELEASE_EXACT = setOf(
        "alpha",
        "a",
        "beta",
        "b",
        "rc",
        "pre",
        "preview",
        "dev",
        "nightly",
        "canary",
        "snapshot",
    )

    private val PRERELEASE_PREFIXES = listOf("alpha", "beta", "rc", "pre")

    private sealed class Ident : Comparable<Ident> {
        data class Num(val value: Long) : Ident()
        data class Text(val value: String) : Ident()

        override fun compareTo(other: Ident): Int = when (this) {
            is Num -> when (other) {
                is Num -> value.compareTo(other.value)
                is Text -> -1
            }
            is Text -> when (other) {
                is Num -> 1
                is Text -> value.compareTo(other.value)
            }
        }
    }

    private sealed class VersionSuffix(val rank: Int) : Comparable<VersionSuffix> {
        data class PreRelease(val idents: List<Ident>) : VersionSuffix(0)
        data object Release : VersionSuffix(1)
        data class PostRelease(val idents: List<Ident>) : VersionSuffix(2)

        override fun compareTo(other: VersionSuffix): Int {
            val rankCmp = rank.compareTo(other.rank)
            if (rankCmp != 0) return rankCmp
            return when {
                this is PreRelease && other is PreRelease -> compareIdentLists(idents, other.idents)
                this is PostRelease && other is PostRelease -> compareIdentLists(idents, other.idents)
                else -> 0
            }
        }
    }

    private data class ParsedVersion(
        val major: Long,
        val minor: Long,
        val patch: Long,
        val suffix: VersionSuffix,
    ) : Comparable<ParsedVersion> {
        override fun compareTo(other: ParsedVersion): Int {
            var c = major.compareTo(other.major)
            if (c != 0) return c
            c = minor.compareTo(other.minor)
            if (c != 0) return c
            c = patch.compareTo(other.patch)
            if (c != 0) return c
            return suffix.compareTo(other.suffix)
        }
    }

    /** 仅当 [latest] 严格高于 [current] 时返回 `true`；任一版本号无效时返回 `false`。 */
    fun isNewer(current: String, latest: String): Boolean {
        val cur = parseVersion(current) ?: return false
        val lat = parseVersion(latest) ?: return false
        return lat > cur
    }

    /**
     * 解析 GitHub `/releases/latest` 响应 JSON。
     *
     * * `tag_name` 缺失或空白时返回 `null`；
     * * `html_url` 为空或不是安全 HTTPS URL 时回退到 [RELEASES_PAGE_URL]；
     * * `apkUrl` 优先匹配首个包含 `arm64-v8a` 的 `.apk` 资产，否则回退到首个 `.apk` 资产（要求 `https://`）。
     */
    fun parseRelease(json: String): ParsedRelease? {
        val obj = try {
            JSONObject(json)
        } catch (_: Exception) {
            return null
        }

        val tagName = obj.stringOrNull("tag_name")?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        val rawHtmlUrl = obj.stringOrNull("html_url")?.trim().orEmpty()
        val htmlUrl = if (isSafeHttpsUrl(rawHtmlUrl)) rawHtmlUrl else RELEASES_PAGE_URL

        var arm64ApkUrl: String? = null
        var fallbackApkUrl: String? = null
        val assets = obj.optJSONArray("assets")
        if (assets != null) {
            for (i in 0 until assets.length()) {
                val asset = assets.optJSONObject(i) ?: continue
                val name = asset.stringOrNull("name")?.trim().orEmpty()
                val downloadUrl = asset.stringOrNull("browser_download_url")?.trim().orEmpty()
                if (!isSafeHttpsUrl(downloadUrl)) continue
                val urlPath = downloadUrl.substringBefore('?').substringBefore('#')
                val isApk = name.endsWith(".apk", ignoreCase = true) ||
                    urlPath.endsWith(".apk", ignoreCase = true)
                if (!isApk) continue

                if (fallbackApkUrl == null) {
                    fallbackApkUrl = downloadUrl
                }
                if (arm64ApkUrl == null &&
                    (name.contains("arm64-v8a", ignoreCase = true) ||
                        urlPath.contains("arm64-v8a", ignoreCase = true))
                ) {
                    arm64ApkUrl = downloadUrl
                }
            }
        }

        return ParsedRelease(
            tagName = tagName,
            htmlUrl = htmlUrl,
            apkUrl = arm64ApkUrl ?: fallbackApkUrl,
        )
    }

    /** 将解析后的远端发布信息与当前版本比对为 [UpdateResult]。 */
    fun evaluate(currentVersion: String, release: ParsedRelease): UpdateResult =
        if (isNewer(currentVersion, release.tagName)) {
            UpdateResult.Available(
                current = currentVersion,
                latest = release.tagName,
                releaseUrl = release.htmlUrl,
                apkUrl = release.apkUrl,
            )
        } else {
            UpdateResult.UpToDate(
                current = currentVersion,
                releaseUrl = release.htmlUrl,
            )
        }

    /** 在 [Dispatchers.IO] 上查询 GitHub Releases 最新版本。 */
    suspend fun checkLatest(currentVersion: String): UpdateResult = withContext(Dispatchers.IO) {
        var conn: HttpURLConnection? = null
        try {
            conn = (URI(RELEASES_API_URL).toURL().openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                instanceFollowRedirects = true
                connectTimeout = CONNECT_TIMEOUT_MS
                readTimeout = READ_TIMEOUT_MS
                setRequestProperty("Accept", "application/vnd.github+json")
                setRequestProperty("User-Agent", "Airhand-Android/$currentVersion")
            }

            val statusCode = conn.responseCode
            if (statusCode != HttpURLConnection.HTTP_OK) {
                val errBody = conn.errorStream?.use { readUtf8Bounded(it, MAX_ERROR_BYTES) }.orEmpty()
                val apiMessage = extractGitHubErrorMessage(errBody)
                val statusMsg = apiMessage
                    ?: conn.responseMessage?.trim()?.takeIf { it.isNotEmpty() }
                val detail = if (statusMsg != null) "HTTP $statusCode ($statusMsg)" else "HTTP $statusCode"
                return@withContext UpdateResult.Failed(detail, RELEASES_PAGE_URL)
            }

            val body = conn.inputStream.use { readUtf8Bounded(it, MAX_RESPONSE_BYTES) }
            val parsed = parseRelease(body)
                ?: return@withContext UpdateResult.Failed("Invalid release response", RELEASES_PAGE_URL)
            evaluate(currentVersion, parsed)
        } catch (e: CancellationException) {
            throw e
        } catch (e: SocketTimeoutException) {
            UpdateResult.Failed(
                e.message?.takeIf { it.isNotBlank() } ?: "Request timed out",
                RELEASES_PAGE_URL,
            )
        } catch (e: IOException) {
            UpdateResult.Failed(
                e.message?.takeIf { it.isNotBlank() } ?: e.javaClass.simpleName,
                RELEASES_PAGE_URL,
            )
        } catch (e: Exception) {
            UpdateResult.Failed(
                e.message?.takeIf { it.isNotBlank() } ?: e.javaClass.simpleName,
                RELEASES_PAGE_URL,
            )
        } finally {
            conn?.disconnect()
        }
    }

    private fun parseVersion(raw: String): ParsedVersion? {
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) return null
        val stripped = when {
            trimmed.startsWith('v') || trimmed.startsWith('V') -> trimmed.substring(1)
            else -> trimmed
        }
        val withoutBuild = stripped.substringBefore('+')
        val dashIdx = withoutBuild.indexOf('-')
        val core = if (dashIdx >= 0) withoutBuild.substring(0, dashIdx) else withoutBuild
        val suffixRaw = if (dashIdx >= 0) withoutBuild.substring(dashIdx + 1) else null

        val coreParts = core.split('.')
        if (coreParts.size !in 2..3) return null
        val major = parseNonNegativeLong(coreParts[0]) ?: return null
        val minor = parseNonNegativeLong(coreParts[1]) ?: return null
        val patch = if (coreParts.size == 3) {
            parseNonNegativeLong(coreParts[2]) ?: return null
        } else {
            0L
        }

        val suffix = if (suffixRaw == null) {
            VersionSuffix.Release
        } else {
            if (suffixRaw.isEmpty()) return null
            val parts = suffixRaw.split('.')
            val idents = ArrayList<Ident>(parts.size)
            for (part in parts) {
                if (part.isEmpty()) return null
                if (part.isAsciiDigits()) {
                    val num = part.toLongOrNull() ?: return null
                    idents.add(Ident.Num(num))
                } else {
                    idents.add(Ident.Text(part.lowercase(Locale.ROOT)))
                }
            }
            if (isPrereleaseIdent(idents[0])) {
                VersionSuffix.PreRelease(idents)
            } else {
                VersionSuffix.PostRelease(idents)
            }
        }

        return ParsedVersion(major, minor, patch, suffix)
    }

    private fun isPrereleaseIdent(ident: Ident): Boolean {
        val s = (ident as? Ident.Text)?.value ?: return false
        if (s in PRERELEASE_EXACT) return true
        return PRERELEASE_PREFIXES.any { prefix ->
            s.startsWith(prefix) && s.length > prefix.length && s.substring(prefix.length).isAsciiDigits()
        }
    }

    private fun compareIdentLists(a: List<Ident>, b: List<Ident>): Int {
        val minSize = minOf(a.size, b.size)
        for (i in 0 until minSize) {
            val c = a[i].compareTo(b[i])
            if (c != 0) return c
        }
        return a.size.compareTo(b.size)
    }

    private fun String.isAsciiDigits(): Boolean = isNotEmpty() && all { it in '0'..'9' }

    private fun parseNonNegativeLong(s: String): Long? =
        if (s.isAsciiDigits()) s.toLongOrNull() else null

    private fun isSafeHttpsUrl(url: String): Boolean =
        url.startsWith("https://") &&
            url.length > "https://".length &&
            url.none { it <= ' ' || it.code == 0x7F }

    private fun JSONObject.stringOrNull(key: String): String? {
        if (isNull(key)) return null
        return opt(key) as? String
    }

    private fun extractGitHubErrorMessage(body: String): String? {
        if (body.isBlank()) return null
        return try {
            JSONObject(body).stringOrNull("message")?.trim()?.takeIf { it.isNotEmpty() }?.take(120)
        } catch (_: Exception) {
            null
        }
    }

    private fun readUtf8Bounded(stream: InputStream, maxBytes: Int): String {
        val out = ByteArrayOutputStream()
        val buf = ByteArray(4096)
        var total = 0
        while (total < maxBytes) {
            val toRead = minOf(buf.size, maxBytes - total)
            val n = stream.read(buf, 0, toRead)
            if (n <= 0) break
            out.write(buf, 0, n)
            total += n
        }
        return String(out.toByteArray(), StandardCharsets.UTF_8)
    }
}
