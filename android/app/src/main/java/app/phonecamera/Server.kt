package app.phonecamera

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.util.Log
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.InputStream
import java.io.OutputStream
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/** What the server needs from the camera side. */
interface CameraHost {
    fun capabilities(): JSONObject
    fun state(): JSONObject
    /** Starts streaming [p] into [sink]; any earlier stream ends first. */
    fun startStream(p: StreamParams, sink: StreamSink)
    fun streamEnded(sink: StreamSink)
    fun control(patch: JSONObject)
    fun tally(state: String)
}

/**
 * The PC's view of a stream: packets queue here and a writer thread sends
 * them. When the network falls behind, frames are dropped (never queued
 * without bound) and the next keyframe resumes the picture.
 */
class StreamSink(private val socket: Socket, private val out: OutputStream) {
    private val queue = ArrayBlockingQueue<ByteArray>(24)
    @Volatile var closed = false
        private set
    @Volatile private var waitKey = false
    @Volatile var onNeedKeyframe: (() -> Unit)? = null
    var bytesSent = 0L
        private set

    fun offer(data: ByteArray, ptsUs: Long, key: Boolean) {
        if (closed) return
        if (waitKey && !key) return
        waitKey = false
        val pkt = ByteArray(16 + data.size)
        pkt[0] = 'C'.code.toByte(); pkt[1] = 'P'.code.toByte(); pkt[2] = 1; pkt[3] = 1
        for (i in 0 until 8) pkt[4 + i] = (ptsUs ushr (56 - 8 * i)).toByte()
        pkt[12] = if (key) 1 else 0
        pkt[13] = (data.size ushr 16).toByte(); pkt[14] = (data.size ushr 8).toByte(); pkt[15] = data.size.toByte()
        System.arraycopy(data, 0, pkt, 16, data.size)
        if (!queue.offer(pkt)) {
            // Behind: drop everything queued and restart at a keyframe.
            queue.clear()
            waitKey = true
            onNeedKeyframe?.invoke()
        }
    }

    /** Sends queued packets until the PC goes away (call from the request thread). */
    fun pump() {
        // A reader notices the PC closing its side.
        thread(name = "stream-eof") {
            runCatching { while (socket.getInputStream().read() >= 0) { } }
            close()
        }
        try {
            while (!closed) {
                val p = queue.poll(500, TimeUnit.MILLISECONDS) ?: continue
                out.write(p)
                bytesSent += p.size
            }
        } catch (_: Exception) {
        } finally {
            close()
        }
    }

    fun close() {
        closed = true
        runCatching { socket.close() }
    }
}

class Server(private val ctx: Context, private val host: CameraHost) {
    private var server: ServerSocket? = null
    private var udp: DatagramSocket? = null
    @Volatile private var running = false
    private var nsd: NsdManager.RegistrationListener? = null
    private var multicast: WifiManager.MulticastLock? = null

    fun start() {
        running = true
        thread(name = "http") {
            try {
                val s = ServerSocket()
                s.reuseAddress = true
                s.bind(InetSocketAddress(PORT))
                server = s
                while (running) {
                    val c = s.accept()
                    thread(name = "http-client") { handle(c) }
                }
            } catch (e: Exception) {
                if (running) Log.e(TAG, "server stopped: $e")
            }
        }
        startBeacon()
        registerNsd()
    }

    fun stop() {
        running = false
        runCatching { server?.close() }
        runCatching { udp?.close() }
        runCatching { nsd?.let { ctx.getSystemService(NsdManager::class.java).unregisterService(it) } }
        runCatching { multicast?.release() }
    }

    private fun handle(c: Socket) {
        try {
            c.tcpNoDelay = true
            c.soTimeout = 10_000
            val input = BufferedInputStream(c.getInputStream())
            val line = readLine(input) ?: return
            val parts = line.split(" ")
            if (parts.size < 2) return
            val method = parts[0]
            val (path, query) = parts[1].split("?", limit = 2).let { it[0] to it.getOrElse(1) { "" } }
            var length = 0
            while (true) {
                val h = readLine(input) ?: return
                if (h.isEmpty()) break
                if (h.startsWith("content-length:", true)) length = h.substringAfter(":").trim().toIntOrNull()?.coerceIn(0, 65536) ?: 0
            }
            val body = ByteArray(length)
            var got = 0
            while (got < length) {
                val n = input.read(body, got, length - got)
                if (n < 0) break
                got += n
            }
            val out = c.getOutputStream()
            when {
                method == "GET" && path == "/v1/capabilities" -> json(out, 200, host.capabilities())
                method == "GET" && path == "/v1/state" -> json(out, 200, host.state())
                method == "PATCH" && path == "/v1/control" -> {
                    host.control(runCatching { JSONObject(String(body)) }.getOrDefault(JSONObject()))
                    json(out, 200, JSONObject().put("status", "applied"))
                }
                method == "PUT" && path == "/v1/tally" -> {
                    val st = runCatching { JSONObject(String(body)).optString("state", "idle") }.getOrDefault("idle")
                    host.tally(st)
                    json(out, 200, JSONObject().put("tally", st))
                }
                method == "GET" && path == "/v1/stream" -> {
                    val q = query.split("&").mapNotNull { kv -> kv.split("=", limit = 2).takeIf { it.size == 2 }?.let { it[0] to it[1] } }.toMap()
                    val (w, h) = (q["res"] ?: "1920x1080").split("x").let { (it.getOrNull(0)?.toIntOrNull() ?: 1920) to (it.getOrNull(1)?.toIntOrNull() ?: 1080) }
                    val lens = q["lens"] ?: "back"
                    val p = StreamParams(
                        facing = if (lens == "front" || lens == "1") "front" else "back",
                        width = w, height = h,
                        fps = q["fps"]?.toIntOrNull() ?: 30,
                        hevc = q["codec"] == "hevc",
                        bitrate = q["bitrate"]?.toIntOrNull() ?: 0,
                    )
                    // The answer goes out before any video, always.
                    out.write("HTTP/1.1 200 OK\r\nContent-Type: application/x-camphone-stream\r\nConnection: close\r\n\r\n".toByteArray())
                    out.flush()
                    c.soTimeout = 0
                    val sink = StreamSink(c, out)
                    host.startStream(p, sink)
                    sink.pump()
                    host.streamEnded(sink)
                }
                else -> json(out, 404, JSONObject().put("error", "not_found"))
            }
        } catch (e: Exception) {
            Log.w(TAG, "request: $e")
        } finally {
            runCatching { c.close() }
        }
    }

    private fun readLine(i: InputStream): String? {
        val sb = StringBuilder()
        while (true) {
            val b = i.read()
            if (b < 0) return if (sb.isEmpty()) null else sb.toString()
            if (b == '\n'.code) return sb.toString().trimEnd('\r')
            if (sb.length > 8192) return null
            sb.append(b.toChar())
        }
    }

    private fun json(out: OutputStream, code: Int, body: JSONObject) {
        val b = body.toString().toByteArray()
        out.write("HTTP/1.1 $code ${if (code == 200) "OK" else "Error"}\r\nContent-Type: application/json\r\nContent-Length: ${b.size}\r\nConnection: close\r\n\r\n".toByteArray())
        out.write(b)
        out.flush()
    }

    // ---- discovery: CameraPhone's UDP beacon and mDNS, so PCs find the phone by itself

    private fun beacon(): ByteArray = "CAMPHONE_HERE_V1|$PORT|usb-zero-config|${Build.MANUFACTURER} ${Build.MODEL}".toByteArray()

    private fun startBeacon() {
        multicast = ctx.getSystemService(WifiManager::class.java).createMulticastLock("phonecamera").apply { setReferenceCounted(false); acquire() }
        thread(name = "beacon") {
            try {
                val s = DatagramSocket(null)
                s.reuseAddress = true
                s.broadcast = true
                s.soTimeout = 2000
                s.bind(InetSocketAddress(BEACON_PORT))
                udp = s
                val buf = ByteArray(256)
                var last = 0L
                while (running) {
                    if (System.currentTimeMillis() - last > 2000) {
                        last = System.currentTimeMillis()
                        runCatching { s.send(DatagramPacket(beacon(), beacon().size, InetAddress.getByName("255.255.255.255"), BEACON_PORT)) }
                    }
                    val p = DatagramPacket(buf, buf.size)
                    try {
                        s.receive(p)
                    } catch (_: java.net.SocketTimeoutException) {
                        continue
                    }
                    if (String(p.data, 0, p.length).startsWith("CAMPHONE_DISCOVER_V1")) {
                        val b = beacon()
                        s.send(DatagramPacket(b, b.size, p.address, p.port))
                    }
                }
            } catch (e: Exception) {
                if (running) Log.w(TAG, "beacon: $e")
            }
        }
    }

    private fun registerNsd() {
        val info = NsdServiceInfo().apply {
            serviceName = "CameraPhone-${Build.MODEL}"
            serviceType = "_cameraphone._tcp."
            port = PORT
        }
        val l = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(i: NsdServiceInfo) {}
            override fun onRegistrationFailed(i: NsdServiceInfo, e: Int) { Log.w(TAG, "mDNS registration failed: $e") }
            override fun onServiceUnregistered(i: NsdServiceInfo) {}
            override fun onUnregistrationFailed(i: NsdServiceInfo, e: Int) {}
        }
        runCatching { ctx.getSystemService(NsdManager::class.java).registerService(info, NsdManager.PROTOCOL_DNS_SD, l) }
        nsd = l
    }

    companion object {
        const val PORT = 4748
        const val BEACON_PORT = 4749
        private const val TAG = "Server"
    }
}
