package app.airhand.android.controller

import android.content.Context
import android.hardware.input.InputManager
import android.os.Build
import android.os.CombinedVibration
import android.os.Handler
import android.os.Looper
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import androidx.annotation.RequiresApi
import app.airhand.android.R
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.roundToInt

/** 一个手柄现在的样子：XInput 的格式（同 Rust 的 `InputEvent::Gamepad`：扳机 0-255，摇杆 -32768..32767、Y 向上为正） */
data class PadState(
    val buttons: Int = 0,
    val leftTrigger: Int = 0,
    val rightTrigger: Int = 0,
    val leftX: Int = 0,
    val leftY: Int = 0,
    val rightX: Int = 0,
    val rightY: Int = 0,
) {
    /** 和上次发的比，值不值得再发：按钮、扳机变了，或者摇杆动了至少 [STICK_STEP]（回到正中间也算）。和控制台的 gamepad.ts 一样 */
    fun differs(o: PadState?): Boolean {
        if (o == null || buttons != o.buttons || leftTrigger != o.leftTrigger || rightTrigger != o.rightTrigger) return true
        return listOf(leftX to o.leftX, leftY to o.leftY, rightX to o.rightX, rightY to o.rightY)
            .any { (a, b) -> abs(a - b) >= STICK_STEP || (a == 0) != (b == 0) }
    }

    companion object {
        /** 摇杆变化不到这么多不算（-32768..32767 里约 0.2%）：放着不动时读数也在跳 */
        const val STICK_STEP = 64

        /** -1..1 → -32768..32767 */
        fun stick(v: Float): Int {
            val x = v.coerceIn(-1f, 1f)
            return (if (x < 0) x * 32768f else x * 32767f).roundToInt()
        }

        /** 0..1 → 0..255 */
        fun trigger(v: Float): Int = (v.coerceIn(0f, 1f) * 255f).roundToInt()
    }
}

/** XInput 的按钮位（`airhand_proto::session::gamepad_buttons`） */
object XInput {
    const val DPAD_UP = 0x0001
    const val DPAD_DOWN = 0x0002
    const val DPAD_LEFT = 0x0004
    const val DPAD_RIGHT = 0x0008
    const val START = 0x0010
    const val BACK = 0x0020
    const val LEFT_THUMB = 0x0040
    const val RIGHT_THUMB = 0x0080
    const val LEFT_SHOULDER = 0x0100
    const val RIGHT_SHOULDER = 0x0200
    const val GUIDE = 0x0400
    const val A = 0x1000
    const val B = 0x2000
    const val X = 0x4000
    const val Y = 0x8000

    /** Android 的手柄按键 → XInput 的按钮（L2 / R2 是扳机，另外处理） */
    val KEYS: Map<Int, Int> = mapOf(
        KeyEvent.KEYCODE_BUTTON_A to A,
        KeyEvent.KEYCODE_BUTTON_B to B,
        KeyEvent.KEYCODE_BUTTON_X to X,
        KeyEvent.KEYCODE_BUTTON_Y to Y,
        KeyEvent.KEYCODE_BUTTON_L1 to LEFT_SHOULDER,
        KeyEvent.KEYCODE_BUTTON_R1 to RIGHT_SHOULDER,
        KeyEvent.KEYCODE_BUTTON_THUMBL to LEFT_THUMB,
        KeyEvent.KEYCODE_BUTTON_THUMBR to RIGHT_THUMB,
        KeyEvent.KEYCODE_BUTTON_START to START,
        KeyEvent.KEYCODE_BUTTON_SELECT to BACK,
        KeyEvent.KEYCODE_BUTTON_MODE to GUIDE,
        KeyEvent.KEYCODE_DPAD_UP to DPAD_UP,
        KeyEvent.KEYCODE_DPAD_DOWN to DPAD_DOWN,
        KeyEvent.KEYCODE_DPAD_LEFT to DPAD_LEFT,
        KeyEvent.KEYCODE_DPAD_RIGHT to DPAD_RIGHT,
    )

    /** 游戏按键里手柄按钮的名字（`GameBind.PAD_BUTTONS`）→ XInput 的按钮（扳机 lt / rt 不是按钮，另外处理） */
    val NAMES: Map<String, Int> = mapOf(
        "a" to A,
        "b" to B,
        "x" to X,
        "y" to Y,
        "lb" to LEFT_SHOULDER,
        "rb" to RIGHT_SHOULDER,
        "back" to BACK,
        "start" to START,
        "guide" to GUIDE,
        "ls" to LEFT_THUMB,
        "rs" to RIGHT_THUMB,
        "up" to DPAD_UP,
        "down" to DPAD_DOWN,
        "left" to DPAD_LEFT,
        "right" to DPAD_RIGHT,
    )
}

/** 这台设备接着的一个手柄（界面列出来） */
data class LocalPad(val pad: Int, val name: String, val rumble: Boolean)

/**
 * 这台设备接着的手柄（蓝牙、USB、掌机自带的）：变成发给被控端的手柄输入，被控端插成虚拟的 Xbox 360 手柄
 * （见 Rust 的 `airhand_proto::session` 的"手柄"），游戏让它震动时这里跟着震。和控制台的 `gamepad.ts` 是同一套规则：
 *
 * * 手柄的编号（pad，0..[MAX_PADS]-1）：先用到（按了键、动了摇杆）的用小的，拔掉之后空出来给下一个；拔掉时告诉对方
 *   （[Input.gamepadRemoved]）。只是接着、没用过的手柄不插到对方那里；
 * * 按键（`KEYCODE_BUTTON_*`、方向键）和轴（摇杆 `AXIS_X/Y`、`AXIS_Z/RZ`，没有时 `AXIS_RX/RY`；扳机 `AXIS_LTRIGGER/RTRIGGER`
 *   或 `AXIS_BRAKE/GAS`，只有 L2 / R2 键的当作按到底；方向键也可能是 `AXIS_HAT_X/Y`）合成 XInput 的格式，
 *   Y 轴反过来（Android 向下为正）。只在变了的时候发，按钮变了马上发，只是摇杆动了合并着发（见 [InputSender]）；
 * * 交出去的事件不再给系统（方向键不会变成画面上的方向键，B 不会变成返回）。[paused] 时不拦（电视上打开菜单时用手柄选），
 *   返回键、主页键从来不拦；
 * * 震动：手柄自己的震动马达（Android 12 起每个马达单独控制，大马达是第一个），震着的时候每 [RUMBLE_REFRESH_MS] 重新放一次
 *   （网页一样：一次只能放一段时间）；
 * * 画面上的手柄（游戏按键里的手柄按钮、摇杆，见 [screen]）也是这样一个手柄：第一次按下时分一个编号，方案里不再有手柄时
 *   拔掉；游戏让它震动时手机自己震（方案里开着"按下时振动"的话）。
 *
 * 在主线程上用（按键、轴从窗口来）；[rumble] 可以从会话的线程来。
 */
class Gamepads(context: Context, private val send: (events: List<Any>, now: Boolean) -> Unit) :
    InputManager.InputDeviceListener {
    private val app = context.applicationContext
    private val input = context.getSystemService(Context.INPUT_SERVICE) as InputManager
    private val main = Handler(Looper.getMainLooper())

    /** 手机自己的振动马达：游戏让画面上的手柄震动时用 */
    private val phone: Vibrator? by lazy {
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                app.getSystemService(VibratorManager::class.java)?.defaultVibrator
            } else {
                @Suppress("DEPRECATION")
                app.getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator
            }
        }.getOrNull()?.takeIf { it.hasVibrator() }
    }

    /** 画面上的手柄现在的样子（[screen]） */
    private var screenState = PadState()

    /** 游戏让画面上的手柄震动时手机跟着震（方案里的"按下时振动"） */
    private var screenRumble = true

    /** 每个编号的手柄是哪个设备（[InputDevice.getId]）；null = 空着 */
    private val slots = arrayOfNulls<Int>(MAX_PADS)

    /** 每个手柄现在的按键（方向键可能来自按键也可能来自轴，分开记）、轴、扳机键 */
    private val keyButtons = IntArray(MAX_PADS)
    private val hatButtons = IntArray(MAX_PADS)
    private val digitalTriggers = IntArray(MAX_PADS)
    private val axes = arrayOfNulls<PadState>(MAX_PADS)

    /** 最近发出去的（[resync] 清掉：重新发完整的） */
    private val sent = arrayOfNulls<PadState>(MAX_PADS)

    /** 对方要的震动（大、小马达 0-255） */
    private val rumbles = arrayOfNulls<Pair<Int, Int>>(MAX_PADS)

    private val _pads = MutableStateFlow<List<LocalPad>>(emptyList())

    /** 这里接着的、用过的手柄（按编号） */
    val pads: StateFlow<List<LocalPad>> = _pads.asStateFlow()

    /** 把手柄交给对方（会话 Live、对方能接、开关打开、窗口在前台有焦点）。不是的时候手柄照常给系统 */
    @Volatile
    var active = false
        set(v) {
            if (field == v) return
            if (!v) settle()
            field = v
            if (v) resync() else stopRumble()
        }

    /** 暂时不拦（电视上开着菜单、对话框：用手柄选）。开始暂停时和 [active] 变成 false 一样让对方放回原位 */
    var paused = false
        set(v) {
            if (field == v) return
            if (v) settle()
            field = v
        }

    /** 拦下来了、但对方接不了手柄时（按下按钮）：界面说一声为什么 */
    var onRefused: (() -> Unit)? = null

    /** 对方接不了手柄（缺驱动、不支持……）：照样拦下来（不变成方向键），不发，按下按钮时说一声（[onRefused]） */
    @Volatile
    var refuse = false
        set(v) {
            if (field == v) return
            field = v
            if (!v) resync()
        }

    /** 同时按下 Select + Start：电视上打开菜单（只用手柄的人也能出来） */
    var onMenuChord: (() -> Unit)? = null

    /** 按了画面上的手柄，却没有交给对方（开关关着、对方没说它能不能接）：界面说一声为什么 */
    var onScreenIdle: (() -> Unit)? = null

    private val refresh = object : Runnable {
        override fun run() {
            for (pad in 0 until MAX_PADS) rumbles[pad]?.let { (l, s) -> vibrate(pad, l, s) }
            if (rumbles.any { it != null }) main.postDelayed(this, RUMBLE_REFRESH_MS)
        }
    }

    init {
        input.registerInputDeviceListener(this, main)
    }

    fun release() {
        input.unregisterInputDeviceListener(this)
        stopRumble()
    }

    /**
     * 不再把手柄交给对方之前（[active] 变成 false、[paused]）：让对方把按着的手柄放回原位，之后这里的变化它收不到。
     * 攒着的按键、轴也清掉：窗口不在前台、菜单开着时收不到它们的松开，留着的话下次交给对方（[resync]）会把早就松开的
     * 又按下去。实体手柄从原位重新攒起（摇杆要动一下才知道它在哪）；画面上的手柄以 GameControls 说的为准
     */
    private fun settle() {
        val events = ArrayList<Any>()
        for (pad in 0 until MAX_PADS) {
            val id = slots[pad] ?: continue
            if (id != SCREEN) {
                keyButtons[pad] = 0
                hatButtons[pad] = 0
                digitalTriggers[pad] = 0
                axes[pad] = null
            }
            val prev = sent[pad] ?: continue
            if (prev == PadState()) continue
            sent[pad] = PadState()
            events += Input.gamepad(pad, PadState())
        }
        if (active && !paused && !refuse && events.isNotEmpty()) send(events, true)
    }

    /** 对方把手柄放回了原位（释放所有按键）、刚能接手柄：下次有输入时把完整的状态发一遍 */
    fun resync() {
        sent.fill(null)
        val events = ArrayList<Any>()
        for (pad in 0 until MAX_PADS) {
            if (slots[pad] == null) events += Input.gamepadRemoved(pad) else state(pad).let { s ->
                sent[pad] = s
                events += Input.gamepad(pad, s)
            }
        }
        if (active && !refuse) send(events, true)
    }

    /** 窗口收到的按键：手柄的就拦下来（返回 true） */
    fun key(e: KeyEvent): Boolean {
        if (!active || paused) return false
        val device = e.device ?: return false
        if (!isPad(device)) return false
        val code = e.keyCode
        val trigger = code == KeyEvent.KEYCODE_BUTTON_L2 || code == KeyEvent.KEYCODE_BUTTON_R2
        val bit = XInput.KEYS[code]
        if (bit == null && !trigger) return false
        val pad = assign(device.id) ?: return true
        val down = e.action == KeyEvent.ACTION_DOWN
        if (e.action != KeyEvent.ACTION_DOWN && e.action != KeyEvent.ACTION_UP) return true
        if (trigger) {
            val mask = if (code == KeyEvent.KEYCODE_BUTTON_L2) 1 else 2
            digitalTriggers[pad] = if (down) digitalTriggers[pad] or mask else digitalTriggers[pad] and mask.inv()
        } else {
            keyButtons[pad] = if (down) keyButtons[pad] or bit!! else keyButtons[pad] and bit!!.inv()
        }
        val s = state(pad)
        val chord = XInput.START or XInput.BACK
        if (down && (s.buttons and chord) == chord) onMenuChord?.let {
            // 不是给对方的：手柄放回原位，交给界面
            keyButtons[pad] = 0
            update(pad, true)
            it()
            return true
        }
        update(pad, true)
        return true
    }

    /** 窗口收到的摇杆、扳机、方向键（轴）：手柄的就拦下来 */
    fun motion(e: MotionEvent): Boolean {
        if (!active || paused) return false
        if (!e.isFromSource(InputDevice.SOURCE_JOYSTICK) || e.action != MotionEvent.ACTION_MOVE) return false
        val device = e.device ?: return false
        if (!isPad(device)) return false
        val pad = assign(device.id) ?: return true
        fun has(axis: Int) = device.getMotionRange(axis, e.source) != null
        val rx = if (has(MotionEvent.AXIS_Z)) MotionEvent.AXIS_Z else MotionEvent.AXIS_RX
        val ry = if (has(MotionEvent.AXIS_RZ)) MotionEvent.AXIS_RZ else MotionEvent.AXIS_RY
        axes[pad] = PadState(
            leftTrigger = PadState.trigger(max(e.getAxisValue(MotionEvent.AXIS_LTRIGGER), e.getAxisValue(MotionEvent.AXIS_BRAKE))),
            rightTrigger = PadState.trigger(max(e.getAxisValue(MotionEvent.AXIS_RTRIGGER), e.getAxisValue(MotionEvent.AXIS_GAS))),
            leftX = PadState.stick(e.getAxisValue(MotionEvent.AXIS_X)),
            leftY = PadState.stick(-e.getAxisValue(MotionEvent.AXIS_Y)),
            rightX = PadState.stick(e.getAxisValue(rx)),
            rightY = PadState.stick(-e.getAxisValue(ry)),
        )
        val hx = e.getAxisValue(MotionEvent.AXIS_HAT_X)
        val hy = e.getAxisValue(MotionEvent.AXIS_HAT_Y)
        hatButtons[pad] = (if (hx < -0.5f) XInput.DPAD_LEFT else 0) or (if (hx > 0.5f) XInput.DPAD_RIGHT else 0) or
            (if (hy < -0.5f) XInput.DPAD_UP else 0) or (if (hy > 0.5f) XInput.DPAD_DOWN else 0)
        update(pad, false)
        return true
    }

    /**
     * 画面上的手柄（游戏按键里的手柄按钮、摇杆）现在的样子：和接着的手柄一样占一个编号，第一次按下时分。
     * `null`：方案里不再有手柄了（关掉了游戏按键、换了方案），拔掉。收起、松开时发的是放回原位的样子，不拔掉：
     * 游戏不会以为手柄断开了。[rumble]：游戏让它震动时手机跟着震
     */
    fun screen(s: PadState?, rumble: Boolean = true) {
        val pad = slots.indexOf(SCREEN).takeIf { it >= 0 }
        if (s == null) {
            pad?.let(::free)
            screenState = PadState()
            return
        }
        if (screenRumble != rumble) {
            screenRumble = rumble
            if (!rumble && pad != null && rumbles[pad] != null) vibrate(pad, 0, 0)
        }
        screenState = s
        if (!active) {
            if (s.buttons != 0 || s.leftTrigger != 0 || s.rightTrigger != 0) onScreenIdle?.invoke()
            return
        }
        // 没用过（放回原位的样子）不插
        val p = pad ?: (if (s == PadState()) null else assign(SCREEN)) ?: return
        update(p, false)
    }

    /** 被控端让第 `pad` 个手柄震动（会话的线程上来） */
    fun rumble(pad: Int, large: Int, small: Int) {
        if (pad !in 0 until MAX_PADS) return
        main.post {
            if (!active) return@post
            rumbles[pad] = if (large == 0 && small == 0) null else large to small
            vibrate(pad, large, small)
            main.removeCallbacks(refresh)
            if (rumbles.any { it != null }) main.postDelayed(refresh, RUMBLE_REFRESH_MS)
        }
    }

    /** 第 `pad` 个手柄现在的样子 */
    private fun state(pad: Int): PadState {
        if (slots[pad] == SCREEN) return screenState
        val a = axes[pad] ?: PadState()
        val t = digitalTriggers[pad]
        return a.copy(
            buttons = keyButtons[pad] or hatButtons[pad],
            leftTrigger = if (t and 1 != 0) 255 else a.leftTrigger,
            rightTrigger = if (t and 2 != 0) 255 else a.rightTrigger,
        )
    }

    private fun update(pad: Int, urgent: Boolean) {
        val s = state(pad)
        val prev = sent[pad]
        if (!s.differs(prev)) return
        if (refuse) {
            if (s.buttons != 0 && s.buttons != prev?.buttons) onRefused?.invoke()
            sent[pad] = s
            return
        }
        sent[pad] = s
        send(listOf(Input.gamepad(pad, s)), urgent || prev == null || prev.buttons != s.buttons)
    }

    /** 这个设备的编号（新的就分一个空着的）。满了是 null */
    private fun assign(id: Int): Int? {
        slots.indexOf(id).takeIf { it >= 0 }?.let { return it }
        val free = slots.indexOf(null).takeIf { it >= 0 } ?: return null
        slots[free] = id
        keyButtons[free] = 0
        hatButtons[free] = 0
        digitalTriggers[free] = 0
        axes[free] = null
        sent[free] = null
        publish()
        return free
    }

    private fun publish() {
        _pads.value = slots.mapIndexedNotNull { pad, id ->
            if (id == SCREEN) return@mapIndexedNotNull LocalPad(pad, app.getString(R.string.gamepad_screen), phone != null)
            val d = id?.let { InputDevice.getDevice(it) } ?: return@mapIndexedNotNull null
            LocalPad(pad, d.name, hasRumble(d))
        }
    }

    override fun onInputDeviceAdded(deviceId: Int) {}

    override fun onInputDeviceChanged(deviceId: Int) = publish()

    override fun onInputDeviceRemoved(deviceId: Int) {
        slots.indexOf(deviceId).takeIf { it >= 0 }?.let(::free)
    }

    /** 第 `pad` 个手柄拔掉了：编号空出来，告诉对方 */
    private fun free(pad: Int) {
        // 手机在替画面上的手柄震：停下（接着的手柄拔掉了就不震了）
        if (slots[pad] == SCREEN && rumbles[pad] != null) vibrate(pad, 0, 0)
        slots[pad] = null
        rumbles[pad] = null
        val wasSent = sent[pad] != null
        sent[pad] = null
        publish()
        if (active && !refuse && wasSent) send(listOf(Input.gamepadRemoved(pad)), true)
    }

    private fun stopRumble() {
        main.removeCallbacks(refresh)
        for (pad in 0 until MAX_PADS) {
            if (rumbles[pad] != null) {
                rumbles[pad] = null
                vibrate(pad, 0, 0)
            }
        }
    }

    private fun device(pad: Int): InputDevice? = slots[pad]?.let { InputDevice.getDevice(it) }

    private fun vibrate(pad: Int, large: Int, small: Int) {
        if (slots[pad] == SCREEN) {
            vibratePhone(if (screenRumble) max(large, small) else 0)
            return
        }
        val d = device(pad) ?: return
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                val vm = d.vibratorManager
                val ids = vm.vibratorIds
                if (ids.isEmpty()) return
                if (large == 0 && small == 0) {
                    vm.cancel()
                    return
                }
                val c = CombinedVibration.startParallel()
                if (ids.size >= 2) {
                    if (large > 0) c.addVibrator(ids[0], oneShot(large))
                    if (small > 0) c.addVibrator(ids[1], oneShot(small))
                } else {
                    c.addVibrator(ids[0], oneShot(max(large, small)))
                }
                vm.vibrate(c.combine())
            } else {
                @Suppress("DEPRECATION")
                val v = d.vibrator
                if (!v.hasVibrator()) return
                if (large == 0 && small == 0) {
                    v.cancel()
                } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    v.vibrate(oneShot(max(large, small)))
                } else {
                    @Suppress("DEPRECATION")
                    v.vibrate(RUMBLE_MS)
                }
            }
        }
    }

    /** 画面上的手柄震动：手机自己的马达只有一个，按大、小马达里大的震（调不了强弱的手机只能震或者不震） */
    private fun vibratePhone(amplitude: Int) {
        val v = phone ?: return
        runCatching {
            if (amplitude <= 0) {
                v.cancel()
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                v.vibrate(
                    VibrationEffect.createOneShot(
                        RUMBLE_MS,
                        if (v.hasAmplitudeControl()) amplitude.coerceIn(1, 255) else VibrationEffect.DEFAULT_AMPLITUDE,
                    ),
                )
            } else {
                @Suppress("DEPRECATION")
                v.vibrate(RUMBLE_MS)
            }
        }
    }

    /** 一段 [RUMBLE_MS] 的震动：Android 8（API 26）才有，调用的地方都先看过系统版本 */
    @RequiresApi(Build.VERSION_CODES.O)
    private fun oneShot(amplitude: Int): VibrationEffect = VibrationEffect.createOneShot(RUMBLE_MS, amplitude.coerceIn(1, 255))

    companion object {
        /** 最多同时接几个手柄（`airhand_proto::session::MAX_GAMEPADS`） */
        const val MAX_PADS = 4

        /** 画面上的手柄在 [slots] 里的"设备"（真的设备的 ID 不会是负数） */
        private const val SCREEN = Int.MIN_VALUE

        /** 一次震动放多久；震着的时候提前重新放 */
        const val RUMBLE_MS = 5000L
        const val RUMBLE_REFRESH_MS = 4000L

        /** 是手柄（不是遥控器、键盘）：有手柄的按键或者摇杆，不是系统虚拟出来的 */
        fun isPad(d: InputDevice?): Boolean {
            if (d == null || d.isVirtual) return false
            val s = d.sources
            return s and InputDevice.SOURCE_GAMEPAD == InputDevice.SOURCE_GAMEPAD ||
                s and InputDevice.SOURCE_JOYSTICK == InputDevice.SOURCE_JOYSTICK
        }

        private fun hasRumble(d: InputDevice): Boolean = runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                d.vibratorManager.vibratorIds.isNotEmpty()
            } else {
                @Suppress("DEPRECATION")
                d.vibrator.hasVibrator()
            }
        }.getOrDefault(false)
    }
}
