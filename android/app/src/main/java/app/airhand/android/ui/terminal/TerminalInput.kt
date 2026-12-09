package app.airhand.android.ui.terminal

import android.annotation.SuppressLint
import android.content.Context
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import app.airhand.android.controller.TerminalSession
import app.airhand.android.ui.session.KeyboardController.Sticky

/**
 * 远程终端的键盘：软键盘打的字、快捷键栏的特殊键、外接键盘，都交给 [TerminalSession]（页面里换成终端的字节）。
 *
 * Ctrl / Alt 在快捷键栏上是"粘滞"的（和远程画面的快捷键栏一样）：点一下只对下一个键有效，再点一下锁定，再点取消。
 * 比如点 Ctrl 再在软键盘上打 c，发出去的就是 Ctrl+C（0x03）。
 */
class TerminalKeys(private val session: TerminalSession) {
    var ctrl by mutableStateOf(Sticky.OFF)
    var alt by mutableStateOf(Sticky.OFF)

    /** 输入法正在组字（例如拼音）的内容，还没有发出去，界面上显示出来 */
    var composing by mutableStateOf("")

    fun toggleCtrl() {
        ctrl = next(ctrl)
    }

    fun toggleAlt() {
        alt = next(alt)
    }

    private fun next(s: Sticky) = when (s) {
        Sticky.OFF -> Sticky.ONCE
        Sticky.ONCE -> Sticky.LOCK
        Sticky.LOCK -> Sticky.OFF
    }

    private fun consumeOnce() {
        if (ctrl == Sticky.ONCE) ctrl = Sticky.OFF
        if (alt == Sticky.ONCE) alt = Sticky.OFF
    }

    /** 按一个特殊键（W3C 的 KeyboardEvent.key：Escape、ArrowUp……），带上快捷键栏上点了的修饰键 */
    fun key(name: String, shift: Boolean = false, ctrl: Boolean = false, alt: Boolean = false) {
        session.key(name, ctrl || this.ctrl != Sticky.OFF, alt || this.alt != Sticky.OFF, shift)
        consumeOnce()
    }

    /** 打的字 */
    fun text(s: String, ctrl: Boolean = false, alt: Boolean = false) {
        if (s.isEmpty()) return
        session.text(s, ctrl || this.ctrl != Sticky.OFF, alt || this.alt != Sticky.OFF)
        consumeOnce()
    }

    /**
     * 外接键盘（和输入法发来的）按键事件：特殊键按名字发，别的按打出来的字发（按着 Ctrl / Alt 的换成控制字符 / 加 ESC）。
     * 返回是否处理了（抬起也算：按下处理了的键，抬起不要再给别人）
     */
    fun hardKey(e: KeyEvent): Boolean {
        // 一串字（键盘上没有的字，其他应用模拟输入时会这样发）
        @Suppress("DEPRECATION")
        if (e.action == KeyEvent.ACTION_MULTIPLE && e.keyCode == KeyEvent.KEYCODE_UNKNOWN) {
            val s = e.characters ?: return false
            text(s)
            return true
        }
        val name = NAMES[e.keyCode]
        if (e.action != KeyEvent.ACTION_DOWN) return e.action == KeyEvent.ACTION_UP && (name != null || printable(e) != 0)
        if (name != null) {
            key(name, shift = e.isShiftPressed, ctrl = e.isCtrlPressed, alt = e.isAltPressed)
            return true
        }
        val ch = printable(e)
        if (ch == 0) return false
        text(String(Character.toChars(ch)), ctrl = e.isCtrlPressed, alt = e.isAltPressed)
        return true
    }

    /** 这个键打出来的字（不算 Ctrl / Alt / Meta）；没有字的、死键（组合重音）是 0 */
    private fun printable(e: KeyEvent): Int {
        val meta = e.metaState and (KeyEvent.META_CTRL_MASK or KeyEvent.META_ALT_MASK or KeyEvent.META_META_MASK).inv()
        val c = e.getUnicodeChar(meta)
        return if (c == 0 || c and KeyCharacterMap.COMBINING_ACCENT != 0) 0 else c
    }

    companion object {
        private val NAMES: Map<Int, String> = buildMap {
            put(KeyEvent.KEYCODE_DPAD_UP, "ArrowUp")
            put(KeyEvent.KEYCODE_DPAD_DOWN, "ArrowDown")
            put(KeyEvent.KEYCODE_DPAD_LEFT, "ArrowLeft")
            put(KeyEvent.KEYCODE_DPAD_RIGHT, "ArrowRight")
            put(KeyEvent.KEYCODE_MOVE_HOME, "Home")
            put(KeyEvent.KEYCODE_MOVE_END, "End")
            put(KeyEvent.KEYCODE_PAGE_UP, "PageUp")
            put(KeyEvent.KEYCODE_PAGE_DOWN, "PageDown")
            put(KeyEvent.KEYCODE_INSERT, "Insert")
            put(KeyEvent.KEYCODE_FORWARD_DEL, "Delete")
            put(KeyEvent.KEYCODE_DEL, "Backspace")
            put(KeyEvent.KEYCODE_ENTER, "Enter")
            put(KeyEvent.KEYCODE_NUMPAD_ENTER, "Enter")
            put(KeyEvent.KEYCODE_TAB, "Tab")
            put(KeyEvent.KEYCODE_ESCAPE, "Escape")
            for (i in 0 until 12) put(KeyEvent.KEYCODE_F1 + i, "F${i + 1}")
        }
    }
}

/**
 * 接软键盘的视图（看不见，1×1）：终端的页面不拿键盘焦点，键盘输入都从这里来。
 * 输入法的连接和远程画面的一样（[app.airhand.android.ui.session.RemoteInputConnection]）：本地的编辑框始终是空的，
 * 提交的文字马上发出去，拼音这类组字留在输入法里、提交时才发，删除键变成退格键。
 */
@SuppressLint("ViewConstructor")
class TerminalInputView(context: Context, private val keys: TerminalKeys) : View(context) {
    private var wanted = false
    private var showPending = false

    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun onCheckIsTextEditor(): Boolean = wanted

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection? {
        if (!wanted) return null
        // 不要联想（不然打的字会被输入法改掉），也不要全屏的编辑框。不用"密码"类型（那样每个字马上发出去）：
        // 很多中文输入法在密码框里只能打英文
        outAttrs.inputType = android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_ACTION_NONE
        outAttrs.initialSelStart = 0
        outAttrs.initialSelEnd = 0
        return TerminalInputConnection(this, keys)
    }

    /** 弹出软键盘。菜单（另一个窗口）刚关上时窗口还没拿回焦点，等拿到焦点再弹 */
    fun showKeyboard() {
        wanted = true
        requestFocus()
        if (hasWindowFocus()) doShow() else showPending = true
    }

    private fun doShow() {
        val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        imm.restartInput(this)
        imm.showSoftInput(this, 0)
        (context as? android.app.Activity)?.window?.let {
            WindowCompat.getInsetsController(it, this).show(WindowInsetsCompat.Type.ime())
        }
    }

    fun hideKeyboard() {
        showPending = false
        val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        imm.hideSoftInputFromWindow(windowToken, 0)
        wanted = false
        keys.composing = ""
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (hasWindowFocus && showPending && wanted) {
            showPending = false
            post { doShow() }
        }
    }

    /** 直接送到这里的按键（输入法没有处理的、其他应用模拟的）：和外接键盘一样发给终端。返回、音量键这些留给本机 */
    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean =
        keyCode !in LOCAL_KEYS && keys.hardKey(event) || super.onKeyDown(keyCode, event)

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean =
        keyCode !in LOCAL_KEYS && keys.hardKey(event) || super.onKeyUp(keyCode, event)

    companion object {
        /** 留给本机的键 */
        val LOCAL_KEYS = setOf(
            KeyEvent.KEYCODE_BACK, KeyEvent.KEYCODE_VOLUME_UP, KeyEvent.KEYCODE_VOLUME_DOWN, KeyEvent.KEYCODE_VOLUME_MUTE,
            KeyEvent.KEYCODE_POWER, KeyEvent.KEYCODE_HOME, KeyEvent.KEYCODE_APP_SWITCH,
        )
    }
}

/** 软键盘的输入连接（见 [TerminalInputView]） */
private class TerminalInputConnection(view: View, private val keys: TerminalKeys) : BaseInputConnection(view, true) {
    private fun clear() {
        editable?.let {
            removeComposingSpans(it)
            it.clear()
        }
        keys.composing = ""
    }

    override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
        val s = text?.toString() ?: ""
        clear()
        keys.text(s)
        return true
    }

    override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
        super.setComposingText(text, newCursorPosition)
        keys.composing = text?.toString() ?: ""
        return true
    }

    override fun finishComposingText(): Boolean {
        val pending = editable?.toString() ?: ""
        clear()
        super.finishComposingText()
        if (pending.isNotEmpty()) keys.text(pending)
        return true
    }

    override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
        if (keys.composing.isNotEmpty()) return super.deleteSurroundingText(beforeLength, afterLength)
        repeat(beforeLength.coerceAtMost(64)) { keys.key("Backspace") }
        repeat(afterLength.coerceAtMost(64)) { keys.key("Delete") }
        return true
    }

    override fun sendKeyEvent(event: KeyEvent): Boolean = keys.hardKey(event) || super.sendKeyEvent(event)

    override fun performEditorAction(actionCode: Int): Boolean {
        keys.key("Enter")
        return true
    }
}
