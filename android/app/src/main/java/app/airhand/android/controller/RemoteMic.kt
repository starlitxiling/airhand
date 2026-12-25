package app.airhand.android.controller

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioRecord
import android.media.MediaRecorder
import android.util.Log
import app.airhand.android.core.MicState
import app.airhand.android.core.Native
import app.airhand.android.core.OpusCapture
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

/** 用户的开关和实际录音分开：电脑插入虚拟设备时会从 ready 转为 preparing，再回到 ready。 */
internal class RemoteMic(
    private val allowed: () -> Boolean,
    private val command: (Boolean) -> Boolean,
    private val start: (Capture) -> Unit,
) {
    enum class Failure { DENIED, NO_ENCODER, RECORDING, REMOTE }

    data class Status(
        val host: MicState = MicState.UNSUPPORTED,
        val detail: String? = null,
        val enabled: Boolean = false,
        val live: Boolean = false,
        val failure: Failure? = null,
    )

    private val _status = MutableStateFlow(Status())
    val status = _status.asStateFlow()
    private var requestId = 0L
    private var seq = 0
    @Volatile private var capture: Capture? = null

    /** 只响应这次点击。授权框还在时可能已切后台、断线重连或失去控制权。 */
    @Synchronized
    fun requestPermission(): ((Boolean) -> Unit)? {
        if (!canOpen()) return null
        val id = ++requestId
        return { granted -> permissionResult(id, granted) }
    }

    private fun canOpen() = allowed() && status.value.host == MicState.READY && !status.value.enabled

    @Synchronized
    private fun permissionResult(id: Long, granted: Boolean) {
        if (id != requestId || !canOpen()) return
        requestId++
        val failure = when {
            !granted -> Failure.DENIED
            !command(true) -> Failure.REMOTE
            else -> null
        }
        update(status.value.copy(enabled = failure == null, failure = failure))
    }

    @Synchronized
    fun offer(host: MicState, detail: String?) {
        val old = status.value
        if (host != MicState.READY) requestId++
        val keep = old.enabled && allowed() && (host == MicState.READY || host == MicState.PREPARING)
        // 释放设备后对方可能马上恢复 ready，仍要让用户知道转发中断了，不自动重开。
        val failure = if (old.enabled && !keep) Failure.REMOTE else old.failure
        update(Status(host, detail, enabled = keep, live = keep && host == MicState.READY && old.live, failure = failure))
    }

    @Synchronized
    fun stop(reset: Boolean = false) {
        requestId++
        update(if (reset) Status() else Status(status.value.host, status.value.detail))
    }

    private fun update(next: Status) {
        val record = next.enabled && next.host == MicState.READY
        if (!record) capture = null
        if (status.value.enabled && !next.enabled) command(false)
        _status.value = next
        if (record && capture == null) {
            val c = Capture()
            capture = c
            start(c)
        }
    }

    /** 关掉、重新打开后，旧录音线程最后读到的声音和错误都不能落到新的录音里。 */
    inner class Capture {
        val running get() = capture === this && allowed()

        fun packet(send: (seq: Int, start: Boolean) -> Unit) = synchronized(this@RemoteMic) {
            if (!running) return@synchronized
            val first = !status.value.live
            send(++seq, first)
            if (first) _status.value = status.value.copy(live = true)
        }

        fun failed(reason: Failure) = synchronized(this@RemoteMic) {
            if (capture === this) update(status.value.copy(enabled = false, live = false, failure = reason))
        }
    }
}

/** 单独的录音线程，不改手机的播放路由。VOICE_COMMUNICATION 让系统在支持的设备上做回声消除。 */
internal fun RemoteMic.Capture.record(context: Context, handle: Long, sid: Int) {
    if (!running) return
    if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
        failed(RemoteMic.Failure.DENIED)
        return
    }
    try {
        val source = AudioRecord.Builder().setAudioSource(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
        OpusCapture.MIC.record(source, running = { running }) { buf, info ->
            packet { seq, start ->
                Native.ctlMic(handle, sid, buf, info.offset, info.size, seq, start, info.presentationTimeUs)
            }
        }
    } catch (e: Exception) {
        if (!running) return
        Log.w("airhand", "microphone capture failed", e)
        val reason = when (e) {
            is SecurityException -> RemoteMic.Failure.DENIED
            is OpusCapture.NoEncoder -> RemoteMic.Failure.NO_ENCODER
            else -> RemoteMic.Failure.RECORDING
        }
        failed(reason)
    }
}
