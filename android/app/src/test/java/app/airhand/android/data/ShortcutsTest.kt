package app.airhand.android.data

import app.airhand.android.core.OsKind
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ShortcutsTest {
    @Test fun copyUsesTheRemoteOperatingSystem() {
        assertEquals(listOf("MetaLeft", "KeyC"), ShortcutDefaults.forOs(OsKind.MAC).first { it.id == "combo_copy_mac" }.codes)
        assertEquals(listOf("ControlLeft", "KeyC"), ShortcutDefaults.forOs(OsKind.WINDOWS).first { it.id == "combo_copy" }.codes)
        assertEquals(listOf("ControlLeft", "KeyC"), ShortcutDefaults.forOs(OsKind.LINUX).first { it.id == "combo_copy" }.codes)
    }

    @Test fun savedShortcutRejectsNonKeyboardInput() {
        fun parse(vararg codes: String) =
            SavedShortcut.parse(JSONObject().put("id", "custom:x").put("title", "X").put("codes", JSONArray(codes.toList())))
        assertNull(parse("mouse:left"))
        assertNull(parse("ControlLeft", "wheel:up"))
        assertNull(parse("pad:a"))
        assertNull(parse())
        assertNull(parse("ControlLeft", "AltLeft", "ShiftLeft", "MetaLeft", "KeyA"))
        assertEquals(listOf("MetaLeft", "KeyC"), parse("MetaLeft", "KeyC")?.codes)
    }

    @Test fun modifiersArePressedFirst() {
        assertEquals(listOf("ControlLeft", "ShiftLeft", "KeyC"), SavedShortcut.ordered(listOf("KeyC", "ControlLeft", "ShiftLeft")))
        assertEquals(listOf("MetaLeft", "Tab"), SavedShortcut.ordered(listOf("MetaLeft", "Tab")))
    }

    @Test fun savedListKeepsOrderAndPicksUpNewPresets() {
        val defaults = ShortcutDefaults.merge(OsKind.LINUX, null)
        assertEquals(ShortcutDefaults.forOs(OsKind.LINUX).map { it.id }, defaults.map { it.id })

        // 用户把复制挪到最前、加了一个自己的；保存的列表里少了一个内置的（新版本加的）、多了一个已经去掉的内置的
        val custom = SavedShortcut("custom:1", "Find", listOf("ControlLeft", "KeyF"))
        val saved = listOf(defaults.first { it.id == "combo_copy" }, custom, SavedShortcut("combo_gone", null, listOf("KeyG"))) +
            defaults.filter { it.id != "combo_copy" && it.id != "combo_undo" }
        val merged = ShortcutDefaults.merge(OsKind.LINUX, saved)
        assertEquals("combo_copy", merged[0].id)
        assertEquals(custom, merged[1])
        assertEquals("combo_undo", merged.last().id)
        assertEquals(defaults.size + 1, merged.size)
    }
}
