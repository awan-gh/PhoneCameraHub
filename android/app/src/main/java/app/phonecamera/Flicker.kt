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
 *    multiples; each held a few frames, scored by band movement (each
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
        phase = Phase.Baseline
    }

    fun stop() {
        if (phase != Phase.Run) expNs = 0
        phase = Phase.Idle
    }

    /** Back to the last result (same camera and rate, e.g. after the PC reconnects). */
    fun resume(): Boolean {
        if (expNs <= 0 || baseLevel <= 0) return false
        phase = Phase.Run
        setExposure(expNs, iso)
        return true
    }

    fun setEv(v: Int) {
        if (baseLevel > 0) baseLevel *= 2.0.pow((v - ev) / 6.0)
        ev = v
    }

    /** ISO that gives auto exposure's brightness at shutter [exp]. */
    private fun isoFor(exp: Long) = (startIso * startExpNs.toDouble() / exp).toInt().coerceIn(isoRange)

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
        val longest = frameNs.toDouble()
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
        }
        if (candidateFrames < 6) return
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
            begin(LongArray(9) { i -> (e * (0.96 + 0.01 * i)).toLong().coerceAtMost(frameNs) }.distinct().toLongArray(), Phase.Fine)
            return
        }
        val best = avg.indices.minByOrNull { avg[it] } ?: 0
        improvement = if (worst > 0) 1 - avg[best] / worst else 0.0
        expNs = candidates[best]
        // Name the mains rate when the shutter is a whole number of its periods.
        hz = listOf(100.0, 120.0).firstOrNull { r ->
            val periods = expNs * r / 1e9
            abs(periods - Math.round(periods)) < 0.03 && periods >= 0.97
        } ?: 0.0
        apply(expNs)
        phase = Phase.Run
    }

    private fun adjust(rows: FloatArray) {
        val level = rows.average()
        if (level < 1 || baseLevel <= 0) return
        // Gentle steps toward auto exposure's brightness, so nothing pumps.
        val step = (baseLevel / level).pow(0.3).coerceIn(0.9, 1.1)
        val next = (iso * step).toInt().coerceIn(isoRange)
        if (abs(next - iso) >= max(2, iso / 40)) {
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
            " · rolling cut ${(improvement * 100).toInt()}%"
    }
}
