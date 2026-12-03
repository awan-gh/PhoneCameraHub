package app.phonecamera

import kotlin.math.abs
import kotlin.math.exp
import kotlin.math.ln
import kotlin.math.max
import kotlin.math.pow
import kotlin.math.sqrt

/**
 * Flicker-free exposure for any light: mains lamps (100/120 Hz), LED panels
 * whose drivers pulse at their own rate, slow ripple, whatever. Rather than
 * guessing the light's rate (a slow ripple shows less than one band per
 * frame and can't be measured that way), it tries shutter speeds and keeps
 * the one whose picture rolls least.
 *
 * 1. Baseline: note how bright auto exposure makes the picture (the look to keep).
 * 2. Sweep: ~40 shutters from 1/500 s to the frame time, plus the mains
 *    multiples; each held ~14 frames, scored by band movement (each
 *    frame's row profile divided by the previous one: the still scene
 *    cancels, rolling bands don't). ISO keeps the brightness the same.
 * 3. Fine: ±4 % around the best, in 1 % steps.
 * 4. Run: that shutter stays; brightness follows the scene through ISO alone.
 */
class Flicker(private val setExposure: (expNs: Long, iso: Int) -> Unit) {
    enum class Phase { Idle, Baseline, Sweep, Fine, Run }

    @Volatile var phase = Phase.Idle
        private set
    /** Light rate the chosen shutter matches, when it's a mains one (else 0). */
    @Volatile var hz = 0.0
        private set
    @Volatile var expNs = 0L
        private set
    @Volatile var iso = 400
        private set
    /** How much the best shutter cut the rolling, vs the worst (0..1). */
    @Volatile var improvement = 0.0
        private set

    private var isoRange = 50..3200
    private var frameNs = 16_666_666L
    /** Longest shutter that keeps the frame rate: a full-frame shutter leaves the
     *  sensor no time between frames and it halves the rate (60 fps became 30). */
    private val maxExpNs get() = frameNs - frameNs / 12
    private var ev = 0
    private var baseLevel = 0.0
    private var baseSum = 0.0
    private var baseCount = 0
    private var startIso = 400
    private var startExpNs = 10_000_000L
    private var prev: FloatArray? = null

    private var candidates = LongArray(0)
    private var scores = DoubleArray(0)
    private var counts = IntArray(0)
    private var candidate = 0
    private var candidateFrames = 0
    private var worst = 0.0

    fun start(fps: Int, isoMin: Int, isoMax: Int, aeIso: Int, aeExpNs: Long, ev: Int) {
        frameNs = 1_000_000_000L / fps
        isoRange = isoMin..isoMax
        this.ev = ev
        startIso = aeIso
        startExpNs = aeExpNs.coerceAtLeast(100_000L)
        baseSum = 0.0; baseCount = 0
        prev = null; hz = 0.0; improvement = 0.0
        smoothLevel = 0.0; sinceStep = 0
        gainFix = 1.0; calSum = 0.0; calCount = 0
        phase = Phase.Baseline
    }

    fun stop() {
        if (phase != Phase.Run) expNs = 0
        phase = Phase.Idle
    }

    /**
     * Back to the last result (same camera; e.g. after the PC reconnects or asks for
     * another size or rate). Only choosing Any light or Measure again measures anew.
     */
    fun resume(fps: Int): Boolean {
        if (expNs <= 0 || baseLevel <= 0) return false
        frameNs = 1_000_000_000L / fps
        // A faster rate has a shorter frame: keep the shutter inside it, ISO keeping the brightness.
        if (expNs > maxExpNs) {
            iso = (iso * expNs.toDouble() / maxExpNs).toInt().coerceIn(isoRange)
            expNs = maxExpNs
            hz = mainsHz(expNs)
        }
        phase = Phase.Run
        setExposure(expNs, iso)
        return true
    }

    fun setEv(v: Int) {
        if (baseLevel > 0) baseLevel *= 2.0.pow((v - ev) / 6.0)
        ev = v
    }

    /** Auto exposure also adds gain we can't see (the Pixel boosts after the
     *  sensor), so ISO x shutter alone comes out too dark: measured once at
     *  the start of the sweep and applied from then on. */
    private var gainFix = 1.0
    private var calSum = 0.0
    private var calCount = 0

    /** ISO that gives auto exposure's brightness at shutter [exp]. */
    private fun isoFor(exp: Long) = (startIso * startExpNs.toDouble() / exp * gainFix).toInt().coerceIn(isoRange)

    fun feed(rows: FloatArray, @Suppress("UNUSED_PARAMETER") readoutNs: Long) {
        when (phase) {
            Phase.Idle -> {}
            Phase.Baseline -> {
                baseSum += rows.average(); baseCount++
                if (baseCount >= 6) {
                    baseLevel = baseSum / baseCount
                    startSweep()
                }
            }
            Phase.Sweep, Phase.Fine -> tune(rows)
            Phase.Run -> adjust(rows)
        }
    }

    private fun startSweep() {
        val shortest = 2_000_000.0 // 1/500 s
        val longest = maxExpNs.toDouble()
        val set = sortedSetOf<Long>()
        // Log-spaced over the usable range...
        val n = 32
        for (i in 0 until n) set += exp(ln(shortest) + (ln(longest) - ln(shortest)) * i / (n - 1)).toLong()
        // ...and the mains multiples that fit (they're exact for 50/60 Hz lamps).
        for (rate in listOf(100.0, 120.0)) {
            var m = 1
            while (m * 1e9 / rate <= longest) { set += (m * 1e9 / rate).toLong(); m++ }
        }
        begin(set.toLongArray(), Phase.Sweep)
    }

    private fun begin(c: LongArray, p: Phase) {
        candidates = c
        scores = DoubleArray(c.size)
        counts = IntArray(c.size)
        candidate = 0
        candidateFrames = 0
        prev = null
        phase = p
        apply(candidates[0])
    }

    private fun apply(e: Long) {
        expNs = e
        iso = isoFor(e)
        setExposure(expNs, iso)
    }

    /** Band movement between two frames: rms of the row ratio, scene cancelled. */
    private fun movement(a: FloatArray, b: FloatArray): Double {
        var s = 0.0; var s2 = 0.0; var n = 0
        for (i in a.indices) {
            if (a[i] > 4f && b[i] > 4f) {
                val v = b[i].toDouble() / a[i] - 1.0
                s += v; s2 += v * v; n++
            }
        }
        if (n == 0) return 0.0
        val m = s / n
        return sqrt(max(0.0, s2 / n - m * m))
    }

    private fun tune(rows: FloatArray) {
        val p = prev
        prev = rows
        candidateFrames++
        // The first two frames after a change may still carry the old shutter.
        if (candidateFrames > 2 && p != null) {
            scores[candidate] += movement(p, rows)
            counts[candidate]++
            if (phase == Phase.Sweep && candidate == 0) { calSum += rows.average(); calCount++ }
        }
        // ~11 frame pairs per shutter: fewer made the pick change from one measurement to the next.
        if (candidateFrames < 14) return
        if (phase == Phase.Sweep && candidate == 0 && calCount > 0 && baseLevel > 0) {
            gainFix = (baseLevel / (calSum / calCount)).coerceIn(0.25, 8.0)
        }
        candidate++
        candidateFrames = 0
        prev = null
        if (candidate < candidates.size) {
            apply(candidates[candidate])
            return
        }
        val avg = DoubleArray(scores.size) { if (counts[it] > 0) scores[it] / counts[it] else Double.MAX_VALUE }
        val least = avg.minOrNull() ?: 0.0
        if (phase == Phase.Sweep) {
            worst = avg.filter { it < Double.MAX_VALUE }.maxOrNull() ?: least
            // Of the shutters that roll about as little as the best, the
            // longest: lower ISO, less grain.
            val best = avg.indices.filter { avg[it] <= least * 1.2 }.maxByOrNull { candidates[it] } ?: 0
            val e = candidates[best]
            begin(LongArray(9) { i -> (e * (0.96 + 0.01 * i)).toLong().coerceAtMost(maxExpNs) }.distinct().toLongArray(), Phase.Fine)
            return
        }
        val best = avg.indices.minByOrNull { avg[it] } ?: 0
        improvement = if (worst > 0) 1 - avg[best] / worst else 0.0
        expNs = candidates[best]
        hz = mainsHz(expNs)
        apply(expNs)
        phase = Phase.Run
    }

    /** The mains rate when the shutter is a whole number of its periods (else 0). */
    private fun mainsHz(e: Long) = listOf(100.0, 120.0).firstOrNull { r ->
        val periods = e * r / 1e9
        abs(periods - Math.round(periods)) < 0.03 && periods >= 0.97
    } ?: 0.0

    /** Frame time: the longest shutter the frame rate allows. */
    val frameTimeNs get() = maxExpNs

    /**
     * Fine-tuning by hand after a measurement: a different shutter, the ISO
     * changed to keep the brightness. Brightness keeps following the scene.
     */
    fun setShutter(ns: Long) {
        if (phase != Phase.Run) return
        val e = ns.coerceIn(500_000L, maxExpNs)
        iso = (iso * expNs.toDouble() / e).toInt().coerceIn(isoRange)
        expNs = e
        hz = mainsHz(e)
        improvement = 0.0
        setExposure(expNs, iso)
    }

    /** For diagnostics: measured brightness and the target it steers to. */
    val level get() = smoothLevel
    val target get() = baseLevel
    private var smoothLevel = 0.0
    private var sinceStep = 0

    private fun adjust(rows: FloatArray) {
        val level = rows.average()
        if (level < 1 || baseLevel <= 0) return
        // Brightness follows the scene slowly: averaged over time, small
        // differences ignored, at most a 3 % ISO change every ~half second.
        // Reacting to every frame made the picture pulse.
        smoothLevel = if (smoothLevel <= 0) level else smoothLevel * 0.85 + level * 0.15
        if (++sinceStep < 12) return
        sinceStep = 0
        val ratio = baseLevel / smoothLevel
        val off = abs(ln(ratio))
        if (off < 0.06) return
        // Far off (a new scene, a light switched): close in quickly. Near: gently.
        val maxStep = if (off > 0.4) 1.35 else 1.03
        val next = (iso * ratio.pow(0.6).coerceIn(1 / maxStep, maxStep)).toInt().coerceIn(isoRange)
        if (next != iso) {
            iso = next
            setExposure(expNs, iso)
        }
    }

    fun describe(): String = when (phase) {
        Phase.Idle -> ""
        Phase.Baseline, Phase.Sweep -> "Trying shutter speeds against the light…"
        Phase.Fine -> "Fine-tuning the shutter…"
        Phase.Run -> "Shutter 1/${(1e9 / expNs).toInt()} · ISO $iso" +
            (if (hz > 0) " · in step with ${(hz / 2).toInt()} Hz mains" else "") +
            (if (improvement > 0) " · rolling cut ${(improvement * 100).toInt()}%" else " · set by hand")
    }
}
