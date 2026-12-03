package app.phonecamera

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Surface
import java.util.concurrent.Executor

/**
 * One camera per side: the logical camera Android hands apps (on a Pixel 8,
 * ID 0 at the back and 1 at the front). Its zoom ratio picks the physical
 * lens by itself: 0.67x is the ultra wide, 1x the main, 2x the main's
 * centre crop, so "lenses" are zoom presets here, which is the only way
 * an app can reach them all on these phones.
 */
class CameraEngine(private val ctx: Context) {
    private val manager = ctx.getSystemService(CameraManager::class.java)
    private val thread = HandlerThread("camera").apply { start() }
    val handler = Handler(thread.looper)
    private val executor = Executor { handler.post(it) }

    private var device: CameraDevice? = null
    private var deviceFacing = ""
    private var session: CameraCaptureSession? = null
    private var request: CaptureRequest.Builder? = null
    private var target: Surface? = null
    private var extra: Surface? = null
    private var fps = 30
    /** Bumped by every start and stop: callbacks from an older one are ignored. */
    private var generation = 0
    private var last: CameraSettings? = null
    /** Shutter and ISO chosen by the flicker-free exposure ("Any light"), when on. */
    @Volatile var manualOverride: Pair<Long, Int>? = null
    /** From each frame's result: what the camera is actually doing. */
    @Volatile var resultExposureNs = 0L
    @Volatile var resultIso = 0
    @Volatile var rollingSkewNs = 0L
    private val results = object : CameraCaptureSession.CaptureCallback() {
        override fun onCaptureCompleted(s: CameraCaptureSession, r: CaptureRequest, res: android.hardware.camera2.TotalCaptureResult) {
            res.get(android.hardware.camera2.CaptureResult.SENSOR_EXPOSURE_TIME)?.let { resultExposureNs = it }
            res.get(android.hardware.camera2.CaptureResult.SENSOR_SENSITIVITY)?.let { resultIso = it }
            res.get(android.hardware.camera2.CaptureResult.SENSOR_ROLLING_SHUTTER_SKEW)?.let { rollingSkewNs = it }
        }
    }

    @Volatile var onError: ((String) -> Unit)? = null

    data class Lens(val id: String, val facing: String, val chars: CameraCharacteristics) {
        val zoomRange: Range<Float> = chars.get(CameraCharacteristics.CONTROL_ZOOM_RATIO_RANGE) ?: Range(1f, 1f)
        val iso: Range<Int> = chars.get(CameraCharacteristics.SENSOR_INFO_SENSITIVITY_RANGE) ?: Range(100, 3200)
        val exposure: Range<Long> = chars.get(CameraCharacteristics.SENSOR_INFO_EXPOSURE_TIME_RANGE) ?: Range(100_000L, 100_000_000L)
        val hasFlash = chars.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
        val sensorOrientation = chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90
        val minFocus = chars.get(CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE) ?: 0f
        /** Shutter and ISO can be set by hand (needed for manual exposure and Any light). */
        val manualSensor = (chars.get(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES) ?: IntArray(0))
            .contains(CameraMetadata.REQUEST_AVAILABLE_CAPABILITIES_MANUAL_SENSOR)
        val stabilization = (chars.get(CameraCharacteristics.CONTROL_AVAILABLE_VIDEO_STABILIZATION_MODES) ?: IntArray(0))
            .contains(CameraMetadata.CONTROL_VIDEO_STABILIZATION_MODE_ON)
        /** The white balance presets this camera has. */
        val awbModes: List<String> = (chars.get(CameraCharacteristics.CONTROL_AWB_AVAILABLE_MODES) ?: IntArray(0)).let { have ->
            CameraSettings.AWB_MODES.filter { it == "auto" || awbMode(it) in have }
        }
        /** Share of the sensor's rows a 16:9 picture covers (it's cut from a 4:3 sensor). */
        val rowsShare: Double = chars.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE)?.let { a ->
            minOf(1.0, a.width() * 9.0 / 16 / a.height())
        } ?: 0.75
        val fpsRanges: Array<Range<Int>> = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES) ?: emptyArray()
        private val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)!!
        /** The main lens of a multi-lens camera (same focal length as the logical camera). */
        fun mainPhysical(m: CameraManager): String? {
            val f = chars.get(CameraCharacteristics.LENS_INFO_AVAILABLE_FOCAL_LENGTHS)?.firstOrNull() ?: return null
            return chars.physicalCameraIds.takeIf { it.size > 1 }?.firstOrNull { id ->
                runCatching { m.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_INFO_AVAILABLE_FOCAL_LENGTHS)?.firstOrNull() }.getOrNull() == f
            }
        }

        /** 16:9 sizes up to 4K, with the frame rates each can run at. */
        fun sizes(): List<Pair<Size, List<Int>>> = map.getOutputSizes(SurfaceTexture::class.java)
            .filter { it.width <= 3840 && it.width * 9 == it.height * 16 }
            .sortedByDescending { it.width }
            .map { s ->
                val minDur = map.getOutputMinFrameDuration(SurfaceTexture::class.java, s)
                val maxFps = if (minDur > 0) (1e9 / minDur).toInt() else 30
                s to listOf(24, 30, 60).filter { f -> f <= maxFps + 1 && fpsRanges.any { it.upper >= f && it.lower <= f } }
            }
            .filter { it.second.isNotEmpty() }

        /** A small YUV size for the segmenter (about 320 wide, 16:9). */
        fun smallYuv(): Size = map.getOutputSizes(android.graphics.ImageFormat.YUV_420_888)
            .filter { it.width * 9 == it.height * 16 && it.width >= 256 }
            .minByOrNull { it.width } ?: Size(640, 360)
    }

    val lenses: List<Lens> = manager.cameraIdList.mapNotNull { id ->
        val c = manager.getCameraCharacteristics(id)
        val facing = when (c.get(CameraCharacteristics.LENS_FACING)) {
            CameraMetadata.LENS_FACING_BACK -> "back"
            CameraMetadata.LENS_FACING_FRONT -> "front"
            else -> return@mapNotNull null
        }
        Lens(id, facing, c)
    }.distinctBy { it.facing }

    fun lens(facing: String): Lens = lenses.firstOrNull { it.facing == facing } ?: lenses.first()

    /**
     * Opens (or reopens) the camera for [facing] streaming into [target] at
     * [fps], plus [extra] (the segmenter's reader) when given. Runs on the
     * camera thread; [then] runs once the session is live.
     */
    @SuppressLint("MissingPermission")
    fun start(facing: String, target: Surface, extra: Surface?, fps: Int, settings: CameraSettings, then: () -> Unit = {}) = handler.post {
        this.fps = fps
        val gen = ++generation
        val lens = lens(facing)
        val sameDevice = device != null && deviceFacing == lens.facing
        closeSession()
        if (!sameDevice) {
            device?.close()
            device = null
        }
        this.target = target
        this.extra = extra
        val begin = { d: CameraDevice -> createSession(d, settings, then) }
        val d = device
        if (d != null) {
            begin(d)
            return@post
        }
        try {
            manager.openCamera(lens.id, executor, object : CameraDevice.StateCallback() {
                override fun onOpened(cam: CameraDevice) {
                    if (gen != generation) {
                        cam.close()
                        return
                    }
                    device = cam
                    deviceFacing = lens.facing
                    begin(cam)
                }
                override fun onDisconnected(cam: CameraDevice) {
                    cam.close()
                    if (device == cam) device = null
                    onError?.invoke("Camera taken by another app")
                }
                override fun onError(cam: CameraDevice, error: Int) {
                    cam.close()
                    if (device == cam) device = null
                    onError?.invoke("Camera error $error")
                }
            })
        } catch (e: Exception) {
            onError?.invoke("Can't open the camera: ${e.message}")
        }
    }

    private fun createSession(d: CameraDevice, settings: CameraSettings, then: () -> Unit) {
        // An output can be gone by now (replaced by a newer start); that start
        // will set things up again, so just skip this one.
        val outs = try {
            // Manual exposure (Any light) makes a Pixel's logical camera stream from the
            // ultra wide even at 1x (a grainy crop): stream from the main lens directly.
            val pin = if (settings.antibanding == "any" && settings.zoom >= 1f) lens(deviceFacing).mainPhysical(manager) else null
            listOfNotNull(target, extra).map { s -> OutputConfiguration(s).also { o -> pin?.let { o.setPhysicalCameraId(it) } } }
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "output gone before the session: $e")
            return
        }
        val cfg = SessionConfiguration(SessionConfiguration.SESSION_REGULAR, outs, executor, object : CameraCaptureSession.StateCallback() {
            override fun onConfigured(s: CameraCaptureSession) {
                // A stop or a newer start may have closed this camera meanwhile.
                if (device !== d) {
                    runCatching { s.close() }
                    return
                }
                try {
                    session = s
                    request = d.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                        listOfNotNull(target, extra).forEach { addTarget(it) }
                    }
                } catch (e: Exception) {
                    Log.w(TAG, "camera gone while configuring: $e")
                    session = null
                    request = null
                    return
                }
                apply(settings)
                then()
            }
            override fun onConfigureFailed(s: CameraCaptureSession) {
                onError?.invoke("The camera refused this size or frame rate")
            }
        })
        try {
            d.createCaptureSession(cfg)
        } catch (e: Exception) {
            onError?.invoke("Camera session failed: ${e.message}")
        }
    }

    /** Applies live settings to the running session (no restart). */
    fun apply(s: CameraSettings) = handler.post { applyNow(s) }

    /** Time to read the rows of the stream's picture. */
    fun readoutNs(): Long = (rollingSkewNs * lens(deviceFacing.ifEmpty { "back" }).rowsShare).toLong()

    /** Re-applies the last settings (after the flicker logic changed shutter/ISO). */
    fun reapply() = handler.post { last?.let { applyNow(it) } }

    private fun applyNow(s: CameraSettings) {
        last = s
        val r = request ?: return
        val sess = session ?: return
        val lens = lens(deviceFacing)
        r.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO)
        r.set(CaptureRequest.CONTROL_ZOOM_RATIO, s.zoom.coerceIn(lens.zoomRange.lower, lens.zoomRange.upper))
        r.set(CaptureRequest.CONTROL_AE_ANTIBANDING_MODE, when (s.antibanding) {
            "50" -> CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_50HZ
            "60" -> CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_60HZ
            "off" -> CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_OFF
            else -> CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_AUTO
        })
        val frameNs = 1_000_000_000L / fps
        // A shutter as long as the frame halves the rate (the sensor needs a gap).
        val maxExp = frameNs - frameNs / 12
        val ov = manualOverride
        if (ov != null) {
            r.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_OFF)
            r.set(CaptureRequest.SENSOR_SENSITIVITY, ov.second.coerceIn(lens.iso.lower, lens.iso.upper))
            r.set(CaptureRequest.SENSOR_EXPOSURE_TIME, ov.first.coerceIn(lens.exposure.lower, minOf(lens.exposure.upper, maxExp)))
            r.set(CaptureRequest.SENSOR_FRAME_DURATION, frameNs)
        } else if (s.aeAuto || !lens.manualSensor) {
            r.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_ON)
            r.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, Range(fps, fps))
            r.set(CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION, s.ev)
            r.set(CaptureRequest.CONTROL_AE_LOCK, s.lock)
        } else {
            // Manual: the frame duration must be set too, or the sensor falls
            // back to its default (30 fps on a Pixel).
            r.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_OFF)
            r.set(CaptureRequest.SENSOR_SENSITIVITY, s.iso.coerceIn(lens.iso.lower, lens.iso.upper))
            r.set(CaptureRequest.SENSOR_EXPOSURE_TIME, s.shutterNs.coerceIn(lens.exposure.lower, minOf(lens.exposure.upper, maxExp)))
            r.set(CaptureRequest.SENSOR_FRAME_DURATION, frameNs)
        }
        if (s.afAuto || lens.minFocus <= 0f) {
            r.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO)
        } else {
            r.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_OFF)
            r.set(CaptureRequest.LENS_FOCUS_DISTANCE, s.focus.coerceIn(0f, lens.minFocus))
        }
        r.set(CaptureRequest.CONTROL_AWB_MODE, awbMode(if (s.awb in lens.awbModes) s.awb else "auto"))
        r.set(CaptureRequest.CONTROL_AWB_LOCK, s.lock && s.awb == "auto")
        r.set(CaptureRequest.FLASH_MODE, if (s.torch && lens.hasFlash) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF)
        r.set(CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE,
            if (s.stabilization && lens.stabilization) CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_ON else CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF)
        try {
            sess.setRepeatingRequest(r.build(), results, handler)
        } catch (e: Exception) {
            Log.w(TAG, "repeating request: $e")
        }
    }

    private fun closeSession() {
        runCatching { session?.close() }
        session = null
        request = null
    }

    fun stop() = handler.post {
        generation++
        closeSession()
        device?.close()
        device = null
        deviceFacing = ""
    }

    fun release() {
        stop()
        handler.post { thread.quitSafely() }
    }

    companion object { private const val TAG = "CameraEngine" }
}

/** Camera2's white balance mode for one of [CameraSettings.AWB_MODES]. */
fun awbMode(name: String) = when (name) {
    "daylight" -> CaptureRequest.CONTROL_AWB_MODE_DAYLIGHT
    "cloudy" -> CaptureRequest.CONTROL_AWB_MODE_CLOUDY_DAYLIGHT
    "shade" -> CaptureRequest.CONTROL_AWB_MODE_SHADE
    "tungsten" -> CaptureRequest.CONTROL_AWB_MODE_INCANDESCENT
    "fluorescent" -> CaptureRequest.CONTROL_AWB_MODE_FLUORESCENT
    "warm-fluorescent" -> CaptureRequest.CONTROL_AWB_MODE_WARM_FLUORESCENT
    "twilight" -> CaptureRequest.CONTROL_AWB_MODE_TWILIGHT
    else -> CaptureRequest.CONTROL_AWB_MODE_AUTO
}
