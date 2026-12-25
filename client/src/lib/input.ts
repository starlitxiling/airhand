// 输入：把本机的鼠标、键盘变成发给被控端的输入事件，合并后成批发送。
// 断开 / 换了会话之后，还没发出去的输入全部丢掉：延迟的定时器绝不能把旧输入发给新的会话。
//
// 鼠标有两种发法（见 airhand_proto::session 的"鼠标"）：
// * 绝对坐标：本机指针在画面的哪里，被控端的光标就在哪里；
// * 相对移动：发移动了多少（mouseDelta）。这时锁定本机指针（Pointer Lock）：指针不会碰到屏幕边就停下，
//   移动量也是鼠标的原始计数（unadjustedMovement）。
//
// 三种鼠标模式（MouseMode，用户在工具栏的鼠标菜单里选，按设备记住）：
// * 自动（默认）：平时发绝对坐标；被控端的光标隐藏了（游戏里按住右键转视角、第一人称游戏）时自动锁定、
//   改发相对移动，光标重新出现时解除。锁定不了（浏览器不支持、被拒绝）也照样发相对移动；
// * 桌面：一直发绝对坐标，从不锁定（看视频、画图这些会隐藏光标、却不该锁定的软件）。对方隐藏光标时本机显示普通的指针；
// * 游戏：一直锁定、发相对移动，被控端把光标画进画面里（QualitySettings.drawCursor，session.ts 加上），
//   本机指针不显示：看到的就是对方真实的光标，不用管它隐藏没有。没锁定的时候（还没点过画面、按 Esc 放开了、
//   切到别的窗口回来）鼠标什么也不发：点一下画面重新锁定，这一下不发给对方（游戏里点一下可能就是开枪）；
//   键盘照常发。
//
// 自动模式什么时候锁定：
// * 被控端光标隐藏时按下鼠标键，或者按着键时光标隐藏了（游戏按住右键转视角）：马上锁定；
// * 被控端光标隐藏时只是移动（第一人称游戏）：持续移动一小会儿光标还是隐藏的才锁定。
//   Windows 打字时会暂时隐藏光标，鼠标一动就重新出现，这种情况不锁定；
// * 被控端光标重新出现：自动锁定的解除锁定，本机指针回到锁定时的位置（游戏也会把光标放回原处）；
// * 按着鼠标键时光标出现了先不算，松开所有键再解除。这是防御性的：万一转视角时光标隐藏 / 出现来回跳（被控端的
//   检测抖动、个别游戏自己在闪），跟着它就会解除、再锁定，浏览器每次都提示"按 Esc 显示光标"，中间还改发绝对坐标，
//   视角乱跳。实际游戏里还没见过这样跳：以前魔兽世界里按住右键转视角时反复锁定、解除，是锁定后把按着的键当成了松开、
//   给对方发了松开，游戏真的退出了转视角、光标真的出现了（见 buttonsAfter）。代价：游戏在按着键时真的把光标显示出来
//   （例如转视角时弹出菜单），要等松开才改回绝对坐标，这期间看不到光标；
// * 用户按 Esc 解除了锁定：到下一次点击之前不再自动锁定，指针照常显示。
//
// 不管哪种模式，锁定期间按键的状态只跟着按下 / 松开走，不看单纯移动的 buttons（Windows 上锁定时它是 0，见 buttonsAfter）。
//
// 怎么放开鼠标（解除锁定）：
// * 浏览器自己的 Esc：只在 Esc 没被键盘锁定时有用。全屏时键盘整个被锁定（见 actions.ts），
//   Esc 交给网页、发给对方（游戏要用），浏览器不再用它解除锁定，而这时指针也碰不到顶端、叫不出工具栏；
// * 所以锁定时长按 Esc（ESC_HOLD_MS）由这里自己解除：短按照常马上发给对方，按住期间不发自动重复。
// 放开之后：自动模式到下一次点击之前不再自动锁定，游戏模式点一下画面重新锁定。
//
// Ctrl+Alt+Shift+M：进入 / 退出游戏模式（退出时回到之前的自动或桌面模式）。
//
// 同时看对方的好几个显示器（多屏）时，画面是几个 canvas 拼在一起的：事件挂在包着它们的元素上，绝对坐标是指针所在
// （落在缝里时是最近）的那一路画面上的位置，带着第几路（见 screens.ts 的 hitTest）。
//
// 画面可能在主窗口打开的弹出窗口里（一个显示器单独一个窗口，见 popout.ts）：那里的画面另有一个 RemoteInput。
// 指针锁定、设备像素比例都按画面所在的窗口算（element.ownerDocument），不是主窗口的。
import type { InputEvent, MouseButton, MouseMode, NativeKeyModifier, StylusPhase } from "./api";
import { isPasteKey } from "./files.ts";

/** 指针在网页里的位置 */
type Point = Pick<MouseEvent, "clientX" | "clientY">;

const IS_MAC = typeof navigator !== "undefined" && /Mac/.test(navigator.platform || navigator.userAgent);
const CTRL_COMMAND_SWAP = new Map([
  ["ControlLeft", "MetaLeft"], ["MetaLeft", "ControlLeft"],
  ["ControlRight", "MetaRight"], ["MetaRight", "ControlRight"],
]);
const CTRL_KEYS = new Set(["ControlLeft", "ControlRight"]);
const META_KEYS = new Set(["MetaLeft", "MetaRight"]);
const ARROW_KEYS = new Set(["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown"]);
const MODIFIERS = new Set(["ShiftLeft", "ShiftRight", "ControlLeft", "ControlRight", "AltLeft", "AltRight", "MetaLeft", "MetaRight", "CapsLock", "Fn"]);
/** PointerEvent.buttons 的位 → 鼠标键 */
const BUTTON_BITS: [number, MouseButton][] = [[1, "left"], [2, "right"], [4, "middle"], [8, "back"], [16, "forward"]];

/** W3C PointerEvent.button（0=左、1=中、2=右、3=后退、4=前进）→ PointerEvent.buttons 位掩码 */
function pointerButtonBit(button: number | undefined): number {
  switch (button) {
    case 0: return 1;
    case 1: return 4;
    case 2: return 2;
    case 3: return 8;
    case 4: return 16;
    default: return 0;
  }
}
/** 被控端光标隐藏着、只是移动（没按键）时，持续这么久光标还是隐藏的才锁定（见文件开头） */
const AUTO_LOCK_AFTER_MS = 300;
/**
 * 鼠标移动（不急的输入）两批之间至少隔这么久（毫秒）。前沿节流：离上一批已经超过这么久就马上发（同一个任务里的一起发），
 * 否则等到那个时候再发合并好的。指针事件的频率不超过 1000 / MOVE_INTERVAL_MS 时每一下都不用等
 */
const MOVE_INTERVAL_MS = 8;
/** 锁定时按住 Esc 这么久就解除锁定（见文件开头） */
const ESC_HOLD_MS = 1000;
/**
 * 锁定被拒绝之后，自动锁定（光标隐藏着一直在移动时）这么久之内不再试：被拒绝时每次移动都请求的话，一秒钟能失败几十次
 * （例如刚解除就又要锁定，浏览器还不让）
 */
const LOCK_RETRY_MS = 500;
/** iPad Apple Pencil 抬笔/悬停后的防误触静默窗口（ms），期间忽略手掌触控事件 */
const PALM_REJECTION_MS = 350;

/**
 * 这个键盘事件是哪个物理键（W3C `KeyboardEvent.code`），认不出时是空字符串。
 *
 * Windows 11 上用新版微软输入法（微软拼音、日文 IME 等，TSF）时，右 Shift 的按键消息带着扩展键标志（扫描码成了 E0 36，
 * 本来是 36），Chromium（WebView2、Chrome、Edge）认不出这个扫描码：`code` 是空的，`location` 也是 0，只有 `key` 还是 "Shift"。
 * 左 Shift 不受影响，所以没有 `code` 的 Shift 就当右 Shift。不这样的话右 Shift 整个不发给对方，按住右 Shift 打 1 出来的是 1
 */
export function physicalCode(e: KeyboardEvent): string {
  if (e.code && e.code !== "Unidentified") return e.code;
  // location 1 = DOM_KEY_LOCATION_LEFT
  if (e.key === "Shift") return e.location === 1 ? "ShiftLeft" : "ShiftRight";
  return "";
}

/** 进入 / 退出游戏模式的快捷键：Ctrl+Alt+Shift+M */
export function isLockShortcut(e: KeyboardEvent): boolean {
  return e.code === "KeyM" && e.ctrlKey && e.altKey && e.shiftKey && !e.metaKey;
}

export type DisplayShortcutAction = "all" | "cycle" | number;

/** 多屏切换快捷键：Ctrl+Alt+1~9 切到对应显示器，Ctrl+Alt+0 切换全部显示器，Ctrl+Alt+` 轮切 */
export function displayShortcutAction(e: KeyboardEvent): DisplayShortcutAction | null {
  if (!e.ctrlKey || !e.altKey || e.shiftKey || e.metaKey) return null;
  if (e.code === "Digit0") return "all";
  if (e.code === "Backquote") return "cycle";
  if (/^Digit[1-9]$/.test(e.code)) return Number(e.code.slice(5)) - 1;
  return null;
}

type Lockable = HTMLElement & { requestPointerLock(options?: { unadjustedMovement?: boolean }): Promise<void> | void };

/** 指针（屏幕坐标）在第几路画面上、在它上面的归一化坐标（0..1）；应用会话可选携带稳定窗口 ID */
export type Locate = (clientX: number, clientY: number) => { x: number; y: number; stream: number; windowId?: number };

export class RemoteInput {
  /** 画面（几路画面拼在一起时是包着它们的元素）：事件挂在它上面，锁定指针也是它 */
  private canvas: HTMLElement;
  /** 画面所在的网页（主窗口的，或者弹出窗口的）：指针锁定在它上面；测试里没有时为 null */
  private readonly doc: Document | null;
  private locate: Locate | null;
  private send: (events: InputEvent[]) => void;
  private connected: () => boolean;
  private _interactive = false;
  private queue: InputEvent[] = [];
  private timer: ReturnType<typeof setTimeout> | undefined;
  private scheduled = false;
  /** 上一批发出去的时刻（performance.now()） */
  private lastSent = -Infinity;
  private generation = 0;
  private wheel = { x: 0, y: 0 };
  /** 上一次发绝对坐标时指针的位置（网页坐标），见 repoint */
  private lastPointer: Point | null = null;
  /** 上一次发出的归一化绝对坐标（用于跳过 pointerup 上原地零位移的冗余 mouseMove） */
  private lastAbsPos: { x: number; y: number; stream?: number; windowId?: number } | null = null;
  /** 当前按下的物理键 → 实际发给被控端的键码（防止组合途中豁免切换后松开错键而卡键） */
  private pressed = new Map<string, string>();
  shouldSwapCtrlCommand: (() => boolean) | null = null;
  /**
   * 非 macOS 控制 macOS 且开启 Ctrl / Command 互换时，纯 `Ctrl + 方向键` 豁免互换：
   * 直接以真实 Control 发给被控端，以便触发 macOS 的 Spaces / Mission Control / App Exposé
   */
  shouldExemptCtrlArrowSwap: (() => boolean) | null = null;
  /**
   * macOS 控制 Windows / Linux 且开启 Ctrl / Command 互换时，纯 `Control + Space` 豁免互换：
   * 直接以真实 Ctrl + Space 发给被控端切换中英文输入法（而非换成 Win + Space）
   */
  shouldExemptCtrlSpaceSwap: (() => boolean) | null = null;
  shouldInvertScroll: (() => boolean) | null = null;
  /** 鼠标滑入画面区域时自动夺取键盘焦点（副屏全屏借用 / 沉浸全屏模式下免点击即可打字） */
  hoverToFocus: (() => boolean) | null = null;
  onHoverFocus: (() => void) | null = null;

  // ── iPad Safari / 触屏手势状态（单指点击/拖拽/长按右键，双指轻点右键/双指滚动） ──
  private touches = new Map<number, { x: number; y: number; startX: number; startY: number }>();
  private touchMode: "idle" | "pending" | "dragging" | "twoFinger" | "done" = "idle";
  private touchStartedAt = 0;
  private touchPanDist = 0;
  private touchMid = { x: 0, y: 0 };
  private touchWheelFrac = { x: 0, y: 0 };
  private twoFingerScrolled = false;
  private touchLongTimer: ReturnType<typeof setTimeout> | undefined;

  // ── iPad-Only Apple Pencil 压感笔 + 350ms 防手掌误触状态（仅当 shouldUseStylus() 为真时启用） ──
  shouldUseStylus: (() => boolean) | null = null;
  private penInRange = false;
  private penDown = false;
  private penPointerId: number | null = null;
  private penLastAt = -Infinity;
  private penLastPos: { x: number; y: number; stream?: number } | null = null;
  private penEraser = false;
  /** 一组按键全部松开前沿用按下时的映射，避免切换开关后松开了另一个键 */
  private swapForChord = false;
  /** 当前组合键期间是否已按下过非修饰、非豁免键（避免 Ctrl+A 后紧接方向键/空格时中途翻转修饰键） */
  private chordUsedNonExempt = false;
  private isCtrlSwapExemptKey(code: string): boolean {
    if (ARROW_KEYS.has(code) && (this.shouldExemptCtrlArrowSwap?.() ?? false)) return true;
    if (code === "Space" && (this.shouldExemptCtrlSpaceSwap?.() ?? false)) return true;
    return false;
  }
  /**
   * 若当前按下的是豁免键且已按住的键全部是物理 Ctrl（先前被互换成了 Meta），把修饰键切回真实 Control。
   * 对于 Windows/Linux 的 `Ctrl + Space`，先按真实 Control 再抬起 Meta，避免 Windows 将单独的 Win 按下/抬起识别为打开开始菜单。
   */
  private applyCtrlSwapExemption(code: string, events: InputEvent[]) {
    if (
      !this.swapForChord ||
      this.chordUsedNonExempt ||
      !this.isCtrlSwapExemptKey(code) ||
      this.pressed.size === 0
    ) {
      return;
    }
    for (const held of this.pressed.keys()) {
      if (!CTRL_KEYS.has(held)) return;
    }
    const ctrlBeforeMetaRelease = code === "Space";
    for (const [physCtrl, prevOutgoing] of this.pressed) {
      if (META_KEYS.has(prevOutgoing)) {
        if (ctrlBeforeMetaRelease) {
          events.push({ type: "key", code: physCtrl, down: true });
          events.push({ type: "key", code: prevOutgoing, down: false });
        } else {
          events.push({ type: "key", code: prevOutgoing, down: false });
          events.push({ type: "key", code: physCtrl, down: true });
        }
        this.pressed.set(physCtrl, physCtrl);
      }
    }
  }
  private outgoingCode(code: string) {
    return this.swapForChord ? CTRL_COMMAND_SWAP.get(code) ?? code : code;
  }
  /** 按着的鼠标键（PointerEvent.buttons 的位） */
  private buttons = 0;
  /** 拦下来的快捷键：抬起时也不发 */
  private swallowed = new Set<string>();
  /** 网页版等待 paste 事件之后再发的粘贴键：若 paste 或松开先到则立刻按序补发，防止键卡住 */
  private pendingPaste = new Map<string, { timer: ReturnType<typeof setTimeout>; outgoing: string }>();
  private abort = new AbortController();

  // ── 相对移动 ──
  /** 被控端的光标隐藏了（按着鼠标键时出现了先不算，见 setRemoteCursorHidden） */
  private remoteHidden = false;
  /** 被控端最新说的：光标隐藏着。按着键时 remoteHidden 可能还是 true，松开所有键时再跟上它 */
  private remoteHiddenNow = false;
  /** 鼠标模式（见文件开头） */
  private _mode: MouseMode = "auto";
  /** 进入游戏模式之前的模式：Ctrl+Alt+Shift+M 退出游戏模式时回到它 */
  private lastMode: Exclude<MouseMode, "game"> = "auto";
  /** 游戏模式下点画面重新锁定的那一下：按下到松开都不发给对方 */
  private swallowing = false;
  /** 请求了锁定，还没有结果 */
  private lockPending = false;
  /** 锁定被拒绝了：自动锁定到这个时刻之前不再试（见 LOCK_RETRY_MS） */
  private lockRetryAt = 0;
  /** 是我们自己解除的锁定（不是用户按了 Esc） */
  private unlocking = false;
  /** 用户按 Esc 解除了锁定：到下一次点击之前不自动锁定 */
  private userUnlocked = false;
  /** 被控端光标隐藏着、没锁定时，开始移动的时刻 */
  private hiddenMoveSince: number | null = null;
  /** 锁定时拿到的是鼠标的原始计数 */
  private raw = false;
  /** 还不够一个计数的移动量 */
  private frac = { x: 0, y: 0 };
  /** 锁定时按下了 Esc、还没松开：不发它的自动重复 */
  private escHeld = false;
  /** 按住 Esc 够久就解除锁定的定时器 */
  private escTimer: ReturnType<typeof setTimeout> | undefined;

  /** 鼠标的方式变了（相对移动 / 锁定 / 鼠标模式），界面据此刷新指针和工具栏 */
  onModeChange: (() => void) | null = null;
  /** 鼠标模式变了（工具栏、快捷键）：会话据此让对方画不画光标、记进我的设备 */
  onMouseMode: ((mode: MouseMode) => void) | null = null;
  allowGame = true;
  /** 多屏快捷键（Ctrl+Alt+1~9 / 0 / `）：返回 true 时拦下不发给对方，单屏返回 false 照常透传 */
  onDisplayShortcut: ((action: DisplayShortcutAction) => boolean) | null = null;
  /**
   * 粘贴键先让浏览器触发 paste 事件（网页版：里面可能有这里复制的文件，见 files.ts），这个键等它处理完再发。
   * 不设置时粘贴键和别的键一样直接发（桌面版的剪贴板由 Rust 端自己同步）
   */
  onPaste: ((e: ClipboardEvent) => void) | null = null;
  /** 让对方释放了所有按键（对方也把手柄放回了原位）：会话据此把手柄现在的样子重新发一遍（见 gamepad.ts） */
  onReleaseAll: (() => void) | null = null;
  /** 控 Android 手机时的鼠标快捷键模式："on" = 拦截并映射为返回/主页，"off" = 吞掉右键/中键/侧键/Esc 防误触，null = 桌面设备不拦截 */
  androidShortcuts: (() => "on" | "off" | null) | null = null;
  /** 控 Android 手机时由鼠标快捷键触发的系统操作（"back" / "home"） */
  onAndroidSystem: ((action: "back" | "home") => void) | null = null;

  /** `locate`：指针在第几路画面上（多屏）；不给就是整个元素都是第 0 路画面 */
  constructor(canvas: HTMLElement, connected: () => boolean, send: (events: InputEvent[]) => void, locate?: Locate) {
    this.canvas = canvas; this.connected = connected; this.send = send;
    this.locate = locate ?? null;
    this.doc = canvas.ownerDocument ?? (typeof document !== "undefined" ? document : null);
    this.bind();
  }

  get interactive() { return this._interactive; }
  set interactive(v: boolean) {
    this._interactive = v;
    if (!v) {
      this.cancelEscHold();
      this.clearTouchState();
      this.unlock();
      this.swallowing = false;
    }
  }

  /** 鼠标模式（见文件开头） */
  get mode(): MouseMode {
    return this._mode;
  }

  /**
   * 换鼠标模式。要在用户操作里调用（点菜单、按快捷键）：游戏模式马上锁定指针，没有用户操作时浏览器不让锁定
   * （那就等用户点一下画面）。会话刚建好时用记着的模式不算换，不通知（`notify` 为 false）
   */
  setMode(mode: MouseMode, notify = true) {
    if (!this.allowGame && mode === "game") mode = this.lastMode;
    if (mode !== "game") this.lastMode = mode;
    if (mode === this._mode) {
      // 游戏模式里再选一次游戏模式：重新锁定（例如放开了鼠标之后）
      if (mode === "game") this.lock();
      return;
    }
    this._mode = mode;
    this.userUnlocked = false;
    this.hiddenMoveSince = null;
    this.frac = { x: 0, y: 0 };
    if (mode === "game") this.lock();
    // 自动模式下对方的光标还隐藏着（例如从游戏模式回来时游戏还在转视角）：接着锁定
    else if (mode === "desktop" || !this.remoteHidden) this.unlock();
    this.onModeChange?.();
    if (notify) this.onMouseMode?.(mode);
  }

  /** Ctrl+Alt+Shift+M：进入 / 退出游戏模式（退出时回到之前的模式）。要在用户操作里调用 */
  toggleGame() {
    this.setMode(this._mode === "game" ? this.lastMode : "game");
  }

  /** 本机指针锁定在画面上了 */
  get locked(): boolean {
    return this.doc?.pointerLockElement === this.canvas;
  }

  /** 鼠标现在发相对移动 */
  get relative(): boolean {
    if (!this.allowGame) return false;
    switch (this._mode) {
      // 浏览器不能锁定指针时游戏模式也照样发相对移动（指针会停在屏幕边上）
      case "game": return this.locked || !this.canLock;
      case "desktop": return false;
      default: return this.locked || (this.remoteHidden && !this.userUnlocked);
    }
  }

  /** 游戏模式下指针没有锁定（还没点过画面、放开了鼠标、切走过）：鼠标不发给对方，点一下画面重新锁定 */
  get gamePaused(): boolean {
    return this._mode === "game" && !this.relative;
  }

  /** 这个浏览器能锁定指针 */
  private get canLock(): boolean {
    return typeof (this.canvas as unknown as Partial<Lockable>).requestPointerLock === "function";
  }

  reset() {
    this.generation++;
    clearTimeout(this.timer);
    this.timer = undefined;
    this.scheduled = false;
    this.cancelPendingPaste();
    this.queue = [];
    this.pressed.clear();
    this.chordUsedNonExempt = false;
    this.buttons = 0;
    this.wheel = { x: 0, y: 0 };
    this.lastPointer = null;
    this.lastAbsPos = null;
    this.frac = { x: 0, y: 0 };
    this.remoteHidden = false;
    this.remoteHiddenNow = false;
    this.hiddenMoveSince = null;
    this.userUnlocked = false;
    this.swallowing = false;
    this.penInRange = false;
    this.penDown = false;
    this.penPointerId = null;
    this.penLastAt = -Infinity;
    this.penLastPos = null;
    this.penEraser = false;
    clearTimeout(this.touchLongTimer);
    this.touchLongTimer = undefined;
    this.touches.clear();
    this.touchMode = "idle";
    this.touchPanDist = 0;
    this.touchWheelFrac = { x: 0, y: 0 };
    this.twoFingerScrolled = false;
    this.cancelEscHold();
    this.unlock();
  }
  dispose() { this.reset(); this.abort.abort(); }
  releaseAll() {
    this.cancelPendingPaste();
    this.pressed.clear();
    this.chordUsedNonExempt = false;
    this.buttons = 0;
    this.lastAbsPos = null;
    if (this.penInRange || this.penDown) {
      const p = this.penLastPos ?? { x: 0.5, y: 0.5 };
      this.enqueue(
        [{
          type: "stylus",
          ...p,
          pressure: 0,
          tiltX: 0,
          tiltY: 0,
          twist: 0,
          phase: "cancel",
          eraser: this.penEraser,
          pointerId: this.penPointerId ?? 1,
        }],
        true,
      );
      this.penInRange = false;
      this.penDown = false;
    }
    this.enqueue([{ type: "releaseAll" }], true);
    this.settleRemoteCursor();
    this.onReleaseAll?.();
  }
  focus() { this.canvas.focus({ preventScroll: true }); }
  /**
   * 画面在指针下面移动了（原始大小时的滚屏方式，见 scroll-style.ts）：指着的地方变了，按指针现在的位置再发一次。
   * `at`：指针现在在哪（被推回去了），不给就是没动
   */
  repoint(at?: Point) {
    if (at) this.lastPointer = { clientX: at.clientX, clientY: at.clientY };
    if (!this._interactive || this.relative || this.gamePaused || !this.lastPointer) return;
    const p = this.pos(this.lastPointer);
    this.lastAbsPos = p;
    this.enqueue([{ type: "mouseMove", ...p }], false);
  }

  enqueue(events: InputEvent[], urgent: boolean) {
    if (!this.connected()) return;
    for (const event of events) {
      const last = this.queue[this.queue.length - 1];
      // 连续的绝对移动只留最后一个，连续的相对移动加起来（不越过点击和按键）；同一个手柄连续几个按钮没变的状态只留最后一个
      if (event.type === "mouseMove" && last?.type === "mouseMove") {
        this.queue[this.queue.length - 1] = event;
      } else if (
        event.type === "gamepad" && last?.type === "gamepad"
        && last.pad === event.pad && (last.buttons ?? 0) === (event.buttons ?? 0)
      ) {
        this.queue[this.queue.length - 1] = event;
      } else if (event.type === "mouseDelta" && last?.type === "mouseDelta") {
        this.queue[this.queue.length - 1] = { type: "mouseDelta", dx: last.dx + event.dx, dy: last.dy + event.dy };
      } else if (
        event.type === "stylus" && last?.type === "stylus"
        && event.phase === "hover"
        && last.phase === "hover"
        && last.pointerId === event.pointerId
        && (last.stream ?? 0) === (event.stream ?? 0)
        && last.eraser === event.eraser
      ) {
        this.queue[this.queue.length - 1] = event;
      } else this.queue.push(event);
      // Bound even a synchronous sendText loop. Keyboard edges stay ordered.
      if (this.queue.length >= 64) this.flush();
    }
    // 已经约好在这个任务结束时发了：一起发
    if (this.scheduled || this.queue.length === 0) return;
    const gen = this.generation;
    const wait = urgent ? 0 : this.lastSent + MOVE_INTERVAL_MS - performance.now();
    if (wait <= 0) {
      this.scheduled = true;
      queueMicrotask(() => { if (gen === this.generation) this.flush(); });
    } else if (this.timer === undefined) {
      this.timer = setTimeout(() => { if (gen === this.generation) this.flush(); }, wait);
    }
  }
  private flush() {
    this.scheduled = false;
    clearTimeout(this.timer); this.timer = undefined;
    const batch = this.queue; this.queue = [];
    if (batch.length && this.connected()) {
      this.lastSent = performance.now();
      this.send(batch);
    }
  }

  // ───────────────────────── 相对移动 / 锁定 ─────────────────────────

  /** 被控端的光标隐藏 / 出现了 */
  setRemoteCursorHidden(hidden: boolean) {
    this.remoteHiddenNow = hidden;
    // 按着键时（游戏按住键转视角）光标出现了：松开所有键再算（见文件开头、settleRemoteCursor）
    if (!hidden && this.remoteHidden && this.buttons !== 0) return;
    this.applyRemoteHidden(hidden);
  }

  /** 松开了所有鼠标键：按着键期间光标出现了的，现在解除 */
  private settleRemoteCursor() {
    if (this.buttons === 0 && this.remoteHidden && !this.remoteHiddenNow) this.applyRemoteHidden(false);
  }

  private applyRemoteHidden(hidden: boolean) {
    if (this.remoteHidden === hidden) return;
    this.remoteHidden = hidden;
    this.hiddenMoveSince = null;
    // 只有支持游戏相对移动的桌面会话在自动模式下跟着对方的光标锁定、解除；单应用会话永不锁定指针
    if (this._mode === "auto" && this.allowGame) {
      if (hidden) {
        // 按着键时光标隐藏了（游戏按住右键转视角）：马上锁定，按下鼠标键的那一下还算用户操作
        if (this._interactive && this.buttons !== 0 && !this.userUnlocked) this.lock();
      } else {
        this.userUnlocked = false;
        this.unlock();
      }
      this.frac = { x: 0, y: 0 };
    }
    this.onModeChange?.();
  }

  /** 用户放开鼠标（长按 Esc）：和浏览器的 Esc 一样，自动模式到下一次点击之前不再自动锁定，游戏模式点一下画面再锁定 */
  release() {
    if (this._mode === "auto" && this.remoteHidden) this.userUnlocked = true;
    this.hiddenMoveSince = null;
    this.frac = { x: 0, y: 0 };
    this.unlock();
    this.onModeChange?.();
  }

  /** 锁定时按下了 Esc：开始计时，按住够久就解除 */
  private holdEsc() {
    this.cancelEscHold();
    this.escHeld = true;
    this.escTimer = setTimeout(() => {
      this.escTimer = undefined;
      // 这期间可能已经解除了（例如游戏打开菜单，光标出现了）
      if (this.relative) this.release();
    }, ESC_HOLD_MS);
  }
  private cancelEscHold() {
    this.escHeld = false;
    clearTimeout(this.escTimer);
    this.escTimer = undefined;
  }

  private lock() {
    const c = this.canvas as unknown as Lockable;
    if (!this.allowGame || !this._interactive || this.locked || this.lockPending || typeof c.requestPointerLock !== "function") return;
    this.lockPending = true;
    const attempt = (raw: boolean): Promise<void> => {
      let r: Promise<void> | void;
      try {
        r = raw ? c.requestPointerLock({ unadjustedMovement: true }) : c.requestPointerLock();
      } catch (e) {
        return Promise.reject(e);
      }
      // 返回 Promise 的浏览器才认识 unadjustedMovement（不认识时会拒绝）
      this.raw = raw && r instanceof Promise;
      return Promise.resolve(r);
    };
    attempt(true)
      .catch((e: unknown) => ((e as { name?: string })?.name === "NotSupportedError" ? attempt(false) : Promise.reject(e)))
      // 锁定不了（例如没有用户操作、浏览器不允许）：自动模式照样发相对移动，只是指针会停在屏幕边上；
      // 游戏模式等用户点画面
      .catch(() => {})
      .finally(() => { this.lockPending = false; });
  }

  private unlock() {
    if (!this.locked) return;
    this.unlocking = true;
    this.doc?.exitPointerLock();
  }

  private onLockChange() {
    this.lockPending = false;
    this.frac = { x: 0, y: 0 };
    if (!this.locked) {
      // 用户按了 Esc（或者浏览器收回了锁定）：自动锁定到下一次点击之前不再来；游戏模式等用户点画面
      if (!this.unlocking && this._mode === "auto" && this.remoteHidden) this.userUnlocked = true;
      this.unlocking = false;
    }
    this.onModeChange?.();
  }

  /** 相对移动：鼠标移动了多少 */
  private moveBy(e: PointerEvent) {
    // 锁定时拿到的是原始计数；否则是 CSS 像素，换算成设备像素（约等于被控端的像素；按画面所在的窗口算）
    const dpr = this.doc?.defaultView?.devicePixelRatio ?? (typeof devicePixelRatio === "number" ? devicePixelRatio : 1);
    const scale = this.locked && this.raw ? 1 : dpr || 1;
    this.frac.x += e.movementX * scale;
    this.frac.y += e.movementY * scale;
    const dx = Math.trunc(this.frac.x), dy = Math.trunc(this.frac.y);
    if (!dx && !dy) return;
    this.frac.x -= dx; this.frac.y -= dy;
    this.enqueue([{ type: "mouseDelta", dx, dy }], false);
  }

  // ───────────────────────── 事件 ─────────────────────────

  /** 绝对坐标：在第几路画面上的哪里（第 0 路不写 stream；应用会话携带 windowId） */
  private pos(e: Point): { x: number; y: number; stream?: number; windowId?: number } {
    if (this.locate) {
      const { x, y, stream, windowId } = this.locate(e.clientX, e.clientY);
      const out: { x: number; y: number; stream?: number; windowId?: number } = stream ? { x, y, stream } : { x, y };
      if (windowId !== undefined) out.windowId = windowId;
      return out;
    }
    const r = this.canvas.getBoundingClientRect();
    return { x: Math.min(1, Math.max(0, (e.clientX - r.left) / Math.max(1, r.width))),
      y: Math.min(1, Math.max(0, (e.clientY - r.top) / Math.max(1, r.height))) };
  }

  /** 按着的鼠标键变了：发按下 / 松开（同时按几个键时，后按的键也只在 pointermove 里出现） */
  private buttonEvents(now: number): InputEvent[] {
    const out: InputEvent[] = [];
    const changed = now ^ this.buttons;
    for (const [bit, button] of BUTTON_BITS) {
      if (changed & bit) out.push({ type: "mouseButton", button, down: (now & bit) !== 0 });
    }
    this.buttons = now;
    return out;
  }

  private hasPointerCapture(pointerId: number): boolean {
    if (typeof pointerId !== "number") return false;
    const c = this.canvas as HTMLElement & { hasPointerCapture?: (id: number) => boolean };
    if (typeof c.hasPointerCapture !== "function") return false;
    try {
      return c.hasPointerCapture(pointerId);
    } catch {
      return false;
    }
  }

  /**
   * 这个指针事件之后按着哪些键（PointerEvent.buttons 的位）。`kind`：事件阶段。
   *
   * 1. 锁定时单纯的移动（button 是 -1 的 pointermove）不改按键状态：Windows 上的 Chromium / WebView2 按
   *    unadjustedMovement 锁定之后，移动改从 Raw Input（WM_INPUT）拿，而 Raw Input 只有按下 / 松开的变化、
   *    没有"现在按着哪些键"，这些 pointermove 的 buttons 是 0（新版 Chromium 自己记了按键状态，可锁定之前就按着的键
   *    它还是不知道）。游戏里按着右键转视角正好是先按下、光标隐藏了才锁定：把这个 0 当成松开，就会给对方发右键松开，
   *    游戏退出转视角、光标出现、解除锁定，下一次移动又按下、又锁定……一秒钟好几次，每次都提示"按 Esc 显示光标"，
   *    视角走走停停。
   * 2. macOS 的 WKWebView 从 WindowServer 实时查询 `+[NSEvent pressedMouseButtons]` 填充 `PointerEvent.buttons`：
   *    - 触控板轻点（Tap-to-Click）或极快点击时，`pointerdown` 到达 WebKit 时物理按键已经松开，`e.button` 是 0 但 `e.buttons`
   *      已经是 0；若只看 `e.buttons` 会把整个点击丢掉，因此 `down` 必须合并 `pointerButtonBit(e.button)`，`up` 必须清除该位。
   *    - 拖拽松手瞬间排在队列尾部的 `LeftMouseDragged` 可能在物理抬手后才被反序列化，表现为持有 pointer capture 期间先收到
   *      `button === -1, buttons === 0` 的 `pointermove`、紧接着才收到最终坐标上的 `pointerup`；持有捕获期间保持当前按键直到
   *      `pointerup` / `pointercancel` / `lostpointercapture`。
   */
  private buttonsAfter(e: PointerEvent, kind: "down" | "move" | "up"): number {
    if (kind === "move" && !(e.button >= 0)) {
      if (this.locked) return this.buttons;
      if (e.buttons === 0 && this.buttons !== 0 && this.hasPointerCapture(e.pointerId)) {
        return this.buttons;
      }
    }
    const bit = pointerButtonBit(e.button);
    const raw =
      kind === "down"
        ? (e.buttons ?? 0) | bit
        : kind === "up"
          ? (e.buttons ?? 0) & ~bit
          : (e.buttons ?? 0);
    // 控 Android 手机时屏蔽右键(2)/中键(4)/侧退键(8)，避免混入 this.buttons 或触发 Android InputService 默认返回/主页
    if (this.androidShortcuts?.() !== null && this.androidShortcuts?.() !== undefined) {
      return raw & ~(2 | 4 | 8);
    }
    return raw;
  }

  /** 一个指针事件：位置（绝对坐标时）+ 按键变化。 */
  private pointer(e: PointerEvent, urgent: boolean, kind: "down" | "move" | "up") {
    // 游戏模式没锁定：什么也不发（不发绝对坐标，对方的光标留在原处）；点画面重新锁定的那一下也不发
    if (this.gamePaused || this.swallowing) return;
    const buttons = this.buttonEvents(this.buttonsAfter(e, kind));
    if (this.relative) {
      this.lastAbsPos = null;
      this.moveBy(e);
      if (this._mode === "auto" && !this.locked && this.remoteHidden && !this.userUnlocked && kind === "move") {
        // 光标隐藏着一直在移动（第一人称游戏）：锁定，指针才不会碰到屏幕边就停下。刚被拒绝过就等一会儿再试
        const now = performance.now();
        if (this.hiddenMoveSince === null) this.hiddenMoveSince = now;
        else if (now - this.hiddenMoveSince >= AUTO_LOCK_AFTER_MS && now >= this.lockRetryAt) this.lock();
      }
      if (buttons.length) this.enqueue(buttons, true);
    } else {
      // 绝对坐标：按下/移动先移到当前位置；松开时若与上次已发绝对坐标完全重合则不重复带原地 mouseMove，
      // 避免被控端在 MouseUp 前几微秒多注入一帧零位移的 LeftMouseDragged。
      this.lastPointer = { clientX: e.clientX, clientY: e.clientY };
      const p = this.pos(e);
      const skipRedundantUpMove =
        kind === "up" &&
        this.lastAbsPos !== null &&
        this.lastAbsPos.x === p.x &&
        this.lastAbsPos.y === p.y &&
        (this.lastAbsPos.stream ?? 0) === (p.stream ?? 0) &&
        (this.lastAbsPos.windowId ?? null) === (p.windowId ?? null);
      this.lastAbsPos = p;
      const batch: InputEvent[] = skipRedundantUpMove ? buttons : [{ type: "mouseMove", ...p }, ...buttons];
      if (batch.length) this.enqueue(batch, urgent || buttons.length > 0);
    }
    // 松开最后一个键（照上面的方式发出去之后）：按着键期间光标出现了的，现在解除
    if (buttons.length) this.settleRemoteCursor();
  }

  private bind() {
    const c = this.canvas;
    const signal = this.abort.signal;
    const on = <K extends keyof HTMLElementEventMap>(name: K, fn: (e: HTMLElementEventMap[K]) => void, opts?: AddEventListenerOptions) =>
      c.addEventListener(name, fn as EventListener, { ...opts, signal });
    const doc = this.doc;
    if (doc) {
      doc.addEventListener("pointerlockchange", () => this.onLockChange(), { signal });
      doc.addEventListener("pointerlockerror", () => {
        this.lockPending = false;
        this.lockRetryAt = performance.now() + LOCK_RETRY_MS;
        this.onModeChange?.();
      }, { signal });
    }
    on("pointerenter", () => {
      if (!this._interactive) return;
      if (this.hoverToFocus?.()) {
        this.onHoverFocus?.();
        this.focus();
      }
    });
    on("pointermove", e => {
      if (!this._interactive) return;
      if (e.pointerType === "pen" && this.shouldUseStylus?.()) {
        e.preventDefault();
        return this.handlePenMove(e);
      }
      if (e.pointerType === "touch") {
        if (this.isPalmRejected()) {
          e.preventDefault();
          return;
        }
        return this.handleTouchMove(e);
      }
      this.pointer(e, false, "move");
    });
    on("pointerdown", e => {
      if (!this._interactive) return;
      if (e.pointerType === "pen" && this.shouldUseStylus?.()) {
        e.preventDefault();
        this.focus();
        return this.handlePenDown(e);
      }
      if (e.pointerType === "touch") {
        if (this.isPalmRejected()) {
          e.preventDefault();
          return;
        }
        return this.handleTouchDown(e);
      }
      e.preventDefault(); this.focus();
      const androidMode = this.androidShortcuts?.() ?? null;
      if (androidMode !== null && (e.button === 1 || e.button === 2 || e.button === 3)) {
        return;
      }
      // 游戏模式没锁定：这一下只是锁定，从按下到松开都不发给对方（游戏里点一下可能就是开枪、选中东西）
      if (this.gamePaused) {
        this.swallowing = true;
        this.lock();
        return;
      }
      // 锁定时不能再捕获指针（会抛异常），也用不着
      if (!this.locked) try { c.setPointerCapture(e.pointerId); } catch { /* 已经锁定 */ }
      // 点一下：Esc 之后暂停的自动锁定恢复；被控端光标隐藏着就锁定（这次按下就是用户操作）
      if (this.userUnlocked) { this.userUnlocked = false; this.onModeChange?.(); }
      if (this.allowGame && this._mode === "auto" && this.remoteHidden) this.lock();
      this.pointer(e, true, "down");
    });
    on("pointerup", e => {
      if (!this._interactive) return;
      if (e.pointerType === "pen" && (this.shouldUseStylus?.() || this.penInRange || this.penDown)) {
        e.preventDefault();
        return this.handlePenUp(e);
      }
      if (e.pointerType === "touch") {
        if (this.isPalmRejected() && !this.touches.has(e.pointerId)) {
          e.preventDefault();
          return;
        }
        return this.handleTouchUp(e);
      }
      e.preventDefault();
      const androidMode = this.androidShortcuts?.() ?? null;
      if (androidMode !== null && (e.button === 1 || e.button === 2 || e.button === 3)) {
        if (androidMode === "on") {
          this.onAndroidSystem?.(e.button === 1 ? "home" : "back");
        }
        return;
      }
      // 重新锁定的那一下松开了（按下时一起按着的键都松开）：之后的照常发
      if (this.swallowing) {
        if (e.buttons === 0) this.swallowing = false;
        return;
      }
      this.pointer(e, true, "up");
    });
    on("lostpointercapture", e => {
      if (!this.locked && !this.lockPending && this.buttons !== 0 && e.buttons === 0) {
        const buttons = this.buttonEvents(0);
        if (buttons.length) {
          this.enqueue(buttons, true);
          this.settleRemoteCursor();
        }
      }
    });
    // macOS WKWebView 触控板第二段用力点按（Force Click / 查词预览）会抢占指针并触发 pointercancel，
    // 导致远端滑块拖拽或长按锁定（如 Codex 思考强度滑块）中途断流弹回。
    on("webkitmouseforcewillbegin" as keyof HTMLElementEventMap, e => {
      if (this._interactive) e.preventDefault();
    });
    on("dragstart", e => e.preventDefault());
    on("pointerleave", e => {
      if (e.pointerType === "pen" && this.penInRange && !this.penDown) {
        this.handlePenCancel(e);
      }
    });
    on("pointercancel", e => {
      if (e.pointerType === "pen" && (this.penInRange || this.penDown)) {
        this.handlePenCancel(e);
        return;
      }
      if (e.pointerType === "touch") this.clearTouchState();
      this.releaseAll();
    });
    on("contextmenu", e => e.preventDefault());
    on("auxclick", e => e.preventDefault());
    on("wheel", e => {
      if (!this._interactive) return;
      e.preventDefault();
      if (this.gamePaused) return;
      const unit = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 360 : 1.2;
      const sign = this.shouldInvertScroll?.() ? -1 : 1;
      this.wheel.x += e.deltaX * sign * unit; this.wheel.y -= e.deltaY * sign * unit;
      const dx = Math.trunc(this.wheel.x), dy = Math.trunc(this.wheel.y);
      if (!dx && !dy) return;
      this.wheel.x -= dx; this.wheel.y -= dy;
      const clamp = (n: number) => Math.max(-32000, Math.min(32000, n)) || 0;
      this.enqueue([{ type: "wheel", dx: clamp(dx), dy: clamp(dy) }], true);
    }, { passive: false });
    on("paste", e => {
      if (!this._interactive) return;
      this.onPaste?.(e);
      this.flushPendingPaste();
    });
    on("keydown", e => {
      if (!this._interactive) return;
      // 粘贴键：不拦住浏览器，它接着触发 paste 事件（见 onPaste）；这个键放到它后面发
      const paste = this.onPaste !== null && !e.repeat && isPasteKey(e, IS_MAC);
      if (!paste) e.preventDefault();
      e.stopPropagation();
      const code = physicalCode(e);
      if (!code) return;
      if (!this.pressed.size) {
        this.swapForChord = this.shouldSwapCtrlCommand?.() ?? false;
        this.chordUsedNonExempt = false;
      }
      if (paste) {
        const outgoing = this.outgoingCode(code);
        this.pressed.set(code, outgoing);
        this.chordUsedNonExempt = true;
        const gen = this.generation;
        const prev = this.pendingPaste.get(code);
        if (prev) clearTimeout(prev.timer);
        const timer = setTimeout(() => {
          if (gen !== this.generation) return;
          const cur = this.pendingPaste.get(code);
          if (!cur || cur.timer !== timer) return;
          this.pendingPaste.delete(code);
          this.enqueue([{ type: "key", code: cur.outgoing, down: true }], true);
        }, 0);
        this.pendingPaste.set(code, { timer, outgoing });
        return;
      }
      if (this.allowGame && isLockShortcut(e)) {
        if (!e.repeat) this.toggleGame();
        this.swallowed.add(code);
        return;
      }
      const displayAction = displayShortcutAction(e);
      if (displayAction !== null) {
        if (e.repeat) {
          if (this.swallowed.has(code)) return;
        } else if (this.onDisplayShortcut?.(displayAction) === true) {
          this.swallowed.add(code);
          return;
        }
      }
      // 控 Android 手机时由桌面端接管 Esc（开 = 返回，关 = 吞掉防重复触发 Android InputService 默认返回）
      const androidKeyMode = this.androidShortcuts?.() ?? null;
      if (code === "Escape" && androidKeyMode !== null && !this.locked) {
        this.swallowed.add(code);
        if (!e.repeat && androidKeyMode === "on") {
          this.onAndroidSystem?.("back");
        }
        return;
      }
      // 锁定时的 Esc（全屏时浏览器不再用它解除锁定）：照常发给对方，按住够久就解除，松开之前不发自动重复
      if (code === "Escape" && (this.escHeld || this.locked)) {
        if (e.repeat) return;
        this.holdEsc();
      }
      if (IS_MAC && code === "CapsLock") return this.tapCaps();
      if (e.repeat) {
        const existing = this.pressed.get(code);
        if (!existing) return;
        this.enqueue([{ type: "key", code: existing, down: true }], true);
        return;
      }
      if (!MODIFIERS.has(code) && !this.isCtrlSwapExemptKey(code)) {
        this.chordUsedNonExempt = true;
      }
      const events: InputEvent[] = [];
      this.applyCtrlSwapExemption(code, events);
      const outgoing = this.pressed.get(code) ?? this.outgoingCode(code);
      this.pressed.set(code, outgoing);
      events.push({ type: "key", code: outgoing, down: true });
      this.enqueue(events, true);
    });
    on("keyup", e => {
      if (!this._interactive) return;
      e.preventDefault(); e.stopPropagation();
      const code = physicalCode(e);
      if (!code) return;
      if (this.swallowed.delete(code)) return;
      if (code === "Escape") this.cancelEscHold();
      if (IS_MAC && code === "CapsLock") return this.tapCaps();
      this.flushPendingPaste(code);
      const outgoing = this.pressed.get(code) ?? this.outgoingCode(code);
      this.pressed.delete(code);
      const events: InputEvent[] = [];
      if (IS_MAC && META_KEYS.has(code)) {
        for (const [held, heldOutgoing] of this.pressed) {
          if (MODIFIERS.has(held)) continue;
          this.flushPendingPaste(held);
          this.pressed.delete(held);
          events.push({ type: "key", code: heldOutgoing, down: false });
        }
      }
      events.push({ type: "key", code: outgoing, down: false });
      if (!this.pressed.size) this.chordUsedNonExempt = false;
      this.enqueue(events, true);
    });
    on("blur", () => {
      this.cancelEscHold();
      this.releaseAll();
    });
  }

  private flushPendingPaste(code?: string) {
    if (code !== undefined) {
      const entry = this.pendingPaste.get(code);
      if (!entry) return;
      clearTimeout(entry.timer);
      this.pendingPaste.delete(code);
      this.enqueue([{ type: "key", code: entry.outgoing, down: true }], true);
      return;
    }
    if (!this.pendingPaste.size) return;
    const events: InputEvent[] = [];
    for (const entry of this.pendingPaste.values()) {
      clearTimeout(entry.timer);
      events.push({ type: "key", code: entry.outgoing, down: true });
    }
    this.pendingPaste.clear();
    this.enqueue(events, true);
  }

  private cancelPendingPaste() {
    for (const entry of this.pendingPaste.values()) clearTimeout(entry.timer);
    this.pendingPaste.clear();
  }

  private tapCaps() {
    this.enqueue([{ type: "key", code: "CapsLock", down: true }, { type: "key", code: "CapsLock", down: false }], true);
  }

  private isPalmRejected(now = performance.now()): boolean {
    if (!this.shouldUseStylus?.()) return false;
    return this.penDown || now - this.penLastAt < PALM_REJECTION_MS;
  }

  private buildStylusEvent(e: PointerEvent, phase: StylusPhase): InputEvent {
    const p = this.pos(e);
    this.penLastPos = p;
    const isEraser =
      e.button === 5 || (e.buttons & 32) !== 0 || (phase === "up" && this.penEraser);
    if (phase !== "up" && phase !== "cancel") {
      this.penEraser = isEraser;
    }
    const rawPressure = typeof e.pressure === "number" && Number.isFinite(e.pressure) ? e.pressure : 0;
    const pressure =
      phase === "hover" || phase === "up" || phase === "cancel"
        ? 0
        : Math.max(0, Math.min(1, rawPressure > 0 ? rawPressure : 0.5));
    const tiltX =
      typeof e.tiltX === "number" && Number.isFinite(e.tiltX)
        ? Math.max(-90, Math.min(90, Math.round(e.tiltX)))
        : 0;
    const tiltY =
      typeof e.tiltY === "number" && Number.isFinite(e.tiltY)
        ? Math.max(-90, Math.min(90, Math.round(e.tiltY)))
        : 0;
    const rawTwist = (e as PointerEvent & { twist?: number }).twist;
    const twist =
      typeof rawTwist === "number" && Number.isFinite(rawTwist)
        ? ((Math.round(rawTwist) % 360) + 360) % 360
        : 0;
    const pointerId = e.pointerId > 0 ? Math.trunc(e.pointerId) : 1;
    return {
      type: "stylus",
      ...p,
      pressure,
      tiltX,
      tiltY,
      twist,
      phase,
      eraser: isEraser,
      pointerId,
    };
  }

  private handlePenDown(e: PointerEvent) {
    if (this.touches.size > 0) this.clearTouchState();
    this.penInRange = true;
    this.penDown = true;
    this.penPointerId = e.pointerId > 0 ? Math.trunc(e.pointerId) : 1;
    this.penLastAt = performance.now();
    try { this.canvas.setPointerCapture(e.pointerId); } catch { /* ignore */ }
    this.enqueue([this.buildStylusEvent(e, "down")], true);
  }

  private handlePenMove(e: PointerEvent) {
    this.penInRange = true;
    this.penPointerId = e.pointerId > 0 ? Math.trunc(e.pointerId) : 1;
    this.penLastAt = performance.now();
    const phase: StylusPhase = this.penDown ? "move" : "hover";
    if (phase === "move" && typeof e.getCoalescedEvents === "function") {
      const coalesced = e.getCoalescedEvents();
      if (Array.isArray(coalesced) && coalesced.length > 0) {
        const lastRaw = coalesced[coalesced.length - 1];
        const list =
          lastRaw.clientX === e.clientX && lastRaw.clientY === e.clientY
            ? coalesced
            : [...coalesced, e];
        const maxSamples = 8;
        let samples: PointerEvent[];
        if (list.length <= maxSamples) {
          samples = list;
        } else {
          samples = [];
          const lastIdx = list.length - 1;
          for (let i = 0; i < maxSamples; i++) {
            samples.push(list[Math.round((i * lastIdx) / (maxSamples - 1))]);
          }
        }
        this.enqueue(
          samples.map((pt) => this.buildStylusEvent(pt, "move")),
          false,
        );
        return;
      }
    }
    this.enqueue([this.buildStylusEvent(e, phase)], false);
  }

  private handlePenUp(e: PointerEvent) {
    this.penDown = false;
    this.penLastAt = performance.now();
    this.enqueue([this.buildStylusEvent(e, "up")], true);
    this.penEraser = false;
  }

  private handlePenCancel(e: PointerEvent) {
    this.penInRange = false;
    this.penDown = false;
    this.penLastAt = performance.now();
    this.enqueue([this.buildStylusEvent(e, "cancel")], true);
    this.penEraser = false;
  }

  private clearTouchState() {
    clearTimeout(this.touchLongTimer);
    this.touchLongTimer = undefined;
    if (this.touchMode === "dragging") {
      this.enqueue([{ type: "mouseButton", button: "left", down: false }], true);
    }
    this.touches.clear();
    this.touchMode = "idle";
    this.touchPanDist = 0;
    this.touchWheelFrac = { x: 0, y: 0 };
    this.twoFingerScrolled = false;
  }

  private handleTouchDown(e: PointerEvent) {
    e.preventDefault();
    try { this.canvas.setPointerCapture(e.pointerId); } catch { /* ignore */ }
    this.touches.set(e.pointerId, {
      x: e.clientX,
      y: e.clientY,
      startX: e.clientX,
      startY: e.clientY,
    });

    if (this.touches.size === 1) {
      this.touchMode = "pending";
      this.touchStartedAt = performance.now();
      this.touchPanDist = 0;
      const p = this.pos(e);
      this.enqueue([{ type: "mouseMove", ...p }], true);
      clearTimeout(this.touchLongTimer);
      this.touchLongTimer = setTimeout(() => {
        this.touchLongTimer = undefined;
        if (this._interactive && this.touchMode === "pending" && this.touches.size === 1) {
          this.touchMode = "done";
          this.enqueue([
            { type: "mouseButton", button: "right", down: true },
            { type: "mouseButton", button: "right", down: false },
          ], true);
        }
      }, 480);
    } else if (this.touches.size === 2) {
      clearTimeout(this.touchLongTimer);
      this.touchLongTimer = undefined;
      if (this.touchMode === "dragging") {
        this.enqueue([{ type: "mouseButton", button: "left", down: false }], true);
      }
      this.touchMode = "twoFinger";
      this.touchPanDist = 0;
      this.touchWheelFrac = { x: 0, y: 0 };
      this.twoFingerScrolled = false;
      const pts = [...this.touches.values()];
      this.touchMid = {
        x: (pts[0].x + pts[1].x) * 0.5,
        y: (pts[0].y + pts[1].y) * 0.5,
      };
    }
  }

  private handleTouchMove(e: PointerEvent) {
    const t = this.touches.get(e.pointerId);
    if (!t) return;
    e.preventDefault();
    t.x = e.clientX;
    t.y = e.clientY;

    if (this.touches.size >= 2 && this.touchMode === "twoFinger") {
      const pts = [...this.touches.values()];
      const mx = (pts[0].x + pts[1].x) * 0.5;
      const my = (pts[0].y + pts[1].y) * 0.5;
      const dxPx = mx - this.touchMid.x;
      const dyPx = my - this.touchMid.y;
      this.touchMid = { x: mx, y: my };
      this.touchPanDist += Math.hypot(dxPx, dyPx);
      if (this.touchPanDist >= 8) {
        this.twoFingerScrolled = true;
      }
      const sign = this.shouldInvertScroll?.() ? -1 : 1;
      this.touchWheelFrac.x += -dxPx * sign * 2.2;
      this.touchWheelFrac.y += dyPx * sign * 2.2;
      const wx = Math.trunc(this.touchWheelFrac.x);
      const wy = Math.trunc(this.touchWheelFrac.y);
      if (wx || wy) {
        this.touchWheelFrac.x -= wx;
        this.touchWheelFrac.y -= wy;
        this.twoFingerScrolled = true;
        const clamp = (n: number) => Math.max(-32000, Math.min(32000, n)) || 0;
        this.enqueue([{ type: "wheel", dx: clamp(wx), dy: clamp(wy) }], true);
      }
      return;
    }

    if (this.touches.size === 1) {
      const dist = Math.hypot(t.x - t.startX, t.y - t.startY);
      if (this.touchMode === "pending" && dist >= 10) {
        clearTimeout(this.touchLongTimer);
        this.touchLongTimer = undefined;
        this.touchMode = "dragging";
        this.enqueue([{ type: "mouseButton", button: "left", down: true }], true);
      }
      if (this.touchMode === "dragging") {
        const p = this.pos(e);
        this.lastAbsPos = p;
        this.enqueue([{ type: "mouseMove", ...p }], false);
      }
    }
  }

  private handleTouchUp(e: PointerEvent) {
    const had = this.touches.get(e.pointerId);
    if (!had) return;
    e.preventDefault();
    this.touches.delete(e.pointerId);
    clearTimeout(this.touchLongTimer);
    this.touchLongTimer = undefined;

    if (this.touchMode === "pending" && this.touches.size === 0) {
      const p = this.pos(e);
      this.enqueue([
        { type: "mouseMove", ...p },
        { type: "mouseButton", button: "left", down: true },
        { type: "mouseButton", button: "left", down: false },
      ], true);
      this.touchMode = "idle";
      return;
    }

    if (this.touchMode === "dragging" && this.touches.size === 0) {
      const p = this.pos(e);
      const samePos =
        this.lastAbsPos !== null &&
        this.lastAbsPos.x === p.x &&
        this.lastAbsPos.y === p.y &&
        (this.lastAbsPos.stream ?? 0) === (p.stream ?? 0) &&
        (this.lastAbsPos.windowId ?? null) === (p.windowId ?? null);
      this.lastAbsPos = p;
      this.enqueue(
        samePos
          ? [{ type: "mouseButton", button: "left", down: false }]
          : [
              { type: "mouseMove", ...p },
              { type: "mouseButton", button: "left", down: false },
            ],
        true,
      );
      this.touchMode = "idle";
      return;
    }

    if (this.touchMode === "twoFinger" && this.touches.size === 0) {
      const elapsed = performance.now() - this.touchStartedAt;
      if (!this.twoFingerScrolled && elapsed < 320 && this.touchPanDist < 12) {
        this.enqueue([
          { type: "mouseButton", button: "right", down: true },
          { type: "mouseButton", button: "right", down: false },
        ], true);
      }
      this.touchMode = "idle";
      this.touchPanDist = 0;
      this.touchWheelFrac = { x: 0, y: 0 };
      this.twoFingerScrolled = false;
      return;
    }

    if (this.touches.size === 0) {
      this.touchMode = "idle";
    }
  }

  /**
   * 注入 macOS 原生 CGEventTap 拦下的系统快捷键（例如 Ctrl+方向键、Cmd+W/Q/H/M）。
   * 若按下时对应修饰键尚未进入 pressed（如聚焦前已按住 Ctrl / Command），先补发对应的修饰键按下，
   * 避免远端只收到单键。
   */
  injectNativeKey(code: string, down: boolean, modifier: NativeKeyModifier | null) {
    if (!this._interactive || !code) return;
    if (down) {
      if (!this.pressed.size) {
        this.swapForChord = this.shouldSwapCtrlCommand?.() ?? false;
        this.chordUsedNonExempt = false;
      }
      if (!MODIFIERS.has(code) && !this.isCtrlSwapExemptKey(code)) {
        this.chordUsedNonExempt = true;
      }
      const events: InputEvent[] = [];
      if (modifier) {
        const pair = META_KEYS.has(modifier) ? META_KEYS : CTRL_KEYS;
        let held = false;
        for (const k of pair) if (this.pressed.has(k)) { held = true; break; }
        if (!held) {
          const exemptMod =
            this.swapForChord &&
            !this.chordUsedNonExempt &&
            this.isCtrlSwapExemptKey(code) &&
            CTRL_KEYS.has(modifier) &&
            this.pressed.size === 0;
          const modOutgoing = exemptMod ? modifier : this.outgoingCode(modifier);
          this.pressed.set(modifier, modOutgoing);
          events.push({ type: "key", code: modOutgoing, down: true });
        }
      }
      this.applyCtrlSwapExemption(code, events);
      if (!this.pressed.has(code)) {
        const outgoing = this.outgoingCode(code);
        this.pressed.set(code, outgoing);
        events.push({ type: "key", code: outgoing, down: true });
      } else if (code === "CapsLock") {
        // Windows 物理长按 CapsLock 时需要持续透传重复 down，便于 macOS 被控端实时识别长按切换大写锁定
        const outgoing = this.pressed.get(code) ?? this.outgoingCode(code);
        events.push({ type: "key", code: outgoing, down: true });
      }
      if (events.length) this.enqueue(events, true);
    } else {
      const outgoing = this.pressed.get(code);
      if (outgoing !== undefined) {
        this.pressed.delete(code);
        if (!this.pressed.size) this.chordUsedNonExempt = false;
        this.enqueue([{ type: "key", code: outgoing, down: false }], true);
      }
    }
  }
}
