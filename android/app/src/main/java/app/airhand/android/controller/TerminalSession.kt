package app.airhand.android.controller

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import app.airhand.android.AirhandApp
import app.airhand.android.R
import app.airhand.android.core.Codec
import app.airhand.android.core.Native
import app.airhand.android.core.OsKind
import app.airhand.android.core.Problem
import app.airhand.android.core.Quality
import app.airhand.android.core.ServerState
import app.airhand.android.core.WakeOnLan
import app.airhand.android.core.optStringOrNull
import app.airhand.android.data.Settings
import app.airhand.android.ui.terminal.TerminalWebView
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import org.json.JSONObject
import java.nio.ByteBuffer
import java.nio.CharBuffer
import java.nio.charset.CharsetDecoder
import java.nio.charset.CodingErrorAction
import kotlin.concurrent.thread
import kotlin.io.encoding.Base64
import kotlin.io.encoding.ExperimentalEncodingApi

/**
 * 流式 UTF-8 解码器：PTY 的输出按字节块（16 KiB）读取，一个多字节 UTF-8 字符（中文、Emoji）可能跨两块，
 * 这里保留末尾未满的多字节尾巴到下一块一起解，避免在块边界出现乱码 ``。
 */
internal class Utf8StreamDecoder {
    private var decoder: CharsetDecoder = newDecoder()
    private var tail = ByteArray(0)

    private fun newDecoder(): CharsetDecoder = Charsets.UTF_8.newDecoder()
        .onMalformedInput(CodingErrorAction.REPLACE)
        .onUnmappableCharacter(CodingErrorAction.REPLACE)

    fun reset() {
        decoder = newDecoder()
        tail = ByteArray(0)
    }

    fun decode(chunk: ByteArray): String {
        if (chunk.isEmpty()) return ""
        val combined = if (tail.isEmpty()) chunk else tail + chunk
        val inBuf = ByteBuffer.wrap(combined)
        val outBuf = CharBuffer.allocate(combined.size * 2 + 4)
        decoder.decode(inBuf, outBuf, false)
        tail = if (inBuf.hasRemaining()) {
            ByteArray(inBuf.remaining()).also { inBuf.get(it) }
        } else {
            ByteArray(0)
        }
        outBuf.flip()
        return outBuf.toString()
    }
}

/**
 * 远程终端（免亮屏终端会话）：连接后立即关闭视频采集（`videoEnabled(false)`），在对方电脑上开一个加密伪终端，
 * 用与桌面控制台同款的 xterm.js 显示（[TerminalWebView]）。
 *
 * 同一时间一个终端会话（和远程画面的会话互不影响），属于整个应用：离开终端界面再回来还是它。
 */
@OptIn(ExperimentalEncodingApi::class)
class TerminalSession(
    private val app: AirhandApp,
    val code: String,
    /** 配对码（对方要求配对、或者对方的身份变了要重新配对时用户输入的），只用于这一次连接 */
    pairing: String? = null,
) : TerminalWebView.Listener {
    /** 终端现在怎么样（会话连着的时候）：正在开、开着、里面的程序退出了、开不了 */
    enum class TermState { OPENING, OPEN, EXITED, FAILED }

    /** 开不了的原因（unavailable / noUser / tooMany / expired / spawnFailed）和技术信息 */
    data class TermError(val error: String, val detail: String?)

    /** 页面上的手势，界面来处理 */
    enum class Gesture { TAP, LONG_PRESS, BELL }

    private val client = app.controller
    private val main = Handler(Looper.getMainLooper())
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    private val _phase = MutableStateFlow<RemoteSession.Phase>(RemoteSession.Phase.Connecting)
    val phase: StateFlow<RemoteSession.Phase> = _phase.asStateFlow()

    private val saved = app.devices.get(code)
    val hostName = MutableStateFlow(saved?.title() ?: "")
    val hostOs = MutableStateFlow(saved?.hostOs ?: "")

    /** 对方报告的平台（Hello 之后才有） */
    val platform = MutableStateFlow(OsKind.UNKNOWN)

    /** 往返时延（输入、输出都走加密通道） */
    val rttMs = MutableStateFlow<Float?>(null)

    /** 安全码（连上之后才有）：对方屏幕上显示的是同一个 */
    val safety = MutableStateFlow<String?>(null)
    val termState = MutableStateFlow(TermState.OPENING)

    /** 里面的程序的退出码（[TermState.EXITED]，不知道时为 null） */
    val exitCode = MutableStateFlow<Int?>(null)
    val termError = MutableStateFlow<TermError?>(null)
    val fontSize = MutableStateFlow(app.settings.value.terminalFont)

    private val _gestures = MutableSharedFlow<Gesture>(extraBufferCapacity = 8)
    val gestures: SharedFlow<Gesture> = _gestures.asSharedFlow()

    private val _web = MutableStateFlow(TerminalWebView(app, fontSize.value, this))

    /**
     * 显示终端的页面：会话一开始就建好（主线程），界面只是把它放进来。页面的进程没了（系统在后台收回了内存）时换一个新的
     * （[onGone]），界面跟着换
     */
    val webView: StateFlow<TerminalWebView> = _web.asStateFlow()
    private val web: TerminalWebView get() = _web.value

    @Volatile
    private var resume: String? = saved?.resume

    @Volatile
    private var hostKey: String? = saved?.hostKey

    @Volatile
    private var pairing: String? = pairing

    @Volatile
    private var handle = 0L

    @Volatile
    private var sid = -1

    @Volatile
    private var closed = false

    @Volatile
    private var abortProblem: Problem? = null

    private var connectedOnce = false
    private val wake = Object()
    private var woken = false

    // ── 终端的状态（主线程）──

    /** 这个会话里的终端的编号（每开一次加一） */
    private var termId = 0

    /** 之前已经成功开出过一个 shell（断线重连后重开时提示一声） */
    private var hadShell = false

    /** 交给页面的累积字节位置 */
    private var received = 0L

    private val utf8 = Utf8StreamDecoder()

    /** 页面量出来的终端大小（字符数），还没量时是 0 */
    private var cols = 0
    private var rows = 0
    private var openTimeout: Runnable? = null

    fun start() {
        // 等的被控端上线了 / 与服务器重新连上了：叫醒等待中的连接线程
        scope.launch { client.hostOnline.collect { if (it == code) signal() } }
        scope.launch {
            var was: ServerState? = null
            client.server.collect {
                if (it is ServerState.Connected && was !is ServerState.Connected) signal()
                was = it
            }
        }
        thread(name = "airhand-terminal") { run() }
    }

    // ───────────────────────────── 连接 ─────────────────────────────

    private fun signal() = synchronized(wake) {
        woken = true
        wake.notifyAll()
    }

    private fun sleep(ms: Long) = synchronized(wake) {
        if (!woken && !closed) wake.wait(ms)
        woken = false
    }

    private fun ui(f: () -> Unit) {
        main.post { if (!closed) f() }
    }

    private fun run() {
        client.acquire()
        try {
            var attempts = 0
            while (!closed) {
                val serverProblem = waitServer(if (connectedOnce) Long.MAX_VALUE else FIRST_SERVER_WAIT_MS)
                if (closed) break
                if (serverProblem != null) {
                    _phase.value = RemoteSession.Phase.Failed(serverProblem)
                    break
                }
                val h = client.handle()
                abortProblem = null
                val cmd = Commands.connect(code, resume, SETTINGS, hostKey, pairing, audio = false)
                val r = runCatching { JSONObject(Native.ctlCall(h, cmd.toString())) }
                    .getOrElse { JSONObject().put("err", JSONObject().put("kind", "failed").put("detail", it.toString())) }
                if (closed) {
                    r.optJSONObject("ok")?.let { Native.ctlCall(h, Commands.disconnect(it.getInt("sid")).toString()) }
                    break
                }
                val ok = r.optJSONObject("ok")
                if (ok != null) {
                    attempts = 0
                    onConnected(h, ok)
                    val end = pump(h, ok.getInt("sid")) ?: break
                    sid = -1
                    rttMs.value = null
                    if (closed) break
                    if (!end.second) {
                        if (end.first.kind == "kicked" || end.first.kind == "codeChanged") {
                            resume = null
                        }
                        _phase.value = if (end.first.kind == "terminalUnavailable" || !connectedOnce) {
                            RemoteSession.Phase.Failed(end.first)
                        } else {
                            RemoteSession.Phase.Ended(end.first)
                        }
                        break
                    }
                    _phase.value = RemoteSession.Phase.Reconnecting(end.first)
                    sleep(RETRY_MS)
                    continue
                }
                val p = Problem.parse(r.optJSONObject("err"))
                attempts++
                when (p.kind) {
                    "hostOffline" -> {
                        _phase.value = RemoteSession.Phase.WaitingHost(p)
                        sleep(OFFLINE_RECHECK_MS)
                    }
                    "kicked" -> {
                        val retryPlain = resume != null && !connectedOnce
                        resume = null
                        if (retryPlain) continue
                        _phase.value = if (connectedOnce) RemoteSession.Phase.Ended(p) else RemoteSession.Phase.Failed(p)
                        break
                    }
                    "notConnected", "serverTimeout", "serverLost" -> {
                        if (!connectedOnce && attempts >= 3) {
                            _phase.value = RemoteSession.Phase.Failed(p)
                            break
                        }
                        if (connectedOnce) _phase.value = RemoteSession.Phase.Reconnecting(p)
                        sleep(RETRY_MS * 2)
                    }
                    else -> {
                        _phase.value = if (connectedOnce) RemoteSession.Phase.Ended(p) else RemoteSession.Phase.Failed(p)
                        break
                    }
                }
            }
        } catch (e: Exception) {
            Log.e(TAG, "terminal thread failed", e)
            _phase.value = RemoteSession.Phase.Failed(Problem("failed", e.toString()))
        } finally {
            client.release()
            if (closed) _phase.value = RemoteSession.Phase.Closed
        }
    }

    private fun waitServer(limitMs: Long): Problem? {
        val start = SystemClock.elapsedRealtime()
        while (!closed) {
            when (val s = client.server.value) {
                is ServerState.Connected -> if (client.handle() != 0L) return null
                is ServerState.Disconnected -> {
                    if (!connectedOnce && s.reason.kind in listOf("incompatible", "certMismatch", "failed")) return s.reason
                    if (SystemClock.elapsedRealtime() - start > limitMs) return s.reason
                }
                else -> if (SystemClock.elapsedRealtime() - start > limitMs) return Problem("serverTimeout")
            }
            Thread.sleep(100)
        }
        return null
    }

    /** 连上了：立刻停掉视频采集与编码（免亮屏终端），记进"我的设备"，打开伪终端 */
    private fun onConnected(h: Long, ok: JSONObject) {
        handle = h
        val newSid = ok.getInt("sid")
        sid = newSid
        Native.ctlCall(h, Commands.videoEnabled(newSid, false).toString())
        resume = Resume.fromJson(ok.optJSONArray("resume")) ?: resume
        ok.optString("hostKey").takeIf { it.isNotBlank() }?.let { hostKey = it }
        safety.value = ok.optString("safety").takeIf { it.isNotBlank() }
        pairing = null
        val name = ok.optString("hostName")
        val os = ok.optString("hostOs")
        if (name.isNotBlank() && saved?.alias.isNullOrBlank()) hostName.value = name
        if (os.isNotBlank()) hostOs.value = os
        if (OsKind.of(os) == OsKind.ANDROID) {
            abortProblem = Problem("terminalUnavailable")
            Native.ctlCall(h, Commands.disconnect(newSid).toString())
            return
        }
        app.devices.connected(code, name, os, resume ?: "", hostKey)
        connectedOnce = true
        _phase.value = RemoteSession.Phase.Live
        ui { openTerminal() }
        Log.i(TAG, "terminal session connected to $code ($name, $os)")
    }

    /** 读会话数据直到会话结束。返回 (原因, 是否重连)；用户关闭时返回 null */
    private fun pump(h: Long, sid: Int): Pair<Problem, Boolean>? {
        var quickNulls = 0
        while (!closed) {
            abortProblem?.let { return it to false }
            if (client.handle() != h) return Problem("serverLost", "connection restarted") to true
            val t0 = SystemClock.elapsedRealtime()
            val b = Native.ctlPollSession(h, sid, 250)
            if (b == null) {
                abortProblem?.let { return it to false }
                if (SystemClock.elapsedRealtime() - t0 < 50 && ++quickNulls > 20) return Problem("sessionEnded") to true
                continue
            }
            quickNulls = 0
            if (b.isEmpty()) continue
            if (b[0] != '{'.code.toByte()) {
                // 视频停掉之前若先到了一两帧画面，顺手确认掉再丢弃
                if (Media.kind(b) == Media.VIDEO) Native.ctlAck(h, sid, Media.seq(b))
                continue
            }
            val e = runCatching { JSONObject(String(b, Charsets.UTF_8)) }.getOrNull() ?: continue
            if (e.optString("type") == "closed") {
                Native.ctlCall(h, Commands.disconnect(sid).toString())
                val reason = abortProblem ?: Problem.parse(e.optJSONObject("reason"))
                val retry = if (abortProblem != null) false else e.optBoolean("retry", true)
                return reason to retry
            }
            handleEvent(h, sid, e)
            abortProblem?.let { return it to false }
        }
        return null
    }

    private fun handleEvent(h: Long, sid: Int, e: JSONObject) {
        when (e.optString("type")) {
            "hello" -> {
                val p = OsKind.fromWire(e.optString("platform"))
                val name = e.optString("hostname")
                e.optStringOrNull("mac")?.let { WakeOnLan.normalizeMac(it) }?.let { app.devices.autoSaveMac(code, it) }
                if (p == OsKind.ANDROID) {
                    abortProblem = Problem("terminalUnavailable")
                    Native.ctlCall(h, Commands.disconnect(sid).toString())
                    return
                }
                ui {
                    platform.value = p
                    web.call("windows", p == OsKind.WINDOWS)
                    if (name.isNotBlank() && saved?.alias.isNullOrBlank()) hostName.value = name
                }
            }
            "stats" -> rttMs.value = if (e.isNull("rttMs")) null else e.optDouble("rttMs").toFloat()
            "termOpened" -> {
                val term = e.optInt("termId")
                val ok = e.optBoolean("ok")
                val detail = e.optStringOrNull("detail")
                ui {
                    if (ok) {
                        onOpened(term)
                    } else {
                        onFailed(term, TermError("spawnFailed", detail))
                    }
                }
            }
            "termOutput" -> {
                val term = e.optInt("termId")
                val b64 = e.optString("dataB64")
                if (b64.isEmpty()) return
                val bytes = runCatching { Base64.Default.decode(b64) }.getOrNull() ?: return
                if (bytes.isEmpty()) return
                ui { onOutput(term, bytes) }
            }
            "termExited" -> {
                val term = e.optInt("termId")
                val c = if (e.isNull("exitCode")) null else e.optInt("exitCode")
                ui { onExited(term, c) }
            }
        }
    }

    // ───────────────────────────── 终端（主线程）─────────────────────────────

    /** 会话连上了：开终端。程序退出了、开不了的不再自动重开（用户点"重新打开"才开新的） */
    private fun openTerminal() {
        if (sid < 0) return
        if (termState.value == TermState.EXITED || termState.value == TermState.FAILED) return
        termState.value = TermState.OPENING
        termId++
        val id = termId
        utf8.reset()
        val (c, r) = size()
        Log.d(TAG, "terminal $id: opening ${c}x$r")
        command { Commands.termOpen(it, id, c, r) }
        openTimeout?.let(main::removeCallbacks)
        val timeout = Runnable {
            if (termId != id || termState.value != TermState.OPENING || sid < 0) return@Runnable
            termError.value = TermError("unavailable", "no answer (the remote Airhand may be too old for terminals)")
            termState.value = TermState.FAILED
        }
        openTimeout = timeout
        main.postDelayed(timeout, OPEN_TIMEOUT_MS)
    }

    /** 终端的大小：页面量出来的；还没量（终端界面还没打开）时按屏幕的大小估一个，打开之后再改 */
    private fun size(): Pair<Int, Int> {
        if (cols > 0 && rows > 0) return cols to rows
        val dm = app.resources.displayMetrics
        val w = dm.widthPixels / dm.density
        val h = dm.heightPixels / dm.density
        val font = fontSize.value.toFloat()
        return ((w - 8) / (font * 0.6f)).toInt().coerceIn(20, 500) to ((h - 170) / (font * 1.3f)).toInt().coerceIn(5, 300)
    }

    private fun onOpened(term: Int) {
        if (term != termId) return
        if (hadShell) {
            web.call("note", app.getString(R.string.terminal_new_shell))
        }
        openTimeout?.let(main::removeCallbacks)
        hadShell = true
        received = 0L
        web.call("begin", termId, 0L)
        termState.value = TermState.OPEN
        sendResize()
    }

    private fun onOutput(term: Int, bytes: ByteArray) {
        if (term != termId) return
        val text = utf8.decode(bytes)
        received += bytes.size.toLong()
        if (text.isNotEmpty()) {
            web.call("write", text, received, termId)
        }
    }

    private fun onExited(term: Int, c: Int?) {
        if (term != termId) return
        exitCode.value = c
        termState.value = TermState.EXITED
        hadShell = false
    }

    private fun onFailed(term: Int, err: TermError) {
        if (term != termId) return
        openTimeout?.let(main::removeCallbacks)
        termError.value = err
        termState.value = TermState.FAILED
    }

    /** 程序退出了 / 开不了之后，开一个新的终端 */
    fun restart() {
        hadShell = false
        exitCode.value = null
        termError.value = null
        termState.value = TermState.OPENING
        web.call("reset")
        openTerminal()
    }

    private fun sendResize() {
        if (sid < 0 || termState.value != TermState.OPEN || cols <= 0 || rows <= 0) return
        val id = termId
        val (c, r) = cols to rows
        Log.d(TAG, "terminal $id: ${c}x$r")
        command { Commands.termResize(it, id, c, r) }
    }

    // ── 页面发来的（TerminalWebView.Listener，主线程）──

    override fun onReady(cols: Int, rows: Int, measured: Boolean) {
        if (measured) onSize(cols, rows)
    }

    override fun onData(data: String) {
        if (sid < 0 || termState.value != TermState.OPEN) return
        val id = termId
        for (part in chunks(data, INPUT_CHUNK)) {
            val b64 = Base64.Default.encode(part.toByteArray(Charsets.UTF_8))
            command { Commands.termInput(it, id, b64) }
        }
    }

    override fun onSize(cols: Int, rows: Int) {
        if (cols <= 0 || rows <= 0) return
        this.cols = cols
        this.rows = rows
        if (redraw && rows > 1 && sid >= 0 && termState.value == TermState.OPEN) {
            redraw = false
            val id = termId
            command { Commands.termResize(it, id, cols, rows - 1) }
        }
        sendResize()
    }

    override fun onAck(term: Int, offset: Long) {
        // Bulk 通道已自带 QUIC 流级背压，本地无需额外发送确认帧
    }

    override fun onTap() {
        _gestures.tryEmit(Gesture.TAP)
    }

    override fun onLongPress() {
        _gestures.tryEmit(Gesture.LONG_PRESS)
    }

    override fun onFont(size: Int) {
        val s = size.coerceIn(Settings.TERMINAL_FONT_MIN, Settings.TERMINAL_FONT_MAX)
        fontSize.value = s
        if (app.settings.value.terminalFont != s) app.updateSettings { it.copy(terminalFont = s) }
    }

    override fun onBell() {
        _gestures.tryEmit(Gesture.BELL)
    }

    override fun onGone() {
        if (closed) return
        Log.w(TAG, "the terminal page is gone, starting a new one")
        val old = web
        _web.value = TerminalWebView(app, fontSize.value, this)
        old.release()
        web.call("windows", platform.value == OsKind.WINDOWS)
        web.call("inset", inset)
        web.call("note", app.getString(R.string.terminal_redrawn))
        web.call("begin", termId, received)
        if (sid >= 0 && termState.value == TermState.OPEN) {
            redraw = true
        }
    }

    /** 新的页面量出大小之后让程序重画（[onGone]） */
    private var redraw = false

    // ───────────────────────────── 输入（界面调用，主线程）─────────────────────────────

    /** 快捷键栏 / 外接键盘的特殊键（W3C 的 KeyboardEvent.key，见 client/mobile-terminal/keys.js） */
    fun key(name: String, ctrl: Boolean = false, alt: Boolean = false, shift: Boolean = false) =
        web.call("key", name, mods(ctrl, alt, shift))

    /** 软键盘 / 外接键盘打的字 */
    fun text(s: String, ctrl: Boolean = false, alt: Boolean = false) {
        if (s.isNotEmpty()) web.call("text", s, mods(ctrl, alt, false))
    }

    /** 粘贴（太长的截掉：本机和对方之间的队列放不下） */
    fun paste(s: String) {
        if (s.isEmpty()) return
        web.call("paste", if (s.length <= MAX_PASTE) s else s.substring(0, cut(s, MAX_PASTE)))
    }

    fun setFont(size: Int) {
        val s = size.coerceIn(Settings.TERMINAL_FONT_MIN, Settings.TERMINAL_FONT_MAX)
        web.call("font", s)
        onFont(s)
    }

    /** 软键盘挡住的高度（dp，就是页面的 CSS 像素）：终端不改大小，页面把光标所在的行挪到键盘上面 */
    fun setInset(dp: Int) {
        if (dp == inset) return
        inset = dp
        web.call("inset", dp)
    }

    private var inset = 0

    /** 回到最新的输出 */
    fun scrollToBottom() = web.call("bottom")

    /** 最近的输出的文字（"复制文字"） */
    fun copyText(done: (String) -> Unit) = web.copyText(COPY_LINES, done)

    private fun mods(ctrl: Boolean, alt: Boolean, shift: Boolean): JSONObject =
        JSONObject().put("ctrl", ctrl).put("alt", alt).put("shift", shift)

    // ───────────────────────────── 其他 ─────────────────────────────

    private fun command(make: (sid: Int) -> JSONObject) {
        val h = handle
        val s = sid
        if (h == 0L || s < 0 || closed) return
        val cmd = make(s)
        val r = Native.ctlCall(h, cmd.toString())
        if (r.contains("\"err\"")) Log.w(TAG, "${cmd.optString("cmd")} failed: $r")
    }

    /** 立即重试（等对方上线时用户点了"重试"） */
    fun retryNow() = signal()

    /** 结束：关掉终端（里面的程序随之结束），再断开 */
    fun close() {
        if (closed) return
        val (h, s, id) = Triple(handle, sid, termId)
        closed = true
        signal()
        openTimeout?.let(main::removeCallbacks)
        if (h != 0L && s >= 0) {
            thread(name = "airhand-close") {
                if (id > 0) Native.ctlCall(h, Commands.termClose(s, id).toString())
                Native.ctlCall(h, Commands.disconnect(s).toString())
            }
        }
        scope.cancel()
        web.release()
        if (_phase.value !is RemoteSession.Phase.Failed) _phase.value = RemoteSession.Phase.Closed
    }

    companion object {
        private const val TAG = "airhand"
        private const val FIRST_SERVER_WAIT_MS = 12_000L
        private const val RETRY_MS = 800L
        private const val OFFLINE_RECHECK_MS = 60_000L

        /** 开终端之后这么久没有回答：对方的 Airhand 多半太旧，不认识终端的消息 */
        private const val OPEN_TIMEOUT_MS = 15_000L

        /** 一次最多粘贴这么多（和桌面一样） */
        const val MAX_PASTE = 512 * 1024

        /** 一条输入最多这么长（UTF-8 编码后不超过 MAX_TERM_CHUNK = 64 KiB） */
        internal const val INPUT_CHUNK = 16 * 1024

        /** "复制文字"最多拿最近这么多行 */
        private const val COPY_LINES = 2000

        /** 终端会话连上后立即关闭视频流，这里传默认画质供握手使用 */
        private val SETTINGS = Quality(30, 4000, 1080, true, Codec.H264)

        /** 切开的位置不在代理对中间：不超过 `max`，`max` 落在代理对中间时往前退一个 */
        fun cut(s: String, max: Int): Int {
            if (max >= s.length) return s.length
            if (max <= 0) return 0
            return if (Character.isHighSurrogate(s[max - 1]) && Character.isLowSurrogate(s[max])) max - 1 else max
        }

        /** 长的输入切成几条，每条都是完整的字符 */
        fun chunks(s: String, max: Int): List<String> {
            val out = ArrayList<String>()
            var i = 0
            while (i < s.length) {
                var n = cut(s.substring(i), max)
                if (n == 0) n = minOf(2, s.length - i)
                out += s.substring(i, i + n)
                i += n
            }
            return out
        }
    }
}
