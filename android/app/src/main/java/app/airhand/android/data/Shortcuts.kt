package app.airhand.android.data

import android.content.Context
import androidx.annotation.StringRes
import app.airhand.android.R
import app.airhand.android.core.OsKind
import app.airhand.android.core.optStringOrNull
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.UUID

/**
 * 快捷键（控制电脑时）：只存在控制端，按的是 W3C `KeyboardEvent.code`，用现有的按键协议发，被控端不用改。
 * 内置的 [id] 是它的字符串资源名，[title] 为空时显示内置的名字（跟着语言变）；自己加的 [id] 以 `custom:` 开头
 */
data class SavedShortcut(val id: String, val title: String?, val codes: List<String>) {
    /** 自己加的（只有这些能删） */
    val custom: Boolean get() = id.startsWith(CUSTOM)

    fun toJson(): JSONObject = JSONObject().put("id", id).put("title", title ?: JSONObject.NULL).put("codes", JSONArray(codes))

    companion object {
        const val CUSTOM = "custom:"

        /** 一个快捷键最多几个键 */
        const val MAX_KEYS = 4

        private val MODIFIERS = setOf("ControlLeft", "ControlRight", "ShiftLeft", "ShiftRight", "AltLeft", "AltRight", "MetaLeft", "MetaRight")

        fun custom() = SavedShortcut(CUSTOM + UUID.randomUUID(), null, emptyList())

        /** 键盘上的键（W3C code 只有字母数字）：鼠标键、滚轮、手柄的按钮（`mouse:left`、`pad:a`）不行 */
        fun isKey(code: String): Boolean = code.length in 1..32 && code.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' }

        /** 修饰键放在前面：按顺序按下、倒序松开，先选了 C 再选 Ctrl 也是 Ctrl+C */
        fun ordered(codes: List<String>): List<String> = codes.sortedBy { if (it in MODIFIERS) 0 else 1 }

        fun parse(o: JSONObject): SavedShortcut? {
            val id = o.optString("id").takeIf { it.isNotBlank() } ?: return null
            val a = o.optJSONArray("codes") ?: return null
            val codes = (0 until a.length()).map { a.optString(it) }
            if (codes.isEmpty() || codes.size > MAX_KEYS || !codes.all(::isKey)) return null
            return SavedShortcut(id, o.optStringOrNull("title")?.takeIf { it.isNotBlank() }, codes)
        }
    }
}

data class ShortcutPreset(val id: String, @StringRes val label: Int, val codes: List<String>) {
    fun saved() = SavedShortcut(id, null, codes)
}

/** 内置的快捷键：按被控端的系统（Mac 的复制是 ⌘C，Windows / Linux 是 Ctrl+C） */
object ShortcutDefaults {
    /** 有快捷键的系统：电脑。手机那边是系统操作（通知栏、截屏……） */
    fun supports(os: OsKind): Boolean = os == OsKind.MAC || os == OsKind.WINDOWS || os == OsKind.LINUX

    fun forOs(os: OsKind): List<ShortcutPreset> = when (os) {
        OsKind.MAC -> listOf(
            ShortcutPreset("combo_cmd_tab", R.string.combo_cmd_tab, listOf("MetaLeft", "Tab")),
            ShortcutPreset("combo_spotlight", R.string.combo_spotlight, listOf("MetaLeft", "Space")),
            ShortcutPreset("combo_mission_control", R.string.combo_mission_control, listOf("ControlLeft", "ArrowUp")),
            ShortcutPreset("combo_cmd_w", R.string.combo_cmd_w, listOf("MetaLeft", "KeyW")),
            ShortcutPreset("combo_cmd_q", R.string.combo_cmd_q, listOf("MetaLeft", "KeyQ")),
            ShortcutPreset("combo_force_quit", R.string.combo_force_quit, listOf("MetaLeft", "AltLeft", "Escape")),
            ShortcutPreset("combo_lock_mac", R.string.combo_lock_mac, listOf("ControlLeft", "MetaLeft", "KeyQ")),
            ShortcutPreset("combo_screenshot_mac", R.string.combo_screenshot_mac, listOf("MetaLeft", "ShiftLeft", "Digit5")),
            ShortcutPreset("combo_copy_mac", R.string.combo_copy_mac, listOf("MetaLeft", "KeyC")),
            ShortcutPreset("combo_paste_mac", R.string.combo_paste_mac, listOf("MetaLeft", "KeyV")),
            ShortcutPreset("combo_undo_mac", R.string.combo_undo_mac, listOf("MetaLeft", "KeyZ")),
        )
        OsKind.WINDOWS -> listOf(
            ShortcutPreset("combo_ctrl_alt_del", R.string.combo_ctrl_alt_del, listOf("ControlLeft", "AltLeft", "Delete")),
            ShortcutPreset("combo_alt_tab", R.string.combo_alt_tab, listOf("AltLeft", "Tab")),
            ShortcutPreset("combo_win", R.string.combo_win, listOf("MetaLeft")),
            ShortcutPreset("combo_win_d", R.string.combo_win_d, listOf("MetaLeft", "KeyD")),
            ShortcutPreset("combo_win_e", R.string.combo_win_e, listOf("MetaLeft", "KeyE")),
            ShortcutPreset("combo_win_l", R.string.combo_win_l, listOf("MetaLeft", "KeyL")),
            ShortcutPreset("combo_alt_f4", R.string.combo_alt_f4, listOf("AltLeft", "F4")),
            ShortcutPreset("combo_task_manager", R.string.combo_task_manager, listOf("ControlLeft", "ShiftLeft", "Escape")),
            ShortcutPreset("combo_copy", R.string.combo_copy, listOf("ControlLeft", "KeyC")),
            ShortcutPreset("combo_paste", R.string.combo_paste, listOf("ControlLeft", "KeyV")),
            ShortcutPreset("combo_undo", R.string.combo_undo, listOf("ControlLeft", "KeyZ")),
            ShortcutPreset("combo_print_screen", R.string.combo_print_screen, listOf("PrintScreen")),
        )
        // 和 Windows 一样，去掉 Linux 上没有对应功能的 Win 系列和任务管理器
        OsKind.LINUX -> listOf(
            ShortcutPreset("combo_ctrl_alt_del", R.string.combo_ctrl_alt_del, listOf("ControlLeft", "AltLeft", "Delete")),
            ShortcutPreset("combo_alt_tab", R.string.combo_alt_tab, listOf("AltLeft", "Tab")),
            ShortcutPreset("combo_alt_f4", R.string.combo_alt_f4, listOf("AltLeft", "F4")),
            ShortcutPreset("combo_copy", R.string.combo_copy, listOf("ControlLeft", "KeyC")),
            ShortcutPreset("combo_paste", R.string.combo_paste, listOf("ControlLeft", "KeyV")),
            ShortcutPreset("combo_undo", R.string.combo_undo, listOf("ControlLeft", "KeyZ")),
            ShortcutPreset("combo_print_screen", R.string.combo_print_screen, listOf("PrintScreen")),
        )
        else -> emptyList()
    }

    /**
     * 保存过的列表 + 后来新加的内置快捷键：内置的删不掉，保存的列表里没有的就是新版本加的，放在最后；
     * 新版本去掉了的内置快捷键也不再显示。没保存过（[saved] 为 null）就是内置的
     */
    fun merge(os: OsKind, saved: List<SavedShortcut>?): List<SavedShortcut> {
        val presets = forOs(os)
        if (saved == null) return presets.map(ShortcutPreset::saved)
        val ids = presets.mapTo(HashSet()) { it.id }
        val kept = saved.filter { it.custom || it.id in ids }
        val have = kept.mapTo(HashSet()) { it.id }
        return kept + presets.filter { it.id !in have }.map(ShortcutPreset::saved)
    }
}

/** 快捷键列表：按被控端的系统分开存（改 Mac 的不影响 Windows 的），只存改过的系统。菜单和键盘的快捷键面板都看这一份 */
class ShortcutStore(context: Context) {
    private val file = File(context.filesDir, "shortcuts.json")
    private val _flow = MutableStateFlow(load())

    /** 系统（[OsKind.wire]）→ 保存的列表 */
    val flow: StateFlow<Map<String, List<SavedShortcut>>> = _flow.asStateFlow()

    private fun load(): Map<String, List<SavedShortcut>> {
        val o = JsonFile.read(file)?.let { runCatching { JSONObject(it) }.getOrNull() } ?: return emptyMap()
        return o.keys().asSequence().associateWith { os ->
            val a = o.optJSONArray(os) ?: JSONArray()
            (0 until a.length()).mapNotNull { i -> a.optJSONObject(i)?.let(SavedShortcut::parse) }
        }
    }

    fun list(os: OsKind, saved: Map<String, List<SavedShortcut>> = _flow.value): List<SavedShortcut> =
        ShortcutDefaults.merge(os, saved[os.wire])

    @Synchronized
    fun save(os: OsKind, items: List<SavedShortcut>) {
        val next = _flow.value + (os.wire to items)
        _flow.value = next
        val o = JSONObject()
        next.forEach { (k, v) -> o.put(k, JSONArray(v.map(SavedShortcut::toJson))) }
        JsonFile.write(file, o.toString())
    }
}
