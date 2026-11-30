package app.airhand.android.core

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class WakeOnLanTest {
    @Test
    fun normalizeMacAcceptsCommonFormats() {
        val expected = "AA:BB:CC:DD:EE:FF"
        for (raw in listOf(
            "AA:BB:CC:DD:EE:FF",
            "aa:bb:cc:dd:ee:ff",
            "  Aa-Bb-Cc-Dd-Ee-Ff  ",
            "aabb.ccdd.eeff",
            "AABB.CCDD.EEFF",
            "aabbccddeeff",
            "AABBCCDDEEFF",
        )) {
            assertEquals(raw, expected, WakeOnLan.normalizeMac(raw))
        }
        assertEquals("00:11:22:33:44:55", WakeOnLan.normalizeMac("00-11-22-33-44-55"))
    }

    @Test
    fun normalizeMacRejectsInvalidZeroBroadcastAndMulticast() {
        for (bad in listOf(
            "",
            "   ",
            "00:00:00:00:00:00",
            "FF:FF:FF:FF:FF:FF",
            "ff-ff-ff-ff-ff-ff",
            "01:00:5E:00:00:01",
            "33:33:00:00:00:01",
            "AA:BB:CC:DD:EE",
            "AA:BB:CC:DD:EE:FF:00",
            "AA:BB:CC:DD:EE:GG",
            "AA:BB-CC:DD:EE:FF",
            "A:BB:CC:DD:EE:FF",
            "AABB.CCDD.EEF",
            "AABBCCDDEEF",
            "not-a-mac",
        )) {
            assertNull("expected null for $bad", WakeOnLan.normalizeMac(bad))
        }
    }

    @Test
    fun buildMagicPacketProducesStandard102Bytes() {
        val mac = byteArrayOf(
            0x00.toByte(),
            0x11.toByte(),
            0x22.toByte(),
            0x33.toByte(),
            0x44.toByte(),
            0x55.toByte(),
        )
        val packet = WakeOnLan.buildMagicPacket(mac)
        assertEquals(102, packet.size)
        assertArrayEquals(ByteArray(6) { 0xFF.toByte() }, packet.copyOfRange(0, 6))
        for (i in 0 until 16) {
            val start = 6 + i * 6
            assertArrayEquals("repeat $i", mac, packet.copyOfRange(start, start + 6))
        }
    }

    @Test(expected = IllegalArgumentException::class)
    fun buildMagicPacketRejectsWrongLength() {
        WakeOnLan.buildMagicPacket(ByteArray(5))
    }
}
