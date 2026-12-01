package app.airhand.android.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class UpdateCheckerTest {
    @Test
    fun isNewerComparesSemverAndCustomTags() {
        assertFalse(UpdateChecker.isNewer("0.3.3", "v0.3.3"))
        assertFalse(UpdateChecker.isNewer("0.3.3", "0.3.3"))
        assertFalse(UpdateChecker.isNewer("0.3.3", "V0.3.3"))
        assertTrue(UpdateChecker.isNewer("0.3.3", "v0.3.4"))
        assertTrue(UpdateChecker.isNewer("0.3.3", "v0.4.0"))
        assertTrue(UpdateChecker.isNewer("0.3.3", "v1.0.0"))
        assertTrue(UpdateChecker.isNewer("0.3.3", "v0.4"))
        assertFalse(UpdateChecker.isNewer("0.3.4", "v0.3.3"))
        assertFalse(UpdateChecker.isNewer("1.0.0", "v0.9.9"))

        // Custom post-release suffixes: 0.3.1 < v0.3.1-custom.1 < v0.3.1-custom.2 < v0.3.1-custom.10 < v0.3.2
        assertTrue(UpdateChecker.isNewer("0.3.1", "v0.3.1-custom.1"))
        assertTrue(UpdateChecker.isNewer("0.3.1-custom.1", "v0.3.1-custom.2"))
        assertTrue(UpdateChecker.isNewer("0.3.1-custom.2", "v0.3.1-custom.10"))
        assertTrue(UpdateChecker.isNewer("0.3.1-custom.2", "v0.3.2"))
        assertFalse(UpdateChecker.isNewer("0.3.1-custom.2", "v0.3.1-custom.2"))
        assertFalse(UpdateChecker.isNewer("0.3.1-custom.2", "v0.3.1-custom.1"))
        assertFalse(UpdateChecker.isNewer("0.3.1-custom.1", "v0.3.1"))
        assertFalse(UpdateChecker.isNewer("0.3.2", "v0.3.1-custom.99"))
    }

    @Test
    fun isNewerComparesPrereleaseAndBuildMetadata() {
        assertFalse(UpdateChecker.isNewer("0.3.3", "v0.3.3-alpha.1"))
        assertFalse(UpdateChecker.isNewer("0.3.3", "v0.3.3-beta.2"))
        assertFalse(UpdateChecker.isNewer("0.3.3", "v0.3.3-rc.1"))
        assertFalse(UpdateChecker.isNewer("0.3.3", "v0.3.3-rc1"))
        assertTrue(UpdateChecker.isNewer("0.3.3-alpha.1", "v0.3.3-beta.1"))
        assertTrue(UpdateChecker.isNewer("0.3.3-rc.1", "v0.3.3-rc.2"))
        assertTrue(UpdateChecker.isNewer("0.3.3-rc.2", "v0.3.3"))
        assertTrue(UpdateChecker.isNewer("0.3.3-rc.2", "v0.3.3-custom.1"))
        assertTrue(UpdateChecker.isNewer("0.3.3", "v0.3.4-rc.1"))

        assertFalse(UpdateChecker.isNewer("0.3.3", "v0.3.3+20261201"))
        assertTrue(UpdateChecker.isNewer("0.3.3+abc", "v0.3.4+def"))
    }

    @Test
    fun isNewerRejectsInvalidTags() {
        for (bad in listOf(
            "",
            "   ",
            "latest",
            "v0.3.3.4",
            "v0.3.3-",
            "v0.3.3-custom..1",
            "-1.0.0",
            "0.-1.0",
            "v",
        )) {
            assertFalse("expected false for latest=$bad", UpdateChecker.isNewer("0.3.3", bad))
            assertFalse("expected false for current=$bad", UpdateChecker.isNewer(bad, "v0.3.4"))
        }
    }

    @Test
    fun parseReleasePrefersArm64ApkAsset() {
        val json = """
            {
              "tag_name": "v0.3.4",
              "html_url": "https://github.com/starlitxiling/airhand/releases/tag/v0.3.4",
              "assets": [
                {
                  "name": "Airhand_0.3.4_x64-setup.exe",
                  "browser_download_url": "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand_0.3.4_x64-setup.exe"
                },
                {
                  "name": "Airhand-0.3.4-universal-release.apk",
                  "browser_download_url": "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand-0.3.4-universal-release.apk"
                },
                {
                  "name": "Airhand-0.3.4-arm64-v8a-release.apk",
                  "browser_download_url": "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand-0.3.4-arm64-v8a-release.apk"
                }
              ]
            }
        """.trimIndent()

        val parsed = UpdateChecker.parseRelease(json)
        assertNotNull(parsed)
        assertEquals("v0.3.4", parsed!!.tagName)
        assertEquals("https://github.com/starlitxiling/airhand/releases/tag/v0.3.4", parsed.htmlUrl)
        assertEquals(
            "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand-0.3.4-arm64-v8a-release.apk",
            parsed.apkUrl,
        )
    }

    @Test
    fun parseReleaseFallsBackToFirstHttpsApkAndHandlesMissingAssets() {
        val fallbackJson = """
            {
              "tag_name": "v0.3.4",
              "html_url": "https://github.com/starlitxiling/airhand/releases/tag/v0.3.4",
              "assets": [
                {
                  "name": "Airhand-0.3.4-arm64-v8a-release.apk",
                  "browser_download_url": "http://insecure.example.com/Airhand-0.3.4-arm64-v8a-release.apk"
                },
                {
                  "name": "Airhand-0.3.4-release.apk",
                  "browser_download_url": "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand-0.3.4-release.apk"
                }
              ]
            }
        """.trimIndent()

        val parsedFallback = UpdateChecker.parseRelease(fallbackJson)
        assertNotNull(parsedFallback)
        assertEquals(
            "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand-0.3.4-release.apk",
            parsedFallback!!.apkUrl,
        )

        val noApkJson = """
            {
              "tag_name": "v0.3.4",
              "html_url": "https://github.com/starlitxiling/airhand/releases/tag/v0.3.4",
              "assets": [
                {
                  "name": "Airhand_0.3.4_aarch64.dmg",
                  "browser_download_url": "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand_0.3.4_aarch64.dmg"
                }
              ]
            }
        """.trimIndent()

        val parsedNoApk = UpdateChecker.parseRelease(noApkJson)
        assertNotNull(parsedNoApk)
        assertNull(parsedNoApk!!.apkUrl)
    }

    @Test
    fun parseReleaseSanitizesInvalidUrlsAndRejectsMalformedJson() {
        for (badUrl in listOf(
            """""""",
            """"   """",
            "null",
            """"http://github.com/starlitxiling/airhand/releases/tag/v0.3.4"""",
            """"javascript:alert(1)"""",
            """"https://github.com/foo bar"""",
        )) {
            val parsed = UpdateChecker.parseRelease("""{"tag_name":"v0.3.4","html_url":$badUrl}""")
            assertNotNull("expected release for html_url=$badUrl", parsed)
            assertEquals(UpdateChecker.RELEASES_PAGE_URL, parsed!!.htmlUrl)
        }

        val missingUrl = UpdateChecker.parseRelease("""{"tag_name":"v0.3.4"}""")
        assertNotNull(missingUrl)
        assertEquals(UpdateChecker.RELEASES_PAGE_URL, missingUrl!!.htmlUrl)
        assertNull(missingUrl.apkUrl)

        assertNull(UpdateChecker.parseRelease("""{"tag_name":""}"""))
        assertNull(UpdateChecker.parseRelease("""{"tag_name":"   "}"""))
        assertNull(UpdateChecker.parseRelease("""{"tag_name":null}"""))
        assertNull(UpdateChecker.parseRelease("""{}"""))
        assertNull(UpdateChecker.parseRelease("not json"))
        assertNull(UpdateChecker.parseRelease("[]"))
    }

    @Test
    fun evaluateDistinguishesAvailableAndUpToDate() {
        val release = ParsedRelease(
            tagName = "v0.3.4",
            htmlUrl = "https://github.com/starlitxiling/airhand/releases/tag/v0.3.4",
            apkUrl = "https://github.com/starlitxiling/airhand/releases/download/v0.3.4/Airhand-0.3.4-arm64-v8a-release.apk",
        )

        assertEquals(
            UpdateResult.Available(
                current = "0.3.3",
                latest = "v0.3.4",
                releaseUrl = release.htmlUrl,
                apkUrl = release.apkUrl,
            ),
            UpdateChecker.evaluate("0.3.3", release),
        )
        assertEquals(
            UpdateResult.UpToDate(
                current = "0.3.4",
                releaseUrl = release.htmlUrl,
            ),
            UpdateChecker.evaluate("0.3.4", release),
        )
        assertEquals(
            UpdateResult.UpToDate(
                current = "0.3.5",
                releaseUrl = release.htmlUrl,
            ),
            UpdateChecker.evaluate("0.3.5", release),
        )
    }
}
