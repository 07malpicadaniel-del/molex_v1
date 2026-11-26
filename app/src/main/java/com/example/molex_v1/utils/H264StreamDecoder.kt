package com.example.molex_v1.utils

import android.annotation.SuppressLint
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import android.view.Surface
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.InputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.security.SecureRandom
import java.security.cert.X509Certificate
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLException
import javax.net.ssl.SSLSocket
import javax.net.ssl.X509TrustManager

data class StreamTelemetry(
    val width: Int = 2560,
    val height: Int = 1080,
    val fps: Int = 0,
    val encrypted: Boolean = false,
    val protocol: String = "",
    val connected: Boolean = false
)

class H264StreamDecoder(
    private val surface: Surface,
    private val onTelemetry: (StreamTelemetry) -> Unit = {}
) {

    private var socket: Socket? = null
    private var decoder: MediaCodec? = null
    private var drainThread: Thread? = null

    @Volatile
    var isRunning = false
        private set

    @Volatile
    private var currentWidth = 2560

    @Volatile
    private var currentHeight = 1080

    @Volatile
    private var currentFps = 0

    @Volatile
    private var isEncrypted = false

    @Volatile
    private var activeProtocol = ""

    private data class ConnectedStream(
        val socket: Socket,
        val inputStream: InputStream,
        val encrypted: Boolean,
        val protocol: String
    )

    private fun emitTelemetry(connected: Boolean = isRunning) {
        onTelemetry(
            StreamTelemetry(
                width = currentWidth,
                height = currentHeight,
                fps = currentFps,
                encrypted = isEncrypted,
                protocol = activeProtocol,
                connected = connected
            )
        )
    }

    @SuppressLint("CustomX509TrustManager", "TrustAllX509TrustManager")
    private fun createTlsContext(): SSLContext {
        val trustAll = object : X509TrustManager {
            override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?) {}
            override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?) {}
            override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
        }
        val ctx = try {
            SSLContext.getInstance("TLSv1.3")
        } catch (_: Exception) {
            SSLContext.getInstance("TLS")
        }
        ctx.init(null, arrayOf(trustAll), SecureRandom())
        return ctx
    }

    private fun openRawTcpSocket(host: String, port: Int): Socket {
        return Socket().apply {
            tcpNoDelay = true
            try {
                receiveBufferSize = 512 * 1024
                trafficClass = 0x10 // IPTOS_LOWDELAY
            } catch (_: Exception) {
            }
            connect(InetSocketAddress(host, port), 4000)
        }
    }

    private fun openVideoStream(host: String, port: Int): ConnectedStream? {
        // 1. Intentar conexión cifrada TLS 1.3 (AES-GCM / ChaCha20 acelerado por hardware ARMv8)
        var rawSocket: Socket? = null
        try {
            rawSocket = openRawTcpSocket(host, port)
            rawSocket.soTimeout = 3500

            val sslContext = createTlsContext()
            val sslSocket = sslContext.socketFactory.createSocket(
                rawSocket,
                host,
                port,
                true
            ) as SSLSocket
            sslSocket.tcpNoDelay = true

            val supported = sslSocket.supportedProtocols.toSet()
            val preferred = listOf("TLSv1.3", "TLSv1.2").filter { it in supported }
            if (preferred.isNotEmpty()) {
                sslSocket.enabledProtocols = preferred.toTypedArray()
            }

            sslSocket.startHandshake()
            sslSocket.soTimeout = 0

            val proto = sslSocket.session?.protocol ?: "TLSv1.3"
            Log.i("H264StreamDecoder", "Stream H.264 cifrado conectado ($proto, ${sslSocket.session?.cipherSuite}) a $host:$port")
            return ConnectedStream(
                socket = sslSocket,
                inputStream = sslSocket.inputStream,
                encrypted = true,
                protocol = proto
            )
        } catch (sslErr: SSLException) {
            Log.w(
                "H264StreamDecoder",
                "Handshake TLS rechazado por $host:$port (${sslErr.message}); usando fallback TCP legacy"
            )
            try {
                rawSocket?.close()
            } catch (_: Exception) {
            }
        } catch (e: Exception) {
            Log.e("H264StreamDecoder", "No se pudo conectar al host $host:$port -> ${e.message}")
            try {
                rawSocket?.close()
            } catch (_: Exception) {
            }
            return null
        }

        // 2. Fallback compatible con daemons Molex antiguos sin TLS (protegido por Tailscale)
        return try {
            val plain = openRawTcpSocket(host, port)
            ConnectedStream(
                socket = plain,
                inputStream = plain.getInputStream(),
                encrypted = false,
                protocol = "TCP"
            )
        } catch (e: Exception) {
            Log.e("H264StreamDecoder", "Fallo fallback TCP a $host:$port -> ${e.message}")
            null
        }
    }

    private fun configureLowLatencyDecoder(): MediaCodec {
        val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        val lowLatencyFormat = MediaFormat.createVideoFormat(
            MediaFormat.MIMETYPE_VIDEO_AVC,
            currentWidth,
            currentHeight
        ).apply {
            setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 2 * 1024 * 1024)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                setInteger(MediaFormat.KEY_OPERATING_RATE, 120)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            setInteger("vendor.low-latency.enable", 1)
        }

        try {
            codec.configure(lowLatencyFormat, surface, null, 0)
        } catch (e: Exception) {
            Log.w("H264StreamDecoder", "Fallback a MediaFormat estándar: ${e.message}")
            val basicFormat = MediaFormat.createVideoFormat(
                MediaFormat.MIMETYPE_VIDEO_AVC,
                currentWidth,
                currentHeight
            ).apply {
                setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 2 * 1024 * 1024)
            }
            codec.configure(basicFormat, surface, null, 0)
        }
        return codec
    }

    private fun extractFormatWidth(format: MediaFormat): Int {
        return if (format.containsKey("crop-right") && format.containsKey("crop-left")) {
            format.getInteger("crop-right") - format.getInteger("crop-left") + 1
        } else if (format.containsKey(MediaFormat.KEY_WIDTH)) {
            format.getInteger(MediaFormat.KEY_WIDTH)
        } else {
            0
        }
    }

    private fun extractFormatHeight(format: MediaFormat): Int {
        return if (format.containsKey("crop-bottom") && format.containsKey("crop-top")) {
            format.getInteger("crop-bottom") - format.getInteger("crop-top") + 1
        } else if (format.containsKey(MediaFormat.KEY_HEIGHT)) {
            format.getInteger(MediaFormat.KEY_HEIGHT)
        } else {
            0
        }
    }

    /**
     * Inicia la sesión de decodificación H.264.
     * Devuelve `true` si llegó a conectarse al host (permite reconexión rápida tras cambio de monitor),
     * o `false` si no fue posible establecer conexión TCP/TLS.
     */
    suspend fun start(host: String, port: Int = 9091): Boolean = withContext(Dispatchers.IO) {
        if (!surface.isValid) {
            Log.e("H264StreamDecoder", "Superficie no válida al iniciar")
            return@withContext false
        }

        val connected = openVideoStream(host, port) ?: return@withContext false
        socket = connected.socket
        isEncrypted = connected.encrypted
        activeProtocol = connected.protocol
        currentFps = 0
        isRunning = true
        emitTelemetry(connected = true)

        try {
            val codec = configureLowLatencyDecoder()
            codec.start()
            decoder = codec

            // Hilo de drenaje "latest-frame-wins" para eliminar acumulación de latencia
            drainThread = Thread {
                val bufferInfo = MediaCodec.BufferInfo()
                var renderedFrames = 0
                var fpsWindowStartNs = System.nanoTime()

                while (isRunning) {
                    val currentDecoder = decoder ?: break
                    try {
                        val firstIdx = currentDecoder.dequeueOutputBuffer(bufferInfo, 8000)
                        if (firstIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                            updateResolutionFromFormat(currentDecoder.outputFormat)
                            continue
                        }
                        if (firstIdx < 0) continue

                        var latestIdx = firstIdx
                        var latestSize = bufferInfo.size
                        while (true) {
                            val nextIdx = currentDecoder.dequeueOutputBuffer(bufferInfo, 0)
                            if (nextIdx >= 0) {
                                // Descarta frames atrasados y conserva únicamente el más reciente
                                currentDecoder.releaseOutputBuffer(latestIdx, false)
                                latestIdx = nextIdx
                                latestSize = bufferInfo.size
                            } else {
                                if (nextIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                                    updateResolutionFromFormat(currentDecoder.outputFormat)
                                }
                                break
                            }
                        }

                        val doRender = latestSize > 0
                        currentDecoder.releaseOutputBuffer(latestIdx, doRender)
                        if (doRender) {
                            renderedFrames++
                            val nowNs = System.nanoTime()
                            val elapsedNs = nowNs - fpsWindowStartNs
                            if (elapsedNs >= 500_000_000L) {
                                currentFps = ((renderedFrames * 1_000_000_000L) / elapsedNs).toInt()
                                renderedFrames = 0
                                fpsWindowStartNs = nowNs
                                emitTelemetry(connected = true)
                            }
                        }
                    } catch (e: Exception) {
                        if (!isRunning) break
                        Log.e("H264StreamDecoder", "Error en drain thread: ${e.message}")
                    }
                }
            }.apply {
                name = "H264-DrainThread"
                priority = Thread.MAX_PRIORITY
                start()
            }

            processStream(connected.inputStream)
            true
        } catch (e: Exception) {
            Log.e("H264StreamDecoder", "Fallo crítico en decodificador: ${e.message}", e)
            true
        } finally {
            stop()
            emitTelemetry(connected = false)
        }
    }

    private fun updateResolutionFromFormat(outFmt: MediaFormat) {
        val w = extractFormatWidth(outFmt)
        val h = extractFormatHeight(outFmt)
        if (w > 0 && h > 0 && (w != currentWidth || h != currentHeight)) {
            currentWidth = w
            currentHeight = h
            Log.i("H264StreamDecoder", "Resolución detectada dinámicamente: ${w}x${h}")
            emitTelemetry(connected = isRunning)
        }
    }

    private fun processStream(inputStream: InputStream) {
        val buffer = ByteArray(2 * 1024 * 1024)
        var bufferLength = 0
        var hasSps = false
        var hasPps = false
        var isWaitingForKeyframe = true

        while (isRunning) {
            val bytesRead = inputStream.read(buffer, bufferLength, buffer.size - bufferLength)
            if (bytesRead == -1) break
            bufferLength += bytesRead

            var offset = 0
            while (offset < bufferLength - 3) {
                val is4ByteStart = (offset + 3 < bufferLength) &&
                    buffer[offset] == 0.toByte() &&
                    buffer[offset + 1] == 0.toByte() &&
                    buffer[offset + 2] == 0.toByte() &&
                    buffer[offset + 3] == 1.toByte()

                val is3ByteStart = !is4ByteStart &&
                    buffer[offset] == 0.toByte() &&
                    buffer[offset + 1] == 0.toByte() &&
                    buffer[offset + 2] == 1.toByte()

                if (is4ByteStart || is3ByteStart) {
                    val startCodeSize = if (is4ByteStart) 4 else 3

                    var nextStartCodeOffset = -1
                    var i = offset + startCodeSize
                    val searchLimit = bufferLength - 2
                    while (i < searchLimit) {
                        if (buffer[i] == 0.toByte() && buffer[i + 1] == 0.toByte()) {
                            if (buffer[i + 2] == 1.toByte() ||
                                (i + 3 < bufferLength && buffer[i + 2] == 0.toByte() && buffer[i + 3] == 1.toByte())
                            ) {
                                nextStartCodeOffset = i
                                break
                            }
                        }
                        i++
                    }

                    if (nextStartCodeOffset != -1) {
                        val nalLength = nextStartCodeOffset - offset
                        if (nalLength > startCodeSize) {
                            val nalType = buffer[offset + startCodeSize].toInt() and 0x1F
                            when (nalType) {
                                7 -> {
                                    hasSps = true
                                    feedDecoder(buffer, offset, nalLength, MediaCodec.BUFFER_FLAG_CODEC_CONFIG, isConfig = true)
                                }
                                8 -> {
                                    hasPps = true
                                    feedDecoder(buffer, offset, nalLength, MediaCodec.BUFFER_FLAG_CODEC_CONFIG, isConfig = true)
                                }
                                // Omitir AUD (9) y Filler Data CBR (12) para ahorrar buffers de entrada en MediaCodec
                                9, 12 -> {}
                                5 -> {
                                    if (hasSps && hasPps) {
                                        isWaitingForKeyframe = false
                                        feedDecoder(buffer, offset, nalLength, MediaCodec.BUFFER_FLAG_KEY_FRAME, isConfig = false)
                                    }
                                }
                                else -> {
                                    if (hasSps && hasPps && !isWaitingForKeyframe) {
                                        feedDecoder(buffer, offset, nalLength, 0, isConfig = false)
                                    }
                                }
                            }
                        }
                        offset = nextStartCodeOffset
                    } else {
                        break
                    }
                } else {
                    offset++
                }
            }

            if (offset > 0) {
                val remaining = bufferLength - offset
                if (remaining > 0) {
                    System.arraycopy(buffer, offset, buffer, 0, remaining)
                }
                bufferLength = remaining
            } else if (bufferLength == buffer.size) {
                bufferLength = 0
            }
        }
    }

    private fun feedDecoder(
        data: ByteArray,
        offset: Int,
        length: Int,
        flags: Int,
        isConfig: Boolean
    ) {
        val currentDecoder = this.decoder ?: return
        var retries = 4
        while (retries > 0 && isRunning) {
            try {
                val inputBufferIndex = currentDecoder.dequeueInputBuffer(8000)
                if (inputBufferIndex >= 0) {
                    val inputBuffer = currentDecoder.getInputBuffer(inputBufferIndex)
                    if (inputBuffer != null) {
                        inputBuffer.clear()
                        if (length <= inputBuffer.capacity()) {
                            inputBuffer.put(data, offset, length)
                            val pts = if (isConfig) 0L else System.nanoTime() / 1000L
                            currentDecoder.queueInputBuffer(inputBufferIndex, 0, length, pts, flags)
                        }
                    }
                    break
                } else {
                    retries--
                }
            } catch (e: Exception) {
                if (isRunning) {
                    Log.e("H264StreamDecoder", "Error alimentando MediaCodec: ${e.message}", e)
                }
                break
            }
        }
    }

    fun stop() {
        isRunning = false
        try {
            socket?.close()
        } catch (_: Exception) {
        }
        socket = null

        try {
            drainThread?.join(300)
        } catch (_: Exception) {
        }
        drainThread = null

        try {
            decoder?.stop()
            decoder?.release()
        } catch (_: Exception) {
        }
        decoder = null
    }
}
