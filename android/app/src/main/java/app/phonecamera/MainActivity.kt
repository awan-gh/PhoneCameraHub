package app.phonecamera

import androidx.compose.material.icons.filled.BlurOn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.horizontalScroll
import android.Manifest
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Bundle
import android.os.IBinder
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.Icon
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlin.math.ln
import kotlin.math.exp
import kotlin.math.roundToInt

// LensLink's palette.
private val Accent = Color(0xFF3D7BFF)
private val LiveGreen = Color(0xFF30D158)
private val Amber = Color(0xFFFF9F0A)
private val IdleGrey = Color(0xFF8E8E93)
private val TallyRed = Color(0xFFFF3B30)
private val CameraYellow = Color(0xFFFFD60A)
private val Glass = Color(0x73000000)
private val GlassChip = Color(0x33FFFFFF)

class MainActivity : ComponentActivity() {
    private val service = MutableStateFlow<CameraService?>(null)
    private val conn = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, b: IBinder?) { service.value = (b as CameraService.LocalBinder).service }
        override fun onServiceDisconnected(name: ComponentName?) { service.value = null }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        immersive(true)
        val needed = arrayOf(Manifest.permission.CAMERA, Manifest.permission.POST_NOTIFICATIONS)
            .filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (needed.isEmpty()) begin() else requestPermissions(needed.toTypedArray(), 1)
        setContent { Root(service, ::setDark) }
    }

    override fun onRequestPermissionsResult(code: Int, perms: Array<String>, results: IntArray) {
        super.onRequestPermissionsResult(code, perms, results)
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) begin()
    }

    override fun onResume() {
        super.onResume()
        immersive(true)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        // Dialogs (the permission prompt) bring the bars back; hide them again.
        if (hasFocus) immersive(true)
    }

    private fun begin() {
        CameraService.start(this)
        bindService(Intent(this, CameraService::class.java), conn, Context.BIND_AUTO_CREATE)
    }

    override fun onDestroy() {
        runCatching { unbindService(conn) }
        super.onDestroy()
    }

    /** Full screen, no status or navigation bar (they come back with a swipe). */
    private fun immersive(on: Boolean) {
        val c = WindowInsetsControllerCompat(window, window.decorView)
        c.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        if (on) c.hide(WindowInsetsCompat.Type.systemBars()) else c.show(WindowInsetsCompat.Type.systemBars())
    }

    /** Dark (OLED) screen: all black, lowest backlight, nothing drawn. */
    private fun setDark(on: Boolean) {
        immersive(true)
        window.attributes = window.attributes.apply {
            screenBrightness = if (on) 0.01f else WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE
        }
        if (on) window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        else window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
    }
}

@Composable
private fun Root(serviceFlow: StateFlow<CameraService?>, setDark: (Boolean) -> Unit) {
    val service by serviceFlow.collectAsStateWithLifecycle()
    val svc = service ?: return Box(Modifier.fillMaxSize().background(Color.Black))
    val ui by svc.state.collectAsStateWithLifecycle()
    var dark by remember { mutableStateOf(false) }
    var tray by remember { mutableStateOf(false) }
    val ctx = androidx.compose.ui.platform.LocalContext.current
    val prefs = remember { ctx.getSharedPreferences("ui", android.content.Context.MODE_PRIVATE) }
    var autoDimSec by remember { mutableIntStateOf(prefs.getInt("autoDim", 30)) }
    var lastTouch by remember { mutableLongStateOf(System.currentTimeMillis()) }
    // Auto dim: while a PC streams, go dark after a while without touches
    // (saves the screen and keeps the phone cooler).
    LaunchedEffect(dark, ui.streaming, autoDimSec, lastTouch) {
        if (dark || !ui.streaming || autoDimSec <= 0) return@LaunchedEffect
        val wait = lastTouch + autoDimSec * 1000L - System.currentTimeMillis()
        if (wait > 0) kotlinx.coroutines.delay(wait)
        dark = true
        setDark(true)
    }

    // No background here: the preview SurfaceView shows through a hole in the
    // window, and anything painted on this box would cover it.
    Box(Modifier.fillMaxSize().pointerInput(Unit) {
        // Any touch restarts the auto-dim countdown (watched, never consumed).
        awaitPointerEventScope {
            while (true) {
                awaitPointerEvent(PointerEventPass.Initial)
                lastTouch = System.currentTimeMillis()
            }
        }
    }) {
        if (!dark) {
            Preview(svc)
            // Tally: red while this phone is the webcam on air, amber while a PC only streams it.
            val tally = when { ui.onAir -> TallyRed; ui.streaming -> Amber; else -> Color.Transparent }
            Box(Modifier.fillMaxSize().border(if (ui.onAir) 6.dp else 4.dp, tally))
            Overlay(svc, ui, tray, { tray = it }, onDark = { dark = true; setDark(true) }, autoDimSec = autoDimSec,
                setAutoDim = { autoDimSec = it; prefs.edit().putInt("autoDim", it).apply() })
        } else {
            DarkScreen(ui) { dark = false; lastTouch = System.currentTimeMillis(); setDark(false) }
        }
    }
}

@Composable
private fun Preview(svc: CameraService) {
    AndroidView(factory = { ctx ->
        SurfaceView(ctx).apply {
            holder.addCallback(object : SurfaceHolder.Callback {
                override fun surfaceCreated(h: SurfaceHolder) {}
                override fun surfaceChanged(h: SurfaceHolder, f: Int, w: Int, hgt: Int) = svc.setPreview(h.surface, w, hgt)
                override fun surfaceDestroyed(h: SurfaceHolder) = svc.setPreview(null, 0, 0)
            })
        }
    }, modifier = Modifier.fillMaxSize())
}

@Composable
private fun DarkScreen(ui: UiState, wake: () -> Unit) {
    var hint by remember { mutableStateOf(true) }
    // A new spot each time it shows, so nothing ever sits on the same pixels.
    var spot by remember { mutableStateOf(Alignment.Center) }
    val spots = listOf(Alignment.Center, Alignment.TopStart, Alignment.TopEnd, Alignment.BottomStart, Alignment.BottomEnd,
        Alignment.TopCenter, Alignment.BottomCenter, Alignment.CenterStart, Alignment.CenterEnd)
    LaunchedEffect(Unit) { kotlinx.coroutines.delay(2500); hint = false }
    Box(
        Modifier.fillMaxSize().background(Color.Black).padding(48.dp).pointerInput(Unit) {
            detectTapGestures(onDoubleTap = { wake() }, onTap = { spot = spots.random(); hint = true })
        },
    ) {
        AnimatedVisibility(hint, enter = fadeIn(), exit = fadeOut(), modifier = Modifier.align(spot)) {
            Text(
                (if (ui.streaming) "Live · " else "") + "Double-tap to wake",
                color = Color(0xFF3A3A3C), fontSize = 14.sp,
            )
        }
        LaunchedEffect(hint) { if (hint) { kotlinx.coroutines.delay(2500); hint = false } }
    }
}

@Composable
private fun Overlay(svc: CameraService, ui: UiState, tray: Boolean, setTray: (Boolean) -> Unit, onDark: () -> Unit, autoDimSec: Int, setAutoDim: (Int) -> Unit) {
    val s = ui.settings
    Box(Modifier.fillMaxSize().padding(horizontal = 20.dp, vertical = 14.dp)) {
        // Top bar: status pill (left), dark screen (right).
        Column(Modifier.align(Alignment.TopStart)) {
            StatusPill(ui)
            if (ui.vpn && !ui.streaming) Text(
                "A VPN is on, so the PC can't reach this phone. Turn it off, or exclude Phone Camera in the VPN's split tunneling.",
                color = Color.White, fontSize = 13.sp,
                modifier = Modifier.padding(top = 8.dp).widthIn(max = 320.dp).clip(RoundedCornerShape(12.dp)).background(Color(0xCC8A1C1C)).padding(10.dp),
            )
        }
        Row(Modifier.align(Alignment.TopEnd)) {
            RoundButton(Icons.Filled.DarkMode, "Dark screen", onClick = onDark)
        }
        ui.error?.let {
            Text(it, color = Color.White, fontSize = 13.sp,
                modifier = Modifier.align(Alignment.TopCenter).padding(top = 48.dp).clip(RoundedCornerShape(12.dp)).background(Color(0xCCFF453A)).padding(10.dp, 6.dp))
        }

        Column(Modifier.align(Alignment.BottomCenter), horizontalAlignment = Alignment.CenterHorizontally) {
            LensRow(svc, s)
            Spacer(Modifier.height(10.dp))
            if (tray) Tray(svc, s, onClose = { setTray(false) }, autoDimSec = autoDimSec, setAutoDim = setAutoDim)
            else RoundButton(Icons.Filled.KeyboardArrowUp, "Adjust", size = 36) { setTray(true) }
        }
    }
}

@Composable
private fun StatusPill(ui: UiState) {
    val (dot, word) = when {
        ui.streaming && ui.onAir -> LiveGreen to "Live"
        ui.streaming -> Amber to "Connected"
        else -> IdleGrey to "Waiting for PC"
    }
    Row(
        Modifier.clip(RoundedCornerShape(50)).background(Glass).padding(horizontal = 12.dp, vertical = 7.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.size(9.dp).clip(CircleShape).background(dot))
        Spacer(Modifier.width(8.dp))
        Text(word, color = Color.White, fontSize = 14.sp, fontWeight = FontWeight.SemiBold)
        val detail = if (ui.streaming && ui.params != null) {
            val p = ui.params
            "  ${p.height}p${p.fps} ${if (p.hevc) "HEVC" else "H.264"} · ${ui.fps} fps · ${"%.1f".format(ui.mbps)} Mb/s"
        } else if (ui.address.isNotEmpty()) "  ${ui.address}" else ""
        Text(detail, color = Color(0xFFBBBBBB), fontSize = 13.sp)
    }
}

/** Lens presets as zoom ratios (.6 ultra wide, 1 main, 2 crop), flashlight, green screen, portrait, switch side. */
@Composable
private fun LensRow(svc: CameraService, s: CameraSettings) {
    val lens = remember(s.facing) { runCatching { svc.lens(s.facing) }.getOrNull() }
    val min = lens?.zoomRange?.lower ?: 1f
    val max = lens?.zoomRange?.upper ?: 1f
    val presets = buildList {
        if (min < 0.95f) add(min)
        add(1f)
        if (max >= 2f && s.facing == "back") add(2f)
    }
    Row(verticalAlignment = Alignment.CenterVertically) {
        RoundButton(Icons.Filled.Cameraswitch, "Switch camera") {
            svc.update { it.copy(facing = if (it.facing == "back") "front" else "back", zoom = 1f, torch = false) }
        }
        Spacer(Modifier.width(12.dp))
        if (lens?.hasFlash == true) {
            RoundButton(if (s.torch) Icons.Filled.FlashOn else Icons.Filled.FlashOff, "Flashlight", active = s.torch) {
                svc.update { it.copy(torch = !it.torch) }
            }
            Spacer(Modifier.width(8.dp))
        }
        Row(Modifier.clip(RoundedCornerShape(50)).background(Glass).padding(4.dp), verticalAlignment = Alignment.CenterVertically) {
            // The preset nearest the live zoom is the active one and shows the zoom itself.
            val active = presets.minByOrNull { kotlin.math.abs(ln(s.zoom / it)) } ?: 1f
            for (p in presets) {
                val on = p == active
                val label = if (on) "${fmt(s.zoom)}×" else fmt(p)
                Box(
                    Modifier.padding(2.dp).size(if (on) 40.dp else 32.dp).clip(CircleShape)
                        .background(Color(0x55000000)).clickable { svc.update { it.copy(zoom = p) } },
                    contentAlignment = Alignment.Center,
                ) {
                    Text(label, color = if (on) CameraYellow else Color.White, fontSize = if (on) 12.sp else 11.sp, fontWeight = FontWeight.SemiBold)
                }
            }
        }
        Spacer(Modifier.width(8.dp))
        RoundButton(Icons.Filled.PersonOutline, "Green screen", active = s.greenScreen) {
            svc.update { it.copy(greenScreen = !it.greenScreen) }
        }
        Spacer(Modifier.width(8.dp))
        RoundButton(Icons.Filled.BlurOn, "Portrait", active = s.blur > 0 && !s.greenScreen) {
            svc.update { if (it.blur > 0 && !it.greenScreen) it.copy(blur = 0) else it.copy(blur = if (it.blur > 0) it.blur else 60, greenScreen = false) }
        }
    }
}

private fun fmt(z: Float): String {
    val r = (z * 10).roundToInt() / 10f
    val t = if (r == r.toInt().toFloat()) r.toInt().toString() else r.toString()
    return if (t.startsWith("0.")) t.substring(1) else t
}

private enum class Chip(val label: String) { Zoom("Zoom"), Focus("Focus"), Ev("EV"), Iso("ISO"), Shutter("Shutter"), Wb("WB"), Look("Look"), Background("Background"), Flicker("Flicker"), Screen("Screen") }

private val AWB_LABELS = listOf("Auto" to "auto", "Daylight" to "daylight", "Cloudy" to "cloudy", "Shade" to "shade", "Tungsten" to "tungsten", "Fluorescent" to "fluorescent")

private val SHUTTERS = listOf(25, 30, 50, 60, 100, 120, 200, 250, 500, 1000)

@Composable
private fun Tray(svc: CameraService, s: CameraSettings, onClose: () -> Unit, autoDimSec: Int, setAutoDim: (Int) -> Unit) {
    var chip by remember { mutableStateOf(Chip.Zoom) }
    val lens = remember(s.facing) { runCatching { svc.lens(s.facing) }.getOrNull() }
    Column(
        // Fixed width: the chips stay put whichever tab is open.
        Modifier.fillMaxWidth(0.95f).widthIn(max = 640.dp).clip(RoundedCornerShape(16.dp)).background(Color(0xB3000000)).padding(12.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        // Only what this camera can do: no ISO/shutter without manual sensor control, no focus on fixed-focus lenses.
        val chips = Chip.entries.filter { c ->
            when (c) {
                Chip.Iso, Chip.Shutter -> lens?.manualSensor != false
                Chip.Focus -> (lens?.minFocus ?: 1f) > 0f
                else -> true
            }
        }
        Row(Modifier.horizontalScroll(rememberScrollState()), verticalAlignment = Alignment.CenterVertically) {
            for (c in chips) {
                val auto = when (c) { Chip.Focus -> s.afAuto; Chip.Iso, Chip.Shutter -> s.aeAuto; Chip.Wb -> s.awb == "auto"; Chip.Flicker -> s.antibanding == "auto"; else -> false }
                Box {
                    Text(c.label, color = if (c == chip) Color.Black else Color.White, fontSize = 13.sp,
                        modifier = Modifier.padding(3.dp).clip(RoundedCornerShape(50)).background(if (c == chip) Color.White else GlassChip)
                            .clickable { chip = c }.padding(horizontal = 12.dp, vertical = 6.dp))
                    if (auto) Text("A", color = Color.Black, fontSize = 8.sp, fontWeight = FontWeight.Bold,
                        modifier = Modifier.align(Alignment.TopEnd).clip(CircleShape).background(CameraYellow).padding(horizontal = 3.dp))
                }
            }
            Spacer(Modifier.width(6.dp))
            RoundButton(Icons.Filled.KeyboardArrowDown, "Close", size = 30, onClick = onClose)
        }
        Spacer(Modifier.height(8.dp))
        when (chip) {
            Chip.Zoom -> {
                val min = lens?.zoomRange?.lower ?: 1f
                val max = (lens?.zoomRange?.upper ?: 1f).coerceAtMost(10f)
                // Log scale, like the Camera app's dial.
                Dial("${fmt(s.zoom)}×", ln(s.zoom), ln(min)..ln(max)) { v -> svc.update { it.copy(zoom = exp(v)) } }
            }
            Chip.Focus -> {
                AutoRow("Autofocus", s.afAuto) { a -> svc.update { it.copy(afAuto = a) } }
                if (!s.afAuto) {
                    val maxD = lens?.minFocus ?: 10f
                    val cm = if (s.focus <= 0.01f) "∞" else "${(100 / s.focus).roundToInt()} cm"
                    Dial(cm, s.focus, 0f..maxD) { v -> svc.update { it.copy(focus = v, afAuto = false) } }
                }
            }
            Chip.Ev -> {
                Dial("Brightness %+d".format(s.ev), s.ev.toFloat(), -12f..12f, steps = 23) { v -> svc.update { it.copy(ev = v.roundToInt()) } }
                if (!s.aeAuto) Note("Brightness steers auto exposure: with manual ISO/shutter it does nothing.")
                ChoiceRow(listOf("Follow the scene" to false, "Lock exposure & colour" to true), s.lock) { v -> svc.update { it.copy(lock = v) } }
                Note("Lock stops the picture brightening and darkening as you move: set it while the shot looks right.")
            }
            Chip.Iso -> {
                AutoRow("Auto exposure", s.aeAuto) { a -> svc.update { it.copy(aeAuto = a) } }
                if (!s.aeAuto) {
                    val lo = (lens?.iso?.lower ?: 50).toFloat(); val hi = (lens?.iso?.upper ?: 3200).toFloat()
                    Dial("ISO ${s.iso}", ln(s.iso.toFloat()), ln(lo)..ln(hi)) { v -> svc.update { it.copy(iso = exp(v).roundToInt(), aeAuto = false) } }
                }
            }
            Chip.Shutter -> {
                AutoRow("Auto exposure", s.aeAuto) { a -> svc.update { it.copy(aeAuto = a) } }
                if (!s.aeAuto) ChoiceRow(SHUTTERS.map { "1/$it" to (1_000_000_000L / it) }, s.shutterNs) { ns -> svc.update { it.copy(shutterNs = ns, aeAuto = false) } }
                Note("Under flickering lights pick 1/100 (50 Hz mains) or 1/120 (60 Hz). Faster than the frame rate keeps 60 fps.")
            }
            Chip.Wb -> {
                ChoiceRow(AWB_LABELS.filter { lens == null || it.second in lens.awbModes }, s.awb) { v -> svc.update { it.copy(awb = v) } }
                Dial("Warmth %+d".format(s.warmth), s.warmth.toFloat(), -100f..100f) { v -> svc.update { it.copy(warmth = v.roundToInt()) } }
                Dial("Tint %+d".format(s.tint), s.tint.toFloat(), -100f..100f) { v -> svc.update { it.copy(tint = v.roundToInt()) } }
            }
            Chip.Look -> {
                Dial("Saturation %+d".format(s.saturation), s.saturation.toFloat(), -100f..100f) { v -> svc.update { it.copy(saturation = v.roundToInt()) } }
                Dial("Contrast %+d".format(s.contrast), s.contrast.toFloat(), -100f..100f) { v -> svc.update { it.copy(contrast = v.roundToInt()) } }
                Dial("Hue %+d°".format(s.hue), s.hue.toFloat(), -180f..180f) { v -> svc.update { it.copy(hue = v.roundToInt()) } }
                ChoiceRow(listOf("Reset look" to true), false) { _ -> svc.update { it.copy(warmth = 0, tint = 0, saturation = 0, contrast = 0, hue = 0) } }
            }
            Chip.Background -> {
                val mode = when { s.greenScreen -> "green"; s.blur > 0 -> "blur"; else -> "off" }
                ChoiceRow(listOf("Off" to "off", "Green screen" to "green", "Portrait blur" to "blur"), mode) { v ->
                    svc.update {
                        when (v) {
                            "green" -> it.copy(greenScreen = true)
                            "blur" -> it.copy(greenScreen = false, blur = if (it.blur > 0) it.blur else 60)
                            else -> it.copy(greenScreen = false, blur = 0)
                        }
                    }
                }
                if (mode == "blur") Dial("Blur ${s.blur}", s.blur.toFloat(), 1f..100f) { v -> svc.update { it.copy(blur = v.roundToInt()) } }
                if (mode == "off") Note("Green screen replaces everything behind you with chroma green (key it in OBS); portrait blurs it. Both run on the phone.")
            }
            Chip.Screen -> {
                Text("Dim the screen while streaming after", color = Color.White, fontSize = 13.sp)
                ChoiceRow(listOf("15 s" to 15, "30 s" to 30, "1 min" to 60, "5 min" to 300, "Never" to 0), autoDimSec, setAutoDim)
                Note("The dark screen is pure black at the lowest backlight: the phone stays cooler and the stream keeps going. Double-tap to wake. You can also lock the phone; streaming continues.")
            }
            Chip.Flicker -> {
                // Any light sets the shutter by hand: only on cameras that allow it.
                val modes = listOf("Any light" to "any", "Mains" to "auto", "50 Hz" to "50", "60 Hz" to "60", "Off" to "off")
                ChoiceRow(modes.filter { it.second != "any" || lens?.manualSensor != false }, s.antibanding) { v -> svc.update { it.copy(antibanding = v, aeAuto = true) } }
                val st by svc.state.collectAsStateWithLifecycle()
                if (s.antibanding == "any" && st.flicker.isNotEmpty()) Text(st.flicker, color = CameraYellow, fontSize = 13.sp, modifier = Modifier.padding(top = 6.dp))
                // Still rolling (or the lights changed)? Measure again.
                if (s.antibanding == "any") ChoiceRow(listOf("Measure again" to true), false) { _ -> svc.remeasureFlicker() }
                // Fine-tune by hand: slide until the lines stop (log scale, 1/500 s to the frame time).
                val exp = svc.flickerExpNs()
                if (s.antibanding == "any" && exp > 0) {
                    val maxNs = svc.flickerMaxNs().toFloat()
                    Dial("Shutter 1/%.0f s (%.2f ms)".format(1e9 / exp, exp / 1e6), ln(exp.toFloat()), ln(2_000_000f)..ln(maxNs)) { v ->
                        svc.setFlickerShutter(exp(v).toLong())
                    }
                }
                Note(if (s.antibanding == "any") "Measures how fast your lights pulse (LED panels have their own rate) and keeps the shutter in step with it; brightness follows the scene through ISO."
                     else "Mains: auto exposure keeps in step with 50/60 Hz mains lighting. For LED panels with rolling bands, choose Any light.")
            }
        }
    }
}

@Composable
private fun Dial(readout: String, value: Float, range: ClosedFloatingPointRange<Float>, steps: Int = 0, onChange: (Float) -> Unit) {
    Column(horizontalAlignment = Alignment.CenterHorizontally) {
        Text(readout, color = CameraYellow, fontSize = 15.sp, fontWeight = FontWeight.SemiBold)
        Slider(
            value = value.coerceIn(range.start, range.endInclusive), onValueChange = onChange, valueRange = range, steps = steps,
            modifier = Modifier.widthIn(max = 420.dp).fillMaxWidth(0.9f),
            colors = SliderDefaults.colors(thumbColor = CameraYellow, activeTrackColor = CameraYellow, inactiveTrackColor = Color(0x55FFFFFF)),
        )
    }
}

@Composable
private fun AutoRow(label: String, on: Boolean, set: (Boolean) -> Unit) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Text(label, color = Color.White, fontSize = 13.sp)
        Spacer(Modifier.width(10.dp))
        ChoiceRow(listOf("Auto" to true, "Manual" to false), on, set)
    }
}

@Composable
private fun <T> ChoiceRow(items: List<Pair<String, T>>, current: T, pick: (T) -> Unit) {
    Row {
        for ((label, v) in items) {
            val on = v == current
            Text(label, color = if (on) Color.Black else Color.White, fontSize = 13.sp,
                modifier = Modifier.padding(3.dp).clip(RoundedCornerShape(50)).background(if (on) CameraYellow else GlassChip)
                    .clickable { pick(v) }.padding(horizontal = 12.dp, vertical = 6.dp))
        }
    }
}

@Composable
private fun Note(text: String) {
    Text(text, color = Color(0xFFAAAAAA), fontSize = 12.sp, modifier = Modifier.widthIn(max = 520.dp).padding(top = 6.dp))
}

@Composable
private fun RoundButton(icon: ImageVector, desc: String, active: Boolean = false, size: Int = 40, onClick: () -> Unit) {
    Box(
        Modifier.size(size.dp).clip(CircleShape).background(if (active) CameraYellow else Glass).clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Icon(icon, desc, tint = if (active) Color.Black else Color.White, modifier = Modifier.size((size * 0.55f).dp))
    }
}
