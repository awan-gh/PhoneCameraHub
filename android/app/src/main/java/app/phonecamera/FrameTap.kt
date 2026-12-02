package app.phonecamera

import android.graphics.ImageFormat
import android.media.ImageReader
import android.os.Handler

/**
 * A small YUV copy of the camera's frames for the phone's own analysis: the
 * row brightness for flicker measurement and frames for the green screen's
 * segmentation. Only attached while one of them is on.
 */
class FrameTap(width: Int, height: Int, handler: Handler, private val flicker: () -> Flicker?, private val segmenter: () -> Segmenter?, private val readoutNs: () -> Long) {
    val reader: ImageReader = ImageReader.newInstance(width, height, ImageFormat.YUV_420_888, 3)

    init {
        reader.setOnImageAvailableListener({ r ->
            val img = r.acquireLatestImage() ?: return@setOnImageAvailableListener
            flicker()?.let { f ->
                if (f.phase != Flicker.Phase.Idle) {
                    val y = img.planes[0]
                    val buf = y.buffer
                    val rows = FloatArray(img.height)
                    val step = maxOf(1, img.width / 64) * y.pixelStride
                    for (row in 0 until img.height) {
                        var sum = 0; var n = 0
                        var i = row * y.rowStride
                        val end = i + img.width * y.pixelStride
                        while (i < end) { sum += buf.get(i).toInt() and 0xFF; n++; i += step }
                        rows[row] = sum.toFloat() / n
                    }
                    f.feed(rows, readoutNs())
                }
            }
            val seg = segmenter()
            if (seg == null || !seg.offer(img)) img.close()
        }, handler)
    }

    fun close() = reader.close()
}
