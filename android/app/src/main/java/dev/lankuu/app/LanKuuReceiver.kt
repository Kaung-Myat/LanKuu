package dev.lankuu.app

import android.content.ContentValues
import android.content.Context
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.util.Log
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.ByteArrayOutputStream
import java.net.BindException
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketTimeoutException
import java.nio.charset.StandardCharsets
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.RejectedExecutionException
import java.util.ArrayDeque
import java.util.HashSet
import java.util.concurrent.ConcurrentHashMap

internal class LanKuuReceiver(
    private val context: Context,
    private val report: (String) -> Unit,
    private val pairingToken: () -> String?,
) {
    private val running = AtomicBoolean(false)
    private val generation = AtomicInteger(0)
    private val transfers = ThreadPoolExecutor(4, 4, 0, TimeUnit.MILLISECONDS, ArrayBlockingQueue(1))
    private val replayLock = Any()
    private val receivedNonces = HashSet<String>()
    private val nonceOrder = ArrayDeque<String>()
    private val recentPeers = ConcurrentHashMap<String, Long>()
    @Volatile
    private var serverSocket: ServerSocket? = null
    @Volatile
    private var discoverySocket: DatagramSocket? = null

    fun start() {
        if (!running.compareAndSet(false, true)) return
        val session = generation.incrementAndGet()
        Thread({ receiveLoop(session) }, "lankuu-receiver").start()
    }

    fun stop() {
        generation.incrementAndGet()
        running.set(false)
        runCatching { serverSocket?.close() }
        runCatching { discoverySocket?.close() }
        transfers.shutdownNow()
        serverSocket = null
        discoverySocket = null
    }

    fun isRunning(): Boolean = running.get()

    private fun isSessionActive(session: Int): Boolean =
        running.get() && generation.get() == session

    private fun receiveLoop(session: Int) {
        var localServer: ServerSocket? = null
        try {
            val server = bindServerSocket()
            localServer = server
            if (!isSessionActive(session)) {
                server.close()
                return
            }
            serverSocket = server
            val activePort = server.localPort
            Thread(
                { discoveryLoop(session, activePort) },
                "lankuu-discovery-responder",
            ).start()
            report("Receiving on port $activePort")
            while (isSessionActive(session)) {
                val socket = try {
                    server.accept()
                } catch (error: Exception) {
                    if (!isSessionActive(session)) break else throw error
                }
                val now = System.currentTimeMillis()
                val peer = socket.inetAddress.hostAddress.orEmpty()
                val previous = recentPeers.put(peer, now)
                if (previous != null && now - previous < MIN_CONNECTION_INTERVAL_MS) {
                    socket.close()
                    continue
                }
                try {
                    transfers.execute { handle(socket) }
                } catch (_: RejectedExecutionException) {
                    socket.close()
                }
            }
        } catch (error: Exception) {
            if (isSessionActive(session)) {
                Log.e(LOG_TAG, "Receiver failed to start or stopped unexpectedly", error)
                report("Receiver error: ${error.userMessage()}")
            }
        } finally {
            runCatching { localServer?.close() }
            if (serverSocket === localServer) serverSocket = null
            if (generation.get() == session) running.set(false)
        }
    }

    private fun bindServerSocket(): ServerSocket {
        return try {
            newServerSocket(LanKuuProtocol.transferPort)
        } catch (error: BindException) {
            Log.w(LOG_TAG, "Port ${LanKuuProtocol.transferPort} is busy; selecting a free port", error)
            newServerSocket(0)
        }
    }

    private fun newServerSocket(port: Int): ServerSocket {
        val server = ServerSocket()
        return try {
            server.reuseAddress = true
            server.bind(InetSocketAddress(port))
            server
        } catch (error: Exception) {
            runCatching { server.close() }
            throw error
        }
    }

    private fun handle(socket: Socket) {
        socket.use {
            it.soTimeout = 5_000
            val input = DataInputStream(BufferedInputStream(it.getInputStream(), 1024 * 1024))
            val output = DataOutputStream(it.getOutputStream())
            try {
                val token = pairingToken() ?: error("This device has not been paired")
                val magic = ByteArray(LanKuuProtocol.magic.size)
                input.readFully(magic)
                require(magic.contentEquals(LanKuuProtocol.magic)) { "Not a LanKuu v4 message" }
                val clientPublic = ByteArray(32)
                input.readFully(clientPublic)
                val (serverPublic, serverMac, key) = LanKuuProtocol.acceptHandshake(token, clientPublic)
                output.write(serverPublic)
                output.write(serverMac)
                output.flush()
                val prefix = ByteArray(8)
                input.readFully(prefix)
                val header = LanKuuProtocol.header(LanKuuProtocol.decrypt(key, prefix, 0,
                    LanKuuProtocol.readFrame(input, LanKuuProtocol.maxNameBytes + 11 + LanKuuProtocol.gcmTagBytes)))
                require(recordNonce(prefix)) { "This transfer was already received" }
                it.soTimeout = 30_000
                when (header.kind) {
                    LanKuuProtocol.Kind.TEXT -> receiveText(input, header, key, prefix)
                    LanKuuProtocol.Kind.FILE -> receiveFile(input, header, key, prefix)
                }
                LanKuuProtocol.writeFrame(output, LanKuuProtocol.encrypt(key, prefix,
                    LanKuuProtocol.chunkCount(header.payloadLength) + 1, "OK".toByteArray(Charsets.US_ASCII)))
                output.flush()
            } catch (error: Exception) {
                runCatching {
                    output.flush()
                }
                report("Transfer failed: ${error.userMessage()}")
            }
        }
    }

    private fun receiveText(input: DataInputStream, header: LanKuuProtocol.Header, key: ByteArray, prefix: ByteArray) {
        require(header.payloadLength <= LanKuuProtocol.maxTextBytes) { "Text payload is too large" }
        val bytes = ByteArrayOutputStream(header.payloadLength.toInt())
        readEncrypted(input, bytes, header.payloadLength, key, prefix)
        report("Text received:\n${bytes.toString(StandardCharsets.UTF_8.name())}")
    }

    private fun receiveFile(input: DataInputStream, header: LanKuuProtocol.Header, key: ByteArray, prefix: ByteArray) {
        require(header.payloadLength <= LanKuuProtocol.maxFileBytes) { "File payload is too large" }
        val resolver = context.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, LanKuuProtocol.safeFileName(header.name))
            put(MediaStore.MediaColumns.MIME_TYPE, "application/octet-stream")
            put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/LanKuu")
            put(MediaStore.MediaColumns.IS_PENDING, 1)
        }
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: error("Could not create the destination file")
        try {
            resolver.openOutputStream(uri, "w")?.use { rawOutput ->
                val output = BufferedOutputStream(rawOutput, 1024 * 1024)
                readEncrypted(input, output, header.payloadLength, key, prefix)
                output.flush()
            } ?: error("Could not open the destination file")

            val complete = ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }
            resolver.update(uri, complete, null, null)
            report("Received ${header.name} in Downloads/LanKuu")
        } catch (error: Exception) {
            resolver.delete(uri, null, null)
            throw error
        }
    }

    private fun readEncrypted(input: DataInputStream, output: java.io.OutputStream, length: Long, key: ByteArray, prefix: ByteArray) {
        var copied = 0L
        for (counter in 1..LanKuuProtocol.chunkCount(length)) {
            val wanted = minOf(LanKuuProtocol.chunkBytes.toLong(), length - copied).toInt()
            val encrypted = LanKuuProtocol.readFrame(input, wanted + LanKuuProtocol.gcmTagBytes)
            require(encrypted.size == wanted + LanKuuProtocol.gcmTagBytes) { "Invalid encrypted chunk" }
            val plaintext = LanKuuProtocol.decrypt(key, prefix, counter, encrypted)
            require(plaintext.size == wanted) { "Invalid encrypted chunk" }
            output.write(plaintext)
            copied += wanted
        }
    }

    private fun recordNonce(prefix: ByteArray): Boolean = synchronized(replayLock) {
        val key = prefix.joinToString(separator = "") { "%02x".format(it) }
        if (!receivedNonces.add(key)) return@synchronized false
        nonceOrder.addLast(key)
        if (nonceOrder.size > MAX_RECEIVED_NONCES) receivedNonces.remove(nonceOrder.removeFirst())
        true
    }

    private fun discoveryLoop(session: Int, transferPort: Int) {
        var localSocket: DatagramSocket? = null
        try {
            LanKuuDiscovery.withMulticastLock(context) {
                val socket = DatagramSocket(null).also {
                    it.reuseAddress = true
                    it.bind(InetSocketAddress(LanKuuProtocol.discoveryPort))
                    it.soTimeout = 300
                }
                localSocket = socket
                if (!isSessionActive(session)) {
                    socket.close()
                    return@withMulticastLock
                }
                discoverySocket = socket
                val buffer = ByteArray(128)
                val deviceName = Build.MODEL.replace('|', '_')
                val response = (
                    "${LanKuuProtocol.discoveryResponsePrefix}|$deviceName|$transferPort"
                ).toByteArray(StandardCharsets.UTF_8)

                while (isSessionActive(session)) {
                    val request = DatagramPacket(buffer, buffer.size)
                    try {
                        socket.receive(request)
                        if (request.data.copyOf(request.length).contentEquals(LanKuuProtocol.discoveryQuery)) {
                            socket.send(DatagramPacket(response, response.size, request.address, request.port))
                        }
                    } catch (_: SocketTimeoutException) {
                        // Re-check the running flag.
                    }
                }
            }
        } catch (error: Exception) {
            if (isSessionActive(session)) {
                Log.w(LOG_TAG, "Discovery responder is unavailable", error)
                report("Discovery unavailable: ${error.userMessage()}")
            }
        } finally {
            runCatching { localSocket?.close() }
            if (discoverySocket === localSocket) discoverySocket = null
        }
    }

    private companion object {
        const val LOG_TAG = "LanKuuReceiver"
        const val MAX_RECEIVED_NONCES = 4_096
        const val MIN_CONNECTION_INTERVAL_MS = 1_000L
    }
}

private fun Throwable.userMessage(): String = message ?: javaClass.simpleName
