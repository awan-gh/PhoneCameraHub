package app.phonecamera

import android.content.Context
import org.json.JSONObject

/** What the PC asked the stream to be. Fixed for one stream connection. */
data class StreamParams(
    val facing: String = "back",
    val width: Int = 1920,
    val height: Int = 1080,
    val fps: Int = 30,
    val hevc: Boolean = false,
    /** kbit/s; 0 = pick one for the size and rate. */
    val bitrate: Int = 0,
) {
    /** Bits per second actually used. 1080p60 gets ~14 Mbit/s HEVC / ~20 H.264: plenty
     *  for a webcam and kind to a phone's Wi-Fi. */
    fun bitsPerSecond(): Int {
        if (bitrate > 0) return bitrate * 1000
        val base = if (hevc) 14_000_000.0 else 20_000_000.0
        val scale = (width.toDouble() * height * fps) / (1920.0 * 1080 * 60)
        return (base * scale).coerceIn(2_000_000.0, 50_000_000.0).toInt()
    }
}

/**
 * Live camera settings. Changed from the phone or the PC (PATCH /v1/control),
 * applied without restarting the stream, and remembered between launches.
 */
data class CameraSettings(
    val facing: String = "back",
    val zoom: Float = 1f,
    val torch: Boolean = false,
    val ev: Int = 0,
    val aeAuto: Boolean = true,
    val iso: Int = 400,
    val shutterNs: Long = 10_000_000L,
    val afAuto: Boolean = true,
    /** Diopters (1 / metres); 0 = infinity. */
    val focus: Float = 2f,
    /** "auto", "50", "60" or "off": the mains frequency auto exposure avoids.
     *  "any": measure the light's own pulse rate and expose in step with it. */
    val antibanding: String = "auto",
    val greenScreen: Boolean = false,
    /** Portrait mode: background blur strength, 0 (off) to 100. Green screen wins when both are on. */
    val blur: Int = 0,
    val stabilization: Boolean = false,
    /** Auto exposure and white balance frozen where they are (no pumping as
     *  the scene changes). */
    val lock: Boolean = false,
    /** Camera white balance: auto or one of its presets. */
    val awb: String = "auto",
    /** Look, applied on the phone's GPU after the camera, -100..100 (0 = none). */
    val warmth: Int = 0,
    val tint: Int = 0,
    val saturation: Int = 0,
    val contrast: Int = 0,
    /** Degrees, -180..180. */
    val hue: Int = 0,
) {
    fun toJson(): JSONObject = JSONObject()
        .put("facing", facing).put("zoom", zoom.toDouble()).put("torch", torch).put("ev", ev)
        .put("aeAuto", aeAuto).put("iso", iso).put("shutterNs", shutterNs).put("afAuto", afAuto)
        .put("focus", focus.toDouble()).put("antibanding", antibanding).put("greenScreen", greenScreen).put("blur", blur)
        .put("stabilization", stabilization).put("lock", lock)
        .put("awb", awb).put("warmth", warmth).put("tint", tint).put("saturation", saturation)
        .put("contrast", contrast).put("hue", hue)

    /** Applies the fields present in [j] (a control patch or saved settings). */
    fun merge(j: JSONObject): CameraSettings {
        var s = this
        if (j.has("facing")) s = s.copy(facing = if (j.getString("facing") == "front") "front" else "back")
        if (j.has("zoom")) s = s.copy(zoom = j.getDouble("zoom").toFloat())
        if (j.has("torch")) s = s.copy(torch = j.getBoolean("torch"))
        if (j.has("ev")) s = s.copy(ev = j.getInt("ev"))
        if (j.has("aeAuto")) s = s.copy(aeAuto = j.getBoolean("aeAuto"))
        if (j.has("iso")) s = s.copy(iso = j.getInt("iso"), aeAuto = j.optBoolean("aeAuto", false))
        if (j.has("shutterNs")) s = s.copy(shutterNs = j.getLong("shutterNs"), aeAuto = j.optBoolean("aeAuto", false))
        if (j.has("afAuto")) s = s.copy(afAuto = j.getBoolean("afAuto"))
        if (j.has("focus")) {
            // CameraPhone convention: focus 0 = back to autofocus.
            val f = j.getDouble("focus").toFloat()
            s = if (f <= 0f && !j.has("afAuto")) s.copy(afAuto = true) else s.copy(focus = f, afAuto = j.optBoolean("afAuto", false))
        }
        if (j.has("antibanding")) s = s.copy(antibanding = j.getString("antibanding").takeIf { it in listOf("auto", "50", "60", "off", "any") } ?: "auto")
        if (j.has("greenScreen")) s = s.copy(greenScreen = j.getBoolean("greenScreen"))
        if (j.has("blur")) s = s.copy(blur = j.getInt("blur").coerceIn(0, 100))
        if (j.has("stabilization")) s = s.copy(stabilization = j.getBoolean("stabilization"))
        if (j.has("lock")) s = s.copy(lock = j.getBoolean("lock"))
        if (j.has("awb")) s = s.copy(awb = j.getString("awb").takeIf { it in AWB_MODES } ?: "auto")
        if (j.has("warmth")) s = s.copy(warmth = j.getInt("warmth").coerceIn(-100, 100))
        if (j.has("tint")) s = s.copy(tint = j.getInt("tint").coerceIn(-100, 100))
        if (j.has("saturation")) s = s.copy(saturation = j.getInt("saturation").coerceIn(-100, 100))
        if (j.has("contrast")) s = s.copy(contrast = j.getInt("contrast").coerceIn(-100, 100))
        if (j.has("hue")) s = s.copy(hue = j.getInt("hue").coerceIn(-180, 180))
        return s
    }

    companion object {
        val AWB_MODES = listOf("auto", "daylight", "cloudy", "shade", "tungsten", "fluorescent", "warm-fluorescent", "twilight")

        fun load(ctx: Context): CameraSettings {
            val raw = ctx.getSharedPreferences("camera", Context.MODE_PRIVATE).getString("settings", null) ?: return CameraSettings()
            // The flashlight never comes back on by itself.
            return runCatching { CameraSettings().merge(JSONObject(raw)).copy(torch = false) }.getOrDefault(CameraSettings())
        }

        fun save(ctx: Context, s: CameraSettings) {
            ctx.getSharedPreferences("camera", Context.MODE_PRIVATE).edit().putString("settings", s.toJson().toString()).apply()
        }
    }
}
