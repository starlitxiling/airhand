package app.airhand.android.core

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.IOException
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.InetAddress
import java.net.NetworkInterface

/**
 * Wake-on-LAN（WOL）魔术包构建与局域网广播发送。
 *
 * * 支持 `AA:BB:CC:DD:EE:FF`、`AA-BB-CC-DD-EE-FF`、`AABB.CCDD.EEFF` 和 12 位连续十六进制格式；
 * * 拒绝全零、广播及多播 MAC 地址，规范化为大写冒号分隔格式；
 * * 向本机所有活跃 IPv4 网卡的子网定向广播地址以及 `255.255.255.255` 的 UDP 9 / 7 端口发送 102 字节魔术包。
 */
object WakeOnLan {
    private val PORTS = intArrayOf(9, 7)
    private const val HEX = "0123456789ABCDEF"

    /**
     * 解析 MAC 地址为 6 字节数组；格式无效、全零、广播或多播（首字节最低位为 1）均返回 null。
     */
    fun parseMac(input: String): ByteArray? {
        val trimmed = input.trim()
        if (trimmed.isEmpty()) return null

        val hex = when {
            ':' in trimmed -> {
                val parts = trimmed.split(':')
                if (parts.size != 6 || parts.any { it.length != 2 }) return null
                parts.joinToString("")
            }
            '-' in trimmed -> {
                val parts = trimmed.split('-')
                if (parts.size != 6 || parts.any { it.length != 2 }) return null
                parts.joinToString("")
            }
            '.' in trimmed -> {
                val parts = trimmed.split('.')
                if (parts.size != 3 || parts.any { it.length != 4 }) return null
                parts.joinToString("")
            }
            trimmed.length == 12 -> trimmed
            else -> return null
        }

        if (hex.length != 12) return null
        val bytes = ByteArray(6)
        for (i in 0 until 6) {
            val hi = hexDigit(hex[i * 2])
            val lo = hexDigit(hex[i * 2 + 1])
            if (hi < 0 || lo < 0) return null
            bytes[i] = ((hi shl 4) or lo).toByte()
        }

        if (!isValidUnicastMac(bytes)) return null
        return bytes
    }

    /** 校验 6 字节 MAC 是否为有效单播物理地址：拒绝全零、广播和多播。 */
    fun isValidUnicastMac(bytes: ByteArray): Boolean {
        if (bytes.size != 6) return false
        val allZero = bytes.all { it == 0.toByte() }
        val allFf = bytes.all { it == 0xFF.toByte() }
        val multicast = (bytes[0].toInt() and 0x01) != 0
        return !allZero && !allFf && !multicast
    }

    /** 校验并规范化 MAC 地址为大写 `AA:BB:CC:DD:EE:FF` 格式；无效返回 null。 */
    fun normalizeMac(input: String): String? = parseMac(input)?.let(::formatMac)

    /** 构造标准 102 字节 WOL 魔术包（6 字节 `0xFF` + 目标 MAC 重复 16 次）。 */
    fun buildMagicPacket(macBytes: ByteArray): ByteArray {
        require(macBytes.size == 6) { "MAC address must be 6 bytes" }
        val packet = ByteArray(102)
        for (i in 0 until 6) {
            packet[i] = 0xFF.toByte()
        }
        for (repeat in 0 until 16) {
            System.arraycopy(macBytes, 0, packet, 6 + repeat * 6, 6)
        }
        return packet
    }

    /**
     * 在 [Dispatchers.IO] 上向局域网广播地址的 UDP 9 / 7 端口发送魔术包。
     * 成功时返回规范化后的 MAC 字符串（如 `"AA:BB:CC:DD:EE:FF"`）。
     */
    suspend fun send(mac: String): Result<String> = withContext(Dispatchers.IO) {
        val bytes = parseMac(mac)
            ?: return@withContext Result.failure(IllegalArgumentException("Invalid MAC address"))
        val normalized = formatMac(bytes)
        val packet = buildMagicPacket(bytes)
        val targets = broadcastTargets()

        var sent = 0
        var lastErr: Throwable? = null
        try {
            DatagramSocket().use { socket ->
                socket.broadcast = true
                for (target in targets) {
                    for (port in PORTS) {
                        runCatching {
                            socket.send(DatagramPacket(packet, packet.size, target, port))
                            sent++
                        }.onFailure { lastErr = it }
                    }
                }
            }
        } catch (e: Exception) {
            return@withContext Result.failure(e)
        }

        if (sent == 0) {
            Result.failure(lastErr ?: IOException("No WOL broadcast packets could be sent"))
        } else {
            Result.success(normalized)
        }
    }

    internal fun broadcastTargets(): List<InetAddress> {
        val targets = LinkedHashSet<InetAddress>()
        runCatching {
            val ifaces = NetworkInterface.getNetworkInterfaces() ?: return@runCatching
            while (ifaces.hasMoreElements()) {
                val iface = ifaces.nextElement()
                val usable = runCatching { iface.isUp && !iface.isLoopback }.getOrDefault(false)
                if (!usable) continue
                for (addr in iface.interfaceAddresses) {
                    val ip = addr.address
                    val bcast = addr.broadcast
                    if (ip is Inet4Address && !ip.isLoopbackAddress &&
                        bcast is Inet4Address && !bcast.isAnyLocalAddress && !bcast.isLoopbackAddress
                    ) {
                        targets.add(bcast)
                    }
                }
            }
        }
        runCatching { targets.add(InetAddress.getByName("255.255.255.255")) }
        return targets.toList()
    }

    private fun formatMac(bytes: ByteArray): String {
        val sb = StringBuilder(17)
        for (i in 0 until 6) {
            if (i > 0) sb.append(':')
            val v = bytes[i].toInt() and 0xFF
            sb.append(HEX[v ushr 4])
            sb.append(HEX[v and 0x0F])
        }
        return sb.toString()
    }

    private fun hexDigit(c: Char): Int = when (c) {
        in '0'..'9' -> c - '0'
        in 'a'..'f' -> c - 'a' + 10
        in 'A'..'F' -> c - 'A' + 10
        else -> -1
    }
}
