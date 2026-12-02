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
 * with chroma green using the segmentation mask.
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
        if (!greenScreen) hasMask = false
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
        val pos = GLES20.glGetAttribLocation(program, "aPos")
        GLES20.glEnableVertexAttribArray(pos)
        GLES20.glVertexAttribPointer(pos, 2, GLES20.GL_FLOAT, false, 0, quad)
        GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(program, "uSt"), 1, false, stMatrix, 0)
        val r = Math.toRadians(rotation.toDouble())
        GLES20.glUniform2f(GLES20.glGetUniformLocation(program, "uRot"), Math.cos(r).toFloat(), Math.sin(r).toFloat())
        // Not quarter-turned, the picture is the tall portrait one (camW tall,
        // camH wide): show the middle band that fills the output's shape.
        val crop = if (rotation % 180 == 0) (h.toFloat() / w) / (camW.toFloat() / camH) else 1f
        GLES20.glUniform1f(GLES20.glGetUniformLocation(program, "uCrop"), crop.coerceAtMost(1f))
        val l = look
        GLES20.glUniform4f(GLES20.glGetUniformLocation(program, "uLook"), l[0], l[1], l[2], l[3])
        GLES20.glUniform2f(GLES20.glGetUniformLocation(program, "uHue"), Math.cos(l[4].toDouble()).toFloat(), Math.sin(l[4].toDouble()).toFloat())
        GLES20.glUniform1f(GLES20.glGetUniformLocation(program, "uGreen"), if (greenScreen && hasMask) 1f else 0f)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE0)
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oesTex)
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "uCam"), 0)
        GLES20.glActiveTexture(GLES20.GL_TEXTURE1)
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, maskTex)
        GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "uMask"), 1)
        GLES20.glUniform2f(GLES20.glGetUniformLocation(program, "uMaskTexel"), 1f / maxOf(1, maskW), 1f / maxOf(1, maskH))
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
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
            uniform vec2 uMaskTexel;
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
                c.rgb = look(c.rgb);
                if (uGreen > 0.5) {
                    // The mask is upright already; its rows run top to bottom.
                    vec2 mu = vec2(u.x, 1.0 - u.y);
                    float m = texture2D(uMask, mu).r;
                    if (m > 0.02 && m < 0.98) {
                        // Near an edge: the low-resolution mask is refined against the
                        // full-resolution picture (joint bilateral upsampling), so the cut
                        // follows real colour edges such as hair and shoulders.
                        vec3 c0 = c.rgb;
                        float sw = 0.0, sm = 0.0;
                        for (int y = -1; y <= 1; y++) {
                            for (int x = -1; x <= 1; x++) {
                                vec2 o = vec2(float(x), float(y)) * uMaskTexel;
                                float mv = texture2D(uMask, mu + o).r;
                                vec3 cv = camAt(u + vec2(o.x, -o.y));
                                vec3 dc = cv - c0;
                                float w = exp(-dot(dc, dc) * 40.0) * (x == 0 && y == 0 ? 1.0 : 0.6);
                                sw += w; sm += w * mv;
                            }
                        }
                        m = sm / sw;
                    }
                    float a = smoothstep(0.4, 0.6, m);
                    c = vec4(mix(vec3(0.0, 0.694, 0.251), c.rgb, a), 1.0);
                }
                gl_FragColor = c;
            }
        """
    }
}
