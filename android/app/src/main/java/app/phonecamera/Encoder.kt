package app.phonecamera

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Bundle
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer

/**
 * Hardware H.264/HEVC encoder fed through an input Surface (the GL pipeline
 * draws into it). Every keyframe goes out with its parameter sets in front,
 * so a decoder can join at any keyframe.
 */
class Encoder(val params: StreamParams, private val onPacket: (data: ByteArray, ptsUs: Long, key: Boolean) -> Unit) {
    private val codec: MediaCodec
    val surface: Surface
    private var csd = ByteArray(0)
    @Volatile private var running = true
    private val thread: Thread

    init {
        val mime = if (params.hevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val f = MediaFormat.createVideoFormat(mime, params.width, params.height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, params.bitsPerSecond())
            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
            setInteger(MediaFormat.KEY_FRAME_RATE, params.fps)
            setFloat(MediaFormat.KEY_I_FRAME_INTERVAL, 1f)
            // Realtime priority, no B-frames, no lookahead: latency over squeezing bits.
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            setInteger(MediaFormat.KEY_LATENCY, 1)
            setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            // Resend parameter sets with each sync frame where the encoder supports it.
            setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1)
        }
        codec = MediaCodec.createEncoderByType(mime)
        try {
            codec.configure(f, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        } catch (e: Exception) {
            // Some encoders refuse the optional keys; retry with the essentials.
            Log.w(TAG, "configure with low-latency keys failed, retrying plain: $e")
            f.removeKey(MediaFormat.KEY_LOW_LATENCY); f.removeKey(MediaFormat.KEY_LATENCY)
            f.removeKey(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES)
            codec.configure(f, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        }
        surface = codec.createInputSurface()
        codec.start()
        thread = Thread({ drain() }, "encoder").apply { start() }
    }

    /** Ask for a keyframe now (a new viewer, or after dropped packets). */
    fun requestKeyframe() {
        runCatching { codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) }) }
    }

    private fun drain() {
        val info = MediaCodec.BufferInfo()
        while (running) {
            val i = try { codec.dequeueOutputBuffer(info, 100_000) } catch (e: IllegalStateException) { break }
            if (i < 0) continue
            val buf: ByteBuffer = codec.getOutputBuffer(i) ?: run { codec.releaseOutputBuffer(i, false); continue }
            val bytes = ByteArray(info.size)
            buf.position(info.offset); buf.get(bytes)
            codec.releaseOutputBuffer(i, false)
            if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
                csd = bytes
                continue
            }
            val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
            val out = if (key && csd.isNotEmpty() && !startsWithParams(bytes)) csd + bytes else bytes
            onPacket(out, info.presentationTimeUs, key)
        }
    }

    /** Whether an access unit already begins with VPS/SPS. */
    private fun startsWithParams(b: ByteArray): Boolean {
        val i = if (b.size > 4 && b[2].toInt() == 1) 3 else 4
        if (b.size <= i) return false
        val h = b[i].toInt() and 0xFF
        return if (params.hevc) (h shr 1) and 0x3F in 32..34 else h and 0x1F in 7..8
    }

    fun release() {
        running = false
        runCatching { thread.join(500) }
        runCatching { codec.stop() }
        runCatching { codec.release() }
        surface.release()
    }

    companion object { private const val TAG = "Encoder" }
}
