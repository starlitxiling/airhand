package app.airhand.android.data

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class SettingsTest {
    /** 拖动窗口时显示本地光标：默认打开（保存的设置里没有这一项也是打开），关掉之后记得住 */
    @Test
    fun localCursorIsOnByDefaultAndRemembered() {
        assertTrue(Settings().localCursor)
        assertTrue(Settings.parse(JSONObject().put("navKeys", false)).localCursor)
        val off = Settings(localCursor = false)
        assertFalse(Settings.parse(off.toJson()).localCursor)
        assertEquals(off, Settings.parse(off.toJson()))
    }

    /** SavedDevice 的 mac 字段向后兼容：旧 JSON 没有 mac 时为 null，合法 MAC 会规范化并保留 */
    @Test
    fun savedDeviceMacRoundtripAndBackwardCompat() {
        val legacy = SavedDevice.parse(JSONObject().put("code", "123456").put("hostName", "PC"))
        assertNull(legacy.mac)

        val withMac = SavedDevice(code = "123456", hostName = "PC", mac = "AA:BB:CC:DD:EE:FF")
        val parsed = SavedDevice.parse(withMac.toJson())
        assertEquals("AA:BB:CC:DD:EE:FF", parsed.mac)
        assertEquals(withMac, parsed)

        val normalized = SavedDevice.parse(
            JSONObject().put("code", "123456").put("mac", "aa-bb-cc-dd-ee-ff"),
        )
        assertEquals("AA:BB:CC:DD:EE:FF", normalized.mac)
    }

    /** SavedDevice 的 autoPrivacy / lockOnDisconnect 默认关闭，向后兼容旧 JSON，且可正确往返序列化 */
    @Test
    fun savedDevicePrivacyAndLockPrefsRoundtripAndBackwardCompat() {
        val legacy = SavedDevice.parse(JSONObject().put("code", "654321").put("hostName", "Mac"))
        assertFalse(legacy.autoPrivacy)
        assertFalse(legacy.lockOnDisconnect)

        val enabled = SavedDevice(
            code = "654321",
            hostName = "Mac",
            autoPrivacy = true,
            lockOnDisconnect = true,
        )
        val parsed = SavedDevice.parse(enabled.toJson())
        assertTrue(parsed.autoPrivacy)
        assertTrue(parsed.lockOnDisconnect)
        assertEquals(enabled, parsed)
    }
}
