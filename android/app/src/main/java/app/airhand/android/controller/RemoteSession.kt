package app.airhand.android.controller

import android.graphics.Bitmap
import android.graphics.Color
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import app.airhand.android.AirhandApp
import app.airhand.android.core.ClipFiles
import app.airhand.android.core.Codec
import app.airhand.android.core.DisplayInfo
import app.airhand.android.core.EncoderInfo
import app.airhand.android.core.GamepadSupport
import app.airhand.android.core.HostHello
import app.airhand.android.core.HostMuteState
import app.airhand.android.core.MicState
import app.airhand.android.core.Native
import app.airhand.android.core.Notice
import app.airhand.android.core.OsKind
import app.airhand.android.core.Preset
import app.airhand.android.core.PrivacyState
import app.airhand.android.core.Problem
import app.airhand.android.core.Quality
import app.airhand.android.core.ServerState
import app.airhand.android.core.Stats
import app.airhand.android.core.SystemAction
import app.airhand.android.core.WakeOnLan
import app.airhand.android.core.optStringOrNull
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject
import kotlin.concurrent.thread

/**
 * 远端光标：形状由被控端发来，位置由本机决定（触控板模式下本机画出来）。
 * 隐藏了（游戏里转视角等）时鼠标改发相对移动（见 [Input.delta]）；
 * [inFrame]：已经画在画面里了（对方拖动、缩放窗口等），鼠标照常用绝对坐标，本机画不画看设置（Settings.localCursor）
 */
data class CursorState(
    val visible: Boolean = true,
    val bitmap: Bitmap? = null,
    val hotX: Int = 0,
    val hotY: Int = 0,
    val inFrame: Boolean = false,
)

/** 被控端锁屏 / UAC / CapsLock 实时状态 */
data class RemoteSystemStatus(
    val reqId: Int,
    val locked: Boolean,
    val uacPrompt: Boolean,
    val userLoggedIn: Boolean,
    val desktopName: String,
    val capsLock: Boolean,
    val sasRequired: Boolean,
    val trayReady: Boolean,
)

/**
 * 一个远程会话（看 / 操作一台设备）。连接、断线重连、等对方上线都在这里，界面只观察 [phase] 等状态。
 *
 * * 第一次连接失败（控制码不对、对方不在线、要配对码……）：[Phase.Failed]，回到首页显示原因；
 * * 连上之后断了：带着重连凭证自动重连（[Phase.Reconnecting]）；对方离线了就等它上线（[Phase.WaitingHost]）；
 * * 对方断开了我们 / 换了控制码：[Phase.Ended]，不再重连。
 *
 * 开始会话时把设备（和重连凭证）记进"我的设备"，下次点一下就能连；对方不在线时也能等它上线。
 */
class RemoteSession(
    private val app: AirhandApp,
    val code: String,
    resume: String?,
    /** 只看画面（电视）：不发送任何输入 */
    val viewOnly: Boolean,
    /** 之前记下的对方公钥（我的设备）：只认它，对不上是 hostKeyChanged。null：第一次连 */
    hostKey: String? = null,
    /** 配对码（对方要求配对、或者对方的身份变了要重新配对时用户输入的），只用于这一次连接 */
    pairing: String? = null,
) {
    sealed interface Phase {
        data object Connecting : Phase
        data object Live : Phase
        data class Reconnecting(val reason: Problem) : Phase
        data class WaitingHost(val reason: Problem?) : Phase
        data class Failed(val reason: Problem) : Phase
        data class Ended(val reason: Problem) : Phase
        data object Closed : Phase
    }

    private val client = app.controller
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    private val _phase = MutableStateFlow<Phase>(Phase.Connecting)
    val phase: StateFlow<Phase> = _phase.asStateFlow()

    private val saved = app.devices.get(code)
    val hostName = MutableStateFlow(saved?.title() ?: "")
    val hostOs = MutableStateFlow(saved?.hostOs ?: "")
    val hello = MutableStateFlow<HostHello?>(null)
    val displays = MutableStateFlow<List<DisplayInfo>>(emptyList())
    val currentDisplay = MutableStateFlow(0)
    val encoder = MutableStateFlow<EncoderInfo?>(null)
    val stats = MutableStateFlow<Stats?>(null)

    /** 被控端的提示，按类别（capture / audio / permissions / other）各保留一条 */
    val notices = MutableStateFlow<Map<String, Notice>>(emptyMap())
    val videoSize = MutableStateFlow<Pair<Int, Int>?>(null)
    val cursor = MutableStateFlow(CursorState())
    val audioOn = MutableStateFlow(app.settings.value.audio)
    val avSyncOn = MutableStateFlow(app.settings.value.avSync)

    /** 锁定鼠标：鼠标一直只发移动了多少、不发位置（被控端隐藏光标时会自动这样，这是手动打开的） */
    val mouseLock = MutableStateFlow(false)

    /** 被控端防窥隐私屏状态（null = 对方未上报或版本不支持） */
    val privacyState = MutableStateFlow<PrivacyState?>(null)
    val privacyDetail = MutableStateFlow<String?>(null)

    /** 连接上时是否自动开启防窥隐私屏（按设备记住） */
    val autoPrivacy = MutableStateFlow(saved?.autoPrivacy ?: false)

    /** 断开连接时是否自动锁定对方屏幕（按设备记住，仅电脑端有效） */
    val lockOnDisconnect = MutableStateFlow(saved?.lockOnDisconnect ?: false)

    /** 被控端外放静音状态（null = 对方未上报或版本不支持） */
    val hostMuteState = MutableStateFlow<HostMuteState?>(null)
    val hostMuteDetail = MutableStateFlow<String?>(null)

    /** 远控时是否静音被控端外放（按设备记住） */
    val muteHostAudio = MutableStateFlow(saved?.muteHostAudio ?: false)

    /** 被控端实时锁屏状态（仅 Windows / macOS 轮询） */
    val systemStatus = MutableStateFlow<RemoteSystemStatus?>(null)

    /** 本机 AndroidKeyStore 凭据库中是否已为当前电脑保存解锁密码/PIN */
    val hasUnlockSecret = MutableStateFlow(app.unlockVault.has(code))

    /** 连上锁屏电脑时是否自动使用加密凭据解锁（按设备记住） */
    val autoUnlock = MutableStateFlow(saved?.autoUnlock ?: false)

    /** 正在执行加密锁屏解锁 */
    val unlockBusy = MutableStateFlow(false)

    /** 最近一次解锁错误 / 熔断提示 */
    val unlockError = MutableStateFlow<String?>(null)

    /** 1 次失败熔断保护是否已锁存（更新或删除凭据后自动清零） */
    val unlockLatched = MutableStateFlow(false)

    private var statusPollJob: Job? = null
    private var unlockJob: Job? = null
    private val unlockLock = Any()
    @Volatile
    private var unlockInFlight = false
    @Volatile
    private var statusSupported: Boolean? = null
    @Volatile
    private var entryLockChecked = false
    private val statusReqSeq = java.util.concurrent.atomic.AtomicInteger(1)
    private val pendingStatus = java.util.concurrent.ConcurrentHashMap<Int, CompletableDeferred<RemoteSystemStatus>>()

    /**
     * 对方能不能接这里的手柄（Hello 之后对方会说，见 [Gamepads]）。对方不能接（手机、旧版本）、还没说、重连的间隙里为 null：
     * 手柄照常给系统（不拦）
     */
    val gamepadState = MutableStateFlow<GamepadSupport?>(null)

    /** 对方插不上虚拟手柄的原因（英文技术信息） */
    val gamepadDetail = MutableStateFlow<String?>(null)

    /** 把这里的手柄插到对方电脑上（开关，默认开） */
    val gamepadEnabled = MutableStateFlow(true)

    /** 这里用过的手柄（界面列出来；由会话界面的 [Gamepads] 更新） */
    val localPads = MutableStateFlow<List<LocalPad>>(emptyList())

    /** 让对方释放了所有按键（对方也把手柄放回了原位）：界面让 [Gamepads] 重新发一遍手柄现在的样子 */
    @Volatile
    var onReleaseAll: (() -> Unit)? = null

    /** 游戏让第 pad 个手柄震动（大、小马达 0-255，在会话的线程上）：界面交给 [Gamepads.rumble] */
    @Volatile
    var onRumble: ((pad: Int, large: Int, small: Int) -> Unit)? = null

    sealed interface DecoderNotice {
        data class CodecFallback(val from: Codec, val to: Codec) : DecoderNotice
        data object H264Undecodable : DecoderNotice
    }

    /** 本机播放声音出错 */
    val audioError = MutableStateFlow<String?>(null)

    /** 本机解码器自动回退或无法解码提示 */
    val decoderNotice = MutableStateFlow<DecoderNotice?>(null)

    val quality = MutableStateFlow(
        Preset.of(app.settings.value.preset).quality(
            VideoDecoder.decodable.firstOrNull { it in Codec.PRIORITY } ?: Codec.H264,
        ),
    )

    private val _clipboard = MutableSharedFlow<String>(extraBufferCapacity = 4)

    /** 被控端复制了文本（已经写进本机剪贴板），界面提示一下 */
    val clipboardIn: SharedFlow<String> = _clipboard.asSharedFlow()

    /** 对方的平台：连上之后以对方报告的为准，之前按系统名称猜 */
    val os: OsKind get() = hello.value?.platform?.takeIf { it != OsKind.UNKNOWN } ?: OsKind.of(hostOs.value)

    @Volatile
    private var resume: String? = resume

    /** 对方的端到端加密公钥：连上时确认过的（之后重连只认它） */
    @Volatile
    private var hostKey: String? = hostKey

    /** 配对码：连上之后就不要了 */
    @Volatile
    private var pairing: String? = pairing

    /** 安全码（连上之后才有）：对方屏幕上显示的是同一个，不一样就是中间有人 */
    val safety = MutableStateFlow<String?>(null)

    @Volatile
    private var handle = 0L

    @Volatile
    private var sid = -1

    @Volatile
    private var closed = false

    @Volatile
    private var background = false
    private var connectedOnce = false

    @Volatile
    private var autoPrivacyApplied = false

    @Volatile
    private var lockOnDisconnectSynced = false

    @Volatile
    private var hostMuteApplied = false

    @Volatile
    private var privacyLinkedHostMute = false

    /** 被控端按槽位缓存的光标形状（动画光标反复用到的那几帧只传一次，见 [Media]）。只在一个会话里有效，只在会话线程上用 */
    private val cursorSlots = HashMap<Int, CursorState>()
    private val wake = Object()
    private var woken = false

    /** 本次会话中已判定本机无法解码的编码格式（避免自动重试同一失败格式，切换其他设备时互不影响） */
    private val undecodableCodecs = mutableSetOf<Codec>()

    private val sync = AvSync()
    private val decoder = VideoDecoder(
        sync,
        requestKeyframe = { command { Commands.keyframe(it) } },
        onTooLarge = { c, w, h -> onTooLarge(c, w, h) },
        onUndecodable = { onUndecodable(it) },
    )

    /** 收到过本机解码器放不下的画面：按画面尺寸算出的短边上限（只对那种格式有效；对方换了屏幕 / 转了屏就作废） */
    @Volatile
    private var frameLimit: Pair<Codec, Int>? = null

    /** 双指放大着：整个画面显示多大（本机像素），按它向对方要更清楚的画面（见 [setZoom]）；没放大时为 null */
    @Volatile
    private var zoomShown: Pair<Float, Float>? = null

    /** 最近一次 [setZoom] 要的（等手指停下来才生效），只在主线程上用 */
    private var zoomWanted: Pair<Float, Float>? = null
    private var zoomJob: Job? = null

    /** 最近发给对方的画质设置 */
    @Volatile
    private var sentSettings: Quality? = null

    /** 这次连接在握手里让对方发声音了没有 */
    @Volatile
    private var sentAudio = false
    @Volatile private var audio: AudioPlayer? = null
    private var audioToken = 0L

    // 快速开关或对方正在准备设备时，上一轮必须先释放 AudioRecord，新的才能开始。
    @OptIn(ExperimentalCoroutinesApi::class)
    private val micDispatcher = Dispatchers.IO.limitedParallelism(1)
    internal val mic = RemoteMic(
        allowed = {
            !closed && !background && !viewOnly && _phase.value == Phase.Live &&
                sid >= 0 && handle != 0L && handle == client.handle()
        },
        command = { enabled -> command { Commands.mic(it, enabled) } },
        start = { capture ->
            val h = handle
            val s = sid
            scope.launch(micDispatcher) { capture.record(app, h, s) }
        },
    )

    // 只看画面的会话（电视）也发手柄：在电视上用手柄玩电脑上的游戏（别的输入在 [input] 里就不要了）
    private val sender = InputSender { events -> command { Commands.input(it, events) } }

    fun start() {
        // 等的被控端上线了 / 与服务器重新连上了：叫醒等待中的连接线程
        scope.launch {
            client.hostOnline.collect { if (it == code) signal() }
        }
        scope.launch {
            var was: ServerState? = null
            client.server.collect {
                if (it is ServerState.Connected && was !is ServerState.Connected) signal()
                was = it
            }
        }
        thread(name = "airhand-session") { run() }
    }

    // ───────────────────────────── 连接 ─────────────────────────────

    private fun signal() = synchronized(wake) {
        woken = true
        wake.notifyAll()
    }

    /** 最多等 `ms`，被 [signal] 叫醒时提前返回 */
    private fun sleep(ms: Long) = synchronized(wake) {
        if (!woken && !closed) wake.wait(ms)
        woken = false
    }

    private fun run() {
        client.acquire()
        try {
            var attempts = 0
            while (!closed) {
                val serverProblem = waitServer(if (connectedOnce) Long.MAX_VALUE else FIRST_SERVER_WAIT_MS)
                if (closed) break
                if (serverProblem != null) {
                    _phase.value = Phase.Failed(serverProblem)
                    break
                }
                val h = client.handle()
                val settings = currentSettings()
                sentSettings = settings
                // 开始时的画质和要不要声音在端到端握手里就告诉对方：它一开始就按这个建编码器
                val withAudio = audioOn.value && !background
                sentAudio = withAudio
                val cmd = Commands.connect(code, resume, settings, hostKey, pairing, withAudio)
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
                    mic.stop(reset = true)
                    stopStatusPolling()
                    systemStatus.value = null
                    privacyState.value = null
                    privacyDetail.value = null
                    autoPrivacyApplied = false
                    lockOnDisconnectSynced = false
                    hostMuteState.value = null
                    hostMuteDetail.value = null
                    hostMuteApplied = false
                    privacyLinkedHostMute = false
                    resetGamepads()
                    decoder.resetStream()
                    stopAudio()
                    if (closed) break
                    if (!end.second) {
                        // 对方拒绝 / 没回应 / 断开了我们：第一次就没进去的话回到首页说明原因
                        _phase.value = if (connectedOnce) Phase.Ended(end.first) else Phase.Failed(end.first)
                        break
                    }
                    _phase.value = Phase.Reconnecting(end.first)
                    sleep(RETRY_MS)
                    continue
                }
                val p = Problem.parse(r.optJSONObject("err"))
                attempts++
                when (p.kind) {
                    // 带着凭证（我的设备里保存的、或者断线重连）而对方不在线：等它。凭证作废了的话服务器回答的是
                    // kicked（见下面），所以不用再拿控制码试一次——那样会算一次猜错，占掉这个 IP 的额度
                    "hostOffline" -> {
                        _phase.value = Phase.WaitingHost(p)
                        // 对方上线时服务器通知（signal）；保险起见隔一会儿也再问一次
                        sleep(OFFLINE_RECHECK_MS)
                    }
                    // 重连凭证作废了（对方断开过所有控制端，或者换了控制码）：还没连上过（从我的设备打开）就丢掉凭证、
                    // 用控制码直接连；连上过就不再自动重连
                    "kicked" -> {
                        val retryPlain = resume != null && !connectedOnce
                        resume = null
                        if (retryPlain) continue
                        _phase.value = if (connectedOnce) Phase.Ended(p) else Phase.Failed(p)
                        break
                    }
                    "notConnected", "serverTimeout", "serverLost" -> {
                        if (!connectedOnce && attempts >= 3) {
                            _phase.value = Phase.Failed(p)
                            break
                        }
                        if (connectedOnce) _phase.value = Phase.Reconnecting(p)
                        sleep(RETRY_MS * 2)
                    }
                    else -> {
                        _phase.value = if (connectedOnce) Phase.Ended(p) else Phase.Failed(p)
                        break
                    }
                }
            }
        } catch (e: Exception) {
            Log.e(TAG, "session thread failed", e)
            _phase.value = Phase.Failed(Problem("failed", e.toString()))
        } finally {
            mic.stop(reset = true)
            stopAudio()
            client.release()
            if (closed) _phase.value = Phase.Closed
        }
    }

    /** 等到连上服务器。返回 null 表示连上了；第一次连接时等不到就返回原因 */
    private fun waitServer(limitMs: Long): Problem? {
        val start = SystemClock.elapsedRealtime()
        while (!closed) {
            when (val s = client.server.value) {
                is ServerState.Connected -> if (client.handle() != 0L) return null
                is ServerState.Disconnected -> {
                    // 版本不一致、证书不对、设置写错了：等下去也不会好
                    if (!connectedOnce && s.reason.kind in listOf("incompatible", "certMismatch", "failed")) return s.reason
                    if (SystemClock.elapsedRealtime() - start > limitMs) return s.reason
                }
                else -> if (SystemClock.elapsedRealtime() - start > limitMs) return Problem("serverTimeout")
            }
            Thread.sleep(100)
        }
        return null
    }

    /** 服务器给出的对方名称和系统，开始会话时记进"我的设备" */
    private var grantName = ""
    private var grantOs = ""

    /** 连上了被控端（还没开始：对方可能要先问它的用户，见 [onHello]） */
    private fun onConnected(h: Long, ok: JSONObject) {
        handle = h
        sid = ok.getInt("sid")
        // 光标的槽位是被控端为一个会话分配的：新的会话从头开始
        cursorSlots.clear()
        privacyState.value = null
        privacyDetail.value = null
        autoPrivacyApplied = false
        lockOnDisconnectSynced = false
        hostMuteState.value = null
        hostMuteDetail.value = null
        hostMuteApplied = false
        privacyLinkedHostMute = false
        stopStatusPolling()
        systemStatus.value = null
        statusSupported = null
        entryLockChecked = false
        unlockError.value = null
        hasUnlockSecret.value = app.unlockVault.has(code)
        resetGamepads()
        resume = Resume.fromJson(ok.optJSONArray("resume")) ?: resume
        // 端到端握手确认过的对方公钥：之后重连只认它；配对码用过了
        ok.optString("hostKey").takeIf { it.isNotBlank() }?.let { hostKey = it }
        safety.value = ok.optString("safety").takeIf { it.isNotBlank() }
        pairing = null
        grantName = ok.optString("hostName")
        grantOs = ok.optString("hostOs")
        if (grantName.isNotBlank() && saved?.alias.isNullOrBlank()) hostName.value = grantName
        hostOs.value = grantOs
        // 开始时要不要声音已经在握手里告诉对方了；连接期间变了（例如切到了后台）再告诉它（对方同意之前只是记下来）
        if (audioOn.value && !background) startAudio(tell = !sentAudio) else if (sentAudio) command { Commands.audio(it, false) }
        if (background) applyBackground()
        Log.i(TAG, "connected to $code ($grantName, $grantOs)")
    }

    /** 会话开始（对方同意了，或者不需要同意） */
    private fun onHello() {
        app.devices.connected(code, grantName, grantOs, resume ?: "", hostKey, app.settings.value.server)
        connectedOnce = true
        _phase.value = Phase.Live
    }

    /** 读会话数据直到会话结束。返回 (原因, 是否重连)；用户关闭时返回 null */
    private fun pump(h: Long, sid: Int): Pair<Problem, Boolean>? {
        var quickNulls = 0
        while (!closed) {
            if (client.handle() != h) return Problem("serverLost", "connection restarted") to true
            val t0 = SystemClock.elapsedRealtime()
            val b = Native.ctlPollSession(h, sid, 250)
            if (b == null) {
                // 队列不在了（不应该发生）：别空转
                if (SystemClock.elapsedRealtime() - t0 < 50 && ++quickNulls > 20) return Problem("sessionEnded") to true
                continue
            }
            quickNulls = 0
            if (b.isEmpty()) continue
            if (b[0] == '{'.code.toByte()) {
                val e = runCatching { JSONObject(String(b, Charsets.UTF_8)) }.getOrNull() ?: continue
                if (e.optString("type") == "closed") {
                    Native.ctlCall(h, Commands.disconnect(sid).toString())
                    return Problem.parse(e.optJSONObject("reason")) to e.optBoolean("retry", true)
                }
                handleEvent(e)
            } else {
                handlePacket(h, sid, b)
            }
        }
        return null
    }

    /** 媒体包（格式见 [Media]） */
    private fun handlePacket(h: Long, sid: Int, b: ByteArray) {
        when (Media.kind(b)) {
            Media.VIDEO -> {
                val v = Media.video(b) ?: run {
                    // 不认识的编码格式：丢掉，但照样确认（否则对方的在途帧满了就不再发画面）
                    Native.ctlAck(h, sid, Media.seq(b))
                    return
                }
                if (videoSize.value != v.width to v.height) videoSize.value = v.width to v.height
                decoder.submit(
                    VideoPacket(
                        seq = v.seq,
                        key = v.key,
                        codec = v.codec,
                        width = v.width,
                        height = v.height,
                        ptsUs = v.captureUs,
                        data = b,
                        // 负载从头里写的长度处开始（以后的版本可能把头加长）
                        offset = Media.payload(b),
                        length = b.size - Media.payload(b),
                        ack = { Native.ctlAck(h, sid, v.seq) },
                    ),
                )
            }
            Media.CURSOR -> {
                val c = Media.cursor(b)
                val s = c.shape
                // 新的形状存进槽位；只带槽位的（例如动画光标的下一帧）用槽位里已有的，万一没有就保持原样
                val shape = when {
                    s != null -> cursorBitmap(b, s.width, s.height)
                        ?.let { CursorState(c.visible, it, s.hotX, s.hotY) }
                        ?.also { cursorSlots[c.slot] = it }
                    c.cached -> cursorSlots[c.slot]
                    else -> null
                }
                cursor.value = (shape ?: cursor.value).copy(visible = c.visible, inFrame = c.inFrame)
            }
            Media.AUDIO -> {
                val a = Media.audio(b)
                val o = Media.payload(b)
                audio?.submit(AudioPacket(a.start, a.captureUs, b, o, b.size - o, System.nanoTime()))
            }
        }
    }

    private fun handleEvent(e: JSONObject) {
        when (e.optString("type")) {
            "hello" -> {
                val codecs = e.optJSONArray("codecs").strings().mapNotNull { Codec.fromWire(it) }
                val h = HostHello(
                    hostname = e.optString("hostname"),
                    os = e.optString("os"),
                    version = e.optString("version"),
                    displays = DisplayInfo.parseList(e.optJSONArray("displays")),
                    current = e.optInt("current"),
                    codecs = codecs,
                    platform = OsKind.fromWire(e.optString("platform")),
                    touch = e.optBoolean("touch"),
                    actions = e.optJSONArray("actions").strings().mapNotNull { SystemAction.fromWire(it) },
                    mac = e.optStringOrNull("mac")?.let { WakeOnLan.normalizeMac(it) },
                )
                hello.value = h
                onHello()
                h.mac?.let { app.devices.autoSaveMac(code, it) }
                displays.value = h.displays
                currentDisplay.value = h.current
                if (h.hostname.isNotBlank() && saved?.alias.isNullOrBlank()) hostName.value = h.hostname
                // 用户选的格式；自动时选双方都支持的压缩率最高的格式（对方能编码、本机能硬件解码）
                val best = pickCodec(codecs)
                if (quality.value.codec != best) setQuality(quality.value.copy(codec = best)) else refreshSettings()
                if (lockOnDisconnect.value && os != OsKind.ANDROID && !lockOnDisconnectSynced) {
                    lockOnDisconnectSynced = true
                    command { Commands.lockOnDisconnect(it, true) }
                }
                startStatusPolling()
            }
            "privacy" -> {
                val prev = privacyState.value
                val st = PrivacyState.fromWire(e.optString("state")) ?: PrivacyState.UNSUPPORTED
                val detail = e.optStringOrNull("detail")
                privacyState.value = st
                privacyDetail.value = detail
                if (st == PrivacyState.ON && notices.value.containsKey("privacyLocalExit")) {
                    notices.value = notices.value - "privacyLocalExit"
                }
                if (!autoPrivacyApplied && st != PrivacyState.UNSUPPORTED) {
                    autoPrivacyApplied = true
                    if (autoPrivacy.value && st != PrivacyState.ON) {
                        setPrivacy(true)
                    }
                }
                if (st == PrivacyState.ON && prev != PrivacyState.ON) {
                    linkHostMuteForPrivacy(true)
                } else if (st == PrivacyState.OFF && prev == PrivacyState.ON) {
                    linkHostMuteForPrivacy(false)
                }
            }
            "hostMute" -> {
                val st = HostMuteState.fromWire(e.optString("state")) ?: HostMuteState.UNSUPPORTED
                val detail = e.optStringOrNull("detail")
                hostMuteState.value = st
                hostMuteDetail.value = detail
                if (st != HostMuteState.ON && !muteHostAudio.value) {
                    privacyLinkedHostMute = false
                }
                applyAutoHostMute()
            }
            "mic" -> {
                if (viewOnly || closed) return
                mic.offer(MicState.fromWire(e.optStringOrNull("state")), e.optStringOrNull("detail"))
            }
            "encoder" -> encoder.value = EncoderInfo(
                Codec.fromWire(e.optString("codec")) ?: Codec.H264,
                e.optString("name"),
                e.optBoolean("hardware"),
                e.optInt("width"),
                e.optInt("height"),
            )
            "displays" -> {
                displays.value = DisplayInfo.parseList(e.optJSONArray("displays"))
                currentDisplay.value = e.optInt("current")
                // 转了屏 / 换了屏幕：按新的尺寸重新算解码器放不放得下
                frameLimit = null
                refreshSettings()
            }
            "stats" -> stats.value = Stats(
                e.optDouble("fps").toFloat(),
                e.optDouble("kbps").toFloat(),
                if (e.isNull("rttMs")) null else e.optDouble("rttMs").toFloat(),
                e.optInt("width"),
                e.optInt("height"),
                e.optBoolean("direct"),
            )
            "notice" -> {
                val o = e.optJSONObject("notice") ?: return
                val n = Notice(o.optString("kind"), o.optStringOrNull("detail"), o.optBoolean("screen"), o.optBoolean("input"))
                val m = notices.value.toMutableMap()
                when (n.kind) {
                    "captureRecovered" -> m.remove("capture")
                    "audioRecovered" -> m.remove("audio")
                    "captureFailed" -> m["capture"] = n
                    "audioFailed" -> m["audio"] = n
                    "missingPermissions" -> if (!n.screen && !n.input) m.remove("permissions") else m["permissions"] = n
                    else -> m[n.kind] = n
                }
                notices.value = m
            }
            "clipboard" -> {
                val text = e.optString("text")
                if (text.isNotEmpty()) {
                    scope.launch {
                        app.clipboard.write(text)
                        _clipboard.tryEmit(text)
                    }
                }
            }
            // 对方复制了文件：换一个 key，放进手机的剪贴板（别的应用读的时候才取），通知里可以保存到下载
            "clipboardFiles" -> {
                val h = handle
                val s = sid
                val items = e.optJSONArray("items") ?: return
                if (h == 0L || s < 0) return
                scope.launch(Dispatchers.IO) {
                    val cmd = JSONObject().put("cmd", "remoteFiles").put("sid", s).put("clip", e.optInt("clip"))
                    val r = runCatching { JSONObject(Native.ctlCall(h, cmd.toString())) }.getOrNull() ?: return@launch
                    if (r.has("ok")) ClipFiles.apply(app, r.getLong("ok"), items)
                }
            }
            "fileError" -> Log.w(TAG, "a clipboard file couldn't be transferred: ${e.optString("name")} (${e.optString("error")})")
            "gamepad" -> {
                gamepadDetail.value = e.optStringOrNull("detail")
                gamepadState.value = GamepadSupport.fromWire(e.optStringOrNull("state"))
            }
            "rumble" -> onRumble?.invoke(e.optInt("pad"), e.optInt("large"), e.optInt("small"))
            "systemStatus" -> onSystemStatus(
                RemoteSystemStatus(
                    reqId = e.optInt("reqId"),
                    locked = e.optBoolean("locked"),
                    uacPrompt = e.optBoolean("uacPrompt"),
                    userLoggedIn = e.optBoolean("userLoggedIn"),
                    desktopName = e.optString("desktopName"),
                    capsLock = e.optBoolean("capsLock"),
                    sasRequired = e.optBoolean("sasRequired"),
                    trayReady = e.optBoolean("trayReady"),
                ),
            )
        }
    }

    /** 新的会话、会话断了：对方还没说它能不能接手柄（手柄照常给系统） */
    private fun resetGamepads() {
        gamepadState.value = null
        gamepadDetail.value = null
    }

    /** 这里的手柄的输入（[Gamepads] 拼好的）：只看画面的会话也发；`now=false` 的和后面的合并 */
    fun gamepad(events: List<Any>, now: Boolean) {
        if (_phase.value == Phase.Live && gamepadEnabled.value) sender.send(events, now)
    }

    /** 把这里的手柄插到对方电脑上（开关）：关掉时对方拔掉它们 */
    fun setGamepadEnabled(on: Boolean) {
        if (gamepadEnabled.value == on) return
        if (!on && _phase.value == Phase.Live && gamepadState.value != null) {
            sender.send((0 until Gamepads.MAX_PADS).map { Input.gamepadRemoved(it) }, true)
        }
        gamepadEnabled.value = on
    }

    /** 现在能不能把手机上的文件放进对方的剪贴板（连着） */
    fun canOfferFiles() = handle != 0L && sid >= 0 && !closed && _phase.value == Phase.Live

    /**
     * 手机上分享给 Airhand 的文件（[ClipFiles.offer]）：放进对方的剪贴板。文件描述符不管成不成都归这里：
     * 交给 Rust 就由 Rust 关（出错时也是），没连着时在这里关。没放成返回 false
     */
    fun offerFiles(files: JSONArray): Boolean {
        val h = handle
        val s = sid
        if (h == 0L || s < 0 || closed) {
            ClipFiles.closeFds(files)
            return false
        }
        val cmd = JSONObject().put("cmd", "offerFiles").put("sid", s).put("files", files)
        return !Native.ctlCall(h, cmd.toString()).contains("\"err\"")
    }

    private fun currentSettings(): Quality {
        val q = quality.value.let { it.copy(maxShort = decodableMaxShort(it)) }
        return if (background) q.copy(fps = BACKGROUND_FPS) else q
    }

    /**
     * 本机解码器放得下的短边上限。电视的硬件解码器常常只到 1080p，或者不认竖着的尺寸，
     * 竖屏手机原样的 1080×2400 发过来就一直黑屏：按对方屏幕的尺寸（和收到过的放不下的画面）缩小一些。
     * 双指放大着时先放宽到放大后需要的（见 [setZoom]，不会比画质设置里的低）。界面上的画质选择不变。
     */
    private fun decodableMaxShort(q: Quality): Int {
        var s = q.maxShort
        displays.value.firstOrNull { it.index == currentDisplay.value }?.let { d ->
            zoomShown?.let { (w, h) -> s = VideoFit.looser(s, VideoFit.zoomMaxShort(d.width, d.height, w, h)) }
            s = VideoDecoder.fitMaxShort(q.codec, d.width, d.height, s)
        }
        frameLimit?.let { (c, limit) -> if (c == q.codec) s = VideoFit.stricter(s, limit) }
        return s
    }

    /** 画面太大、本机解码器放不下（对方报的屏幕尺寸可能是逻辑尺寸，比实际画面小）：请对方缩小 */
    private fun onTooLarge(c: Codec, w: Int, h: Int) {
        val limit = VideoDecoder.fitMaxShort(c, w, h, 0)
        if (limit == 0) return
        val prev = frameLimit?.takeIf { it.first == c }?.second ?: 0
        frameLimit = c to VideoFit.stricter(prev, limit)
        Log.i(TAG, "${w}x$h doesn't fit the ${c.label} decoder, asking for a short side of at most ${frameLimit?.second}")
        refreshSettings()
    }

    /** 实际要发的设置变了（对方屏幕变了、解码器放不下）就发给对方 */
    private fun refreshSettings() {
        if (currentSettings() != sentSettings) sendSettings()
    }

    private fun sendSettings() {
        val s = currentSettings()
        sentSettings = s
        command { Commands.settings(it, s) }
    }

    // ───────────────────────────── 命令 ─────────────────────────────

    /** 给当前会话发命令（[Commands]，`make` 拿到会话的 sid）。没连上时丢掉 */
    private fun command(make: (sid: Int) -> JSONObject): Boolean {
        val h = handle
        val s = sid
        if (h == 0L || s < 0 || closed) return false
        val cmd = make(s)
        val r = Native.ctlCall(h, cmd.toString())
        if (r.contains("\"err\"")) {
            Log.w(TAG, "${cmd.optString("cmd")} failed: $r")
            return false
        }
        return true
    }

    fun setSurface(surface: Surface?) = decoder.setSurface(surface)

    /** 输入事件（触控、键盘）。`now=false` 的会和后面的鼠标移动合并 */
    fun input(events: List<Any>, now: Boolean = true) {
        if (viewOnly || _phase.value != Phase.Live) return
        sender.send(events, now)
        if (events.any { (it as? JSONObject)?.optString("type") == "releaseAll" }) onReleaseAll?.invoke()
    }

    fun setQuality(q: Quality) {
        quality.value = q
        sendSettings()
    }

    /**
     * 画面放大了 / 缩回去了（[RemoteView] 每次移动、缩放都会告诉这里，在主线程上）。
     * 放大时向对方要放大后看得清的分辨率（按档位，最多到原始分辨率，还要本机解码器放得下；码率上限不变，
     * 画面静止时几帧之内就补清楚），缩回去之后恢复画质设置里的。手指停下来一会儿才发，免得对方一直重建编码器
     */
    fun setZoom(zoomed: Boolean, shownW: Float, shownH: Float) {
        val want = if (zoomed) shownW to shownH else null
        if (want == zoomWanted) return
        zoomWanted = want
        zoomJob?.cancel()
        zoomJob = scope.launch {
            delay(ZOOM_SETTLE_MS)
            zoomShown = want
            refreshSettings()
        }
    }

    /** 双方都支持且本机可解码的编码格式（对方能编码、本机能硬件解码），压缩率从高到低；还没连上时为空 */
    fun usableCodecs(): List<Codec> = usableCodecs(hello.value?.codecs ?: emptyList())

    private fun usableCodecs(host: List<Codec>): List<Codec> {
        val bad = synchronized(undecodableCodecs) { undecodableCodecs.toSet() }
        return CodecFallback.usable(host, VideoDecoder.decodable, bad)
    }

    /** 要用的格式：用户在设置里选的（双方都支持且未判定不可解码时），否则双方都支持的压缩率最高的 */
    private fun pickCodec(host: List<Codec>): Codec {
        val bad = synchronized(undecodableCodecs) { undecodableCodecs.toSet() }
        return CodecFallback.pick(host, VideoDecoder.decodable, bad, Codec.fromWire(app.settings.value.codec))
    }

    /** 本机解码器无法输出任何画面时自动降级（AV1 → H.265 → H.264） */
    private fun onUndecodable(codec: Codec) {
        if (closed) return
        if (codec == Codec.H264) {
            Log.w(TAG, "can't decode ${codec.label} here")
            decoderNotice.value = DecoderNotice.H264Undecodable
            return
        }
        val bad = synchronized(undecodableCodecs) {
            undecodableCodecs.add(codec)
            undecodableCodecs.toSet()
        }
        val next = CodecFallback.nextAfterFailure(
            failed = codec,
            host = hello.value?.codecs ?: emptyList(),
            decodable = VideoDecoder.decodable,
            undecodable = bad,
            preferred = Codec.fromWire(app.settings.value.codec),
        )
        Log.w(TAG, "can't decode ${codec.label} here, switching to ${next.label}")
        if (quality.value.codec == codec && next != codec) {
            decoderNotice.value = DecoderNotice.CodecFallback(codec, next)
            setQuality(quality.value.copy(codec = next))
        }
    }

    /** 选编码格式（null = 自动）：记进设置，以后的会话（包括重连）也用它；手动选某格式时允许重新尝试 */
    fun setCodec(c: Codec?) {
        if (c != null) synchronized(undecodableCodecs) { undecodableCodecs.remove(c) }
        decoderNotice.value = null
        decoder.resetHealth()
        app.updateSettings { it.copy(codec = c?.wire ?: "") }
        val host = hello.value?.codecs ?: return
        val next = pickCodec(host)
        if (quality.value.codec != next) setQuality(quality.value.copy(codec = next))
    }

    /** 仅本次会话切换编码格式（手机画质菜单手动点选）：允许重试此前失败过的格式 */
    fun selectCodec(c: Codec) {
        synchronized(undecodableCodecs) { undecodableCodecs.remove(c) }
        decoderNotice.value = null
        decoder.resetHealth()
        setQuality(quality.value.copy(codec = c))
    }

    fun selectDisplay(index: Int) {
        command { Commands.display(it, index) }
    }

    fun setAudio(on: Boolean) {
        audioOn.value = on
        if (on) startAudio() else stopAudio()
    }

    /** 开启 / 关闭被控端防窥隐私屏 */
    fun setPrivacy(enabled: Boolean) {
        val st = privacyState.value
        if (st == null || st == PrivacyState.UNSUPPORTED) return
        if (enabled && notices.value.containsKey("privacyLocalExit")) {
            notices.value = notices.value - "privacyLocalExit"
        }
        command { Commands.privacy(it, enabled) }
    }

    /** 设置并记住该设备的“连接时自动开启隐私屏”；若当前在线且未开启，打开时顺带立即开启 */
    fun setAutoPrivacy(enabled: Boolean) {
        autoPrivacy.value = enabled
        app.devices.setAutoPrivacy(code, enabled)
        if (enabled && _phase.value == Phase.Live && privacyState.value == PrivacyState.OFF) {
            setPrivacy(true)
        }
    }

    /** 设置并记住该设备的“断开后自动锁屏”；若当前在线立即同步给被控端 */
    fun setLockOnDisconnect(enabled: Boolean) {
        if (os == OsKind.ANDROID) return
        lockOnDisconnect.value = enabled
        app.devices.setLockOnDisconnect(code, enabled)
        if (_phase.value == Phase.Live) {
            lockOnDisconnectSynced = true
            command { Commands.lockOnDisconnect(it, enabled) }
        }
    }

    /** 开启 / 关闭被控端外放静音（同时按设备记住偏好，手动操作覆盖隐私屏自动联动） */
    fun setHostMute(enabled: Boolean) {
        privacyLinkedHostMute = false
        muteHostAudio.value = enabled
        app.devices.setMuteHostAudio(code, enabled)
        val st = hostMuteState.value
        if (st != null && st != HostMuteState.UNSUPPORTED) {
            command { Commands.hostMute(it, enabled) }
        }
    }

    /** 首次收到被控端外放静音能力时，若设备偏好开启（或隐私屏已开启）则自动开启一次 */
    private fun applyAutoHostMute() {
        val st = hostMuteState.value
        if (hostMuteApplied || st == null || st == HostMuteState.UNSUPPORTED) return
        hostMuteApplied = true
        if (st != HostMuteState.ON) {
            if (muteHostAudio.value) {
                privacyLinkedHostMute = false
                command { Commands.hostMute(it, true) }
            } else if (privacyState.value == PrivacyState.ON) {
                privacyLinkedHostMute = true
                command { Commands.hostMute(it, true) }
            }
        }
    }

    /** 隐私屏开关时的默认联动：开启隐私屏默认静音被控端外放，关闭隐私屏时还原仅由联动开启的静音 */
    private fun linkHostMuteForPrivacy(privacyOn: Boolean) {
        val st = hostMuteState.value
        if (st == null || st == HostMuteState.UNSUPPORTED) return
        if (privacyOn) {
            if (st == HostMuteState.OFF) {
                if (!muteHostAudio.value) privacyLinkedHostMute = true
                command { Commands.hostMute(it, true) }
            }
        } else if (privacyLinkedHostMute) {
            privacyLinkedHostMute = false
            if (st == HostMuteState.ON && !muteHostAudio.value) {
                command { Commands.hostMute(it, false) }
            }
        }
    }

    @Synchronized
    fun setAvSync(on: Boolean) {
        avSyncOn.value = on
        app.updateSettings { it.copy(avSync = on) }
        sync.setEnabled(on && audio != null)
        decoder.refreshTiming()
    }

    /** `tell`：告诉对方开始发声音（连上的时候对方已经按握手里说的开始了，不用） */
    @Synchronized
    private fun startAudio(tell: Boolean = true) {
        if (closed || background || !audioOn.value) return
        if (audio == null) {
            audioError.value = null
            val token = sync.reset()
            audioToken = token
            sync.setEnabled(avSyncOn.value)
            audio = AudioPlayer(sync, token) { error ->
                synchronized(this) {
                    if (audioToken == token) {
                        audioError.value = error
                        audio = null
                        audioToken = sync.reset()
                        sync.setEnabled(false)
                        decoder.refreshTiming()
                    }
                }
            }
        }
        if (tell) command { Commands.audio(it, true) }
    }

    @Synchronized
    private fun stopAudio() {
        command { Commands.audio(it, false) }
        audio?.release()
        audio = null
        audioToken = sync.reset()
        sync.setEnabled(false)
        decoder.refreshTiming()
    }

    /** 把文本同步到对方的剪贴板（对方之后可以粘贴） */
    /** 系统操作（只有对方在 Hello 里列出的才发） */
    fun system(action: SystemAction) {
        if (hello.value?.actions?.contains(action) == true) input(listOf(Input.system(action)))
    }

    fun sendClipboard(text: String) {
        if (text.isNotEmpty()) command { Commands.clipboard(it, text) }
    }

    /** 以键盘输入的方式把文本打到对方当前的输入框里 */
    fun typeText(text: String) {
        text.chunked(512).forEach { input(listOf(Input.text(it))) }
    }

    // ───────────────────────── 手机控电脑：锁屏感知与 AndroidKeyStore 加密解锁 ─────────────────────────

    fun refreshUnlockSecretState() {
        val has = app.unlockVault.has(code)
        hasUnlockSecret.value = has
        if (!has || !app.unlockVault.hasAnyLatch(code)) {
            unlockLatched.value = false
            unlockError.value = null
        }
        autoUnlock.value = app.devices.get(code)?.autoUnlock == true
    }

    fun setAutoUnlock(enabled: Boolean) {
        autoUnlock.value = enabled
        app.devices.setAutoUnlock(code, enabled)
    }

    fun saveUnlockSecret(secret: CharArray): Boolean {
        val ok = app.unlockVault.save(code, secret)
        if (ok) {
            hasUnlockSecret.value = true
            unlockLatched.value = false
            unlockError.value = null
        }
        return ok
    }

    fun deleteUnlockSecret() {
        app.unlockVault.delete(code)
        hasUnlockSecret.value = false
        unlockLatched.value = false
        unlockError.value = null
    }

    private fun startStatusPolling() {
        stopStatusPolling()
        if (closed || viewOnly) return
        if (os != OsKind.WINDOWS && os != OsKind.MAC) return
        statusPollJob = scope.launch(Dispatchers.IO) {
            val first = querySystemStatusOnce(6000L)
            if (first == null) {
                statusSupported = false
                return@launch
            }
            statusSupported = true
            while (!closed && _phase.value == Phase.Live && statusSupported != false) {
                delay(2500L)
                if (!background && !closed && _phase.value == Phase.Live) {
                    val id = statusReqSeq.getAndIncrement()
                    command { Commands.querySystemStatus(it, id) }
                }
            }
        }
    }

    private fun stopStatusPolling() {
        statusPollJob?.cancel()
        statusPollJob = null
        unlockJob?.cancel()
        unlockJob = null
        pendingStatus.values.forEach { it.cancel() }
        pendingStatus.clear()
    }

    private suspend fun querySystemStatusOnce(timeoutMs: Long): RemoteSystemStatus? {
        if (closed || sid < 0) return null
        val id = statusReqSeq.getAndIncrement()
        val deferred = CompletableDeferred<RemoteSystemStatus>()
        pendingStatus[id] = deferred
        command { Commands.querySystemStatus(it, id) }
        return try {
            withTimeoutOrNull(timeoutMs) { deferred.await() }
        } finally {
            pendingStatus.remove(id)
        }
    }

    private fun onSystemStatus(st: RemoteSystemStatus) {
        statusSupported = true
        pendingStatus.remove(st.reqId)?.complete(st)
        systemStatus.value = st
        if (!st.locked) {
            entryLockChecked = true
            unlockError.value = null
            return
        }
        // MF-1 兼容保护：自动解锁仅在初始连入锁屏态触发，绝不因会话中途状态跳变（如旧版 Windows 弹 UAC）误填密码
        val allowAuto = !entryLockChecked
        entryLockChecked = true
        if (
            allowAuto &&
            autoUnlock.value &&
            hasUnlockSecret.value &&
            !viewOnly &&
            !unlockInFlight &&
            !unlockLatched.value &&
            !st.uacPrompt &&
            !st.sasRequired
        ) {
            unlockWithSavedSecret()
        }
    }

    fun sendCtrlAltDel() {
        if (closed || viewOnly) return
        input(Input.chord(listOf("ControlLeft", "AltLeft", "Delete")))
    }

    fun unlockWithSavedSecret() {
        if (closed || viewOnly || _phase.value != Phase.Live) return
        if (os != OsKind.WINDOWS && os != OsKind.MAC) return
        synchronized(unlockLock) {
            if (unlockInFlight) return
            unlockInFlight = true
        }
        unlockBusy.value = true
        unlockError.value = null
        unlockJob = scope.launch(Dispatchers.IO) {
            try {
                val st0 = querySystemStatusOnce(5000L)
                if (st0 == null) {
                    unlockError.value = "status_timeout"
                    return@launch
                }
                if (!st0.locked) return@launch
                if (st0.uacPrompt) {
                    unlockError.value = "uac_prompt"
                    return@launch
                }
                if (st0.sasRequired) {
                    unlockError.value = "sas_required"
                    return@launch
                }

                // 取出瞬时 CharArray 并在 finally 中清零，绝不保留 String 副本
                val secretPair = app.unlockVault.withSecret(code) { chars, hash ->
                    chars.copyOf() to hash
                }
                if (secretPair == null) {
                    hasUnlockSecret.value = false
                    unlockError.value = "no_secret"
                    return@launch
                }
                val (secretChars, secretHash) = secretPair
                try {
                    if (app.unlockVault.isLatched(code, secretHash)) {
                        unlockLatched.value = true
                        unlockError.value = "latched"
                        return@launch
                    }

                    // 1. 抬起 Windows Spotlight 幕布；macOS 锁屏按 Escape 会直接熄屏丢焦点，改发无害 ShiftLeft 唤醒
                    if (os == OsKind.MAC) {
                        if (closed || viewOnly) return@launch
                        input(listOf(Input.key("ShiftLeft", true), Input.key("ShiftLeft", false)))
                        delay(300L)
                    } else {
                        if (closed || viewOnly) return@launch
                        input(listOf(Input.key("Escape", true), Input.key("Escape", false)))
                        delay(150L)
                        if (closed || viewOnly) return@launch
                        input(listOf(Input.key("Space", true), Input.key("Space", false)))
                        delay(650L)
                    }

                    // 2. 复查锁屏状态与 CapsLock
                    val st1 = querySystemStatusOnce(5000L) ?: return@launch
                    if (!st1.locked) return@launch
                    if (st1.uacPrompt) {
                        unlockError.value = "uac_prompt"
                        return@launch
                    }
                    if (st1.capsLock) {
                        if (closed || viewOnly) return@launch
                        input(listOf(Input.key("CapsLock", true), Input.key("CapsLock", false)))
                        delay(100L)
                    }

                    // 3. 清空可能残留的字符
                    val mod = if (os == OsKind.MAC) "MetaLeft" else "ControlLeft"
                    if (closed || viewOnly) return@launch
                    input(Input.chord(listOf(mod, "KeyA")))
                    delay(40L)
                    input(listOf(Input.key("Backspace", true), Input.key("Backspace", false)))
                    delay(80L)

                    // 4. 逐字符硬件扫描码注入（非 ASCII 回退 Input.text）
                    for (ch in secretChars) {
                        if (closed || viewOnly) return@launch
                        val evs = asciiCharToKeyEvents(ch)
                        if (evs != null) {
                            input(evs)
                        } else {
                            input(listOf(Input.text(ch.toString())))
                        }
                        delay(70L)
                    }

                    // 5. 检查 Windows Hello PIN 是否已自动提交解锁（macOS 始终需要回车）
                    if (os == OsKind.WINDOWS) {
                        delay(450L)
                        val st2 = querySystemStatusOnce(5000L)
                        if (st2 != null && !st2.locked) return@launch
                    } else {
                        delay(120L)
                    }

                    // 6. 发送回车并轮询最长 10 秒验证是否解锁（断线或超时绝不误触发 1 次熔断）
                    if (closed || viewOnly || sid < 0 || _phase.value != Phase.Live) return@launch
                    input(listOf(Input.key("Enter", true), Input.key("Enter", false)))
                    var sawLockedReply = false
                    repeat(25) {
                        delay(400L)
                        if (closed || viewOnly || sid < 0 || _phase.value != Phase.Live) return@launch
                        val st = querySystemStatusOnce(4000L)
                        if (st != null) {
                            if (!st.locked) return@launch
                            sawLockedReply = true
                        }
                    }

                    if (sawLockedReply && !closed && sid >= 0 && _phase.value == Phase.Live) {
                        // 1 次真实失败即锁存熔断器，防系统账户锁定
                        app.unlockVault.latchFailure(code, secretHash)
                        unlockLatched.value = true
                        unlockError.value = "latched"
                    } else if (!closed) {
                        unlockError.value = "status_timeout"
                    }
                } finally {
                    secretChars.fill('\u0000')
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "unlockWithSavedSecret failed: $e")
                unlockError.value = e.message ?: "failed"
            } finally {
                synchronized(unlockLock) { unlockInFlight = false }
                unlockBusy.value = false
            }
        }
    }

    /** 立即重试（等对方上线时用户点了"重试"） */
    fun retryNow() = signal()

    /** 画面不在屏幕上（应用切到后台）：降到很低的帧率，回来时恢复并要一个关键帧 */
    fun setBackground(bg: Boolean) {
        if (background == bg) return
        background = bg
        if (bg) mic.stop()
        applyBackground()
    }

    private fun applyBackground() {
        sendSettings()
        if (background) stopAudio() else if (audioOn.value) startAudio()
    }

    fun close() {
        if (closed) return
        mic.stop(reset = true)
        closed = true
        stopStatusPolling()
        signal()
        val (h, s) = handle to sid
        sender.release()
        if (h != 0L && s >= 0) {
            thread(name = "airhand-close") {
                Native.ctlCall(h, Commands.disconnect(s).toString())
            }
        }
        stopAudio()
        decoder.release()
        scope.cancel()
        if (_phase.value !is Phase.Failed) _phase.value = Phase.Closed
    }

    companion object {
        private const val TAG = "airhand"
        private const val FIRST_SERVER_WAIT_MS = 12_000L
        private const val RETRY_MS = 800L
        private const val OFFLINE_RECHECK_MS = 60_000L
        private const val BACKGROUND_FPS = 2

        /** 放大的手势停下来这么久才按新的大小要分辨率 */
        private const val ZOOM_SETTLE_MS = 400L

        /** 光标形状：头后面的 RGBA（非预乘）→ Bitmap */
        fun cursorBitmap(b: ByteArray, w: Int, h: Int): Bitmap? {
            var o = Media.payload(b)
            if (w == 0 || h == 0 || b.size < o + w * h * 4) return null
            val px = IntArray(w * h)
            for (i in px.indices) {
                px[i] = Color.argb(b[o + 3].toInt() and 0xff, b[o].toInt() and 0xff, b[o + 1].toInt() and 0xff, b[o + 2].toInt() and 0xff)
                o += 4
            }
            return Bitmap.createBitmap(px, w, h, Bitmap.Config.ARGB_8888)
        }
    }
}

private fun JSONArray?.strings(): List<String> = if (this == null) emptyList() else (0 until length()).map { optString(it) }

/** 将纯 ASCII 字符转为 W3C 硬件扫描码按抬序列（与桌面端 Rust `mcp::keys::char_to_key_events` 对齐） */
internal fun asciiCharToKeyEvents(ch: Char): List<JSONObject>? {
    val pair: Pair<String, Boolean> = when (ch) {
        in 'a'..'z' -> "Key${ch.uppercaseChar()}" to false
        in 'A'..'Z' -> "Key$ch" to true
        in '0'..'9' -> "Digit$ch" to false
        ' ' -> "Space" to false
        '-' -> "Minus" to false
        '_' -> "Minus" to true
        '=' -> "Equal" to false
        '+' -> "Equal" to true
        '[' -> "BracketLeft" to false
        '{' -> "BracketLeft" to true
        ']' -> "BracketRight" to false
        '}' -> "BracketRight" to true
        '\\' -> "Backslash" to false
        '|' -> "Backslash" to true
        ';' -> "Semicolon" to false
        ':' -> "Semicolon" to true
        '\'' -> "Quote" to false
        '"' -> "Quote" to true
        '`' -> "Backquote" to false
        '~' -> "Backquote" to true
        ',' -> "Comma" to false
        '<' -> "Comma" to true
        '.' -> "Period" to false
        '>' -> "Period" to true
        '/' -> "Slash" to false
        '?' -> "Slash" to true
        '!' -> "Digit1" to true
        '@' -> "Digit2" to true
        '#' -> "Digit3" to true
        '$' -> "Digit4" to true
        '%' -> "Digit5" to true
        '^' -> "Digit6" to true
        '&' -> "Digit7" to true
        '*' -> "Digit8" to true
        '(' -> "Digit9" to true
        ')' -> "Digit0" to true
        else -> return null
    }
    val (code, shifted) = pair
    return if (shifted) {
        listOf(
            Input.key("ShiftLeft", true),
            Input.key(code, true),
            Input.key(code, false),
            Input.key("ShiftLeft", false),
        )
    } else {
        listOf(Input.key(code, true), Input.key(code, false))
    }
}
