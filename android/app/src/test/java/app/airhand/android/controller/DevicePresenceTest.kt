package app.airhand.android.controller

import app.airhand.android.data.SavedDevice
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DevicePresenceTest {
    private val address = "relay.example:4433"
    private val presence = DevicePresence(address)
    private val device = SavedDevice("123456", server = address, resume = "01aB".repeat(8))

    private fun snapshot(command: JSONObject, online: List<Int> = emptyList(), offline: List<Int> = emptyList()) {
        presence.snapshot(JSONObject()
            .put("generation", command.getLong("generation"))
            .put("online", JSONArray(online))
            .put("offline", JSONArray(offline)))
    }

    @Test
    fun onlyValidCredentialsForThisRelay() {
        val command = presence.replace(listOf(
            device.copy(server = "other:4433", resume = "ff".repeat(16)),
            device.copy(code = "023456"),
            device.copy(code = "123-456"),
            device.copy(code = "234567", resume = null),
            device.copy(code = "345678", resume = "fe".repeat(15)),
            device.copy(code = "456789", resume = "-1".repeat(16)),
            device.copy(server = address.uppercase()),
            device.copy(resume = "ff".repeat(16)),
            device.copy(code = "654321", server = ""),
        ))!!
        assertEquals("watchDevices", command.getString("cmd"))
        val devices = command.getJSONArray("devices")
        assertEquals(2, devices.length())
        val entry = devices.getJSONObject(0)
        assertEquals(123456, entry.getInt("code"))
        val token = entry.getJSONArray("resume")
        assertEquals(16, token.length())
        assertEquals(1, token.getInt(0))
        assertEquals(171, token.getInt(1))
        assertEquals(654321, devices.getJSONObject(1).getInt("code"))
        assertNull(presence.replace(listOf(device.copy(alias = "renamed"), device.copy(code = "654321", server = ""))))
    }

    @Test
    fun snapshotsReplaceAndOldGenerationsAreIgnored() {
        val first = presence.replace(listOf(device, device.copy(code = "234567")))!!
        snapshot(first, listOf(123456, 999999), listOf(234567))
        assertEquals(mapOf("123456" to true, "234567" to false), presence.online.value)
        snapshot(first, offline = listOf(123456))
        assertEquals(mapOf("123456" to false), presence.online.value)
        val rotated = device.copy(resume = "fe".repeat(16))
        val second = presence.replace(listOf(rotated))!!
        assertNotEquals(first.getLong("generation"), second.getLong("generation"))
        snapshot(first, listOf(123456))
        assertTrue(presence.online.value.isEmpty())
        snapshot(second, listOf(123456))
        assertEquals(true, presence.online.value[device.code])
        val cancel = presence.replace(emptyList())!!
        assertEquals(0, cancel.getJSONArray("devices").length())
        assertTrue(presence.online.value.isEmpty())
        val reconnect = presence.replace(listOf(rotated))!!
        snapshot(second, listOf(123456))
        assertTrue(presence.online.value.isEmpty())
        snapshot(reconnect, listOf(123456))
        assertEquals(true, presence.online.value[device.code])
    }
}
