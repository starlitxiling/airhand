package app.airhand.android.ui.terminal

import android.annotation.SuppressLint
import android.graphics.Color as AndroidColor
import android.os.Bundle
import android.os.SystemClock
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.automirrored.outlined.HelpOutline
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material.icons.outlined.ContentPaste
import androidx.compose.material.icons.outlined.Keyboard
import androidx.compose.material.icons.outlined.KeyboardDoubleArrowDown
import androidx.compose.material.icons.outlined.KeyboardHide
import androidx.compose.material.icons.outlined.LinkOff
import androidx.compose.material.icons.outlined.CloudOff
import androidx.compose.material.icons.outlined.MoreVert
import androidx.compose.material.icons.outlined.PowerSettingsNew
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Remove
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material.icons.outlined.WarningAmber
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import app.airhand.android.AirhandApp
import app.airhand.android.R
import app.airhand.android.controller.RemoteSession
import app.airhand.android.controller.TerminalSession
import app.airhand.android.core.Code
import app.airhand.android.data.Settings
import app.airhand.android.ui.ConfirmDialog
import app.airhand.android.ui.Messages
import app.airhand.android.ui.session.KeyboardController.Sticky
import app.airhand.android.ui.theme.AirhandTheme
import app.airhand.android.ui.theme.Brand
import app.airhand.android.ui.theme.Mono
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlin.math.roundToInt

/**
 * 远程终端（全屏）：上面一条标题栏（连的是哪台、延迟、菜单），中间是终端（[TerminalWebView]），
 * 下面是快捷键栏（Esc、Tab、Ctrl、Alt、方向键……），弹出软键盘时终端缩到键盘上面（对方跟着改终端的大小）。
 *
 * 会话本身在 [TerminalSession] 里（属于整个应用），这个界面只是显示它：返回键回到首页、终端保持打开
 * （首页上点一下回来），菜单里"关闭终端"才结束它（里面的程序随之结束）。
 */
class TerminalActivity : ComponentActivity() {
    private val app get() = AirhandApp.instance
    private var session: TerminalSession? = null
    private var keys: TerminalKeys? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val s = app.terminal.value
        if (s == null) {
            finish()
            return
        }
        session = s
        val k = TerminalKeys(s)
        keys = k
        val input = TerminalInputView(this, k)
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(AndroidColor.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(AndroidColor.TRANSPARENT),
        )
        setContent {
            AirhandTheme(dark = true) {
                TerminalScreen(s, k, input, onLeave = ::finish)
            }
        }
        // 焦点放在接键盘的视图上（还不弹出软键盘）：外接键盘按键时界面上的按钮不会出现焦点框
        input.post { input.requestFocus() }
    }

    /**
     * 外接键盘（和别的应用模拟的按键）：连着的时候发给终端（特殊键按名字，别的按打出来的字），不管焦点在哪：
     * 回车、方向键不会去按界面上的按钮。返回、音量键这些留给本机。
     * 输入法要的键（打拼音）在这之前已经给了它，软键盘发来的按键走输入连接（[TerminalInputView]）。
     *
     * RestrictedApi：androidx 的 ComponentActivity 把它重写的这个方法标成了库内部的，其实是 Activity 的公开方法
     */
    @SuppressLint("RestrictedApi")
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val s = session
        val k = keys
        val st = s?.termState?.value
        if (s != null && k != null && s.phase.value == RemoteSession.Phase.Live &&
            st != TerminalSession.TermState.EXITED && st != TerminalSession.TermState.FAILED &&
            event.keyCode !in TerminalInputView.LOCAL_KEYS && k.hardKey(event)
        ) {
            return true
        }
        return super.dispatchKeyEvent(event)
    }
}

private val BG = Color(0xFF0B0D14)
private val BAR = Color(0xFF151925)
private val KEY = Color(0xFF2C3244)
private val KEY_DOWN = Color(0xFF474A53)

@OptIn(ExperimentalLayoutApi::class, ExperimentalMaterial3Api::class)
@Composable
private fun TerminalScreen(s: TerminalSession, keys: TerminalKeys, input: TerminalInputView, onLeave: () -> Unit) {
    val app = AirhandApp.instance
    val ctx = LocalContext.current
    val view = LocalView.current
    val phase by s.phase.collectAsState()
    val termState by s.termState.collectAsState()
    val name by s.hostName.collectAsState()
    val rtt by s.rttMs.collectAsState()
    val web by s.webView.collectAsState()
    val who = name.ifBlank { Code.format(s.code) }
    val live = phase == RemoteSession.Phase.Live

    var menu by remember { mutableStateOf(false) }
    var copying by remember { mutableStateOf<String?>(null) }
    var confirmClose by remember { mutableStateOf(false) }
    var help by remember { mutableStateOf(false) }
    var keyboard by remember { mutableStateOf(false) }

    LaunchedEffect(phase) { if (phase is RemoteSession.Phase.Closed) onLeave() }

    // 键盘：点一下终端、快捷键栏上的按钮打开；用系统的返回收起时同步状态
    val imeVisible = WindowInsets.isImeVisible
    var imeWasVisible by remember { mutableStateOf(false) }
    LaunchedEffect(keyboard, live) { if (keyboard && live) input.showKeyboard() else input.hideKeyboard() }
    // 程序退出了、开不了：收起键盘（不然挡着卡片上的按钮）
    LaunchedEffect(termState) {
        if (termState == TerminalSession.TermState.EXITED || termState == TerminalSession.TermState.FAILED) keyboard = false
    }
    LaunchedEffect(imeVisible) {
        if (imeWasVisible && !imeVisible) keyboard = false
        imeWasVisible = imeVisible
    }

    fun openCopy() = s.copyText { copying = it }
    fun paste() {
        val text = app.clipboard.read()
        if (text.isNullOrEmpty()) {
            Toast.makeText(ctx, R.string.problem_no_clipboard_text, Toast.LENGTH_SHORT).show()
        } else {
            s.paste(text)
        }
    }

    // 页面上的手势：点一下弹出键盘，长按复制文字，响铃时震一下（最多一秒一次）
    LaunchedEffect(s) {
        var lastBell = 0L
        s.gestures.collect { g ->
            when (g) {
                TerminalSession.Gesture.TAP -> {
                    val st = s.termState.value
                    if (s.phase.value == RemoteSession.Phase.Live && (st == TerminalSession.TermState.OPEN || st == TerminalSession.TermState.OPENING)) {
                        keyboard = true
                    }
                }
                TerminalSession.Gesture.LONG_PRESS -> {
                    view.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
                    openCopy()
                }
                TerminalSession.Gesture.BELL -> {
                    val now = SystemClock.uptimeMillis()
                    if (now - lastBell > 1000) {
                        lastBell = now
                        view.performHapticFeedback(HapticFeedbackConstants.CONTEXT_CLICK)
                    }
                }
            }
        }
    }

    // 返回键：回到首页，终端保持打开（软键盘开着时是系统先收起键盘）
    BackHandler { onLeave() }

    // 软键盘盖在终端上、终端不改大小（不然每开关一次键盘对方就重排一次，见 terminal.js）：快捷键栏挪到键盘上面，
    // 盖住终端底下这么高（键盘比导航栏高出的部分），页面把光标所在的行挪到它上面
    val density = LocalDensity.current
    val lift = (WindowInsets.ime.getBottom(density) - WindowInsets.navigationBars.getBottom(density)).coerceAtLeast(0)
    val liftDp = with(density) { lift.toDp() }
    LaunchedEffect(lift) { s.setInset(liftDp.value.roundToInt()) }

    Column(
        Modifier
            .fillMaxSize()
            .background(BG)
            .windowInsetsPadding(WindowInsets.systemBars.union(WindowInsets.displayCutout)),
    ) {
        TopBar(
            s = s,
            who = who,
            live = live,
            rtt = rtt,
            menu = menu,
            onMenu = { menu = it },
            onBack = onLeave,
            onCopy = {
                menu = false
                openCopy()
            },
            onPaste = {
                menu = false
                paste()
            },
            onBottom = {
                menu = false
                s.scrollToBottom()
            },
            onHelp = {
                menu = false
                help = true
            },
            onClose = {
                menu = false
                confirmClose = true
            },
        )
        Box(
            Modifier
                .weight(1f)
                .fillMaxWidth(),
        ) {
            // 页面换了（页面的进程没了，会话换了一个新的）时换上新的
            key(web) {
                AndroidView(
                    factory = { c -> web.also { it.attach(c) } },
                    modifier = Modifier.fillMaxSize(),
                    onRelease = { it.detach() },
                )
            }
            AndroidView(factory = { input }, modifier = Modifier.size(1.dp).align(Alignment.BottomStart))

            if (live && termState == TerminalSession.TermState.OPENING) {
                Surface(
                    shape = RoundedCornerShape(16.dp),
                    color = Color.Black.copy(alpha = 0.75f),
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .padding(top = 12.dp),
                ) {
                    Row(Modifier.padding(horizontal = 14.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp, color = Color.White)
                        Spacer(Modifier.width(10.dp))
                        Text(stringResource(R.string.terminal_opening), color = Color.White, style = MaterialTheme.typography.bodyMedium)
                    }
                }
            }

            if (live && (termState == TerminalSession.TermState.EXITED || termState == TerminalSession.TermState.FAILED)) {
                TermDone(s, termState, onClose = { app.endTerminal(s) })
            }

            ConnectionStatus(s, phase, who, onClose = { app.endTerminal(s) })

            // 组字中的文字（拼音等），显示在快捷键栏上方
            if (keys.composing.isNotEmpty()) {
                Surface(
                    shape = RoundedCornerShape(10.dp),
                    color = Color.Black.copy(alpha = 0.85f),
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .padding(bottom = liftDp + 8.dp),
                ) {
                    Text(keys.composing, color = Color.White, modifier = Modifier.padding(horizontal = 14.dp, vertical = 8.dp), fontSize = 18.sp)
                }
            }
        }
        KeyBar(
            keys = keys,
            keyboardOpen = keyboard,
            onPaste = ::paste,
            onKeyboard = { keyboard = !keyboard },
            modifier = Modifier.offset { IntOffset(0, -lift) },
        )
    }

    copying?.let { text ->
        CopySheet(text, onCopy = { t ->
            app.clipboard.write(t)
            Toast.makeText(ctx, R.string.copied, Toast.LENGTH_SHORT).show()
            copying = null
        }, onDismiss = { copying = null })
    }
    if (help) {
        AlertDialog(
            onDismissRequest = { help = false },
            title = { Text(stringResource(R.string.terminal)) },
            text = { Text(stringResource(R.string.terminal_help)) },
            confirmButton = { TextButton(onClick = { help = false }) { Text(stringResource(R.string.close)) } },
        )
    }
    if (confirmClose) {
        ConfirmDialog(
            title = stringResource(R.string.terminal_close_title),
            text = stringResource(R.string.terminal_close_text, who),
            confirm = stringResource(R.string.terminal_close),
            destructive = true,
            onDismiss = { confirmClose = false },
            onConfirm = {
                confirmClose = false
                app.endTerminal(s)
            },
        )
    }
}

@Composable
private fun TopBar(
    s: TerminalSession,
    who: String,
    live: Boolean,
    rtt: Float?,
    menu: Boolean,
    onMenu: (Boolean) -> Unit,
    onBack: () -> Unit,
    onCopy: () -> Unit,
    onPaste: () -> Unit,
    onBottom: () -> Unit,
    onHelp: () -> Unit,
    onClose: () -> Unit,
) {
    val font by s.fontSize.collectAsState()
    val phase by s.phase.collectAsState()
    val dot = when (phase) {
        RemoteSession.Phase.Live -> Brand.good
        is RemoteSession.Phase.Reconnecting, is RemoteSession.Phase.WaitingHost, RemoteSession.Phase.Connecting -> Brand.warn
        else -> Brand.bad
    }
    Row(
        Modifier
            .fillMaxWidth()
            .background(BAR)
            .height(48.dp)
            .padding(end = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        IconButton(onClick = onBack) {
            Icon(Icons.AutoMirrored.Outlined.ArrowBack, stringResource(R.string.terminal_minimize), tint = Color.White)
        }
        Box(
            Modifier
                .size(8.dp)
                .clip(CircleShape)
                .background(dot),
        )
        Spacer(Modifier.width(8.dp))
        Icon(Icons.Outlined.Terminal, null, tint = Color.White.copy(alpha = 0.7f), modifier = Modifier.size(18.dp))
        Spacer(Modifier.width(6.dp))
        Text(
            who,
            color = Color.White,
            style = MaterialTheme.typography.titleSmall,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f, fill = false),
        )
        if (live) {
            Spacer(Modifier.width(8.dp))
            val ms = rtt?.toInt()
            Text(
                if (ms != null) "$ms ms" else "— ms",
                color = when {
                    ms == null -> Color.White.copy(alpha = 0.5f)
                    ms < 60 -> Brand.good
                    ms < 150 -> Brand.warn
                    else -> Brand.bad
                },
                style = MaterialTheme.typography.bodySmall,
            )
        }
        Spacer(Modifier.weight(1f))
        Box {
            IconButton(onClick = { onMenu(true) }) {
                Icon(Icons.Outlined.MoreVert, stringResource(R.string.more), tint = Color.White)
            }
            DropdownMenu(expanded = menu, onDismissRequest = { onMenu(false) }) {
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.terminal_copy)) },
                    leadingIcon = { Icon(Icons.Outlined.ContentCopy, null) },
                    onClick = onCopy,
                )
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.terminal_paste)) },
                    leadingIcon = { Icon(Icons.Outlined.ContentPaste, null) },
                    onClick = onPaste,
                )
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.terminal_bottom)) },
                    leadingIcon = { Icon(Icons.Outlined.KeyboardDoubleArrowDown, null) },
                    onClick = onBottom,
                )
                // 字号：− 13 +
                Row(Modifier.padding(horizontal = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    IconButton(onClick = { s.setFont(font - 1) }, enabled = font > Settings.TERMINAL_FONT_MIN) {
                        Icon(Icons.Outlined.Remove, stringResource(R.string.terminal_font_smaller))
                    }
                    Text(
                        stringResource(R.string.terminal_font_size, font),
                        style = MaterialTheme.typography.bodyMedium,
                        textAlign = TextAlign.Center,
                        modifier = Modifier.widthIn(min = 72.dp),
                    )
                    IconButton(onClick = { s.setFont(font + 1) }, enabled = font < Settings.TERMINAL_FONT_MAX) {
                        Icon(Icons.Outlined.Add, stringResource(R.string.terminal_font_larger))
                    }
                }
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.menu_help)) },
                    leadingIcon = { Icon(Icons.AutoMirrored.Outlined.HelpOutline, null) },
                    onClick = onHelp,
                )
                HorizontalDivider()
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.terminal_close), color = MaterialTheme.colorScheme.error) },
                    leadingIcon = { Icon(Icons.Outlined.PowerSettingsNew, null, tint = MaterialTheme.colorScheme.error) },
                    onClick = onClose,
                )
            }
        }
    }
}

/** 终端里的程序退出了 / 开不了终端：重新打开一个，或者关掉 */
@Composable
private fun TermDone(s: TerminalSession, state: TerminalSession.TermState, onClose: () -> Unit) {
    val ctx = LocalContext.current
    val code by s.exitCode.collectAsState()
    val err by s.termError.collectAsState()
    Box(
        Modifier
            .fillMaxSize()
            .background(Color.Black.copy(alpha = 0.6f))
            // 盖住的时候点不到终端
            .pointerInput(Unit) { detectTapGestures { } },
        contentAlignment = Alignment.Center,
    ) {
        Surface(shape = RoundedCornerShape(20.dp), color = MaterialTheme.colorScheme.surfaceContainerHigh, modifier = Modifier.padding(24.dp)) {
            Column(Modifier.padding(24.dp).widthIn(max = 380.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                val failed = state == TerminalSession.TermState.FAILED
                Icon(
                    if (failed) Icons.Outlined.WarningAmber else Icons.Outlined.Terminal,
                    null,
                    tint = if (failed) Brand.warn else Color.White,
                    modifier = Modifier.size(36.dp),
                )
                Spacer(Modifier.height(12.dp))
                Text(
                    when {
                        failed -> stringResource(R.string.terminal_failed)
                        code != null -> stringResource(R.string.terminal_exited_code, code!!)
                        else -> stringResource(R.string.terminal_exited)
                    },
                    style = MaterialTheme.typography.titleMedium,
                    textAlign = TextAlign.Center,
                )
                val e = err
                if (failed && e != null) {
                    Spacer(Modifier.height(6.dp))
                    Text(
                        Messages.termError(ctx, e.error, e.detail),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        textAlign = TextAlign.Center,
                    )
                }
                Spacer(Modifier.height(20.dp))
                Button(onClick = { s.restart() }) {
                    Icon(Icons.Outlined.Refresh, null, Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text(stringResource(R.string.terminal_restart))
                }
                TextButton(onClick = onClose) { Text(stringResource(R.string.terminal_close)) }
            }
        }
    }
}

/** 会话不在正常连着时盖在终端上的说明：正在连接、断线重连、等对方上线、已结束（和远程画面的 SessionStatus 一样） */
@Composable
private fun ConnectionStatus(s: TerminalSession, phase: RemoteSession.Phase, who: String, onClose: () -> Unit) {
    val ctx = LocalContext.current

    data class St(val busy: Boolean, val title: String, val detail: String?, val ended: Boolean)

    val st: St? = when (phase) {
        RemoteSession.Phase.Connecting -> St(true, ctx.getString(R.string.session_connecting, who), null, false)
        RemoteSession.Phase.Live, RemoteSession.Phase.Closed -> null
        is RemoteSession.Phase.Reconnecting -> St(true, ctx.getString(R.string.session_reconnecting), Messages.problem(ctx, phase.reason), false)
        is RemoteSession.Phase.WaitingHost -> St(false, ctx.getString(R.string.session_waiting_host, who), ctx.getString(R.string.session_waiting_host_detail), false)
        is RemoteSession.Phase.Ended -> St(false, ctx.getString(R.string.session_ended), Messages.problem(ctx, phase.reason), true)
        is RemoteSession.Phase.Failed -> St(false, ctx.getString(R.string.session_ended), Messages.problem(ctx, phase.reason), true)
    }
    AnimatedVisibility(st != null, enter = fadeIn(), exit = fadeOut()) {
        val v = st ?: return@AnimatedVisibility
        Box(
            Modifier
                .fillMaxSize()
                .background(Color.Black.copy(alpha = 0.72f))
                // 盖住的时候点不到终端
                .pointerInput(Unit) { detectTapGestures { } },
            contentAlignment = Alignment.Center,
        ) {
            Column(
                Modifier
                    .widthIn(max = 420.dp)
                    .padding(32.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                when {
                    v.busy -> CircularProgressIndicator(Modifier.size(40.dp), color = Color.White)
                    v.ended -> Icon(Icons.Outlined.LinkOff, null, tint = Color.White, modifier = Modifier.size(48.dp))
                    else -> Icon(Icons.Outlined.CloudOff, null, tint = Color.White, modifier = Modifier.size(48.dp))
                }
                Spacer(Modifier.height(20.dp))
                Text(v.title, color = Color.White, style = MaterialTheme.typography.titleMedium, textAlign = TextAlign.Center)
                v.detail?.let {
                    Spacer(Modifier.height(8.dp))
                    Text(it, color = Color.White.copy(alpha = 0.75f), style = MaterialTheme.typography.bodyMedium, textAlign = TextAlign.Center)
                }
                Spacer(Modifier.height(24.dp))
                if (v.ended) {
                    Button(onClick = onClose, shape = RoundedCornerShape(24.dp)) { Text(stringResource(R.string.back)) }
                } else {
                    if (phase is RemoteSession.Phase.WaitingHost) {
                        OutlinedButton(onClick = { s.retryNow() }) { Text(stringResource(R.string.retry)) }
                        Spacer(Modifier.height(8.dp))
                    }
                    OutlinedButton(onClick = onClose) { Text(stringResource(R.string.terminal_close), color = Color.White) }
                }
            }
        }
    }
}

/** 快捷键栏：终端里常用、软键盘上没有的键；最右边是粘贴和键盘的开关 */
@Composable
private fun KeyBar(keys: TerminalKeys, keyboardOpen: Boolean, onPaste: () -> Unit, onKeyboard: () -> Unit, modifier: Modifier) {
    Row(
        modifier
            .fillMaxWidth()
            .height(44.dp)
            .background(BAR),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Row(
            Modifier
                .weight(1f)
                .horizontalScroll(rememberScrollState())
                .padding(horizontal = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Key("Esc") { keys.key("Escape") }
            Key("Tab") { keys.key("Tab") }
            // Shift + Tab：反向（claude code 用它切换模式）
            Key("⇧Tab") { keys.key("Tab", shift = true) }
            ModKey("Ctrl", keys.ctrl) { keys.toggleCtrl() }
            ModKey("Alt", keys.alt) { keys.toggleAlt() }
            Key("←", repeat = true) { keys.key("ArrowLeft") }
            Key("↑", repeat = true) { keys.key("ArrowUp") }
            Key("↓", repeat = true) { keys.key("ArrowDown") }
            Key("→", repeat = true) { keys.key("ArrowRight") }
            Key("↵") { keys.key("Enter") }
            Key("^C") { keys.text("c", ctrl = true) }
            Key("Home") { keys.key("Home") }
            Key("End") { keys.key("End") }
            Key("PgUp", repeat = true) { keys.key("PageUp") }
            Key("PgDn", repeat = true) { keys.key("PageDown") }
            for (c in listOf("~", "|", "/", "-", "`")) Key(c) { keys.text(c) }
            for (i in 1..12) Key("F$i") { keys.key("F$i") }
        }
        IconButton(onClick = onPaste, modifier = Modifier.size(44.dp)) {
            Icon(Icons.Outlined.ContentPaste, stringResource(R.string.terminal_paste), tint = Color.White)
        }
        IconButton(onClick = onKeyboard, modifier = Modifier.size(44.dp)) {
            Icon(
                if (keyboardOpen) Icons.Outlined.KeyboardHide else Icons.Outlined.Keyboard,
                stringResource(if (keyboardOpen) R.string.hide_keyboard else R.string.menu_keyboard),
                tint = Color.White,
            )
        }
    }
}

/**
 * 快捷键栏上的一个键：松手时按一下（在键上开始横着滑是滚动快捷键栏，不算按）；`repeat` 的按住不放一会儿之后连着按
 */
@Composable
private fun Key(label: String, repeat: Boolean = false, onClick: () -> Unit) {
    val click by rememberUpdatedState(onClick)
    val view = LocalView.current
    val scope = rememberCoroutineScope()
    var pressed by remember { mutableStateOf(false) }
    Box(
        Modifier
            .padding(horizontal = 2.dp, vertical = 4.dp)
            .widthIn(min = 44.dp)
            .height(36.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(if (pressed) KEY_DOWN else KEY)
            .semantics { role = Role.Button }
            .pointerInput(repeat) {
                detectTapGestures(onPress = {
                    pressed = true
                    var repeated = false
                    val job = if (repeat) {
                        scope.launch {
                            delay(REPEAT_DELAY_MS)
                            repeated = true
                            while (true) {
                                click()
                                delay(REPEAT_EVERY_MS)
                            }
                        }
                    } else {
                        null
                    }
                    val released = tryAwaitRelease()
                    job?.cancel()
                    pressed = false
                    if (released && !repeated) {
                        click()
                        view.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    }
                })
            }
            .padding(horizontal = 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, color = Color.White, fontSize = 14.sp)
    }
}

/** Ctrl / Alt：点一下对下一个键有效，再点锁定，再点取消（和远程画面的快捷键栏一样） */
@Composable
private fun ModKey(label: String, state: Sticky, onClick: () -> Unit) {
    Box(
        Modifier
            .padding(horizontal = 2.dp, vertical = 4.dp)
            .widthIn(min = 48.dp)
            .height(36.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(
                when (state) {
                    Sticky.LOCK -> Brand.accent
                    Sticky.ONCE -> Brand.accent.copy(alpha = 0.45f)
                    Sticky.OFF -> KEY
                },
            )
            .then(if (state == Sticky.LOCK) Modifier.border(2.dp, Color.White.copy(alpha = 0.7f), RoundedCornerShape(8.dp)) else Modifier)
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, color = Color.White, fontSize = 14.sp, fontWeight = if (state != Sticky.OFF) FontWeight.Bold else FontWeight.Normal)
    }
}

/** 复制文字：终端里最近的输出，选中一段复制，或者全部复制 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalFoundationApi::class)
@Composable
private fun CopySheet(text: String, onCopy: (String) -> Unit, onDismiss: () -> Unit) {
    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val maxHeight = (LocalConfiguration.current.screenHeightDp * 0.65f).dp
    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = sheet, containerColor = MaterialTheme.colorScheme.surfaceContainer) {
        Column(
            Modifier
                .fillMaxWidth()
                .padding(start = 16.dp, end = 16.dp, bottom = 24.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) {
                    Text(stringResource(R.string.terminal_copy), style = MaterialTheme.typography.titleMedium)
                    Text(
                        stringResource(R.string.terminal_copy_hint),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                if (text.isNotEmpty()) {
                    TextButton(onClick = { onCopy(text) }) { Text(stringResource(R.string.terminal_copy_all)) }
                }
            }
            Spacer(Modifier.height(12.dp))
            if (text.isEmpty()) {
                Text(stringResource(R.string.terminal_copy_empty), color = MaterialTheme.colorScheme.onSurfaceVariant)
            } else {
                // 一打开就在最后（最新的输出）
                val scroll = rememberScrollState()
                var atEnd by remember { mutableStateOf(false) }
                LaunchedEffect(scroll.maxValue) {
                    if (!atEnd && scroll.maxValue > 0) {
                        scroll.scrollTo(scroll.maxValue)
                        atEnd = true
                    }
                }
                Box(
                    Modifier
                        .fillMaxWidth()
                        .heightIn(max = maxHeight)
                        .clip(RoundedCornerShape(12.dp))
                        .background(BG)
                        .verticalScroll(scroll)
                        .padding(10.dp),
                ) {
                    SelectionContainer {
                        Text(text, color = Color(0xFFE3E6EF), fontFamily = Mono, fontSize = 12.sp, lineHeight = 16.sp)
                    }
                }
            }
        }
    }
}

private const val REPEAT_DELAY_MS = 400L
private const val REPEAT_EVERY_MS = 60L
