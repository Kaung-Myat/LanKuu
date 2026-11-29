package dev.lankuu.app

import android.content.ContentResolver
import android.database.Cursor
import android.net.Uri
import android.provider.OpenableColumns
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.net.InetSocketAddress
import java.net.Socket

internal class LanKuuSender(private val resolver: ContentResolver) {
    data class FileFailure(val name: String, val reason: String)

    data class BatchResult(
        val deliveredNames: List<String>,
        val failures: List<FileFailure>,
    )

    fun sendText(host: String, port: Int, pairingToken: String, text: String, onProgress: (Long, Long) -> Unit = { _, _ -> }) {
        val bytes = text.toByteArray(Charsets.UTF_8)
        require(bytes.size.toLong() <= LanKuuProtocol.maxTextBytes) { "Text is too large" }
        bytes.inputStream().use { input ->
            send(
                host,
                port,
                LanKuuProtocol.Header(
                    LanKuuProtocol.Kind.TEXT,
                    "message.txt",
                    bytes.size.toLong(),
                ),
                pairingToken,
                input,
                onProgress,
            )
        }
    }

    fun sendFile(host: String, port: Int, pairingToken: String, uri: Uri, onProgress: (Long, Long) -> Unit = { _, _ -> }): String {
        return sendFile(host, port, pairingToken, uri, fileDetails(uri), onProgress)
    }

    fun sendFiles(
        host: String,
        port: Int,
        pairingToken: String,
        uris: List<Uri>,
        onFileStarting: (index: Int, total: Int, name: String) -> Unit,
    ): BatchResult {
        require(uris.isNotEmpty()) { "Choose at least one file" }
        val delivered = mutableListOf<String>()
        val failures = mutableListOf<FileFailure>()

        uris.forEachIndexed { index, uri ->
            val details = runCatching { fileDetails(uri) }
            val name = details.getOrNull()?.first
                ?: LanKuuProtocol.safeFileName(uri.lastPathSegment ?: "selected-file")
            onFileStarting(index + 1, uris.size, name)
            details
                .mapCatching { sendFile(host, port, pairingToken, uri, it) }
                .onSuccess(delivered::add)
                .onFailure { error ->
                    failures += FileFailure(name, error.message ?: error.javaClass.simpleName)
                }
        }
        return BatchResult(delivered, failures)
    }

    private fun sendFile(
        host: String,
        port: Int,
        pairingToken: String,
        uri: Uri,
        details: Pair<String, Long>,
        onProgress: (Long, Long) -> Unit = { _, _ -> },
    ): String {
        val (name, size) = details
        require(size in 0..LanKuuProtocol.maxFileBytes) { "The selected file is too large" }
        resolver.openInputStream(uri)?.use { input ->
            send(
                host,
                port,
                LanKuuProtocol.Header(LanKuuProtocol.Kind.FILE, name, size),
                pairingToken,
                input,
                onProgress,
            )
        } ?: error("Could not open the selected file")
        return name
    }

    private fun send(
        host: String,
        port: Int,
        header: LanKuuProtocol.Header,
        pairingToken: String,
        source: java.io.InputStream,
        onProgress: (Long, Long) -> Unit,
    ) {
        Socket().use { socket ->
            socket.connect(InetSocketAddress(host, port), 8_000)
            socket.soTimeout = 30_000
            socket.tcpNoDelay = true
            socket.sendBufferSize = 4 * 1024 * 1024
            socket.receiveBufferSize = 1024 * 1024
            val output = DataOutputStream(BufferedOutputStream(socket.getOutputStream(), 1024 * 1024))
            val handshake = LanKuuProtocol.beginClientHandshake()
            output.write(LanKuuProtocol.magic)
            output.write(handshake.publicKey)
            output.flush()
            val handshakeInput = DataInputStream(socket.getInputStream())
            val serverPublic = ByteArray(32).also(handshakeInput::readFully)
            val serverMac = ByteArray(32).also(handshakeInput::readFully)
            val key = LanKuuProtocol.finishClientHandshake(handshake, pairingToken, serverPublic, serverMac)
            val prefix = LanKuuProtocol.noncePrefix()
            output.write(prefix)
            LanKuuProtocol.writeFrame(output, LanKuuProtocol.encrypt(key, prefix, 0, LanKuuProtocol.metadata(header)))
            val inputSource = DataInputStream(BufferedInputStream(source, 1024 * 1024))
            var copied = 0L
            onProgress(0, header.payloadLength)
            for (counter in 1..LanKuuProtocol.chunkCount(header.payloadLength)) {
                val count = minOf(LanKuuProtocol.chunkBytes.toLong(), header.payloadLength - copied).toInt()
                val chunk = ByteArray(count)
                inputSource.readFully(chunk)
                LanKuuProtocol.writeFrame(output, LanKuuProtocol.encrypt(key, prefix, counter, chunk))
                copied += count
                onProgress(copied, header.payloadLength)
            }
            output.flush()
            socket.shutdownOutput()

            val input = handshakeInput
            val ack = LanKuuProtocol.decrypt(key, prefix, LanKuuProtocol.chunkCount(header.payloadLength) + 1,
                LanKuuProtocol.readFrame(input, LanKuuProtocol.gcmTagBytes + 2))
            require(ack.contentEquals("OK".toByteArray(Charsets.US_ASCII))) {
                "The receiver rejected the transfer"
            }
        }
    }

    private fun fileDetails(uri: Uri): Pair<String, Long> {
        var name: String? = null
        var size = -1L
        val cursor: Cursor? = resolver.query(
            uri,
            arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
            null,
            null,
            null,
        )
        cursor?.use {
            if (it.moveToFirst()) {
                val nameIndex = it.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                val sizeIndex = it.getColumnIndex(OpenableColumns.SIZE)
                if (nameIndex >= 0 && !it.isNull(nameIndex)) name = it.getString(nameIndex)
                if (sizeIndex >= 0 && !it.isNull(sizeIndex)) size = it.getLong(sizeIndex)
            }
        }
        if (size < 0) size = resolver.openAssetFileDescriptor(uri, "r")?.use { it.length } ?: -1L
        return LanKuuProtocol.safeFileName(name ?: "shared-file") to size
    }
}
