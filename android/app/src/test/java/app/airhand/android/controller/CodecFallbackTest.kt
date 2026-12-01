package app.airhand.android.controller

import app.airhand.android.core.Codec
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class CodecFallbackTest {
    private val allCodecs = listOf(Codec.H264, Codec.H265, Codec.AV1)

    @Test
    fun fallbackOrderFollowsPriorityAv1ToH265ToH264() {
        assertEquals(listOf(Codec.AV1, Codec.H265, Codec.H264), CodecFallback.usable(allCodecs, allCodecs, emptySet()))
        assertEquals(Codec.AV1, CodecFallback.pick(allCodecs, allCodecs, emptySet(), preferred = null))

        // AV1 不可解码 -> 回退到 H.265
        val afterAv1 = CodecFallback.nextAfterFailure(
            failed = Codec.AV1,
            host = allCodecs,
            decodable = allCodecs,
            undecodable = emptySet(),
            preferred = null,
        )
        assertEquals(Codec.H265, afterAv1)

        // H.265 也不可解码 -> 回退到 H.264
        val afterH265 = CodecFallback.nextAfterFailure(
            failed = Codec.H265,
            host = allCodecs,
            decodable = allCodecs,
            undecodable = setOf(Codec.AV1),
            preferred = null,
        )
        assertEquals(Codec.H264, afterH265)
    }

    @Test
    fun fallbackIgnoresPinnedPreferredWhenItFailed() {
        val next = CodecFallback.nextAfterFailure(
            failed = Codec.AV1,
            host = allCodecs,
            decodable = allCodecs,
            undecodable = emptySet(),
            preferred = Codec.AV1,
        )
        assertEquals(Codec.H265, next)

        // 若主机不支持 H.265，则直接从 AV1 回退到 H.264
        val skipH265 = CodecFallback.nextAfterFailure(
            failed = Codec.AV1,
            host = listOf(Codec.AV1, Codec.H264),
            decodable = allCodecs,
            undecodable = emptySet(),
            preferred = Codec.AV1,
        )
        assertEquals(Codec.H264, skipH265)
    }

    @Test
    fun removingCodecFromUndecodableAllowsManualRetry() {
        val blocked = mutableSetOf(Codec.AV1)
        assertEquals(Codec.H265, CodecFallback.pick(allCodecs, allCodecs, blocked, preferred = Codec.AV1))
        blocked.remove(Codec.AV1)
        assertEquals(Codec.AV1, CodecFallback.pick(allCodecs, allCodecs, blocked, preferred = Codec.AV1))
    }

    @Test
    fun configureFailureImmediatelyMarksUndecodableOnce() {
        val h = CodecHealth()
        assertEquals(Codec.AV1, h.onConfigureFailed(Codec.AV1))
        // 同一格式不重复上报
        assertNull(h.onConfigureFailed(Codec.AV1))
        // 切换到新格式后重新追踪
        assertEquals(Codec.H265, h.onConfigureFailed(Codec.H265))
    }

    @Test
    fun repeatedErrorsWithoutOutputTriggerFallbackAtThreshold() {
        val h = CodecHealth()
        assertNull(h.onError(Codec.AV1))
        assertEquals(Codec.AV1, h.onError(Codec.AV1))
        assertNull(h.onError(Codec.AV1))
    }

    @Test
    fun silentBlackInputsAndKeyframesTriggerFallback() {
        // 规则 A：>= 3 帧且持续 >= 2000ms 无输出
        val h1 = CodecHealth()
        val (arm1, u1) = h1.onInputQueued(Codec.AV1, key = true, nowMs = 1_000L)
        assertTrue(arm1)
        assertNull(u1)
        val (arm2, u2) = h1.onInputQueued(Codec.AV1, key = false, nowMs = 2_000L)
        assertFalse(arm2)
        assertNull(u2)
        val (arm3, u3) = h1.onInputQueued(Codec.AV1, key = false, nowMs = 3_000L)
        assertFalse(arm3)
        assertEquals(Codec.AV1, u3)

        // 规则 B：>= 2 个关键帧且持续 >= 1000ms 无输出
        val h2 = CodecHealth()
        assertEquals(true to null, h2.onInputQueued(Codec.AV1, key = true, nowMs = 500L))
        // 未满 1000ms 不触发
        assertEquals(false to null, h2.onInputQueued(Codec.AV1, key = true, nowMs = 1_400L))
        // 满 1000ms 触发
        assertEquals(false to Codec.AV1, h2.onInputQueued(Codec.AV1, key = true, nowMs = 1_500L))
    }

    @Test
    fun watchdogDetectsStaticScreenWithSingleUndecodableKeyframe() {
        val h = CodecHealth()
        val (arm, undecodable) = h.onInputQueued(Codec.AV1, key = true, nowMs = 10_000L)
        assertTrue(arm)
        assertNull(undecodable)
        // 未到时间不触发
        assertNull(h.onWatchdog(nowMs = 11_500L))
        // 超过 2s（实际看门狗在 2.2s 触发）判定不可解码
        assertEquals(Codec.AV1, h.onWatchdog(nowMs = 12_200L))
        // 同一格式不重复触发
        assertNull(h.onWatchdog(nowMs = 15_000L))
    }

    @Test
    fun renderedFrameProtectsAgainstFalseFallbackUntilCodecChanges() {
        val h = CodecHealth()
        h.onInputQueued(Codec.AV1, key = true, nowMs = 0L)
        h.onFrameRendered(Codec.AV1)
        assertTrue(h.renderedForCodec)
        assertNull(h.onError(Codec.AV1))
        assertNull(h.onError(Codec.AV1))
        assertNull(h.onWatchdog(nowMs = 10_000L))
        assertEquals(false to null, h.onInputQueued(Codec.AV1, key = true, nowMs = 20_000L))

        // 切换到 H.265 后健康状态重置
        assertTrue(h.ensureCodec(Codec.H265))
        assertFalse(h.renderedForCodec)
        assertNull(h.onError(Codec.H265))
        assertEquals(Codec.H265, h.onError(Codec.H265))
    }
}
