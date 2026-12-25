package app.airhand.android.host

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.projection.MediaProjection
import android.os.Build
import android.util.Log
import androidx.annotation.RequiresApi
import app.airhand.android.core.Native
import app.airhand.android.core.OpusCapture

/**
 * 共享手机正在播放的声音（Android 10+ 的 AudioPlaybackCapture，不录麦克风），编成 Opus（48 kHz 立体声，
 * 每包 20 ms）交给 Rust。和桌面版一样，静音时不发包。
 *
 * 只有控制端打开了声音时才运行。有的应用（例如一些视频应用）不允许别人录它的声音，那部分是静音。
 */
class AudioCapture(
    private val context: Context,
    private val projection: MediaProjection,
    private val handle: () -> Long,
    private val onFailure: (String?) -> Unit,
) {
    @Volatile
    private var running = true
    private val thread = Thread({ run() }, "airhand-audio-capture").apply { start() }

    fun release() {
        running = false
        thread.interrupt()
        thread.join(1000)
    }

    private fun run() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            onFailure("sharing sound needs Android 10 or newer")
            return
        }
        if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            onFailure("the RECORD_AUDIO permission was not granted on the phone")
            return
        }
        try {
            capture()
        } catch (e: Exception) {
            if (running) {
                Log.w(TAG, "audio capture failed: $e")
                onFailure(if (e is OpusCapture.NoEncoder) e.message else e.toString())
            }
        }
    }

    @SuppressLint("MissingPermission")
    @RequiresApi(Build.VERSION_CODES.Q)
    private fun capture() {
        val config = AudioPlaybackCaptureConfiguration.Builder(projection)
            .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
            .addMatchingUsage(AudioAttributes.USAGE_GAME)
            .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
            .build()
        OpusCapture.PLAYBACK.record(
            AudioRecord.Builder().setAudioPlaybackCaptureConfig(config),
            running = { running },
            onStarted = { onFailure(null) },
        ) { buf, info ->
            val h = handle()
            if (h != 0L) Native.hostAudio(h, buf, info.offset, info.size, info.presentationTimeUs)
        }
    }

    companion object {
        private const val TAG = "airhand"
    }
}
