package app.airhand.android.data

import app.airhand.android.controller.asciiCharToKeyEvents
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class UnlockVaultTest {
    @Test
    fun cleanCodeNormalizesDigitsOnly() {
        assertEquals("620796", UnlockVault.cleanCode("620 796"))
        assertEquals("620796", UnlockVault.cleanCode("620-796"))
        assertNull(UnlockVault.cleanCode("   "))
    }

    @Test
    fun charArrayUtf8RoundtripPreservesAsciiAndSymbols() {
        val sample = "Pin!2026#@Az".toCharArray()
        val bytes = UnlockVault.charsToUtf8(sample)
        val back = UnlockVault.utf8ToChars(bytes)
        assertArrayEquals(sample, back)
    }

    @Test
    fun asciiScancodeMappingCoversShiftAndDigits() {
        val digit = asciiCharToKeyEvents('5')
        assertNotNull(digit)
        assertEquals(2, digit!!.size)
        assertEquals("Digit5", digit[0].getString("code"))

        val upper = asciiCharToKeyEvents('A')
        assertNotNull(upper)
        assertEquals(4, upper!!.size)
        assertEquals("ShiftLeft", upper[0].getString("code"))
        assertEquals("KeyA", upper[1].getString("code"))

        val sym = asciiCharToKeyEvents('!')
        assertNotNull(sym)
        assertEquals(4, sym!!.size)
        assertEquals("Digit1", sym[1].getString("code"))

        assertNull(asciiCharToKeyEvents('中'))
    }
}
