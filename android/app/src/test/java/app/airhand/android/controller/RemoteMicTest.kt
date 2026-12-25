package app.airhand.android.controller

import app.airhand.android.core.MicState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class RemoteMicTest {
    private var allowed = true
    private var acceptCommand = true
    private val commands = mutableListOf<Boolean>()
    private val captures = mutableListOf<RemoteMic.Capture>()
    private val packets = mutableListOf<Pair<Int, Boolean>>()
    private val mic = RemoteMic({ allowed }, { commands += it; acceptCommand }, { captures += it })
    private val status get() = mic.status.value

    private fun RemoteMic.Capture.send() = packet { seq, start -> packets += seq to start }

    @Test
    fun onlyOpenOnExplicitPermissionWhileReadyAndAllowed() {
        assertEquals(MicState.UNSUPPORTED, MicState.fromWire("future"))
        assertEquals(MicState.UNSUPPORTED, MicState.fromWire(null))
        for (host in MicState.entries) {
            if (host == MicState.READY) continue
            mic.offer(host, null)
            assertNull(mic.requestPermission())
        }
        mic.offer(MicState.READY, null)
        allowed = false
        assertNull(mic.requestPermission())
        allowed = true
        mic.requestPermission()!!(false)
        assertEquals(RemoteMic.Failure.DENIED, status.failure)
        assertTrue(commands.isEmpty())
        acceptCommand = false
        mic.requestPermission()!!(true)
        assertEquals(RemoteMic.Failure.REMOTE, status.failure)
        assertFalse(status.enabled)
        assertTrue(captures.isEmpty())
    }

    @Test
    fun latePermissionCannotOpenAfterBackgroundReconnectOrRevokedControl() {
        mic.offer(MicState.READY, null)
        val background = mic.requestPermission()!!
        mic.stop()
        background(true)
        val reconnect = mic.requestPermission()!!
        mic.stop(reset = true)
        assertNull(mic.requestPermission())
        mic.offer(MicState.READY, null)
        reconnect(true)
        val busy = mic.requestPermission()!!
        mic.offer(MicState.BUSY, null)
        mic.offer(MicState.READY, null)
        busy(true)
        val revoked = mic.requestPermission()!!
        allowed = false
        revoked(true)
        assertTrue(commands.isEmpty())
        assertTrue(captures.isEmpty())
    }

    @Test
    fun preparingPausesCaptureAndOnlyTheNewRecorderCanSendOrFail() {
        mic.offer(MicState.READY, null)
        mic.requestPermission()!!(true)
        assertTrue(status.enabled)
        assertFalse(status.live)
        val old = captures.single()
        old.send()
        old.send()
        assertTrue(status.live)
        mic.offer(MicState.PREPARING, null)
        assertTrue(status.enabled)
        assertFalse(status.live)
        assertFalse(old.running)
        old.send()
        mic.offer(MicState.READY, null)
        mic.offer(MicState.READY, null)
        assertEquals(2, captures.size)
        assertEquals(listOf(true), commands)
        old.send()
        old.failed(RemoteMic.Failure.RECORDING)
        val current = captures.last()
        current.send()
        assertEquals(listOf(1 to true, 2 to false, 3 to true), packets)
        current.failed(RemoteMic.Failure.NO_ENCODER)
        assertEquals(RemoteMic.Failure.NO_ENCODER, status.failure)
        assertFalse(status.enabled)
        assertFalse(current.running)
        assertEquals(listOf(true, false), commands)
        mic.requestPermission()!!(true)
        assertNull(status.failure)
        mic.stop()
        mic.stop()
        captures.last().send()
        assertEquals(3, packets.size)
        assertEquals(listOf(true, false, true, false), commands)
    }

    @Test
    fun revokedAccessBlocksPacketsEvenBeforeShutdown() {
        mic.offer(MicState.READY, null)
        mic.requestPermission()!!(true)
        val capture = captures.single()
        allowed = false
        assertFalse(capture.running)
        capture.send()
        mic.stop(reset = true)
        allowed = true
        mic.offer(MicState.READY, null)
        capture.send()
        assertTrue(packets.isEmpty())
        assertFalse(status.enabled)
        assertEquals(listOf(true, false), commands)
    }

    @Test
    fun losingTheHostDeviceCancelsEvenWhilePreparingAndNeverReopensByItself() {
        for (state in listOf(MicState.FAILED, MicState.BUSY, MicState.SETUP_FAILED, MicState.UNSUPPORTED)) {
            mic.offer(MicState.READY, null)
            mic.requestPermission()!!(true)
            mic.offer(MicState.PREPARING, null)
            mic.offer(state, "reason")
            assertEquals("reason", status.detail)
            assertFalse(status.enabled)
            mic.offer(MicState.READY, null)
            assertFalse(status.enabled)
            assertEquals(RemoteMic.Failure.REMOTE, status.failure)
            assertFalse(captures.last().running)
        }
        assertEquals(List(4) { listOf(true, false) }.flatten(), commands)
    }
}
