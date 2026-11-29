package dev.lankuu.app

import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.EOFException
import java.io.InputStream
import java.io.OutputStream
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec
import javax.crypto.Mac
import org.bouncycastle.math.ec.rfc7748.X25519

internal object LanKuuProtocol {
    val magic: ByteArray = "LANKUU04".toByteArray(StandardCharsets.US_ASCII)
    val discoveryQuery: ByteArray = "LANKUU_DISCOVER_V1".toByteArray(StandardCharsets.US_ASCII)
    const val discoveryResponsePrefix = "LANKUU_HERE_V1"
    const val transferPort = 45_454
    const val discoveryPort = 45_455
    const val maxNameBytes = 1_024
    const val maxPairingTokenBytes = 128
    const val maxTextBytes = 16L * 1_024L * 1_024L
    const val maxFileBytes = 4L * 1_024L * 1_024L * 1_024L
    // Keep this in sync with lankuu-core. 256 KiB reduces per-frame crypto and
    // socket overhead without buffering an entire file.
    const val chunkBytes = 256 * 1024
    const val gcmTagBytes = 16

    enum class Kind(val wireValue: Int) {
        TEXT(1),
        FILE(2);

        companion object {
            fun fromWire(value: Int): Kind = entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unsupported payload kind: $value")
        }
    }

    data class Header(
        val kind: Kind,
        val name: String,
        val payloadLength: Long,
    )

    data class ClientHandshake(val privateKey: ByteArray, val publicKey: ByteArray)

    fun beginClientHandshake(): ClientHandshake {
        val privateKey = ByteArray(32)
        X25519.generatePrivateKey(SecureRandom(), privateKey)
        val publicKey = ByteArray(32)
        X25519.generatePublicKey(privateKey, 0, publicKey, 0)
        return ClientHandshake(privateKey, publicKey)
    }

    fun finishClientHandshake(handshake: ClientHandshake, token: String, serverPublic: ByteArray, serverMac: ByteArray): ByteArray {
        val authKey = pairingKey(token)
        val transcript = handshakeTranscript(handshake.publicKey, serverPublic)
        require(MessageDigest.isEqual(hmac(authKey, transcript), serverMac)) { "Secure session authentication failed" }
        val shared = ByteArray(32)
        require(X25519.calculateAgreement(handshake.privateKey, 0, serverPublic, 0, shared, 0)) { "Invalid server key" }
        return hkdf(authKey, shared, "lankuu-v4-session".toByteArray(StandardCharsets.US_ASCII) + transcript)
    }

    fun acceptHandshake(token: String, clientPublic: ByteArray): Triple<ByteArray, ByteArray, ByteArray> {
        val privateKey = ByteArray(32)
        X25519.generatePrivateKey(SecureRandom(), privateKey)
        val publicKey = ByteArray(32)
        X25519.generatePublicKey(privateKey, 0, publicKey, 0)
        val transcript = handshakeTranscript(clientPublic, publicKey)
        val authKey = pairingKey(token)
        val shared = ByteArray(32)
        require(X25519.calculateAgreement(privateKey, 0, clientPublic, 0, shared, 0)) { "Invalid client key" }
        return Triple(publicKey, hmac(authKey, transcript), hkdf(authKey, shared,
            "lankuu-v4-session".toByteArray(StandardCharsets.US_ASCII) + transcript))
    }

    private fun handshakeTranscript(client: ByteArray, server: ByteArray) =
        magic + "x25519-server".toByteArray(StandardCharsets.US_ASCII) + client + server

    private fun hmac(key: ByteArray, value: ByteArray): ByteArray = Mac.getInstance("HmacSHA256").run {
        init(SecretKeySpec(key, "HmacSHA256")); doFinal(value)
    }

    private fun hkdf(salt: ByteArray, input: ByteArray, info: ByteArray): ByteArray {
        val prk = hmac(salt, input)
        return hmac(prk, info + byteArrayOf(1)).copyOf(32)
    }

    fun pairingKey(token: String): ByteArray {
        require(token.toByteArray(StandardCharsets.UTF_8).size in 1..maxPairingTokenBytes) { "Invalid pairing token" }
        return MessageDigest.getInstance("SHA-256").digest(token.toByteArray(StandardCharsets.UTF_8))
    }

    fun noncePrefix(): ByteArray = ByteArray(8).also { SecureRandom().nextBytes(it) }

    fun encrypt(key: ByteArray, prefix: ByteArray, counter: Int, plaintext: ByteArray): ByteArray =
        cipher(Cipher.ENCRYPT_MODE, key, prefix, counter).doFinal(plaintext)

    fun decrypt(key: ByteArray, prefix: ByteArray, counter: Int, ciphertext: ByteArray): ByteArray =
        cipher(Cipher.DECRYPT_MODE, key, prefix, counter).doFinal(ciphertext)

    private fun cipher(mode: Int, key: ByteArray, prefix: ByteArray, counter: Int): Cipher {
        require(prefix.size == 8)
        val nonce = prefix + byteArrayOf(
            (counter ushr 24).toByte(), (counter ushr 16).toByte(),
            (counter ushr 8).toByte(), counter.toByte(),
        )
        return Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(mode, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
            updateAAD(magic)
        }
    }

    fun metadata(header: Header): ByteArray {
        val name = header.name.toByteArray(StandardCharsets.UTF_8)
        require(name.isNotEmpty() && name.size <= maxNameBytes) { "Invalid payload name" }
        return byteArrayOf(header.kind.wireValue.toByte(), (name.size ushr 8).toByte(), name.size.toByte()) +
            java.nio.ByteBuffer.allocate(8).putLong(header.payloadLength).array() + name
    }

    fun header(metadata: ByteArray): Header {
        require(metadata.size >= 11) { "Invalid encrypted metadata" }
        val nameLength = ((metadata[1].toInt() and 0xff) shl 8) or (metadata[2].toInt() and 0xff)
        require(nameLength in 1..maxNameBytes && metadata.size == 11 + nameLength) { "Invalid payload name length" }
        val length = java.nio.ByteBuffer.wrap(metadata, 3, 8).long
        require(length >= 0) { "Invalid payload length" }
        return Header(Kind.fromWire(metadata[0].toInt() and 0xff), String(metadata, 11, nameLength, StandardCharsets.UTF_8), length)
    }

    fun writeFrame(output: DataOutputStream, frame: ByteArray) { output.writeInt(frame.size); output.write(frame) }
    fun readFrame(input: DataInputStream, maximum: Int): ByteArray {
        val length = input.readInt()
        require(length in gcmTagBytes..maximum) { "Invalid encrypted frame length" }
        return ByteArray(length).also(input::readFully)
    }

    fun chunkCount(length: Long): Int = ((length + chunkBytes - 1) / chunkBytes).also {
        require(it <= Int.MAX_VALUE) { "Payload is too large" }
    }.toInt()

    fun copyExactly(input: InputStream, output: OutputStream, expected: Long): Long {
        var remaining = expected
        var copied = 0L
        val buffer = ByteArray(1024 * 1024)
        while (remaining > 0) {
            val count = input.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
            if (count < 0) throw EOFException("Expected $expected bytes but received $copied")
            output.write(buffer, 0, count)
            remaining -= count
            copied += count
        }
        return copied
    }

    fun safeFileName(raw: String): String {
        val component = raw.substringAfterLast('/').substringAfterLast('\\')
        val cleaned = component.map { character ->
            if (character.isISOControl() || character == '/' || character == '\\') '_' else character
        }.joinToString("")
        return if (cleaned.isBlank() || cleaned == "." || cleaned == "..") "received.bin" else cleaned
    }
}
