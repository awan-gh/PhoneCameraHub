package app.phonecamera

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.os.Handler
import android.os.HandlerThread
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.FloatBuffer

/**
 * Camera frames arrive in a SurfaceTexture and are drawn once per output:
 * the encoder's input surface (the stream) and, when the app is on screen,
 * the preview. The shader turns the picture upright for the way the phone
 * is held and, with green screen on, replaces everything but the person
 * with chroma green using the segmentation mask; in portrait mode it blurs
 * the background instead (from a small upright copy of the frame).
 */
class GlPipeline {
    private val thread = HandlerThread("gl").apply { start() }
    val handler = Handler(thread.looper)

    private lateinit var display: EGLDisplay
    private lateinit var context: EGLContext
    private lateinit var config: EGLConfig
    private var pbuffer: EGLSurface = EGL14.EGL_NO_SURFACE
    private var program = 0
    private var oesTex = 0
    private var maskTex = 0
    private var bgProgram = 0
    private var blurProgram = 0
    private var guideProgram = 0
    /** Small upright copy of the picture (rgb) with the coarse mask (alpha): the guided filter's input. */
    private val guideTex = IntArray(1)
    private val guideFbo = IntArray(1)
    /** Two small textures the blur ping-pongs between: [0] ends up holding the result. */
    private val bgTex = IntArray(2)
    private val bgFbo = IntArray(2)
    lateinit var cameraTexture: SurfaceTexture
        private set
    private val stMatrix = FloatArray(16)

    private var encoderSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var encW = 0
    private var encH = 0
    private var previewSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var prevW = 0
    private var prevH = 0

    /** Degrees (0/90/180/270) to turn the picture so it's upright for the way
     *  the phone is held. The camera's transform already turns it upright for
     *  a phone held upright (portrait); that tall picture is cropped to the
     *  middle to fill the 16:9 frame, a quarter turn makes it wide again. */
    @Volatile var rotation = 0
    private var camW = 1920
    private var camH = 1080
    @Volatile var greenScreen = false
    /** Portrait mode's background blur, 0 (off) to 1. */
    @Volatile var blur = 0f
    /** warmth, tint, saturation, contrast (-1..1) and hue (radians). */
    @Volatile var look = floatArrayOf(0f, 0f, 0f, 0f, 0f)
    @Volatile var onFrameDrawn: (() -> Unit)? = null
    private var maskW = 0
    private var maskH = 0
    private var pendingMask: ByteArray? = null
    private var hasMask = false

    private val quad: FloatBuffer = ByteBuffer.allocateDirect(8 * 4).order(ByteOrder.nativeOrder()).asFloatBuffer()
        .apply { put(floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f)); position(0) }

    init {
        runBlocking { setup() }
    }

    private fun runBlocking(f: () -> Unit) {
        val lock = Object()
        var done = false
        handler.post { try { f() } finally { synchronized(lock) { done = true; lock.notifyAll() } } }
        synchronized(lock) { while (!done) lock.wait() }
    }

    private fun setup() {
        display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
        val v = IntArray(2)
        EGL14.eglInitialize(display, v, 0, v, 1)
        val attrs = intArrayOf(
            EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
            EGLExt.EGL_RECORDABLE_ANDROID, 1, EGL14.EGL_NONE,
        )
        val configs = arrayOfNulls<EGLConfig>(1)
        val n = IntArray(1)
        EGL14.eglChooseConfig(display, attrs, 0, configs, 0, 1, n, 0)
        config = configs[0]!!
        context = EGL14.eglCreateContext(display, config, EGL14.EGL_NO_CONTEXT, intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE), 0)
        pbuffer = EGL14.eglCreatePbufferSurface(display, config, intArrayOf(EGL14.EGL_WIDTH, 1, EGL14.EGL_HEIGHT, 1, EGL14.EGL_NONE), 0)
        EGL14.eglMakeCurrent(display, pbuffer, pbuffer, context)

        program = buildProgram(VERTEX, FRAGMENT)
        bgProgram = buildProgram(VERTEX, BG_FRAGMENT)
        blurProgram = buildProgram(VERTEX, BLUR_FRAGMENT)
        guideProgram = buildProgram(VERTEX, GUIDE_FRAGMENT)
        val tex = IntArray(2)
        GLES20.glGenTextures(2, tex, 0)
        oesTex = tex[0]
        maskTex = tex[1]
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oesTex)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, maskTex)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE)
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE)

        // The small upright copies the portrait blur and the guided filter work on.
        GLES20.glGenTextures(2, bgTex, 0); GLES20.glGenFramebuffers(2, bgFbo, 0)
        GLES20.glGenTextures(1, guideTex, 0); GLES20.glGenFramebuffers(1, guideFbo, 0)
        for ((tex, fbo) in listOf(bgTex[0] to bgFbo[0], bgTex[1] to bgFbo[1], guideTex[0] to guideFbo[0])) {
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, tex)
            GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, GLES20.GL_RGBA, BG, BG, 0, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, null)
            for (p in listOf(GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_TEXTURE_MAG_FILTER)) GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, p, GLES20.GL_LINEAR)
            for (p in listOf(GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_TEXTURE_WRAP_T)) GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, p, GLES20.GL_CLAMP_TO_EDGE)
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, fbo)
            GLES20.glFramebufferTexture2D(GLES20.GL_FRAMEBUFFER, GLES20.GL_COLOR_ATTACHMENT0, GLES20.GL_TEXTURE_2D, tex, 0)
        }
        GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)

        cameraTexture = SurfaceTexture(oesTex)
        cameraTexture.setOnFrameAvailableListener({ draw() }, handler)
    }

    /** The camera's frame size (also the stream size). */
    fun setCameraSize(w: Int, h: Int) = runBlocking {
        cameraTexture.setDefaultBufferSize(w, h)
        camW = w; camH = h
    }

    fun setEncoder(surface: Surface?, w: Int, h: Int) = runBlocking {
        if (encoderSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(display, pbuffer, pbuffer, context)
            EGL14.eglDestroySurface(display, encoderSurface)
            encoderSurface = EGL14.EGL_NO_SURFACE
        }
        if (surface != null) {
            encoderSurface = EGL14.eglCreateWindowSurface(display, config, surface, intArrayOf(EGL14.EGL_NONE), 0)
            encW = w; encH = h
        }
    }

    fun setPreview(surface: Surface?, w: Int, h: Int) = runBlocking {
        if (previewSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(display, pbuffer, pbuffer, context)
            EGL14.eglDestroySurface(display, previewSurface)
            previewSurface = EGL14.EGL_NO_SURFACE
        }
        if (surface != null && surface.isValid) {
            previewSurface = EGL14.eglCreateWindowSurface(display, config, surface, intArrayOf(EGL14.EGL_NONE), 0)
            prevW = w; prevH = h
            // Never wait for the screen's refresh: that would hold the camera
            // (and the stream) to the display's pace.
            EGL14.eglMakeCurrent(display, previewSurface, previewSurface, context)
            EGL14.eglSwapInterval(display, 0)
        }
    }

    /** A new person mask (row-major, 0 = background, 255 = person, upright). */
    fun setMask(mask: ByteArray, w: Int, h: Int) {
        handler.post { pendingMask = mask; maskW = w; maskH = h }
    }

    private fun draw() {
        cameraTexture.updateTexImage()
        cameraTexture.getTransformMatrix(stMatrix)
        val ts = cameraTexture.timestamp
        pendingMask?.let {
            EGL14.eglMakeCurrent(display, pbuffer, pbuffer, context)
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, maskTex)
            GLES20.glPixelStorei(GLES20.GL_UNPACK_ALIGNMENT, 1)
            GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, GLES20.GL_LUMINANCE, maskW, maskH, 0, GLES20.GL_LUMINANCE, GLES20.GL_UNSIGNED_BYTE, ByteBuffer.wrap(it))
            pendingMask = null
            hasMask = true
        }
        if (!greenScreen && blur <= 0f) hasMask = false
        if (hasMask) {
            // The guided filter's small copy: picture + coarse mask.
            EGL14.eglMakeCurrent(display, pbuffer, pbuffer, context)
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, guideFbo[0])
            GLES20.glViewport(0, 0, BG, BG)
            GLES20.glUseProgram(guideProgram)
            bindCommon(guideProgram)
            GLES20.glUniform2f(GLES20.glGetUniformLocation(guideProgram, "uTexel"), 0.25f / BG, 0.25f / BG)
            GLES20.glActiveTexture(GLES20.GL_TEXTURE1)
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, maskTex)
            GLES20.glUniform1i(GLES20.glGetUniformLocation(guideProgram, "uMask"), 1)
            GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)
        }
        if (!greenScreen && blur > 0f && hasMask) {
            EGL14.eglMakeCurrent(display, pbuffer, pbuffer, context)
            // 1. Small upright copy of the background only (the person weighted out, weight in alpha).
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, bgFbo[0])
            GLES20.glViewport(0, 0, BG, BG)
            GLES20.glUseProgram(bgProgram)
            bindCommon(bgProgram)
            GLES20.glUniform2f(GLES20.glGetUniformLocation(bgProgram, "uTexel"), 0.25f / BG, 0.25f / BG)
            GLES20.glActiveTexture(GLES20.GL_TEXTURE1)
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, maskTex)
            GLES20.glUniform1i(GLES20.glGetUniformLocation(bgProgram, "uMask"), 1)
            GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
            // 2. Gaussian blur, across then down (twice for the strong end: smooth, no ghost copies).
            GLES20.glUseProgram(blurProgram)
            val pos = GLES20.glGetAttribLocation(blurProgram, "aPos")
            GLES20.glEnableVertexAttribArray(pos)
            GLES20.glVertexAttribPointer(pos, 2, GLES20.GL_FLOAT, false, 0, quad)
            GLES20.glUniform1i(GLES20.glGetUniformLocation(blurProgram, "uSrc"), 0)
            GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
            val step = (0.5f + 2.5f * blur) / BG
            repeat(if (blur > 0.5f) 2 else 1) {
                for ((from, dir) in listOf(0 to floatArrayOf(step, 0f), 1 to floatArrayOf(0f, step))) {
                    GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, bgFbo[1 - from])
                    GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, bgTex[from])
                    GLES20.glUniform2f(GLES20.glGetUniformLocation(blurProgram, "uStep"), dir[0], dir[1])
                    GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
                }
            }
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)
        }
        if (encoderSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(display, encoderSurface, encoderSurface, context)
            render(0, 0, encW, encH, encW, encH)
            EGLExt.eglPresentationTimeANDROID(display, encoderSurface, ts)
            EGL14.eglSwapBuffers(display, encoderSurface)
        }
        if (previewSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(display, previewSurface, previewSurface, context)
            // Letterboxed to the stream's shape (16:9) on whatever the screen is.
            val aspect = if (encW > 0) encW.toFloat() / encH else 16f / 9f
            var w = prevW; var h = (prevW / aspect).toInt()
            if (h > prevH) { h = prevH; w = (prevH * aspect).toInt() }
            GLES20.glViewport(0, 0, prevW, prevH)
            GLES20.glClearColor(0f, 0f, 0f, 1f)
            GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)
            render((prevW - w) / 2, (prevH - h) / 2, w, h, prevW, prevH)
            EGL14.eglSwapBuffers(display, previewSurface)
        }
        onFrameDrawn?.invoke()
    }

    private fun render(x: Int, y: Int, w: Int, h: Int, sw: Int, sh: Int) {
        GLES20.glViewport(x, y, w, h)
        GLES20.glUseProgram(program)
        bindCommon(program)
        // Not quarter-turned, the picture is the tall portrait one (camW tall,
        // camH wide): show the middle band that fills the output's shape.
        val crop = if (rotation % 180 == 0) (h.toFloat() / w) / (camW.toFloat() / camH) else 1f
        GLES20.glUniform1f(GLES20.glGetUniformLocation(program, "uCrop"), crop.coerceAtMost(1f))
        val portrait = !greenScreen && blur > 0f && hasMask
        GLES20.glUniform1f(GLES20.glGetUniformLocation(program, "uBlur"), if (portrait) 1f else 0f)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE2)
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, bgTex[0])
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "uBg"), 2)
        val l = look
        GLES20.glUniform4f(GLES20.glGetUniformLocation(program, "uLook"), l[0], l[1], l[2], l[3])
        GLES20.glUniform2f(GLES20.glGetUniformLocation(program, "uHue"), Math.cos(l[4].toDouble()).toFloat(), Math.sin(l[4].toDouble()).toFloat())
        GLES20.glUniform1f(GLES20.glGetUniformLocation(program, "uGreen"), if (greenScreen && hasMask) 1f else 0f)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE1)
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, maskTex)
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "uMask"), 1)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE3)
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, guideTex[0])
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "uGuide"), 3)
        GLES20.glUniform1f(GLES20.glGetUniformLocation(program, "uGuideTexel"), 1f / BG)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
    }

    /** The quad, the camera texture and the upright turn, shared by both programs. */
    private fun bindCommon(p: Int) {
        val pos = GLES20.glGetAttribLocation(p, "aPos")
        GLES20.glEnableVertexAttribArray(pos)
        GLES20.glVertexAttribPointer(pos, 2, GLES20.GL_FLOAT, false, 0, quad)
        GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(p, "uSt"), 1, false, stMatrix, 0)
        val r = Math.toRadians(rotation.toDouble())
        GLES20.glUniform2f(GLES20.glGetUniformLocation(p, "uRot"), Math.cos(r).toFloat(), Math.sin(r).toFloat())
        GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oesTex)
        GLES20.glUniform1i(GLES20.glGetUniformLocation(p, "uCam"), 0)
    }

    private fun buildProgram(vs: String, fs: String): Int {
        fun shader(type: Int, src: String) = GLES20.glCreateShader(type).also {
            GLES20.glShaderSource(it, src)
            GLES20.glCompileShader(it)
            val ok = IntArray(1)
            GLES20.glGetShaderiv(it, GLES20.GL_COMPILE_STATUS, ok, 0)
            check(ok[0] != 0) { "shader: " + GLES20.glGetShaderInfoLog(it) }
        }
        val p = GLES20.glCreateProgram()
        GLES20.glAttachShader(p, shader(GLES20.GL_VERTEX_SHADER, vs))
        GLES20.glAttachShader(p, shader(GLES20.GL_FRAGMENT_SHADER, fs))
        GLES20.glLinkProgram(p)
        return p
    }

    fun release() {
        handler.post {
            cameraTexture.release()
            EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            EGL14.eglDestroyContext(display, context)
            EGL14.eglTerminate(display)
            thread.quitSafely()
        }
    }

    companion object {
        /** Size of the small copies (square; stretched to the picture). */
        private const val BG = 256
        // The picture (4 taps, a little softened) with the coarse mask in alpha.
        private const val GUIDE_FRAGMENT = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            varying vec2 vPos;
            uniform samplerExternalOES uCam;
            uniform mat4 uSt;
            uniform vec2 uRot;
            uniform vec2 uTexel;
            uniform sampler2D uMask;
            vec3 camAt(vec2 u) {
                vec2 d = u - 0.5;
                vec2 s = 0.5 + vec2(d.x * uRot.x - d.y * uRot.y, d.x * uRot.y + d.y * uRot.x);
                return texture2D(uCam, (uSt * vec4(s, 0.0, 1.0)).xy).rgb;
            }
            void main() {
                vec3 c = camAt(vPos + vec2(-uTexel.x, -uTexel.y)) + camAt(vPos + vec2(uTexel.x, -uTexel.y))
                       + camAt(vPos + vec2(-uTexel.x, uTexel.y)) + camAt(vPos + vec2(uTexel.x, uTexel.y));
                gl_FragColor = vec4(c * 0.25, texture2D(uMask, vec2(vPos.x, 1.0 - vPos.y)).r);
            }
        """
        // 9-tap Gaussian along uStep; the weight (alpha) is blurred with the colour.
        private const val BLUR_FRAGMENT = """
            precision mediump float;
            varying vec2 vPos;
            uniform sampler2D uSrc;
            uniform vec2 uStep;
            void main() {
                vec4 s = texture2D(uSrc, vPos) * 0.2270
                    + (texture2D(uSrc, vPos + uStep) + texture2D(uSrc, vPos - uStep)) * 0.1945
                    + (texture2D(uSrc, vPos + 2.0 * uStep) + texture2D(uSrc, vPos - 2.0 * uStep)) * 0.1216
                    + (texture2D(uSrc, vPos + 3.0 * uStep) + texture2D(uSrc, vPos - 3.0 * uStep)) * 0.0540
                    + (texture2D(uSrc, vPos + 4.0 * uStep) + texture2D(uSrc, vPos - 4.0 * uStep)) * 0.0162;
                gl_FragColor = s;
            }
        """
        // The upright picture, a little softened (4 taps), for the portrait blur.
        private const val BG_FRAGMENT = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            varying vec2 vPos;
            uniform samplerExternalOES uCam;
            uniform mat4 uSt;
            uniform vec2 uRot;
            uniform vec2 uTexel;
            uniform sampler2D uMask;
            vec3 camAt(vec2 u) {
                vec2 d = u - 0.5;
                vec2 s = 0.5 + vec2(d.x * uRot.x - d.y * uRot.y, d.x * uRot.y + d.y * uRot.x);
                return texture2D(uCam, (uSt * vec4(s, 0.0, 1.0)).xy).rgb;
            }
            void main() {
                vec3 c = camAt(vPos + vec2(-uTexel.x, -uTexel.y)) + camAt(vPos + vec2(uTexel.x, -uTexel.y))
                       + camAt(vPos + vec2(-uTexel.x, uTexel.y)) + camAt(vPos + vec2(uTexel.x, uTexel.y));
                // Background weight: the person is left out so they don't bleed into the blur.
                float w = 1.0 - texture2D(uMask, vec2(vPos.x, 1.0 - vPos.y)).r;
                gl_FragColor = vec4(c * 0.25 * w, w);
            }
        """
        private const val VERTEX = """
            attribute vec2 aPos;
            varying vec2 vPos;
            void main() { vPos = aPos * 0.5 + 0.5; gl_Position = vec4(aPos, 0.0, 1.0); }
        """
        // vPos: output position, (0,0) bottom-left of the upright picture.
        private const val FRAGMENT = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            varying vec2 vPos;
            uniform samplerExternalOES uCam;
            uniform sampler2D uMask;
            uniform mat4 uSt;
            uniform vec2 uRot;
            uniform float uCrop;
            uniform float uGreen;
            uniform vec4 uLook;   // warmth, tint, saturation, contrast
            uniform vec2 uHue;    // cos, sin of the hue turn
            uniform sampler2D uGuide;
            uniform float uGuideTexel;
            uniform sampler2D uBg;
            uniform float uBlur;
            // The camera's colour at an upright position.
            vec3 camAt(vec2 u) {
                vec2 d = u - 0.5;
                vec2 s = 0.5 + vec2(d.x * uRot.x - d.y * uRot.y, d.x * uRot.y + d.y * uRot.x);
                return texture2D(uCam, (uSt * vec4(s, 0.0, 1.0)).xy).rgb;
            }
            vec3 look(vec3 c) {
                // Warmth: red up / blue down; tint: green down (magenta) or up.
                c *= vec3(1.0 + 0.25 * uLook.x, 1.0 - 0.2 * uLook.y, 1.0 - 0.25 * uLook.x);
                // Hue: turn the colour around the grey axis (YIQ).
                float y = dot(c, vec3(0.299, 0.587, 0.114));
                float i = dot(c, vec3(0.596, -0.274, -0.322));
                float q = dot(c, vec3(0.211, -0.523, 0.312));
                float i2 = i * uHue.x - q * uHue.y;
                float q2 = i * uHue.y + q * uHue.x;
                // Saturation scales the colour part; contrast the light part.
                float sat = 1.0 + uLook.z;
                i2 *= sat; q2 *= sat;
                y = (y - 0.5) * (1.0 + 0.6 * uLook.w) + 0.5;
                c = vec3(y + 0.956 * i2 + 0.621 * q2, y - 0.272 * i2 - 0.647 * q2, y - 1.106 * i2 + 1.703 * q2);
                return clamp(c, 0.0, 1.0);
            }
            void main() {
                // u: position in the upright picture; s: where that is on the sensor.
                vec2 u = vec2(vPos.x, 0.5 + (vPos.y - 0.5) * uCrop);
                vec2 d = u - 0.5;
                vec2 s = 0.5 + vec2(d.x * uRot.x - d.y * uRot.y, d.x * uRot.y + d.y * uRot.x);
                vec4 c = texture2D(uCam, (uSt * vec4(s, 0.0, 1.0)).xy);
                vec3 raw = c.rgb;
                c.rgb = look(c.rgb);
                if (uGreen > 0.5 || uBlur > 0.0) {
                    // The mask is upright already; its rows run top to bottom.
                    vec2 mu = vec2(u.x, 1.0 - u.y);
                    float m = texture2D(uMask, mu).r;
                    if (m > 0.01 && m < 0.99) {
                        // Near an edge: guided filter (colour guide). Around each pixel the
                        // coarse mask is fitted as a linear function of the picture's colour,
                        // then that fit is applied to the full-resolution colour here, so the
                        // cut snaps to real edges such as hair and shoulders.
                        highp vec3 mI = vec3(0.0), mIP = vec3(0.0), sAA = vec3(0.0), sAB = vec3(0.0);
                        highp float mP = 0.0;
                        for (int y = -2; y <= 2; y++) {
                            for (int x = -2; x <= 2; x++) {
                                highp vec4 t = texture2D(uGuide, u + vec2(float(x), float(y)) * uGuideTexel);
                                mI += t.rgb; mP += t.a; mIP += t.rgb * t.a;
                                sAA += t.rgb * t.rgb; sAB += vec3(t.r * t.g, t.r * t.b, t.g * t.b);
                            }
                        }
                        mI /= 25.0; mP /= 25.0; mIP /= 25.0; sAA /= 25.0; sAB /= 25.0;
                        const highp float e = 0.002;
                        highp float rr = sAA.x - mI.r * mI.r + e, gg = sAA.y - mI.g * mI.g + e, bb = sAA.z - mI.b * mI.b + e;
                        highp float rg = sAB.x - mI.r * mI.g, rb = sAB.y - mI.r * mI.b, gb = sAB.z - mI.g * mI.b;
                        highp vec3 cv = mIP - mI * mP;
                        highp float c00 = gg * bb - gb * gb, c01 = rb * gb - rg * bb, c02 = rg * gb - rb * gg;
                        highp float c11 = rr * bb - rb * rb, c12 = rg * rb - rr * gb, c22 = rr * gg - rg * rg;
                        highp float det = rr * c00 + rg * c01 + rb * c02;
                        highp vec3 ga = vec3(c00 * cv.r + c01 * cv.g + c02 * cv.b,
                                             c01 * cv.r + c11 * cv.g + c12 * cv.b,
                                             c02 * cv.r + c12 * cv.g + c22 * cv.b) / det;
                        m = clamp(dot(ga, raw) + mP - dot(ga, mI), 0.0, 1.0);
                    }
                    float a = smoothstep(0.3, 0.7, m);
                    if (uGreen > 0.5) {
                        c = vec4(mix(vec3(0.0, 0.694, 0.251), c.rgb, a), 1.0);
                    } else if (a < 0.999) {
                        // Portrait: the blurred background (colour carried with its weight).
                        vec4 bg = texture2D(uBg, u);
                        c.rgb = mix(look(bg.rgb / max(bg.a, 0.02)), c.rgb, a);
                    }
                }
                gl_FragColor = c;
            }
        """
    }
}
