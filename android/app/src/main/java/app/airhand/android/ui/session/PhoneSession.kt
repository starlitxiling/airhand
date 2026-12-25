package app.airhand.android.ui.session

import android.Manifest
import android.content.pm.PackageManager
import android.view.HapticFeedbackConstants
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.ArrowDownward
import androidx.compose.material.icons.outlined.ArrowUpward
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.ContentPaste
import androidx.compose.material.icons.outlined.Crop
import androidx.compose.material.icons.outlined.Delete
import androidx.compose.material.icons.automirrored.outlined.HelpOutline
import androidx.compose.material.icons.outlined.HighQuality
import androidx.compose.material.icons.outlined.Sync
import androidx.compose.material.icons.outlined.Keyboard
import androidx.compose.material.icons.outlined.KeyboardCommandKey
import androidx.compose.material.icons.outlined.KeyboardHide
import androidx.compose.material.icons.outlined.Key
import androidx.compose.material.icons.outlined.LinkOff
import androidx.compose.material.icons.outlined.Mic
import androidx.compose.material.icons.outlined.Monitor
import androidx.compose.material.icons.outlined.Mouse
import androidx.compose.material.icons.outlined.Lock
import androidx.compose.material.icons.outlined.SportsEsports
import androidx.compose.material.icons.outlined.StayCurrentLandscape
import androidx.compose.material.icons.outlined.StayCurrentPortrait
import androidx.compose.material.icons.outlined.TouchApp
import androidx.compose.material.icons.outlined.VisibilityOff
import androidx.compose.material.icons.automirrored.outlined.VolumeOff
import androidx.compose.material.icons.automirrored.outlined.VolumeUp
import androidx.compose.material.icons.outlined.WarningAmber
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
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
import app.airhand.android.controller.VideoDecoder
import app.airhand.android.core.Code
import app.airhand.android.core.Codec
import app.airhand.android.core.GamepadSupport
import app.airhand.android.core.HostMuteState
import app.airhand.android.core.MicState
import app.airhand.android.core.OsKind
import app.airhand.android.core.Preset
import app.airhand.android.core.PrivacyState
import app.airhand.android.core.SystemAction
import app.airhand.android.data.SavedShortcut
import app.airhand.android.data.ShortcutDefaults
import app.airhand.android.data.TouchMode
import app.airhand.android.ui.ConfirmDialog
import app.airhand.android.ui.UnlockSecretDialog
import app.airhand.android.ui.Messages
import app.airhand.android.ui.OsAvatar
import app.airhand.android.ui.phone.presetDesc
import app.airhand.android.ui.phone.presetName
import app.airhand.android.ui.theme.Brand
import kotlinx.coroutines.delay
import kotlin.math.roundToInt

/** 手机上看到的操作方式：触控板 / 触屏（控制手机时"触屏"就是直通） */
private enum class UiMode { TRACKPAD, TOUCH }

/** 实际的手势方式："触屏"在对方是手机时是直通，对方能接收多点触摸时每个手指都传过去 */
private fun gestureMode(m: UiMode, os: OsKind, touch: Boolean) = when {
    m == UiMode.TRACKPAD -> Gestures.Mode.TRACKPAD
    touch -> Gestures.Mode.MULTITOUCH
    os == OsKind.ANDROID -> Gestures.Mode.PASSTHROUGH
    else -> Gestures.Mode.TOUCH
}

private fun initialMode(setting: TouchMode, os: OsKind) = when (setting) {
    TouchMode.TRACKPAD -> UiMode.TRACKPAD
    TouchMode.TOUCH -> UiMode.TOUCH
    TouchMode.AUTO -> if (os == OsKind.ANDROID) UiMode.TOUCH else UiMode.TRACKPAD
}

private enum class Page { MAIN, SHORTCUTS, DISPLAYS, QUALITY, CLIPBOARD, GAME, HELP }

/**
 * 手机上的远程画面。
 *
 * 画面占满屏幕，只有一个可以拖动的小圆钮（点开是菜单），尽量不挡画面。
 * 打开键盘时上面多一排特殊键（Esc、Tab、Ctrl、方向键……），画面缩到键盘上面，始终能看到全貌。
 * 控制手机时底部有返回 / 主页 / 最近任务三个键。第一次使用某种操作方式时先说明手势。
 * 控制电脑时可以在画面上叠一层游戏按键（菜单 → 游戏按键，见 [GameControls]），编辑方案时盖上 [GameEditOverlay]。
 * 横屏还是竖屏跟着对方画面走，菜单里可以换（[landscape] 是现在的方向，[onRotate] 换到另一个方向）。
 */
@OptIn(ExperimentalLayoutApi::class, ExperimentalMaterial3Api::class)
@Composable
fun PhoneSession(
    session: RemoteSession,
    view: RemoteView,
    kb: KeyboardController,
    keyboardOpen: MutableState<Boolean>,
    landscape: Boolean,
    onRotate: () -> Unit,
    onExit: () -> Unit,
) {
    val app = AirhandApp.instance
    val ctx = LocalContext.current
    val settings by app.settings.flow.collectAsState()
    val video by session.videoSize.collectAsState()
    val cursor by session.cursor.collectAsState()
    val hello by session.hello.collectAsState()
    val hostOs by session.hostOs.collectAsState()
    val name by session.hostName.collectAsState()
    val notices by session.notices.collectAsState()
    val audioError by session.audioError.collectAsState()
    val mic by session.mic.status.collectAsState()
    val decoderNotice by session.decoderNotice.collectAsState()
    val phase by session.phase.collectAsState()
    // 连上之后以对方报告的平台为准
    val os = hello?.platform?.takeIf { it != OsKind.UNKNOWN } ?: OsKind.of(hostOs)
    val touch = hello?.touch == true
    val actions = hello?.actions ?: emptyList()

    var mode by remember(os) { mutableStateOf(initialMode(settings.touchMode, os)) }
    var menu by remember { mutableStateOf(false) }
    // 键盘换成了快捷键面板（控制电脑时）；关了键盘再打开是系统键盘
    var shortcutsOpen by remember { mutableStateOf(false) }
    LaunchedEffect(keyboardOpen.value) { if (!keyboardOpen.value) shortcutsOpen = false }
    var page by remember { mutableStateOf(Page.MAIN) }
    var confirmExit by remember { mutableStateOf(false) }
    var unlockDialogOpen by remember { mutableStateOf(false) }
    var dismissed by remember { mutableStateOf(setOf<String>()) }
    LaunchedEffect(mic.failure) { dismissed = dismissed - "localMic" }
    val sysStatus by session.systemStatus.collectAsState()
    val hasUnlockSecret by session.hasUnlockSecret.collectAsState()
    val autoUnlock by session.autoUnlock.collectAsState()
    val unlockBusy by session.unlockBusy.collectAsState()
    val unlockLatched by session.unlockLatched.collectAsState()
    val unlockError by session.unlockError.collectAsState()
    val gm = gestureMode(mode, os, touch)
    val tipKey = gm.name.lowercase()
    val showTips = phase == RemoteSession.Phase.Live && video != null && tipKey !in settings.tipsSeen

    // 游戏按键：只在控制电脑时有（手机那边是触摸，没有键盘可按）
    val games by app.games.flow.collectAsState()
    val gameLayout = games.layoutFor(session.code)
    val gameOn = os != OsKind.ANDROID && games.isOn(session.code) && gameLayout != null
    var editor by remember { mutableStateOf<LayoutEditor?>(null) }
    LaunchedEffect(editor) { view.editor = editor }
    DisposableEffect(Unit) { onDispose { view.editor = null } }

    val displays by session.displays.collectAsState()
    val currentDisplay by session.currentDisplay.collectAsState()
    val mouseLock by session.mouseLock.collectAsState()
    LaunchedEffect(video) { video?.let { view.setVideoSize(it.first, it.second) } }
    LaunchedEffect(cursor) { view.setCursor(cursor) }
    LaunchedEffect(mouseLock) { view.mouseLock = mouseLock }
    LaunchedEffect(settings.localCursor) { view.localCursor = settings.localCursor }
    // 相对移动按对方屏幕的像素换算
    LaunchedEffect(displays, currentDisplay) {
        displays.firstOrNull { it.index == currentDisplay }?.let { view.setRemoteSize(it.width, it.height) }
    }
    LaunchedEffect(gm) {
        view.gestures.cancel()
        view.gestures.mode = gm
        view.showCursor = gm == Gestures.Mode.TRACKPAD || gm == Gestures.Mode.TOUCH
    }

    // 键盘：按钮 / 三指点击打开；用系统的返回收起时同步状态。
    // 控制电脑时特殊键那一排上有“快捷键”：把系统键盘换成快捷键面板，再点换回来
    val imeVisible = WindowInsets.isImeVisible
    var imeWasVisible by remember { mutableStateOf(false) }
    val hasShortcuts = ShortcutDefaults.supports(os)
    val shortcutPanel = hasShortcuts && keyboardOpen.value && shortcutsOpen
    LaunchedEffect(keyboardOpen.value, shortcutPanel) {
        if (keyboardOpen.value && !shortcutPanel) view.showKeyboard() else view.hideKeyboard()
    }
    LaunchedEffect(imeVisible) {
        // 换成快捷键面板时系统键盘是我们收起来的，不算关键盘
        if (imeWasVisible && !imeVisible && !shortcutPanel) keyboardOpen.value = false
        imeWasVisible = imeVisible
    }
    // 特殊键那一排：控制电脑时键盘一打开就有（换成快捷键面板、接着实体键盘没弹出系统键盘时也在），控制手机时跟着系统键盘
    val inputBar = if (hasShortcuts) keyboardOpen.value else imeVisible

    BackHandler(enabled = !menu && editor == null) { confirmExit = true }
    // 系统键盘没弹出来（快捷键面板、实体键盘）时返回键关掉键盘；弹出来时返回键是系统键盘自己收
    BackHandler(enabled = inputBar && !imeVisible && !menu && editor == null) { keyboardOpen.value = false }

    val imeBottom = WindowInsets.ime.asPaddingValues().calculateBottomPadding()
    val keyRow = if (landscape) 36.dp else 44.dp
    // 快捷键面板和刚才的系统键盘一样高，换的时候画面不跳；这个方向上还没弹出过系统键盘时用个差不多的高度
    var imeHeight by remember(landscape) { mutableStateOf(0.dp) }
    LaunchedEffect(imeBottom) { if (imeVisible && imeBottom > imeHeight) imeHeight = imeBottom }
    val panelHeight = if (imeHeight >= 120.dp) imeHeight else if (landscape) 180.dp else 260.dp
    val keysBar = when {
        shortcutPanel -> keyRow + panelHeight
        inputBar -> keyRow
        else -> 0.dp
    }
    // 特殊键下面是系统键盘；快捷键面板时它们在最下面
    val barBottom = if (shortcutPanel) 0.dp else imeBottom
    val navActions = listOf(SystemAction.BACK, SystemAction.HOME, SystemAction.RECENTS).filter { it in actions }
    val navBar = if (navActions.isNotEmpty() && settings.navKeys && !inputBar) 48.dp else 0.dp

    Box(Modifier.fillMaxSize().background(Color.Black)) {
        AndroidView(
            factory = { view },
            modifier = Modifier
                .fillMaxSize()
                .padding(bottom = barBottom + keysBar + navBar),
        )

        val covered = SessionStatus(session, big = false, onExit = onExit)

        // 游戏按键：连上了、没盖住、没开键盘（键盘会挡住）、没在编辑时才显示；收起、换方案都先松开按着的键
        val live = phase == RemoteSession.Phase.Live && video != null
        val showGame = gameOn && live && !covered && !inputBar && editor == null
        LaunchedEffect(showGame, gameLayout) { view.setGame(if (showGame) gameLayout else null) }
        // 画面上的手柄：只是收起时放回原位、不拔掉（游戏不会以为手柄断开了）；关掉游戏按键、换成没有手柄的方案时拔掉
        val padLayout = gameOn && gameLayout?.usesPad == true
        LaunchedEffect(padLayout) { if (!padLayout) view.screenPadGone() }

        // 被控端的提示（采集失败、不能操作……）和本机的问题
        val messages = notices.entries.filter { it.key !in dismissed }.map { it.key to Messages.notice(ctx, it.value, os) } +
            listOfNotNull(
                audioError?.let { "localAudio" to ctx.getString(R.string.audio_playback_failed, it) },
                mic.failure?.let { "localMic" to Messages.micHint(ctx, mic) },
                decoderNotice?.let { n ->
                    when (n) {
                        is RemoteSession.DecoderNotice.CodecFallback ->
                            "codecFallback:${n.from.wire}:${n.to.wire}" to ctx.getString(R.string.notice_codec_fallback, n.from.label, n.to.label)
                        RemoteSession.DecoderNotice.H264Undecodable ->
                            "h264Undecodable" to ctx.getString(R.string.notice_h264_undecodable)
                    }
                },
            ).filter { it.first !in dismissed }
        if (editor == null) {
            Column(
                Modifier
                    .align(Alignment.TopCenter)
                    .windowInsetsPadding(WindowInsets.safeDrawing)
                    .padding(top = 8.dp, start = 16.dp, end = 16.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                // 收起菜单后也能看到正在使用麦克风，点一下就能关闭。
                if (mic.enabled && !covered) {
                    IconButton(onClick = { session.mic.stop() }) {
                        Icon(
                            Icons.Outlined.Mic,
                            stringResource(R.string.mic_stop),
                            Modifier.size(32.dp).background(Color.Black.copy(alpha = 0.8f), RoundedCornerShape(50)).padding(5.dp),
                            tint = if (mic.live) Brand.good else Color.White,
                        )
                    }
                }
                val st = sysStatus
                if (live && !covered && !session.viewOnly && (os == OsKind.WINDOWS || os == OsKind.MAC) && st != null && st.locked && !st.uacPrompt) {
                    LockScreenUnlockPill(
                        sasRequired = st.sasRequired,
                        hasSecret = hasUnlockSecret,
                        busy = unlockBusy,
                        latched = unlockLatched,
                        error = unlockError,
                        onSendCad = { session.sendCtrlAltDel() },
                        onUnlock = { session.unlockWithSavedSecret() },
                        onManage = { unlockDialogOpen = true },
                    )
                }
                messages.forEach { (key, text) ->
                    NoticePill(text) { dismissed = dismissed + key }
                }
            }
        }

        // 组字中的文字（拼音等），显示在特殊键上方
        if (inputBar && kb.composing.isNotEmpty()) {
            Surface(
                shape = RoundedCornerShape(10.dp),
                color = Color.Black.copy(alpha = 0.8f),
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(bottom = barBottom + keysBar + 8.dp),
            ) {
                Text(kb.composing, color = Color.White, modifier = Modifier.padding(horizontal = 14.dp, vertical = 8.dp), fontSize = 18.sp)
            }
        }

        if (inputBar) {
            KeysBar(
                kb,
                os,
                compact = landscape,
                shortcuts = shortcutPanel,
                onShortcuts = if (hasShortcuts) ({ shortcutsOpen = !shortcutsOpen }) else null,
                onHide = { keyboardOpen.value = false },
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(bottom = barBottom)
                    .height(keysBar),
            )
        } else if (navBar > 0.dp) {
            AndroidNavBar(
                navActions,
                { session.system(it) },
                Modifier
                    .align(Alignment.BottomCenter)
                    .height(navBar),
            )
        }

        if (!covered && editor == null) {
            MenuHandle(
                bottomInset = barBottom + keysBar + navBar,
                onClick = {
                    page = Page.MAIN
                    menu = true
                },
            )
        }

        if (showTips && !covered) {
            GestureTips(gm, onDone = {
                app.updateSettings { it.copy(tipsSeen = it.tipsSeen + tipKey) }
            })
        } else if (showGame && GAME_TIPS !in settings.tipsSeen) {
            // 第一次打开游戏按键：说明怎么按、空白处怎么转视角、在哪里改
            GameTips(onDone = {
                app.updateSettings { it.copy(tipsSeen = it.tipsSeen + GAME_TIPS) }
            })
        }

        editor?.let { ed ->
            GameEditOverlay(
                ed,
                onCancel = { editor = null },
                onDone = {
                    app.games.save(ed.layout)
                    editor = null
                },
            )
        }
    }

    if (menu) {
        val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { menu = false },
            sheetState = sheet,
            containerColor = MaterialTheme.colorScheme.surfaceContainer,
        ) {
            BackHandler(enabled = page != Page.MAIN) { page = Page.MAIN }
            Column(
                Modifier
                    .verticalScroll(rememberScrollState())
                    .padding(bottom = 16.dp),
            ) {
                when (page) {
                    Page.MAIN -> MainMenu(
                        session, view, name, os, mode, landscape, gameOn,
                        onMode = { mode = it },
                        onRotate = {
                            menu = false
                            onRotate()
                        },
                        onKeyboard = {
                            menu = false
                            keyboardOpen.value = true
                        },
                        onPage = { page = it },
                        onManageUnlock = {
                            menu = false
                            unlockDialogOpen = true
                        },
                        onClose = { menu = false },
                        onDisconnect = {
                            menu = false
                            confirmExit = true
                        },
                    )
                    Page.SHORTCUTS -> SubPage(stringResource(R.string.menu_shortcuts), { page = Page.MAIN }) {
                        if (actions.isNotEmpty()) {
                            // 手机：系统操作（对方列出的）
                            SystemActions(actions) { a ->
                                session.system(a)
                                menu = false
                            }
                        } else {
                            Shortcuts(
                                os,
                                onSend = { codes ->
                                    kb.chord(codes)
                                    menu = false
                                },
                            )
                        }
                    }
                    Page.DISPLAYS -> SubPage(stringResource(R.string.menu_displays), { page = Page.MAIN }) {
                        Displays(session) { menu = false }
                    }
                    Page.QUALITY -> SubPage(stringResource(R.string.menu_quality), { page = Page.MAIN }) {
                        Quality(session)
                    }
                    Page.CLIPBOARD -> SubPage(stringResource(R.string.menu_clipboard), { page = Page.MAIN }) {
                        ClipboardActions(session) { menu = false }
                    }
                    Page.GAME -> SubPage(stringResource(R.string.menu_game), { page = Page.MAIN }) {
                        GamePage(
                            session.code,
                            onEdit = { l ->
                                menu = false
                                keyboardOpen.value = false
                                app.games.setDevice(session.code, on = true, layout = l.id)
                                editor = view.newEditor(l)
                            },
                            onClose = { menu = false },
                        )
                    }
                    Page.HELP -> SubPage(stringResource(R.string.menu_help), { page = Page.MAIN }) {
                        GestureHelp(gm)
                    }
                }
            }
        }
    }

    if (unlockDialogOpen) {
        UnlockSecretDialog(
            hostTitle = name.ifBlank { session.code },
            hasSecret = hasUnlockSecret,
            autoUnlock = autoUnlock,
            onToggleAutoUnlock = { session.setAutoUnlock(it) },
            onSave = { chars -> session.saveUnlockSecret(chars) },
            onDelete = { session.deleteUnlockSecret() },
            onDismiss = { unlockDialogOpen = false },
        )
    }

    if (confirmExit) {
        ConfirmDialog(
            title = stringResource(R.string.disconnect_title),
            text = stringResource(R.string.disconnect_text, name.ifBlank { Code.format(session.code) }),
            confirm = stringResource(R.string.disconnect),
            destructive = true,
            onDismiss = { confirmExit = false },
            onConfirm = {
                confirmExit = false
                onExit()
            },
        )
    }
}

/** 看过游戏按键的说明（Settings.tipsSeen） */
private const val GAME_TIPS = "game"

// ───────────────────────────── 浮动圆钮 ─────────────────────────────

/** 可以拖动的菜单圆钮，松手后贴到最近的左 / 右边缘 */
@Composable
private fun MenuHandle(bottomInset: androidx.compose.ui.unit.Dp, onClick: () -> Unit) {
    val density = LocalDensity.current
    var side by rememberSaveable { mutableFloatStateOf(1f) } // 0 左 1 右
    var fy by rememberSaveable { mutableFloatStateOf(0.35f) } // 纵向位置（比例）
    var drag by remember { mutableStateOf<Pair<Float, Float>?>(null) }
    val size = 48.dp
    BoxWithConstraints(
        Modifier
            .fillMaxSize()
            .windowInsetsPadding(WindowInsets.safeDrawing)
            .padding(bottom = bottomInset),
    ) {
        val wPx = with(density) { maxWidth.toPx() }
        val hPx = with(density) { maxHeight.toPx() }
        val sPx = with(density) { size.toPx() }
        val margin = with(density) { 8.dp.toPx() }
        val restX = if (side < 0.5f) margin else wPx - sPx - margin
        val restY = (fy * (hPx - sPx)).coerceIn(0f, (hPx - sPx).coerceAtLeast(0f))
        val (x, y) = drag ?: (restX to restY)
        Box(
            Modifier
                .offset { IntOffset(x.roundToInt(), y.roundToInt()) }
                .size(size)
                .alpha(if (drag != null) 1f else 0.72f)
                .clip(CircleShape)
                .background(Color.Black.copy(alpha = 0.55f))
                .border(1.dp, Color.White.copy(alpha = 0.25f), CircleShape)
                .pointerInput(wPx, hPx) {
                    detectDragGestures(
                        onDragStart = { drag = restX to restY },
                        onDragEnd = {
                            val (dx, dy) = drag ?: return@detectDragGestures
                            side = if (dx + sPx / 2 < wPx / 2) 0f else 1f
                            fy = if (hPx > sPx) (dy / (hPx - sPx)).coerceIn(0f, 1f) else 0f
                            drag = null
                        },
                        onDragCancel = { drag = null },
                    ) { change, amount ->
                        change.consume()
                        val (cx, cy) = drag ?: (restX to restY)
                        drag = (cx + amount.x).coerceIn(0f, wPx - sPx) to (cy + amount.y).coerceIn(0f, hPx - sPx)
                    }
                }
                .clickable(onClick = onClick),
            contentAlignment = Alignment.Center,
        ) {
            Box(Modifier.size(30.dp).clip(RoundedCornerShape(8.dp)).background(Brand.gradient), contentAlignment = Alignment.Center) {
                androidx.compose.foundation.Image(painterResource(R.drawable.ic_launcher_foreground), stringResource(R.string.menu), Modifier.size(44.dp))
            }
        }
    }
}

// ───────────────────────────── 菜单 ─────────────────────────────

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun MainMenu(
    session: RemoteSession,
    view: RemoteView,
    name: String,
    os: OsKind,
    mode: UiMode,
    landscape: Boolean,
    gameOn: Boolean,
    onMode: (UiMode) -> Unit,
    onRotate: () -> Unit,
    onKeyboard: () -> Unit,
    onPage: (Page) -> Unit,
    onManageUnlock: () -> Unit,
    onClose: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val stats by session.stats.collectAsState()
    val encoder by session.encoder.collectAsState()
    val displays by session.displays.collectAsState()
    val audioOn by session.audioOn.collectAsState()
    val avSyncOn by session.avSyncOn.collectAsState()
    val mouseLock by session.mouseLock.collectAsState()
    val privacyState by session.privacyState.collectAsState()
    val privacyDetail by session.privacyDetail.collectAsState()
    val autoPrivacy by session.autoPrivacy.collectAsState()
    val lockOnDisconnect by session.lockOnDisconnect.collectAsState()
    val hasUnlockSecret by session.hasUnlockSecret.collectAsState()
    val hostMuteState by session.hostMuteState.collectAsState()
    val hostMuteDetail by session.hostMuteDetail.collectAsState()
    val hostOs by session.hostOs.collectAsState()
    val safety by session.safety.collectAsState()

    Row(Modifier.padding(horizontal = 20.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        OsAvatar(hostOs, 40.dp)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Text(name.ifBlank { Code.format(session.code) }, style = MaterialTheme.typography.titleMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
            val parts = listOfNotNull(
                encoder?.codec?.label,
                stats?.let { "${it.fps.roundToInt()} fps" },
                stats?.rttMs?.let { stringResource(R.string.latency_ms, it.roundToInt()) },
                stats?.let { if (it.kbps >= 1000) "%.1f Mbps".format(it.kbps / 1000) else "${it.kbps.roundToInt()} kbps" },
                // 画面走的路：收到画面之后才知道
                stats?.takeIf { it.width > 0 }?.let { stringResource(if (it.direct) R.string.path_direct else R.string.path_relayed) },
            )
            Text(
                parts.joinToString(" · ").ifEmpty { Code.format(session.code) },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            // 安全码：对方显示的是同一个（电脑在托盘里，手机在"共享本机"页），不一样就是中间有人
            safety?.let {
                Text(
                    stringResource(R.string.session_safety, it),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        IconButton(onClick = onClose) { Icon(Icons.Outlined.Close, stringResource(R.string.close)) }
    }
    Spacer(Modifier.height(8.dp))

    // 操作方式：两个大按钮，一眼看出当前是哪种
    Row(Modifier.padding(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        ModeCard(Icons.Outlined.Mouse, stringResource(R.string.mode_trackpad), stringResource(R.string.mode_trackpad_short), mode == UiMode.TRACKPAD, Modifier.weight(1f)) {
            onMode(UiMode.TRACKPAD)
        }
        ModeCard(
            Icons.Outlined.TouchApp,
            stringResource(R.string.mode_touch),
            stringResource(if (os == OsKind.ANDROID) R.string.mode_touch_phone_short else R.string.mode_touch_short),
            mode == UiMode.TOUCH,
            Modifier.weight(1f),
        ) { onMode(UiMode.TOUCH) }
    }
    Spacer(Modifier.height(12.dp))

    FlowRow(
        Modifier.padding(horizontal = 8.dp),
        maxItemsInEachRow = 4,
    ) {
        val cell = Modifier.weight(1f)
        Action(Icons.Outlined.Keyboard, stringResource(R.string.menu_keyboard), cell, onClick = onKeyboard)
        Action(Icons.Outlined.KeyboardCommandKey, stringResource(R.string.menu_shortcuts), cell) { onPage(Page.SHORTCUTS) }
        Action(if (audioOn) Icons.AutoMirrored.Outlined.VolumeUp else Icons.AutoMirrored.Outlined.VolumeOff, stringResource(if (audioOn) R.string.menu_sound_on else R.string.menu_sound_off), cell, active = audioOn) {
            session.setAudio(!audioOn)
        }
        Action(Icons.Outlined.Sync, stringResource(if (avSyncOn) R.string.menu_av_sync_on else R.string.menu_av_sync_off), cell, active = avSyncOn, enabled = audioOn) {
            session.setAvSync(!avSyncOn)
        }
        Action(Icons.Outlined.HighQuality, stringResource(R.string.menu_quality), cell) { onPage(Page.QUALITY) }
        Action(Icons.Outlined.ContentPaste, stringResource(R.string.menu_clipboard), cell) { onPage(Page.CLIPBOARD) }
        if (displays.size > 1) {
            Action(Icons.Outlined.Monitor, stringResource(R.string.menu_displays), cell) { onPage(Page.DISPLAYS) }
        }
        // 锁定鼠标（控制电脑时）：鼠标一直只发移动了多少，游戏里转视角用；游戏按键：画面上的按钮和摇杆
        val lockable = os != OsKind.ANDROID
        if (lockable) {
            Action(Icons.Outlined.Lock, stringResource(if (mouseLock) R.string.menu_mouse_lock_on else R.string.menu_mouse_lock_off), cell, active = mouseLock) {
                session.mouseLock.value = !mouseLock
            }
            Action(Icons.Outlined.SportsEsports, stringResource(R.string.menu_game), cell, active = gameOn) { onPage(Page.GAME) }
        }
        Action(Icons.Outlined.Crop, stringResource(R.string.menu_fit), cell, enabled = view.zoomed) {
            view.fit()
            onClose()
        }
        // 横屏 / 竖屏：显示现在的方向，点一下换到另一个
        Action(
            if (landscape) Icons.Outlined.StayCurrentLandscape else Icons.Outlined.StayCurrentPortrait,
            stringResource(if (landscape) R.string.menu_landscape else R.string.menu_portrait),
            cell,
            onClick = onRotate,
        )
        Action(Icons.AutoMirrored.Outlined.HelpOutline, stringResource(R.string.menu_help), cell) { onPage(Page.HELP) }
        Action(Icons.Outlined.LinkOff, stringResource(R.string.disconnect), cell, danger = true, onClick = onDisconnect)
        // 补齐最后一行，保持格子宽度一致
        val items = 10 + (if (displays.size > 1) 1 else 0) + (if (lockable) 2 else 0)
        repeat((4 - items % 4) % 4) { Spacer(cell) }
    }

    val canPrivacy = privacyState != null && privacyState != PrivacyState.UNSUPPORTED
    val canHostMute = hostMuteState != null && hostMuteState != HostMuteState.UNSUPPORTED
    val mic by session.mic.status.collectAsState()
    val gamepadState by session.gamepadState.collectAsState()
    val gamepadDetail by session.gamepadDetail.collectAsState()
    val gamepadEnabled by session.gamepadEnabled.collectAsState()
    val localPads by session.localPads.collectAsState()
    val canGamepad = gamepadState != null
    val isDesktop = os != OsKind.ANDROID
    val ctx = LocalContext.current
    val hasMic = remember(ctx) { ctx.packageManager.hasSystemFeature(PackageManager.FEATURE_MICROPHONE) }
    val canMic = !session.viewOnly && mic.host != MicState.UNSUPPORTED && hasMic
    if (canMic || canHostMute || canPrivacy || isDesktop || canGamepad) {
        HorizontalDivider(Modifier.padding(horizontal = 20.dp, vertical = 8.dp))
        MicrophoneRow(session)
        gamepadState?.let { gs ->
            SessionSwitchRow(
                icon = Icons.Outlined.SportsEsports,
                title = stringResource(R.string.gamepad_toggle),
                subtitle = Messages.gamepadHint(ctx, gs, os, gamepadDetail),
                subtitleError = gs != GamepadSupport.READY,
                checked = gamepadEnabled,
                onCheckedChange = { session.setGamepadEnabled(it) },
            )
            Text(
                if (localPads.isEmpty()) {
                    stringResource(R.string.gamepad_none)
                } else {
                    localPads.joinToString("\n") {
                        ctx.getString(if (it.rumble) R.string.gamepad_item else R.string.gamepad_no_rumble, it.pad + 1, it.name)
                    }
                },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(start = 56.dp, end = 20.dp, bottom = 6.dp),
            )
        }
        if (canHostMute) {
            val hostMuteSubtitle = when (hostMuteState) {
                HostMuteState.ON -> stringResource(R.string.host_mute_status_on)
                HostMuteState.NEEDS_VIRTUAL_AUDIO -> stringResource(R.string.host_mute_needs_virtual)
                HostMuteState.FAILED -> hostMuteDetail?.takeIf { it.isNotBlank() }
                    ?.let { stringResource(R.string.host_mute_status_failed, it) }
                    ?: stringResource(R.string.host_mute_status_failed_generic)
                else -> stringResource(R.string.host_mute_status_off)
            }
            SessionSwitchRow(
                icon = Icons.AutoMirrored.Outlined.VolumeOff,
                title = stringResource(R.string.host_mute),
                subtitle = hostMuteSubtitle,
                subtitleError = hostMuteState == HostMuteState.FAILED || hostMuteState == HostMuteState.NEEDS_VIRTUAL_AUDIO,
                checked = hostMuteState == HostMuteState.ON,
                onCheckedChange = { session.setHostMute(it) },
            )
        }
        if (canPrivacy) {
            val privacySubtitle = when (privacyState) {
                PrivacyState.ON -> stringResource(R.string.privacy_status_on)
                PrivacyState.FAILED -> privacyDetail?.takeIf { it.isNotBlank() }
                    ?.let { stringResource(R.string.privacy_status_failed, it) }
                    ?: stringResource(R.string.privacy_status_failed_generic)
                else -> stringResource(R.string.privacy_status_off)
            }
            SessionSwitchRow(
                icon = Icons.Outlined.VisibilityOff,
                title = stringResource(R.string.privacy_screen),
                subtitle = privacySubtitle,
                subtitleError = privacyState == PrivacyState.FAILED,
                checked = privacyState == PrivacyState.ON,
                onCheckedChange = { session.setPrivacy(it) },
            )
            SessionSwitchRow(
                icon = null,
                title = stringResource(R.string.privacy_auto),
                subtitle = stringResource(R.string.privacy_auto_desc),
                checked = autoPrivacy,
                onCheckedChange = { session.setAutoPrivacy(it) },
            )
        }
        if (isDesktop) {
            SessionSwitchRow(
                icon = Icons.Outlined.Lock,
                title = stringResource(R.string.lock_on_disconnect),
                subtitle = stringResource(R.string.lock_on_disconnect_desc),
                checked = lockOnDisconnect,
                onCheckedChange = { session.setLockOnDisconnect(it) },
            )
            if (os == OsKind.WINDOWS || os == OsKind.MAC) {
                Row(
                    Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .clickable(onClick = onManageUnlock)
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Icon(Icons.Outlined.Key, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                    Spacer(Modifier.width(12.dp))
                    Column(Modifier.weight(1f)) {
                        Text(stringResource(R.string.unlock_menu_title), style = MaterialTheme.typography.bodyMedium)
                        Text(
                            stringResource(if (hasUnlockSecret) R.string.unlock_menu_saved else R.string.unlock_menu_unset),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun LockScreenUnlockPill(
    sasRequired: Boolean,
    hasSecret: Boolean,
    busy: Boolean,
    latched: Boolean,
    error: String?,
    onSendCad: () -> Unit,
    onUnlock: () -> Unit,
    onManage: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(24.dp),
        color = Color(0xE8121622),
        border = androidx.compose.foundation.BorderStroke(
            1.dp,
            if (latched || error != null) Color(0x99F5B84A) else Color(0x807C95FF),
        ),
    ) {
        Column(
            Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Icon(Icons.Outlined.Lock, null, Modifier.size(16.dp), tint = Color(0xFF9FB5FF))
                Text(
                    stringResource(if (sasRequired) R.string.unlock_sas_required else R.string.unlock_locked_banner),
                    color = Color.White,
                    style = MaterialTheme.typography.labelMedium,
                )
                when {
                    sasRequired -> TextButton(onClick = onSendCad) {
                        Text(stringResource(R.string.unlock_send_cad), color = Color(0xFF9FB5FF))
                    }
                    hasSecret -> {
                        TextButton(enabled = !busy && !latched, onClick = onUnlock) {
                            Text(
                                stringResource(if (busy) R.string.unlock_filling else R.string.unlock_fill_now),
                                color = if (latched) Color.Gray else Color(0xFF9FB5FF),
                            )
                        }
                        TextButton(onClick = onManage) {
                            Text(
                                stringResource(if (latched) R.string.unlock_update else R.string.unlock_manage),
                                color = Color.White.copy(alpha = 0.8f),
                            )
                        }
                    }
                    else -> TextButton(onClick = onManage) {
                        Text(stringResource(R.string.unlock_save_short), color = Color(0xFF9FB5FF))
                    }
                }
            }
            if (latched) {
                Text(
                    stringResource(R.string.unlock_latched_msg),
                    color = Color(0xFFF9CF7A),
                    style = MaterialTheme.typography.labelSmall,
                )
            } else if (error != null && error != "latched") {
                val errText = when (error) {
                    "status_timeout" -> stringResource(R.string.unlock_err_timeout)
                    "uac_prompt" -> stringResource(R.string.unlock_err_uac)
                    "sas_required" -> stringResource(R.string.unlock_sas_required)
                    "no_secret" -> stringResource(R.string.unlock_err_no_secret)
                    "failed" -> stringResource(R.string.unlock_err_failed)
                    else -> error
                }
                Text(
                    errText,
                    color = Color(0xFFF9CF7A),
                    style = MaterialTheme.typography.labelSmall,
                )
            }
        }
    }
}

@Composable
private fun MicrophoneRow(session: RemoteSession) {
    val ctx = LocalContext.current
    val mic by session.mic.status.collectAsState()
    val hasMic = remember(ctx) { ctx.packageManager.hasSystemFeature(PackageManager.FEATURE_MICROPHONE) }
    if (session.viewOnly || mic.host == MicState.UNSUPPORTED || !hasMic) return

    var pending by remember(session) { mutableStateOf<((Boolean) -> Unit)?>(null) }
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        pending?.invoke(granted)
        pending = null
    }
    SessionSwitchRow(
        icon = Icons.Outlined.Mic,
        title = stringResource(R.string.mic_toggle),
        subtitle = Messages.micHint(ctx, mic),
        checked = mic.enabled,
        subtitleError = mic.failure != null || (mic.host != MicState.READY && mic.host != MicState.PREPARING),
        enabled = mic.enabled || (mic.host == MicState.READY && pending == null),
    ) { on ->
        if (!on) {
            session.mic.stop()
        } else {
            pending = session.mic.requestPermission() ?: return@SessionSwitchRow
            permission.launch(Manifest.permission.RECORD_AUDIO)
        }
    }
}

@Composable
private fun SessionSwitchRow(
    icon: ImageVector?,
    title: String,
    subtitle: String,
    checked: Boolean,
    subtitleError: Boolean = false,
    enabled: Boolean = true,
    onCheckedChange: (Boolean) -> Unit,
) {
    val c = MaterialTheme.colorScheme
    Row(
        Modifier
            .fillMaxWidth()
            .clickable(enabled = enabled) { onCheckedChange(!checked) }
            .padding(horizontal = 20.dp, vertical = 10.dp)
            .alpha(if (enabled) 1f else 0.45f),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (icon != null) {
            Icon(icon, null, tint = if (checked) c.primary else c.onSurfaceVariant, modifier = Modifier.size(22.dp))
            Spacer(Modifier.width(14.dp))
        } else {
            Spacer(Modifier.width(36.dp))
        }
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            Text(
                subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = if (subtitleError) c.error else c.onSurfaceVariant,
            )
        }
        Spacer(Modifier.width(12.dp))
        Switch(checked = checked, enabled = enabled, onCheckedChange = onCheckedChange)
    }
}

@Composable
private fun ModeCard(icon: ImageVector, title: String, desc: String, selected: Boolean, modifier: Modifier, onClick: () -> Unit) {
    val c = MaterialTheme.colorScheme
    Surface(
        onClick = onClick,
        shape = RoundedCornerShape(16.dp),
        color = if (selected) c.primaryContainer else c.surfaceContainerHigh,
        border = if (selected) androidx.compose.foundation.BorderStroke(2.dp, c.primary) else null,
        modifier = modifier,
    ) {
        Column(Modifier.padding(14.dp)) {
            Icon(icon, null, tint = if (selected) c.primary else c.onSurfaceVariant)
            Spacer(Modifier.height(6.dp))
            Text(title, style = MaterialTheme.typography.titleSmall)
            Text(desc, style = MaterialTheme.typography.bodySmall, color = c.onSurfaceVariant)
        }
    }
}

@Composable
private fun Action(
    icon: ImageVector,
    label: String,
    modifier: Modifier,
    active: Boolean = false,
    enabled: Boolean = true,
    danger: Boolean = false,
    onClick: () -> Unit,
) {
    val c = MaterialTheme.colorScheme
    Column(
        modifier
            .padding(4.dp)
            .clip(RoundedCornerShape(16.dp))
            .clickable(enabled = enabled, onClick = onClick)
            .padding(vertical = 10.dp)
            .alpha(if (enabled) 1f else 0.38f),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Box(
            Modifier
                .size(48.dp)
                .clip(CircleShape)
                .background(
                    when {
                        danger -> c.errorContainer
                        active -> c.primaryContainer
                        else -> c.surfaceContainerHighest
                    },
                ),
            contentAlignment = Alignment.Center,
        ) {
            Icon(icon, null, tint = if (danger) c.error else if (active) c.primary else c.onSurface)
        }
        Spacer(Modifier.height(6.dp))
        Text(label, style = MaterialTheme.typography.labelMedium, textAlign = TextAlign.Center, maxLines = 2)
    }
}

@Composable
private fun SubPage(title: String, onBack: () -> Unit, content: @Composable () -> Unit) {
    Row(Modifier.padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
        IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, stringResource(R.string.back)) }
        Text(title, style = MaterialTheme.typography.titleMedium)
    }
    Spacer(Modifier.height(4.dp))
    content()
}

/**
 * 快捷键（控制电脑时）：菜单里是一列，键盘的快捷键面板（[panel]）里是一格格的按钮，点了就发。
 * 两处都能添加、编辑（点名字改名字和按键、上下移、删自己加的）；按被控端的系统分开存，两处看的是同一份（[ShortcutStore]）
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Shortcuts(os: OsKind, onSend: (List<String>) -> Unit, panel: Boolean = false) {
    if (!ShortcutDefaults.supports(os)) return
    val store = AirhandApp.instance.shortcuts
    val saved by store.flow.collectAsState()
    val items = store.list(os, saved)
    val context = LocalContext.current
    val labels = remember(os) { ShortcutDefaults.forOs(os).associate { it.id to it.label } }
    fun defaultName(item: SavedShortcut): String? = labels[item.id]?.let { context.getString(it) }
    fun name(item: SavedShortcut): String = item.title ?: defaultName(item) ?: item.id
    var editing by remember(os) { mutableStateOf(false) }
    var selected by remember(os) { mutableStateOf<SavedShortcut?>(null) }
    fun move(index: Int, by: Int) = store.save(os, items.toMutableList().apply { add(index + by, removeAt(index)) })

    Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
        TextButton(onClick = { selected = SavedShortcut.custom() }) { Text(stringResource(R.string.shortcut_add)) }
        Spacer(Modifier.weight(1f))
        TextButton(onClick = { editing = !editing }) {
            Text(stringResource(if (editing) R.string.shortcut_done else R.string.shortcut_edit))
        }
    }
    if (panel && !editing) {
        FlowRow(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            items.forEach { item -> Key(name(item), compact = true, feedback = true) { onSend(item.codes) } }
        }
    } else items.forEachIndexed { index, item ->
        Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(
                name(item),
                style = MaterialTheme.typography.bodyLarge,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier
                    .weight(1f)
                    .clickable { if (editing) selected = item else onSend(item.codes) }
                    .padding(horizontal = 8.dp, vertical = 12.dp),
            )
            if (editing) {
                IconButton(onClick = { move(index, -1) }, enabled = index > 0) {
                    Icon(Icons.Outlined.ArrowUpward, stringResource(R.string.shortcut_move_up))
                }
                IconButton(onClick = { move(index, 1) }, enabled = index < items.lastIndex) {
                    Icon(Icons.Outlined.ArrowDownward, stringResource(R.string.shortcut_move_down))
                }
                if (item.custom) {
                    IconButton(onClick = { store.save(os, items.filterNot { it.id == item.id }) }) {
                        Icon(Icons.Outlined.Delete, stringResource(R.string.delete))
                    }
                } else {
                    Spacer(Modifier.size(48.dp))
                }
            }
        }
    }
    selected?.let { item ->
        ShortcutDialog(
            os,
            item,
            isNew = items.none { it.id == item.id },
            defaultName = defaultName(item),
            onDismiss = { selected = null },
            onSave = { changed ->
                store.save(os, if (items.any { it.id == changed.id }) items.map { if (it.id == changed.id) changed else it } else items + changed)
                selected = null
            },
        )
    }
}

/** 添加 / 编辑一个快捷键：名字和按键（选键时名字还空着就先填上按键）。名字和内置的一样时不存，换了语言跟着变 */
@Composable
private fun ShortcutDialog(
    os: OsKind,
    item: SavedShortcut,
    isNew: Boolean,
    defaultName: String?,
    onDismiss: () -> Unit,
    onSave: (SavedShortcut) -> Unit,
) {
    val context = LocalContext.current
    val text: (Int) -> String = { context.getString(it) }
    fun keysName(codes: List<String>) = codes.joinToString("+") { keyLabel(it, os == OsKind.MAC, text) }
    var title by remember { mutableStateOf(item.title ?: defaultName.orEmpty()) }
    var codes by remember { mutableStateOf(item.codes) }
    var picking by remember { mutableStateOf(false) }
    if (picking) {
        KeyPicker(
            initial = codes,
            onStick = null,
            onPick = {
                codes = SavedShortcut.ordered(it)
                if (title.isBlank()) title = keysName(codes)
                picking = false
            },
            onDismiss = { picking = false },
            keyboardOnly = true,
            macKeys = os == OsKind.MAC,
            maxKeys = SavedShortcut.MAX_KEYS,
        )
        return
    }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(if (isNew) R.string.shortcut_add else R.string.shortcut_edit)) },
        text = {
            Column {
                OutlinedTextField(
                    value = title,
                    onValueChange = { title = it },
                    label = { Text(stringResource(R.string.shortcut_name)) },
                    singleLine = true,
                )
                TextButton(onClick = { picking = true }) {
                    Text(if (codes.isEmpty()) stringResource(R.string.shortcut_pick) else keysName(codes))
                }
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    val name = title.trim()
                    onSave(item.copy(title = name.takeUnless { it == defaultName }, codes = codes))
                },
                enabled = title.isNotBlank() && codes.isNotEmpty(),
            ) { Text(stringResource(R.string.save)) }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cancel)) } },
    )
}

/** 系统操作的名字 */
@Composable
fun actionLabel(a: SystemAction): String = stringResource(
    when (a) {
        SystemAction.BACK -> R.string.action_back
        SystemAction.HOME -> R.string.action_home
        SystemAction.RECENTS -> R.string.action_recents
        SystemAction.NOTIFICATIONS -> R.string.action_notifications
        SystemAction.QUICK_SETTINGS -> R.string.action_quick_settings
        SystemAction.SCREENSHOT -> R.string.action_screenshot
        SystemAction.LOCK_SCREEN -> R.string.action_lock_screen
        SystemAction.POWER_MENU -> R.string.action_power_menu
        SystemAction.VOLUME_UP -> R.string.action_volume_up
        SystemAction.VOLUME_DOWN -> R.string.action_volume_down
    },
)

@Composable
private fun SystemActions(actions: List<SystemAction>, onSend: (SystemAction) -> Unit) {
    actions.forEach { a ->
        Text(
            actionLabel(a),
            style = MaterialTheme.typography.bodyLarge,
            modifier = Modifier
                .fillMaxWidth()
                .clickable { onSend(a) }
                .padding(horizontal = 24.dp, vertical = 14.dp),
        )
    }
}

@Composable
private fun Displays(session: RemoteSession, onDone: () -> Unit) {
    val displays by session.displays.collectAsState()
    val current by session.currentDisplay.collectAsState()
    displays.forEach { d ->
        Row(
            Modifier
                .fillMaxWidth()
                .clickable {
                    session.selectDisplay(d.index)
                    onDone()
                }
                .padding(horizontal = 16.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            RadioButton(selected = d.index == current, onClick = null)
            Spacer(Modifier.width(12.dp))
            Column {
                Text(
                    stringResource(R.string.display_n, d.index + 1) + if (d.primary) " · " + stringResource(R.string.display_primary) else "",
                    style = MaterialTheme.typography.bodyLarge,
                )
                Text("${d.width} × ${d.height}", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Quality(session: RemoteSession) {
    val q by session.quality.collectAsState()
    val hello by session.hello.collectAsState()
    val encoder by session.encoder.collectAsState()
    val current = Preset.match(q)
    Preset.entries.forEach { p ->
        Row(
            Modifier
                .fillMaxWidth()
                .clickable { session.setQuality(p.quality(q.codec)) }
                .padding(horizontal = 16.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            RadioButton(selected = p == current, onClick = null)
            Spacer(Modifier.width(12.dp))
            Column {
                Text(presetName(p), style = MaterialTheme.typography.bodyLarge)
                Text(presetDesc(p), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
    HorizontalDivider(Modifier.padding(vertical = 8.dp, horizontal = 16.dp))
    Text(stringResource(R.string.codec), style = MaterialTheme.typography.titleSmall, modifier = Modifier.padding(horizontal = 24.dp, vertical = 4.dp))
    val hostCodecs = hello?.codecs ?: listOf(Codec.H264)
    FlowRow(Modifier.padding(horizontal = 20.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Codec.PRIORITY.reversed().forEach { c ->
            val ok = c in hostCodecs && c in VideoDecoder.decodable
            FilterChip(
                selected = q.codec == c,
                onClick = { session.selectCodec(c) },
                enabled = ok,
                label = { Text(c.label) },
            )
        }
    }
    encoder?.let { e ->
        Text(
            stringResource(R.string.encoder_info, e.codec.label, e.width, e.height, e.name, stringResource(if (e.hardware) R.string.hardware else R.string.software)),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(horizontal = 24.dp, vertical = 8.dp),
        )
    }
}

@Composable
private fun ClipboardActions(session: RemoteSession, onDone: () -> Unit) {
    val app = AirhandApp.instance
    val ctx = LocalContext.current
    fun withText(f: (String) -> Unit) {
        val t = app.clipboard.read()
        if (t.isNullOrEmpty()) {
            android.widget.Toast.makeText(ctx, R.string.problem_no_clipboard_text, android.widget.Toast.LENGTH_SHORT).show()
        } else {
            f(t)
            onDone()
        }
    }
    MenuRow(stringResource(R.string.clipboard_send), stringResource(R.string.clipboard_send_desc)) {
        withText {
            session.sendClipboard(it)
            android.widget.Toast.makeText(ctx, R.string.clipboard_sent, android.widget.Toast.LENGTH_SHORT).show()
        }
    }
    MenuRow(stringResource(R.string.clipboard_type), stringResource(R.string.clipboard_type_desc)) {
        withText { session.typeText(it) }
    }
}

@Composable
private fun MenuRow(title: String, desc: String, onClick: () -> Unit) {
    Column(
        Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 24.dp, vertical = 12.dp),
    ) {
        Text(title, style = MaterialTheme.typography.bodyLarge)
        Text(desc, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

// ───────────────────────────── 手势说明 ─────────────────────────────

private fun gestureList(mode: Gestures.Mode): List<Pair<Int, Int>> = when (mode) {
    Gestures.Mode.TRACKPAD -> listOf(
        R.string.g_slide to R.string.g_move_pointer,
        R.string.g_tap to R.string.g_left_click,
        R.string.g_long_press to R.string.g_right_click,
        R.string.g_tap_then_drag to R.string.g_drag,
        R.string.g_two_tap to R.string.g_right_click,
        R.string.g_two_slide to R.string.g_scroll,
        R.string.g_pinch to R.string.g_zoom,
        R.string.g_three_tap to R.string.g_keyboard,
    )
    Gestures.Mode.TOUCH -> listOf(
        R.string.g_tap to R.string.g_click_there,
        R.string.g_long_press to R.string.g_right_click_there,
        R.string.g_slide to R.string.g_drag,
        R.string.g_two_slide to R.string.g_scroll,
        R.string.g_pinch to R.string.g_zoom_pan,
        R.string.g_two_tap to R.string.g_right_click,
        R.string.g_three_tap to R.string.g_keyboard,
    )
    Gestures.Mode.PASSTHROUGH -> listOf(
        R.string.g_touch to R.string.g_same_as_phone,
        R.string.g_pinch to R.string.g_zoom_pan_local,
        R.string.g_nav_keys to R.string.g_nav_keys_desc,
        R.string.g_three_tap to R.string.g_keyboard,
    )
    Gestures.Mode.MULTITOUCH -> listOf(
        R.string.g_touch to R.string.g_same_as_phone,
        R.string.g_fingers to R.string.g_fingers_desc,
        R.string.g_nav_keys to R.string.g_nav_keys_desc,
        R.string.g_menu_keyboard to R.string.g_keyboard,
    )
}

@Composable
private fun GestureHelp(mode: Gestures.Mode) {
    gestureList(mode).forEach { (g, a) ->
        Row(Modifier.padding(horizontal = 24.dp, vertical = 8.dp)) {
            Text(stringResource(g), style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.SemiBold, modifier = Modifier.width(130.dp))
            Text(stringResource(a), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

/** 第一次用某种操作方式时的手势说明 */
@Composable
private fun GestureTips(mode: Gestures.Mode, onDone: () -> Unit) {
    Box(
        Modifier
            .fillMaxSize()
            .background(Color.Black.copy(alpha = 0.6f))
            .clickable(onClick = onDone),
        contentAlignment = Alignment.Center,
    ) {
        Surface(shape = RoundedCornerShape(24.dp), color = MaterialTheme.colorScheme.surfaceContainerHigh, modifier = Modifier.widthIn(max = 420.dp).padding(24.dp)) {
            Column(Modifier.padding(vertical = 20.dp)) {
                Text(
                    stringResource(
                        when (mode) {
                            Gestures.Mode.TRACKPAD -> R.string.tips_trackpad
                            Gestures.Mode.TOUCH -> R.string.tips_touch
                            Gestures.Mode.PASSTHROUGH, Gestures.Mode.MULTITOUCH -> R.string.tips_passthrough
                        },
                    ),
                    style = MaterialTheme.typography.titleMedium,
                    modifier = Modifier.padding(horizontal = 24.dp),
                )
                Spacer(Modifier.height(8.dp))
                GestureHelp(mode)
                Text(
                    stringResource(R.string.tips_menu),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = 24.dp, vertical = 8.dp),
                )
                Button(onClick = onDone, modifier = Modifier.align(Alignment.End).padding(horizontal = 20.dp)) {
                    Text(stringResource(R.string.got_it))
                }
            }
        }
    }
}

// ───────────────────────────── 键盘上方的特殊键 / 手机导航键 ─────────────────────────────

/**
 * 键盘上方的特殊键。控制电脑时右边多一个“快捷键”（[onShortcuts]）：点了把系统键盘换成快捷键面板
 * （[shortcuts]，在特殊键下面），这时它变成“键盘”，再点换回来
 */
@Composable
private fun KeysBar(
    kb: KeyboardController,
    os: OsKind,
    compact: Boolean = false,
    shortcuts: Boolean = false,
    onShortcuts: (() -> Unit)? = null,
    onHide: () -> Unit,
    modifier: Modifier,
) {
    val meta = if (os == OsKind.MAC) "⌘" else if (os == OsKind.ANDROID) "◯" else "Win"
    Column(modifier.fillMaxWidth().background(Color(0xFF1B1F2B))) {
        Row(Modifier.height(if (compact) 36.dp else 44.dp), verticalAlignment = Alignment.CenterVertically) {
            Row(
                Modifier
                    .weight(1f)
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Key("Esc", compact) { kb.press("Escape") }
                Key("Tab", compact) { kb.press("Tab") }
                ModKey("Ctrl", kb, KeyboardController.Mod.CTRL, compact)
                ModKey(if (os == OsKind.MAC) "⌥" else "Alt", kb, KeyboardController.Mod.ALT, compact)
                ModKey("⇧", kb, KeyboardController.Mod.SHIFT, compact)
                ModKey(meta, kb, KeyboardController.Mod.META, compact)
                Key("←", compact) { kb.press("ArrowLeft") }
                Key("↑", compact) { kb.press("ArrowUp") }
                Key("↓", compact) { kb.press("ArrowDown") }
                Key("→", compact) { kb.press("ArrowRight") }
                Key("Del", compact) { kb.press("Delete") }
                Key("Home", compact) { kb.press("Home") }
                Key("End", compact) { kb.press("End") }
                Key("PgUp", compact) { kb.press("PageUp") }
                Key("PgDn", compact) { kb.press("PageDown") }
                for (i in 1..12) Key("F$i", compact) { kb.press("F$i") }
            }
            if (onShortcuts != null) {
                Key(stringResource(if (shortcuts) R.string.menu_keyboard else R.string.menu_shortcuts), compact, onClick = onShortcuts)
            }
            IconButton(onClick = onHide, modifier = Modifier.size(if (compact) 36.dp else 44.dp)) {
                Icon(Icons.Outlined.KeyboardHide, stringResource(R.string.hide_keyboard), tint = Color.White)
            }
        }
        if (shortcuts) {
            // 没套 Surface：面板里没写颜色的字和图标用白色（不然是黑色）
            CompositionLocalProvider(LocalContentColor provides Color.White) {
                Column(
                    Modifier
                        .fillMaxWidth()
                        .weight(1f)
                        .verticalScroll(rememberScrollState())
                        .padding(bottom = 8.dp),
                ) {
                    Shortcuts(os, kb::chord, panel = true)
                }
            }
        }
    }
}

@Composable
private fun Key(label: String, compact: Boolean = false, feedback: Boolean = false, onClick: () -> Unit) {
    val interaction = remember { MutableInteractionSource() }
    val pressed by interaction.collectIsPressedAsState()
    var flashSerial by remember { mutableIntStateOf(0) }
    val view = LocalView.current
    LaunchedEffect(flashSerial) {
        if (flashSerial > 0) {
            delay(220)
            flashSerial = 0
        }
    }
    val click = if (feedback) Modifier.clickable(interactionSource = interaction, indication = null) {
        onClick()
        view.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
        flashSerial++
    } else Modifier.clickable(onClick = onClick)
    Box(
        Modifier
            .padding(horizontal = 2.dp, vertical = if (compact) 3.dp else 4.dp)
            .widthIn(min = if (compact) 40.dp else 44.dp)
            .height(if (compact) 30.dp else 36.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(if (feedback && (pressed || flashSerial > 0)) Color(0xFF474A53) else Color(0xFF2C3244))
            .then(click)
            .padding(horizontal = if (compact) 8.dp else 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, color = Color.White, fontSize = if (compact) 13.sp else 14.sp)
    }
}

@Composable
private fun ModKey(label: String, kb: KeyboardController, m: KeyboardController.Mod, compact: Boolean = false) {
    val st = kb.state(m)
    Box(
        Modifier
            .padding(horizontal = 2.dp, vertical = if (compact) 3.dp else 4.dp)
            .widthIn(min = if (compact) 44.dp else 48.dp)
            .height(if (compact) 30.dp else 36.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(
                when (st) {
                    KeyboardController.Sticky.LOCK -> Brand.accent
                    KeyboardController.Sticky.ONCE -> Brand.accent.copy(alpha = 0.45f)
                    KeyboardController.Sticky.OFF -> Color(0xFF2C3244)
                },
            )
            .then(if (st == KeyboardController.Sticky.LOCK) Modifier.border(2.dp, Color.White.copy(alpha = 0.7f), RoundedCornerShape(8.dp)) else Modifier)
            .clickable { kb.toggle(m) }
            .padding(horizontal = if (compact) 8.dp else 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, color = Color.White, fontSize = if (compact) 13.sp else 14.sp, fontWeight = if (st != KeyboardController.Sticky.OFF) FontWeight.Bold else FontWeight.Normal)
    }
}

/** 控制手机时的返回 / 主页 / 最近任务（对方能执行哪些就显示哪些） */
@Composable
private fun AndroidNavBar(actions: List<SystemAction>, onAction: (SystemAction) -> Unit, modifier: Modifier) {
    Row(
        modifier
            .fillMaxWidth()
            .background(Color.Black)
            .windowInsetsPadding(WindowInsets.navigationBars),
        horizontalArrangement = Arrangement.SpaceEvenly,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        for (a in actions) {
            val symbol = when (a) {
                SystemAction.BACK -> "◁"
                SystemAction.HOME -> "○"
                else -> "▢"
            }
            NavKey(symbol, actionLabel(a)) { onAction(a) }
        }
    }
}

@Composable
private fun NavKey(symbol: String, desc: String, onClick: () -> Unit) {
    Box(
        Modifier
            .size(width = 72.dp, height = 44.dp)
            .clip(RoundedCornerShape(22.dp))
            .clickable(onClickLabel = desc, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Text(symbol, color = Color.White, fontSize = 22.sp)
    }
}

@Composable
private fun NoticePill(text: String, onDismiss: () -> Unit) {
    AnimatedVisibility(true, enter = fadeIn(), exit = fadeOut()) {
        Surface(shape = RoundedCornerShape(14.dp), color = Color(0xE6261E10)) {
            Row(Modifier.padding(start = 12.dp, top = 6.dp, bottom = 6.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Outlined.WarningAmber, null, tint = Brand.warn, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(8.dp))
                Text(text, color = Color.White, style = MaterialTheme.typography.bodySmall, modifier = Modifier.weight(1f, fill = false))
                IconButton(onClick = onDismiss, modifier = Modifier.size(32.dp)) {
                    Icon(Icons.Outlined.Close, stringResource(R.string.close), tint = Color.White, modifier = Modifier.size(16.dp))
                }
            }
        }
    }
}
