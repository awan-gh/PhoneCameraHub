package app.phonecamera

import android.media.Image
import com.google.mlkit.vision.common.InputImage
import com.google.mlkit.vision.segmentation.Segmentation
import com.google.mlkit.vision.segmentation.selfie.SelfieSegmenterOptions
import java.nio.ByteOrder

/**
 * Green screen: a small copy of each camera frame goes to ML Kit's on-device
 * selfie segmentation; the person mask it returns (one at a time, as fast as
 * the phone manages) goes to the GL pipeline, which keys out the rest.
 */
class Segmenter(private val rotation: () -> Int, private val onMask: (ByteArray, Int, Int) -> Unit) {
    private val client = Segmentation.getClient(
        SelfieSegmenterOptions.Builder().setDetectorMode(SelfieSegmenterOptions.STREAM_MODE).build()
    )
    @Volatile private var busy = false
    private var lastRun = 0L
    /** Last mask, for smoothing over time (edges otherwise fizz frame to frame). */
    private var prev: FloatArray? = null

    /** Takes [img] (and closes it) unless a frame is still being segmented; false then. */
    fun offer(img: Image): Boolean {
        // At most RATE masks a second: the edge refinement on the GPU follows the
        // live picture in between, and running flat out costs over a CPU core.
        val now = System.nanoTime()
        if (busy || now - lastRun < 1_000_000_000L / RATE) return false
        busy = true
        lastRun = now
        client.process(InputImage.fromMediaImage(img, rotation()))
            .addOnSuccessListener { m ->
                val buf = m.buffer.order(ByteOrder.nativeOrder()).asFloatBuffer()
                val n = m.width * m.height
                val p = prev?.takeIf { it.size == n }
                val cur = FloatArray(n)
                val out = ByteArray(n)
                for (i in 0 until n) {
                    val v = buf.get(i).coerceIn(0f, 1f)
                    // Follow quickly where the mask changes a lot (movement),
                    // smooth where it only jitters.
                    val o = if (p != null) {
                        val d = kotlin.math.abs(v - p[i])
                        val k = if (d > 0.3f) 0.85f else 0.45f
                        p[i] + (v - p[i]) * k
                    } else v
                    cur[i] = o
                    out[i] = (o * 255f).toInt().toByte()
                }
                prev = cur
                onMask(out, m.width, m.height)
            }
            .addOnCompleteListener {
                img.close()
                busy = false
            }
        return true
    }

    fun close() = client.close()

    private companion object { const val RATE = 15 }
}
