package app.airhand.android.controller

import app.airhand.android.core.Code
import app.airhand.android.data.SavedDevice
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject

/** 每条服务器连接独立管理订阅。在 ControllerClient 的锁内更新，没出现在快照里表示未知。 */
internal class DevicePresence(private val defaultAddress: String = "") {
    private var generation = 0L
    private var watchedServer = ""
    private var watched = emptyMap<String, String>()
    private val _online = MutableStateFlow<Map<String, Boolean>>(emptyMap())
    val online = _online.asStateFlow()

    fun replace(devices: List<SavedDevice>): JSONObject? = replace(defaultAddress, devices)

    fun replace(address: String, devices: List<SavedDevice>): JSONObject? {
        val target = address.trim()
        val next = buildMap {
            for (d in devices) {
                if (target.isEmpty()) continue
                if (d.server.isNotEmpty() && !d.server.equals(target, ignoreCase = true)) continue
                if (Code.parse(d.code) != d.code || d.code in this) continue
                val resume = d.resume ?: continue
                if (!TOKEN.matches(resume)) continue
                put(d.code, resume)
                if (size == 128) break
            }
        }
        if (next == watched && (next.isEmpty() || target.equals(watchedServer, ignoreCase = true))) return null
        watchedServer = if (next.isEmpty()) "" else target
        watched = next
        generation = (generation + 1) and 0xffff_ffffL
        _online.value = emptyMap()
        return JSONObject()
            .put("cmd", "watchDevices")
            .put("generation", generation)
            .put("devices", JSONArray(next.map { (code, resume) ->
                JSONObject().put("code", code.toInt()).put("resume", Resume.toJson(resume))
            }))
    }

    fun snapshot(event: JSONObject) {
        if (watched.isEmpty() || event.optLong("generation", -1) != generation) return
        val online = event.optJSONArray("online") ?: return
        val offline = event.optJSONArray("offline") ?: return
        _online.value = buildMap {
            fun add(codes: JSONArray, value: Boolean) {
                for (i in 0 until codes.length()) {
                    val code = codes.optInt(i).toString()
                    if (code in watched) put(code, value)
                }
            }
            add(offline, false)
            add(online, true)
        }
    }

    private companion object {
        val TOKEN = Regex("[0-9a-fA-F]{32}")
    }
}
