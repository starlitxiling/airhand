package app.airhand.android.core

import android.Manifest
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaFormat
import androidx.annotation.RequiresPermission
import java.nio.ByteBuffer

/** 两个方向都是 48 kHz、每包 20 ms。音源由调用方明确指定，只有共享系统声音才跳过静音。 */
internal enum class OpusCapture(private val channels: Int, private val bitRate: Int) {
    PLAYBACK(2, 96_000),
    MIC(1, 32_000);

    class NoEncoder(cause: Exception) : Exception("this phone has no Opus encoder: $cause", cause)

    /** 在采集线程运行。输出缓冲区只在 [packet] 返回前有效。 */
    @RequiresPermission(Manifest.permission.RECORD_AUDIO)
    fun record(
        source: AudioRecord.Builder,
        running: () -> Boolean,
        onStarted: () -> Unit = {},
        packet: (ByteBuffer, MediaCodec.BufferInfo) -> Unit,
    ) {
        val mask = if (channels == 1) AudioFormat.CHANNEL_IN_MONO else AudioFormat.CHANNEL_IN_STEREO
        val format = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(RATE)
            .setChannelMask(mask)
            .build()
        val pcm = ByteArray(RATE * FRAME_MS / 1000 * channels * 2)
        val min = AudioRecord.getMinBufferSize(RATE, mask, AudioFormat.ENCODING_PCM_16BIT)
        check(min > 0) { "AudioRecord.getMinBufferSize: $min" }
        val enc = encoder()
        var rec: AudioRecord? = null
        try {
            if (!running()) return
            rec = source.setAudioFormat(format).setBufferSizeInBytes(maxOf(min, pcm.size * 8)).build()
            if (!running()) return
            rec.startRecording()
            check(rec.recordingState == AudioRecord.RECORDSTATE_RECORDING) { "AudioRecord did not start" }
            onStarted()
            val info = MediaCodec.BufferInfo()
            // 录音设备切换或停供数据时也要能及时关麦，不能无限期堵在 read 里。
            val mode = if (this == MIC) AudioRecord.READ_NON_BLOCKING else AudioRecord.READ_BLOCKING
            var lastPacketNs = System.nanoTime()
            while (running()) {
                var got = 0
                while (got < pcm.size && running()) {
                    if (this == MIC) check(System.nanoTime() - lastPacketNs < 3_000_000_000L) { "microphone stalled" }
                    val n = rec.read(pcm, got, pcm.size - got, mode)
                    if (n == 0 && this == MIC) {
                        Thread.sleep(maxOf(1L, FRAME_MS.toLong() * (pcm.size - got) / pcm.size))
                        continue
                    }
                    check(n > 0) { "AudioRecord.read: $n" }
                    got += n
                }
                if (!running()) break
                val captureUs = System.nanoTime() / 1000 - FRAME_MS * 1000
                if (this == MIC || !silent(pcm)) {
                    val i = enc.dequeueInputBuffer(10_000)
                    if (i >= 0) {
                        enc.getInputBuffer(i)!!.apply { clear(); put(pcm) }
                        enc.queueInputBuffer(i, 0, pcm.size, captureUs, 0)
                    }
                }
                while (running()) {
                    val o = enc.dequeueOutputBuffer(info, 0)
                    if (o == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) continue
                    if (o < 0) break
                    try {
                        if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                            packet(checkNotNull(enc.getOutputBuffer(o)), info)
                            lastPacketNs = System.nanoTime()
                        }
                    } finally {
                        enc.releaseOutputBuffer(o, false)
                    }
                }
            }
        } finally {
            runCatching { rec?.stop() }
            runCatching { rec?.release() }
            runCatching { enc.stop() }
            enc.release()
        }
    }

    private fun encoder(): MediaCodec {
        var enc: MediaCodec? = null
        try {
            enc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
            val f = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, RATE, channels)
            f.setInteger(MediaFormat.KEY_BIT_RATE, bitRate)
            enc.configure(f, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            enc.start()
            return enc
        } catch (e: Exception) {
            enc?.release()
            throw NoEncoder(e)
        }
    }

    /** 一整包都是（几乎）无声 */
    private fun silent(pcm: ByteArray): Boolean {
        var i = 0
        while (i + 1 < pcm.size) {
            val s = (pcm[i].toInt() and 0xff) or (pcm[i + 1].toInt() shl 8)
            if (s > 3 || s < -3) return false
            i += 2
        }
        return true
    }

    companion object {
        private const val RATE = 48_000
        private const val FRAME_MS = 20
    }
}
