package dev.lankuu.app

import android.content.Context
import android.net.ConnectivityManager
import android.net.wifi.WifiManager
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.Inet4Address
import java.net.SocketTimeoutException
import java.nio.charset.StandardCharsets

internal object LanKuuDiscovery {
    data class Device(val name: String, val host: String, val port: Int)

    fun discover(context: Context, timeoutMillis: Long = 2_000): List<Device> {
        val found = linkedMapOf<String, Device>()
        withMulticastLock(context) {
            DatagramSocket().use { socket ->
                socket.broadcast = true
                socket.soTimeout = 250
                broadcastAddresses(context).forEach { broadcast ->
                    socket.send(
                        DatagramPacket(
                            LanKuuProtocol.discoveryQuery,
                            LanKuuProtocol.discoveryQuery.size,
                            broadcast,
                            LanKuuProtocol.discoveryPort,
                        ),
                    )
                }

                val deadline = System.currentTimeMillis() + timeoutMillis
                val buffer = ByteArray(512)
                while (System.currentTimeMillis() < deadline) {
                    val packet = DatagramPacket(buffer, buffer.size)
                    try {
                        socket.receive(packet)
                        val message = String(packet.data, 0, packet.length, StandardCharsets.UTF_8)
                        parse(message, packet.address.hostAddress ?: continue)?.let { device ->
                            found["${device.host}:${device.port}"] = device
                        }
                    } catch (_: SocketTimeoutException) {
                        // Keep collecting until the overall deadline.
                    }
                }
            }
        }
        return found.values.toList()
    }

    private fun broadcastAddresses(context: Context): Set<InetAddress> {
        val addresses = linkedSetOf(InetAddress.getByName("255.255.255.255"))
        val connectivity = context.applicationContext
            .getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
        val properties = connectivity?.activeNetwork?.let(connectivity::getLinkProperties)
        properties?.linkAddresses
            ?.filter { it.address is Inet4Address && it.prefixLength in 1..30 }
            ?.forEach { link ->
                val bytes = link.address.address.copyOf()
                var prefixBits = link.prefixLength
                for (index in bytes.indices) {
                    val networkBits = prefixBits.coerceIn(0, 8)
                    val mask = if (networkBits == 0) 0 else (0xff shl (8 - networkBits)) and 0xff
                    bytes[index] = ((bytes[index].toInt() and mask) or (mask xor 0xff)).toByte()
                    prefixBits -= networkBits
                }
                addresses += InetAddress.getByAddress(bytes)
            }
        return addresses
    }

    inline fun <T> withMulticastLock(context: Context, block: () -> T): T {
        val manager = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
        val lock = manager?.createMulticastLock("lankuu-discovery")?.apply {
            setReferenceCounted(false)
        }
        try {
            lock?.acquire()
            return block()
        } finally {
            if (lock?.isHeld == true) lock.release()
        }
    }

    private fun parse(message: String, host: String): Device? {
        val fields = message.split('|')
        if (fields.size != 3 || fields[0] != LanKuuProtocol.discoveryResponsePrefix) return null
        val port = fields[2].toIntOrNull() ?: return null
        return Device(fields[1], host, port)
    }
}
