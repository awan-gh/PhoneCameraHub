package app.phonecamera

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.MediaCodecList
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.content.IntentFilter
import android.os.BatteryManager
import android.os.Binder
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.view.OrientationEventListener
import android.view.Surface
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.net.NetworkInterface

/** What the screen shows. */
data class UiState(
    val settings: CameraSettings = CameraSettings(),
    /** A PC is pulling the stream. */
    val streaming: Boolean = false,
    /** The PC says this phone is the webcam on air (tally). */
    val onAir: Boolean = false,
    val params: StreamParams? = null,
    val fps: Int = 0,
    val mbps: Float = 0f,
    val address: String = "",
    /** A VPN is on: it usually keeps the PC from reaching this phone. */
    val vpn: Boolean = false,
    val error: String? = null,
    /** Flicker-free exposure status ("Light pulses at 360 Hz · …"). */
    val flicker: String = "",
)

/**
 * Runs the camera, encoder, GL pipeline and server as a camera foreground
 * service: started while the app is on screen, it keeps streaming with the
 * screen off or locked. The camera runs only while a PC streams or the
 * preview is showing.
 */
class CameraService : Service(), CameraHost {
    inner class LocalBinder : Binder() { val service get() = this@CameraService }

    private lateinit var engine: CameraEngine
    private lateinit var gl: GlPipeline
    private lateinit var server: Server
    private var encoder: Encoder? = null
    private var segmenter: Segmenter? = null
    private var tap: FrameTap? = null
    /** Camera and rate the flicker result belongs to. */
    private var flickerKey = ""
    /** Any light measures only when asked: chosen, or Measure again. Never on other changes. */
    private var measureWanted = false
    private val flicker = Flicker { exp, iso ->
        engine.manualOverride = exp to iso
        engine.reapply()
    }
    private var sink: StreamSink? = null
    private var preview: Surface? = null
    private var previewSize = 0 to 0
    /** What the camera is configured for right now (stream or preview). */
    private var running: StreamParams? = null
    private var wake: PowerManager.WakeLock? = null
    private var wifi: WifiManager.WifiLock? = null
    private lateinit var orientation: OrientationEventListener
    private val lock = Any()
    private val cameraSurface by lazy { Surface(gl.cameraTexture) }
    @Volatile private var deviceDeg = 270

    /** The camera's transform makes the picture upright for a phone held
     *  upright; turn it by however far the phone is turned from that (the
     *  front camera sees the turn mirrored). */
    private fun updateRotation() {
        val lens = engine.lens(running?.facing ?: settings.facing)
        val deg = deviceDeg
        val r = if (lens.facing == "front") (360 - deg) % 360 else deg
        if (r != gl.rotation) gl.rotation = r
    }

    /** The full turn from the raw sensor picture (what the segmenter sees). */
    private fun sensorRotation(): Int {
        val lens = engine.lens(running?.facing ?: settings.facing)
        return (gl.rotation + lens.sensorOrientation) % 360
    }

    private val _state = MutableStateFlow(UiState())
    val state: StateFlow<UiState> = _state
    private var settings: CameraSettings
        get() = _state.value.settings
        set(v) { _state.value = _state.value.copy(settings = v) }

    private var frames = 0
    private var lastTick = System.nanoTime()
    private var lastBytes = 0L

    override fun onBind(intent: Intent?): IBinder = LocalBinder()

    override fun onCreate() {
        super.onCreate()
        startForegroundNow()
        engine = CameraEngine(this)
        engine.onError = { e -> _state.value = _state.value.copy(error = e) }
        gl = GlPipeline()
        gl.onFrameDrawn = { countFrame() }
        settings = CameraSettings.load(this)
        applyBackground(settings)
        applyLook(settings)
        server = Server(this, this)
        server.start()
        // The picture stays upright whichever way the phone is held.
        orientation = object : OrientationEventListener(this) {
            override fun onOrientationChanged(deg: Int) {
                if (deg == ORIENTATION_UNKNOWN) return
                deviceDeg = ((deg + 45) / 90 * 90) % 360
                updateRotation()
            }
        }
        orientation.enable()
        refreshNet()
        // Wi-Fi changes and VPNs coming and going: keep the address and the VPN warning current.
        val all = NetworkRequest.Builder().removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build()
        getSystemService(ConnectivityManager::class.java).registerNetworkCallback(all, netCallback)
    }

    private val netCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = refreshNet()
        override fun onLost(network: Network) = refreshNet()
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = refreshNet()
    }

    private fun refreshNet() {
        val cm = getSystemService(ConnectivityManager::class.java)
        @Suppress("DEPRECATION")
        val vpn = cm.allNetworks.any { cm.getNetworkCapabilities(it)?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true }
        _state.value = _state.value.copy(address = localAddress(), vpn = vpn)
    }

    // Not sticky: Android won't let a camera service start again while the app
    // isn't on screen, so a restart after a crash would only crash again.
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int = START_NOT_STICKY

    private fun startForegroundNow() {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel("camera", "Camera", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val n = Notification.Builder(this, "camera")
            .setContentTitle("Phone Camera")
            .setContentText("Ready for the PC at ${localAddress()}")
            .setSmallIcon(android.R.drawable.presence_video_online)
            .setContentIntent(open)
            .setOngoing(true)
            .build()
        try {
            startForeground(1, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA)
        } catch (e: Exception) {
            // Started from the background (not allowed for the camera): give up quietly.
            stopSelf()
        }
    }

    override fun onDestroy() {
        runCatching { getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(netCallback) }
        orientation.disable()
        server.stop()
        sink?.close()
        stopCamera()
        engine.release()
        gl.release()
        super.onDestroy()
    }

    // ---- camera lifecycle

    /** (Re)starts the camera for [p], keeping the encoder when only the lens changed. */
    private fun startCamera(p: StreamParams, withEncoder: Boolean) {
        val needEncoder = withEncoder && (encoder?.params != p.copy(facing = encoder?.params?.facing ?: p.facing))
        if (!withEncoder || needEncoder) {
            gl.setEncoder(null, 0, 0)
            encoder?.release()
            encoder = null
        }
        if (withEncoder && encoder == null) {
            val e = Encoder(p) { data, pts, key -> sink?.offer(data, pts, key) }
            encoder = e
            gl.setEncoder(e.surface, p.width, p.height)
        }
        gl.setCameraSize(p.width, p.height)
        // The old analysis output is closed on the camera thread, after the
        // session that used it (closed by the start below) is gone.
        val oldTap = tap; val oldSeg = segmenter
        tap = null; segmenter = null
        flicker.stop()
        // Same camera with a result: keep its shutter from the first frame (no auto exposure jump).
        val resume = settings.antibanding == "any" && !measureWanted && flickerKey == p.facing
        if (!resume) engine.manualOverride = null
        val lens = engine.lens(p.facing)
        val masks = needsMask(settings)
        if (masks) segmenter = Segmenter({ sensorRotation() }) { m, w, h -> gl.setMask(m, w, h) }
        val anyLight = settings.antibanding == "any" && lens.manualSensor
        // The small analysis copy is always attached (it costs little), so turning green
        // screen / portrait on or off never restarts the camera (which reset exposure).
        val sz = lens.smallYuv()
        tap = FrameTap(sz.width, sz.height, engine.handler, { flicker }, { segmenter }, { engine.readoutNs() })
        running = p
        updateRotation()
        engine.start(p.facing, cameraSurface, tap?.reader?.surface, p.fps, settings.copy(facing = p.facing)) {
            encoder?.requestKeyframe()
            // A measurement: let auto exposure settle, then measure from there.
            if (anyLight) {
                if (measureWanted) engine.handler.postDelayed({ startFlicker() }, 1500) else startFlicker()
            }
        }
        engine.handler.post { oldTap?.close(); oldSeg?.close() }
        holdLocks(withEncoder)
    }

    private fun closeTap() {
        flicker.stop()
        engine.manualOverride = null
        val t = tap; val s = segmenter
        tap = null; segmenter = null
        engine.handler.post { t?.close(); s?.close() }
    }

    private fun needsMask(s: CameraSettings) = s.greenScreen || s.blur > 0

    private fun applyBackground(s: CameraSettings) {
        gl.greenScreen = s.greenScreen
        gl.blur = s.blur / 100f
    }


    private fun startFlicker() {
        val p = running ?: return
        if (settings.antibanding != "any") return
        val lens = engine.lens(p.facing)
        if (!lens.manualSensor) return
        // Per camera only: a new size or frame rate from the PC keeps the measured shutter.
        val key = p.facing
        if (key == flickerKey && flicker.resume(p.fps)) return
        // No result to go back to and not asked to measure: auto exposure stays.
        if (!measureWanted) {
            // A measurement cut short leaves no result: drop its last trial shutter.
            if (engine.manualOverride != null) { engine.manualOverride = null; engine.reapply() }
            return
        }
        measureWanted = false
        flickerKey = key
        val iso = engine.resultIso.takeIf { it > 0 } ?: 400
        val exp = engine.resultExposureNs.takeIf { it > 0 } ?: (1_000_000_000L / p.fps)
        flicker.start(p.fps, lens.iso.lower, lens.iso.upper, iso, exp, settings.ev)
    }

    private fun stopCamera() {
        engine.stop()
        gl.setEncoder(null, 0, 0)
        encoder?.release()
        encoder = null
        closeTap()
        running = null
        holdLocks(false)
    }

    /** While streaming: keep the CPU awake and the Wi-Fi radio out of power save. */
    private fun holdLocks(on: Boolean) {
        if (on) {
            if (wake == null) wake = getSystemService(PowerManager::class.java)
                .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "phonecamera:stream").apply { acquire() }
            if (wifi == null) wifi = getSystemService(WifiManager::class.java)
                .createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "phonecamera").apply { setReferenceCounted(false); acquire() }
        } else {
            wake?.let { if (it.isHeld) it.release() }
            wake = null
            wifi?.let { if (it.isHeld) it.release() }
            wifi = null
        }
    }

    /** Camera for the preview alone (no PC streaming). */
    private fun previewParams() = StreamParams(facing = settings.facing)

    private fun refreshCamera() {
        val s = sink
        when {
            s != null && !s.closed -> startCamera(_state.value.params!!.copy(facing = settings.facing), true)
            preview != null -> startCamera(previewParams(), false)
            else -> stopCamera()
        }
    }

    fun lens(facing: String) = engine.lens(facing)

    private fun applyLook(s: CameraSettings) {
        gl.look = floatArrayOf(s.warmth / 100f, s.tint / 100f, s.saturation / 100f, s.contrast / 100f, Math.toRadians(s.hue.toDouble()).toFloat())
    }

    // ---- preview (from the activity)

    fun setPreview(surface: Surface?, w: Int, h: Int) = synchronized(lock) {
        preview = surface
        previewSize = w to h
        gl.setPreview(surface, w, h)
        if (surface != null && running == null) refreshCamera()
        if (surface == null && sink == null) stopCamera()
    }

    // ---- CameraHost (the PC)

    override fun startStream(p: StreamParams, sink: StreamSink) = synchronized(lock) {
        this.sink?.close()
        this.sink = sink
        sink.onNeedKeyframe = { encoder?.requestKeyframe() }
        // The PC's lens choice wins over the phone's.
        settings = settings.copy(facing = p.facing)
        _state.value = _state.value.copy(streaming = true, params = p, error = null)
        startCamera(p, true)
    }

    override fun streamEnded(sink: StreamSink) = synchronized(lock) {
        if (this.sink !== sink) return
        this.sink = null
        _state.value = _state.value.copy(streaming = false, onAir = false, params = null, fps = 0, mbps = 0f)
        if (preview != null) startCamera(previewParams(), false) else stopCamera()
    }

    override fun control(patch: JSONObject) {
        update { it.merge(patch) }
        if (patch.optBoolean("flickerRemeasure")) remeasureFlicker()
        if (patch.has("flickerShutterNs")) setFlickerShutter(patch.getLong("flickerShutterNs"))
    }

    fun flickerExpNs() = if (flicker.phase == Flicker.Phase.Run) flicker.expNs else 0L
    fun flickerMaxNs() = flicker.frameTimeNs

    /** Any light: nudge the measured shutter by hand (on the camera thread, where the measuring runs). */
    fun setFlickerShutter(ns: Long) {
        engine.handler.post { flicker.setShutter(ns) }
    }

    /** Any light: forget the result and measure the light again (back to auto exposure first). */
    fun remeasureFlicker() {
        synchronized(lock) {
            if (settings.antibanding != "any" || running == null) return
            flickerKey = ""
            measureWanted = true
            flicker.stop()
            engine.manualOverride = null
            engine.reapply()
            // Let auto exposure settle, then measure from there.
            engine.handler.postDelayed({ synchronized(lock) { startFlicker() } }, 1500)
        }
    }

    override fun tally(state: String) {
        _state.value = _state.value.copy(onAir = state == "live")
    }

    /** A settings change from the phone or the PC. */
    fun update(f: (CameraSettings) -> CameraSettings) = synchronized(lock) {
        val old = settings
        val new = f(old)
        settings = new
        CameraSettings.save(this, new)
        applyBackground(new)
        applyLook(new)
        if (new.ev != old.ev) flicker.setEv(new.ev)
        val anyChanged = (new.antibanding == "any") != (old.antibanding == "any")
        // Choosing Any light again measures afresh (the lights may have changed).
        if (anyChanged && new.antibanding == "any") {
            flickerKey = ""
            measureWanted = true
        }
        if (needsMask(new) != needsMask(old) && running != null) {
            // Effects on/off: only the segmenter starts or stops; the camera keeps running.
            val prev = segmenter
            segmenter = if (needsMask(new)) Segmenter({ sensorRotation() }) { m, w, h -> gl.setMask(m, w, h) } else null
            engine.handler.post { prev?.close() }
        }
        // Under Any light the stream is pinned to the main lens at 1x and up (see CameraEngine).
        val pinChanged = new.antibanding == "any" && (new.zoom >= 1f) != (old.zoom >= 1f)
        if (new.facing != old.facing || anyChanged || pinChanged ||
            (new.antibanding == "any" && new.aeAuto && !old.aeAuto)) {
            // A different camera or an extra output: reconfigure (the stream keeps going).
            if (running != null) refreshCamera()
        } else {
            engine.apply(new)
        }
    }

    /** Video encoders this phone has (every Android phone has H.264). */
    private val codecs by lazy {
        val hevc = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { c ->
            c.isEncoder && c.supportedTypes.any { it.equals("video/hevc", true) }
        }
        if (hevc) listOf("h264", "hevc") else listOf("h264")
    }

    override fun capabilities(): JSONObject {
        val manual = engine.lenses.any { it.manualSensor }
        val lenses = JSONArray()
        for (l in engine.lenses) {
            val res = JSONArray()
            for ((size, rates) in l.sizes()) {
                res.put(JSONObject().put("width", size.width).put("height", size.height).put("fps", JSONArray(rates)))
            }
            lenses.put(JSONObject()
                .put("id", l.facing).put("facing", l.facing)
                .put("label", if (l.facing == "back") "Back" else "Front")
                .put("minZoom", l.zoomRange.lower.toDouble()).put("maxZoom", l.zoomRange.upper.toDouble())
                .put("isoMin", l.iso.lower).put("isoMax", l.iso.upper)
                .put("expMinNs", l.exposure.lower).put("expMaxNs", l.exposure.upper)
                .put("minFocus", l.minFocus.toDouble())
                .put("hasFlash", l.hasFlash)
                .put("manualSensor", l.manualSensor).put("stabilization", l.stabilization)
                .put("awb", JSONArray(l.awbModes))
                .put("resolutions", res))
        }
        return JSONObject()
            .put("app", "PhoneCamera").put("version", 1)
            .put("deviceModel", "${Build.MANUFACTURER.replaceFirstChar { it.uppercase() }} ${Build.MODEL}")
            .put("codecs", JSONArray(codecs))
            .put("greenScreen", true).put("portrait", true)
            // Any light needs the shutter set by hand.
            .put("antibanding", JSONArray(listOf("auto", "50", "60", "off") + if (manual) listOf("any") else emptyList()))
            .put("manualSensor", manual)
            .put("stabilization", engine.lenses.any { it.stabilization })
            .put("awb", JSONArray(CameraSettings.AWB_MODES.filter { m -> engine.lenses.any { m in it.awbModes } }))
            .put("look", true)
            .put("lenses", lenses)
    }

    /** Battery percent, charging, battery temperature (°C) and Android's thermal status, for the PC's status line. */
    private fun power(j: JSONObject): JSONObject {
        val b = registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED)) ?: return j
        val scale = b.getIntExtra(BatteryManager.EXTRA_SCALE, 100).coerceAtLeast(1)
        val thermal = getSystemService(PowerManager::class.java).currentThermalStatus
        return j.put("battery", b.getIntExtra(BatteryManager.EXTRA_LEVEL, 0) * 100 / scale)
            .put("charging", b.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) != 0)
            .put("tempC", b.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, 0) / 10.0)
            .put("thermal", listOf("nominal", "light", "moderate", "severe", "critical", "emergency", "shutdown").getOrElse(thermal) { "nominal" })
    }

    override fun state(): JSONObject {
        val s = _state.value
        return power(settings.toJson())
            .put("streaming", s.streaming).put("onAir", s.onAir)
            .put("fps", s.fps).put("mbps", s.mbps.toDouble())
            .put("flicker", flicker.describe()).put("flickerHz", flicker.hz)
            .put("flickerLevel", flicker.level).put("flickerTarget", flicker.target)
            .put("flickerExpNs", if (flicker.phase == Flicker.Phase.Run) flicker.expNs else 0L).put("flickerMaxNs", flicker.frameTimeNs)
            .put("resultIso", engine.resultIso).put("resultExposureNs", engine.resultExposureNs)
    }

    private fun countFrame() {
        frames++
        val now = System.nanoTime()
        if (now - lastTick >= 1_000_000_000L) {
            val secs = (now - lastTick) / 1e9
            val bytes = sink?.bytesSent ?: 0L
            val mbps = if (bytes >= lastBytes) ((bytes - lastBytes) * 8 / secs / 1e6).toFloat() else 0f
            _state.value = _state.value.copy(fps = (frames / secs).toInt(), mbps = mbps, flicker = flicker.describe())
            frames = 0; lastTick = now; lastBytes = bytes
        }
    }

    companion object {
        fun localAddress(): String = runCatching {
            NetworkInterface.getNetworkInterfaces().toList()
                // Not a VPN's tunnel: its address isn't reachable from the PC.
                .filter { it.isUp && !it.isLoopback && !it.isPointToPoint && !it.name.startsWith("tun") }
                .flatMap { it.inetAddresses.toList() }
                .firstOrNull { it is Inet4Address && it.isSiteLocalAddress }?.hostAddress
        }.getOrNull() ?: ""

        fun start(ctx: Context) = ctx.startForegroundService(Intent(ctx, CameraService::class.java))
    }
}
