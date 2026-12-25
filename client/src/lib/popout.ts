// 弹出窗口：把对方的一个显示器放到单独的窗口里。本机也有好几个显示器时，一个窗口放到一个显示器上、各自全屏。
//
// 弹出窗口是主窗口用 window.open 打开的同源空白页（about:blank），里面的东西全由主窗口建、主窗口管：
// * 画面的 canvas 照样交给主窗口的 Worker 绘制（console-worker.ts）：解码、连接都还是那一份，不用另外连一次对方。
//   哪一路画面放在哪个窗口里由会话决定（session.ts 的 placeCanvases）；
// * 鼠标键盘由主窗口挂在这个窗口的画面上（会话给每个弹出窗口一个 RemoteInput，见 input.ts）；
// * 工具栏、提示由主窗口的 React 用 portal 渲染进来（PopoutView.tsx），样式表从主窗口复制过来。
//
// 桌面版：Tauri 默认不让网页开新窗口，控制台窗口把 window.open 建成一个普通的 Tauri 窗口（src-tauri/src/popout.rs），
// 放到控制台不在的那个显示器上。它的 label 由这里定、写在网址的 # 后面：全屏、关闭都按它找到窗口（api.popouts）。
//
// 全屏和主窗口一样（actions.ts 的 applyFullscreen）：网页全屏 + 键盘锁定（Win、Alt+Tab 等发给对方）+ 窗口全屏；
// macOS 桌面版只有窗口全屏（弹出窗口用的是系统全屏）。
import { api, type AppWindow, type Platform } from "./api";
import { ApplicationFit } from "./fit";
import { OS } from "./platform";
import {
  computeInitialAppLogicalSize,
  isStandaloneMacApp,
  resolveAdaptiveAppLogicalSize,
  resolveRemoteAppLogicalSize,
} from "./session-app";
import { watchVisibility } from "./visibility";
import { loadAppWindowArea, recordAppWindowSize } from "./workspaces";

/** 等弹出窗口的空白页准备好最多这么久 */
const READY_TIMEOUT_MS = 5000;
const READY_POLL_MS = 20;
/** 隔这么久看一下窗口是不是被关掉了（关掉 Tauri 窗口时网页不一定收得到 pagehide） */
const CLOSED_CHECK_MS = 500;
/** 窗口大小停下来这么久再问它是不是还全屏（macOS 进出系统全屏有动画） */
const FULLSCREEN_CHECK_MS = 250;
/** 自己刚进 / 出全屏这么久之内不按窗口大小的变化改全屏的状态（窗口还在变） */
const FULLSCREEN_SETTLE_MS = 1500;
/** 用户手动拖拽改变远程应用窗口大小停下这么久后，记入本机每应用记忆面积 */
const USER_RESIZE_DEBOUNCE_MS = 250;
/** 程序主动打开或 fitApplication 调整窗口后的静默保护期，期间 Resize 不算用户手拖 */
const PROGRAMMATIC_RESIZE_GUARD_MS = 450;
/** 判定用户真实手动拖拽的最小逻辑尺寸变化阈值（忽略 DPI / 亚像素舍入抖动） */
const USER_RESIZE_MIN_DELTA_PT = 3;

// macOS 桌面版只用窗口全屏（见 actions.ts 的 WEB_FULLSCREEN）
const WEB_FULLSCREEN = !(api.kind === "desktop" && OS === "mac");

type KeyboardLock = { lock?: (codes?: string[]) => Promise<void>; unlock?: () => void };

let seq = 0;
/** 开着的弹出窗口：主窗口关掉、刷新时一起关（网页版；桌面版控制台关掉时 Rust 那边也会关） */
const opened = new Set<Popout>();
if (typeof window !== "undefined") {
  window.addEventListener("pagehide", () => {
    for (const p of [...opened]) p.close();
  });
}

export class Popout {
  /** 窗口的名字（window.open 的 target）；桌面版也是 Tauri 窗口的 label */
  readonly label: string;
  /** 是否为手机悬浮小窗（PiP） */
  readonly isPhone: boolean;
  /** 是否为远程应用的独立子窗口（`预览` / `图片查看器` / 设置窗） */
  readonly isChild: boolean;
  private readonly isApp: boolean;
  readonly win: Window;
  /** 下面这些在准备好（onReady）之后才有 */
  doc!: Document;
  /** 铺满窗口：画面 + 工具栏。全屏时加上 immersive */
  root!: HTMLDivElement;
  /** 画面的显示区域 */
  host!: HTMLDivElement;
  /** 包着画面的 canvas：键盘焦点、鼠标事件、锁定指针都在它上面 */
  screen!: HTMLDivElement;
  /** 顶部工具栏、提示：React 用 portal 渲染到这里 */
  ui!: HTMLDivElement;
  /** 手机小窗底部导航栏容器（与 stage 为兄弟节点，绝不遮挡视频像素或干扰 ResizeObserver） */
  bottomUi!: HTMLDivElement;

  ready = false;
  loadTimedOut = false;
  closed = false;
  fullscreen = false;
  alwaysOnTop = false;
  hidden = false;

  /** 准备好了：可以往里面放 canvas 了 */
  onReady: (() => void) | null = null;
  /** 窗口关掉了（用户关的，或者 close） */
  onClosed: (() => void) | null = null;
  /** 画面的显示区域变了（窗口大小、全屏、所在显示器的缩放） */
  onResize: (() => void) | null = null;
  /** 最小化或还原，不等于关闭。 */
  onVisibilityChange: (() => void) | null = null;
  /** 全屏变了（界面刷新） */
  onChange: (() => void) | null = null;

  private readonly abort = new AbortController();
  private closedTimer: ReturnType<typeof setInterval> | undefined;
  private fsTimer: ReturnType<typeof setTimeout> | undefined;
  private userResizeTimer: ReturnType<typeof setTimeout> | undefined;
  /** 最近一次自己进 / 出全屏的时刻 */
  private fsAt = -Infinity;
  private ignoreUserResizeUntil = -Infinity;
  private fittingDepth = 0;
  private appDeviceCode: string | null = null;
  private appTitle = "";
  private preferredLogicalArea: number | null = null;
  private userZoomed = false;
  private lastCommittedLogicalSize: { w: number; h: number } | null = null;
  /** 最近一次量到的显示区域（窗口最小化时量不到） */
  private lastViewport: { w: number; h: number } | null = null;
  private readonly appFit = new ApplicationFit();

  private suppressManualResize(durationMs = PROGRAMMATIC_RESIZE_GUARD_MS) {
    this.ignoreUserResizeUntil = Math.max(this.ignoreUserResizeUntil, performance.now() + durationMs);
    clearTimeout(this.userResizeTimer);
    this.userResizeTimer = undefined;
  }

  private snapshotCommittedLogicalSize() {
    if (!this.ready || this.closed) return;
    const r = this.host.getBoundingClientRect();
    if (r.width >= 120 && r.height >= 120) {
      this.lastCommittedLogicalSize = { w: r.width, h: r.height };
    }
  }

  async fitApplication(
    frameW: number,
    frameH: number,
    appWindow?: AppWindow | null,
    hostPlatform?: Platform | null,
  ) {
    if (!api.popouts?.fitApplication || this.closed || !this.ready || this.fullscreen || this.hidden) return;
    if (appWindow?.title) this.appTitle = appWindow.title;
    const target = appWindow
      ? resolveAdaptiveAppLogicalSize({
          appWindow,
          hostPlatform: hostPlatform ?? null,
          frameW,
          frameH,
          child: this.isChild,
          preferredArea: this.preferredLogicalArea,
        })
      : frameW > 0 && frameH > 0
        ? { width: frameW, height: frameH }
        : null;
    if (!target || target.width <= 0 || target.height <= 0) return;
    let next = this.appFit.request(target.width, target.height);
    while (next) {
      if (this.closed || this.fullscreen || this.hidden) {
        this.appFit.finish(false);
        return;
      }
      this.fittingDepth++;
      this.suppressManualResize();
      try {
        await api.popouts.fitApplication(this.label, next[0], next[1], this.userZoomed);
        this.snapshotCommittedLogicalSize();
        next = this.appFit.finish(true);
      } catch (error) {
        console.warn("cannot fit application window", error);
        next = this.appFit.finish(false);
      } finally {
        this.fittingDepth = Math.max(0, this.fittingDepth - 1);
        this.suppressManualResize();
      }
    }
  }

  private constructor(
    label: string,
    isPhone: boolean,
    isApp: boolean,
    isChild: boolean,
    win: Window,
    title: string,
  ) {
    this.label = label;
    this.isPhone = isPhone;
    this.isApp = isApp;
    this.isChild = isChild;
    this.win = win;
    this.appTitle = title;
    this.suppressManualResize();
    opened.add(this);
    this.closedTimer = setInterval(() => this.checkClosed(), CLOSED_CHECK_MS);
    this.waitReady(title);
  }

  /**
   * 打开一个弹出窗口（要在用户操作里调用：浏览器只在点击这类操作里让开新窗口）。打不开（被拦住了）时为 null。
   * 返回时还没准备好，准备好了调用 onReady
   */
  static open(
    title: string,
    opts?: {
      phone?: boolean;
      application?: boolean;
      child?: boolean;
      width?: number;
      height?: number;
      scalePercent?: number | null;
      hostPlatform?: Platform | null;
      deviceCode?: string;
      appTitle?: string;
    },
  ): Popout | null {
    const isPhone = Boolean(opts?.phone);
    const isApp = Boolean(opts?.application);
    const isChild = isApp && Boolean(opts?.child);
    let initApp: { width: number; height: number; area: number; remembered: boolean } | null = null;
    let savedArea: number | null = null;
    if (isApp && opts?.width && opts?.height && opts.width > 0 && opts.height > 0) {
      const remoteLogical = resolveRemoteAppLogicalSize(
        {
          width: opts.width,
          height: opts.height,
          scale_percent: opts.scalePercent,
        },
        opts.hostPlatform ?? null,
      );
      const lookupTitle = opts.appTitle || title;
      savedArea =
        !isChild && opts.deviceCode && lookupTitle
          ? loadAppWindowArea(opts.deviceCode, lookupTitle)
          : null;
      initApp = computeInitialAppLogicalSize({
        remoteLogicalW: remoteLogical.width,
        remoteLogicalH: remoteLogical.height,
        child: isChild,
        savedArea,
        workArea:
          api.kind === "desktop"
            ? null
            : { width: screen.availWidth, height: screen.availHeight },
      });
    }
    const prefix = isPhone
      ? "popout-phone-"
      : isApp
        ? isChild
          ? "popout-app-child-"
          : initApp?.remembered
            ? "popout-app-saved-"
            : "popout-app-"
        : "popout-";
    const label = `${prefix}${Date.now().toString(36)}-${(seq++).toString(36)}`;
    // 桌面版：位置大小由 Rust 按目标显示器的 work_area 与 DPI 精确约束；网页版：按目标逻辑尺寸或主窗口比例打开
    const webW = opts?.width ?? Math.round(window.outerWidth * 0.8);
    const webH = opts?.height ?? Math.round(window.outerHeight * 0.8);
    let features =
      api.kind === "desktop"
        ? "popup"
        : `popup,width=${webW},height=${webH}`;
    if (initApp) {
      features = `popup,width=${Math.max(120, Math.round(initApp.width))},height=${Math.max(120, Math.round(initApp.height))}`;
    }
    let win: Window | null = null;
    try {
      const target = isStandaloneMacApp(isApp, OS, api.kind)
        ? new URL(`/app-window.html?${label}`, window.location.href).href
        : `about:blank#${label}`;
      win = window.open(target, label, features);
    } catch (e) {
      console.warn("can't open a popout window", e);
    }
    if (!win) return null;
    const popout = new Popout(label, isPhone, isApp, isChild, win, title);
    popout.appDeviceCode = opts?.deviceCode ?? null;
    popout.appTitle = opts?.appTitle || title;
    if (initApp) {
      if (api.kind === "desktop") popout.appFit.seed(initApp.width, initApp.height);
      if (initApp.remembered) {
        popout.preferredLogicalArea = initApp.area;
        popout.userZoomed = true;
      }
    }
    return popout;
  }

  /** 等新窗口的空白页加载完（WebView 新建的窗口可能还要再导航一次到 about:blank#label，在那之前放进去的东西会被冲掉） */
  private waitReady(title: string) {
    const start = performance.now();
    const tick = () => {
      if (this.closed) return;
      let ok = false;
      try {
        const { location, document: doc } = this.win;
        const appPage = location.pathname === "/app-window.html"
          && location.search === `?${this.label}`
          && doc.documentElement.hasAttribute("data-airhand-app-window");
        ok = (appPage || location.href.endsWith(`#${this.label}`)) && doc.readyState === "complete";
      } catch {
        // 还没好
      }
      if (ok) return this.build(title);
      if (performance.now() - start > READY_TIMEOUT_MS) {
        this.loadTimedOut = true;
        console.warn("the popout window didn't load");
        this.close();
        return;
      }
      setTimeout(tick, READY_POLL_MS);
    };
    // 第一次也不在这里马上看：空白页可能已经好了，调用的地方还没设好 onReady
    setTimeout(tick, 0);
  }

  private build(title: string) {
    const win = this.win;
    const doc = win.document;
    this.doc = doc;
    doc.title = title;
    const html = doc.documentElement;
    html.lang = document.documentElement.lang;
    // 系统的 class（样式里有区分）；主窗口别的状态（最大化等）和这里无关
    for (const c of document.documentElement.classList) if (c.startsWith("os-")) html.classList.add(c);
    // 只是看画面的窗口：不管主窗口是浅色还是深色，都用深色（窗口本身也是深色的，见 src-tauri/src/popout.rs）
    html.dataset.theme = "dark";
    html.style.colorScheme = "dark";
    // 样式表：开发时是 <style>，打包后是 <link>（相对地址：换成绝对的，空白页的基准地址不一定是主窗口的）
    for (const el of document.head.querySelectorAll('style, link[rel="stylesheet"]')) {
      const copy = doc.importNode(el, true);
      if (el instanceof HTMLLinkElement) (copy as HTMLLinkElement).href = el.href;
      doc.head.appendChild(copy);
    }
    const div = (cls: string) => {
      const d = doc.createElement("div");
      d.className = cls;
      return d;
    };
    this.root = div(this.isPhone ? "popout popout-phone" : "popout");
    const stage = div("stage popout-stage");
    this.host = div("canvas-host");
    this.screen = div("remote-screen");
    this.screen.tabIndex = 0;
    this.ui = div("popout-ui");
    this.bottomUi = div("popout-bottom-ui");
    this.host.appendChild(this.screen);
    stage.appendChild(this.host);
    this.root.append(this.ui, stage, this.bottomUi);
    doc.body.appendChild(this.root);

    const signal = this.abort.signal;
    if (isStandaloneMacApp(this.label.startsWith("popout-app-"), html.classList.contains("os-mac") ? "mac" : "", api.kind)) {
      const grip = div("application-drag");
      this.root.appendChild(grip);
      grip.addEventListener("mousedown", (event) => {
        if (event.button !== 0 || this.fullscreen) return;
        event.preventDefault();
        void api.popouts?.dragApplication?.(this.label).catch(error => console.warn("cannot move application", error));
      }, { signal });
      win.addEventListener("keydown", (e) => {
        if (e.metaKey && !e.altKey && !e.ctrlKey && !e.shiftKey && e.code === "KeyW") {
          e.preventDefault();
          e.stopPropagation();
          this.close();
        }
      }, { capture: true, signal });
    }
    const unVisibility = watchVisibility(
      doc,
      (hidden) => {
        this.hidden = hidden;
        this.suppressManualResize();
        this.onVisibilityChange?.();
      },
      api.frame?.visibilityWindow(this.label),
    );
    signal.addEventListener("abort", unVisibility, { once: true });
    // 显示区域变了：用这个窗口自己的 ResizeObserver（观察的是它的网页）
    const Observer = (win as unknown as typeof globalThis).ResizeObserver;
    const observer = new Observer(() => {
      this.onResize?.();
      this.scheduleUserResizeCommit();
    });
    observer.observe(this.host);
    signal.addEventListener("abort", () => observer.disconnect());
    this.watchDpr();
    win.addEventListener(
      "resize",
      () => {
        this.scheduleFullscreenCheck();
        this.scheduleUserResizeCommit();
      },
      { signal },
    );
    // 网页全屏被浏览器退出了（例如长按 Esc）：窗口也退出
    doc.addEventListener(
      "fullscreenchange",
      () => {
        if (WEB_FULLSCREEN && this.fullscreen && !doc.fullscreenElement) void this.setFullscreen(false);
      },
      { signal },
    );
    // 和主窗口一样屏蔽 WebView 自带的刷新 / 查找 / 打印等快捷键（画面有焦点时按键都发给对方，到不了这里）
    win.addEventListener(
      "keydown",
      (e) => {
        if (e.key === "F5" || ((e.ctrlKey || e.metaKey) && ["r", "p", "f", "g", "j", "u"].includes(e.key.toLowerCase()))) {
          e.preventDefault();
        }
      },
      { signal },
    );
    win.addEventListener("contextmenu", (e) => e.preventDefault(), { signal });
    // 拖进来的文件不让浏览器打开（会把这一页换掉）
    win.addEventListener("dragover", (e) => e.preventDefault(), { signal });
    win.addEventListener("drop", (e) => e.preventDefault(), { signal });
    // 窗口重新获得焦点（Cmd+Tab / 点标题栏 / Tauri set_focus 异步生效）时，若焦点停在 body 上则立刻交给画面接收键盘
    win.addEventListener("focus", () => this.focusScreen(), { signal });
    win.addEventListener("pagehide", () => this.checkClosed(true), { signal });

    this.ready = true;
    this.snapshotCommittedLogicalSize();
    this.suppressManualResize();
    this.onReady?.();
  }

  /** 所在显示器的缩放变了（拖到另一个显示器上）：显示区域的设备像素跟着变，CSS 大小可能没变 */
  private watchDpr() {
    if (this.closed) return;
    const mq = this.win.matchMedia(`(resolution: ${this.win.devicePixelRatio}dppx)`);
    mq.addEventListener(
      "change",
      () => {
        this.suppressManualResize();
        this.onResize?.();
        this.watchDpr();
      },
      { once: true, signal: this.abort.signal },
    );
  }

  /** 窗口关掉了、或者网页被换掉了（放进去的东西都没了）就算关掉了。`gone`：网页正在被卸载 */
  private checkClosed(gone = false) {
    if (this.closed) return;
    let replaced = false;
    try {
      replaced = this.ready && this.win.document !== this.doc;
    } catch {
      replaced = true;
    }
    if (gone || this.win.closed || replaced) this.close();
  }

  /** 显示区域（设备像素）；量不到（例如最小化了）时是上一次的 */
  get viewport(): { w: number; h: number } | null {
    if (!this.ready || this.closed) return this.lastViewport;
    const r = this.host.getBoundingClientRect();
    const dpr = this.dpr;
    if (r.width > 0 && r.height > 0) this.lastViewport = { w: Math.round(r.width * dpr), h: Math.round(r.height * dpr) };
    return this.lastViewport;
  }

  /** 这个窗口的设备像素比例（所在显示器的缩放，可能和主窗口不一样） */
  get dpr(): number {
    return this.win.devicePixelRatio || 1;
  }

  setTitle(title: string) {
    if (this.ready && !this.closed && this.doc.title !== title) this.doc.title = title;
  }

  /** 把键盘焦点交还给画面（仅在焦点未停留在工具栏按钮/输入框等交互控件上时生效） */
  focusScreen() {
    if (!this.ready || this.closed) return;
    const active = this.doc.activeElement;
    if (!active || active === this.doc.body || active === this.doc.documentElement || active === this.screen) {
      this.screen.focus({ preventScroll: true });
    }
  }

  /** 切到这个窗口（桌面版由 Rust 把窗口拿到前面：网页里的 window.focus() 不一定管用） */
  focus() {
    if (this.closed) return;
    if (api.popouts) {
      void api.popouts
        .focus(this.label)
        .catch(() => this.win.focus())
        .finally(() => {
          if (this.ready && !this.closed && !this.screen.contains(this.doc.activeElement)) {
            this.screen.focus({ preventScroll: true });
          }
        });
    } else {
      this.win.focus();
    }
    if (this.ready && !this.screen.contains(this.doc.activeElement)) this.screen.focus({ preventScroll: true });
  }

  /** 切换弹出窗口置顶显示（仅桌面版） */
  async setAlwaysOnTop(on: boolean) {
    if (!this.ready || this.closed || !api.popouts?.setAlwaysOnTop) return;
    try {
      await api.popouts.setAlwaysOnTop(this.label, on);
      if (this.closed) return;
      this.alwaysOnTop = on;
      this.onChange?.();
      this.screen.focus({ preventScroll: true });
    } catch {
      /* ignore */
    }
  }

  /** 按手机实时画面的竖屏/横屏比例调整手机小窗尺寸 */
  async fitPhoneAspect(videoW: number, videoH: number, alwaysOnTop?: boolean) {
    if (!this.isPhone || !this.ready || this.closed || !api.popouts?.configurePhone) return;
    if (videoW <= 0 || videoH <= 0) return;
    const landscape = videoW > videoH;
    const chromeH = 38 + 44; // top popout-bar + bottom 3-key nav bar
    let targetW: number;
    let targetH: number;
    if (landscape) {
      targetW = 680;
      targetH = Math.round((targetW * videoH) / videoW) + chromeH;
    } else {
      const contentH = 700;
      targetW = Math.round((contentH * videoW) / videoH);
      targetW = Math.max(300, Math.min(440, targetW));
      targetH = Math.round((targetW * videoH) / videoW) + chromeH;
    }
    try {
      await api.popouts.configurePhone(this.label, targetW, targetH, alwaysOnTop);
      if (typeof alwaysOnTop === "boolean" && !this.closed) {
        this.alwaysOnTop = alwaysOnTop;
        this.onChange?.();
      }
    } catch {
      /* ignore */
    }
  }

  /** 进入 / 退出全屏（网页全屏 + 键盘锁定 + 窗口全屏）。要进入时在这个窗口里的点击里调用 */
  async setFullscreen(on: boolean) {
    if (!this.ready || this.closed) return;
    this.fsAt = performance.now();
    this.suppressManualResize(FULLSCREEN_SETTLE_MS);
    this.applyFullscreenFlag(on);
    const doc = this.doc;
    const keyboard = (this.win.navigator as Navigator & { keyboard?: KeyboardLock }).keyboard;
    if (WEB_FULLSCREEN && on) {
      // 先进入网页全屏（键盘锁定的前提），再让窗口全屏
      if (!doc.fullscreenElement) await doc.documentElement.requestFullscreen?.().catch(() => {});
      await keyboard?.lock?.().catch(() => {});
    } else if (WEB_FULLSCREEN) {
      keyboard?.unlock?.();
      if (doc.fullscreenElement) await doc.exitFullscreen().catch(() => {});
    }
    if (this.closed) return;
    await api.popouts?.setFullscreen(this.label, on).catch(() => {});
    this.fsAt = performance.now();
    this.suppressManualResize(FULLSCREEN_SETTLE_MS);
    this.screen.focus({ preventScroll: true });
  }

  private applyFullscreenFlag(on: boolean) {
    if (this.fullscreen === on) return;
    this.fullscreen = on;
    this.suppressManualResize(FULLSCREEN_SETTLE_MS);
    this.root.classList.toggle("immersive", on);
    this.onChange?.();
  }

  private scheduleUserResizeCommit() {
    if (
      !this.isApp ||
      !this.ready ||
      this.closed ||
      this.fullscreen ||
      this.hidden ||
      this.fittingDepth > 0 ||
      performance.now() < this.ignoreUserResizeUntil ||
      performance.now() - this.fsAt < FULLSCREEN_SETTLE_MS
    ) {
      return;
    }
    clearTimeout(this.userResizeTimer);
    this.userResizeTimer = setTimeout(() => {
      this.userResizeTimer = undefined;
      void this.commitUserResize();
    }, USER_RESIZE_DEBOUNCE_MS);
  }

  private async commitUserResize() {
    if (
      !this.isApp ||
      !this.ready ||
      this.closed ||
      this.fullscreen ||
      this.hidden ||
      this.fittingDepth > 0 ||
      performance.now() < this.ignoreUserResizeUntil ||
      performance.now() - this.fsAt < FULLSCREEN_SETTLE_MS
    ) {
      return;
    }
    if (api.popouts?.isFullscreen) {
      const nativeFs = await api.popouts.isFullscreen(this.label).catch(() => false);
      if (nativeFs || this.closed || this.fullscreen || this.hidden || this.fittingDepth > 0) return;
    }
    const r = this.host.getBoundingClientRect();
    if (!(r.width >= 120 && r.height >= 120)) return;
    const prev = this.lastCommittedLogicalSize;
    if (
      prev &&
      Math.abs(r.width - prev.w) < USER_RESIZE_MIN_DELTA_PT &&
      Math.abs(r.height - prev.h) < USER_RESIZE_MIN_DELTA_PT
    ) {
      return;
    }
    this.lastCommittedLogicalSize = { w: r.width, h: r.height };
    this.preferredLogicalArea = r.width * r.height;
    this.userZoomed = true;
    this.appFit.seed(r.width, r.height);
    if (!this.isChild && this.appDeviceCode && this.appTitle) {
      recordAppWindowSize(this.appDeviceCode, this.appTitle, r.width, r.height);
    }
  }

  /**
   * 窗口大小变了：可能被系统退出了全屏（macOS 的绿色按钮、菜单），或者被系统放进了全屏，跟着改。
   * 网页版只有网页全屏，看 fullscreenchange
   */
  private scheduleFullscreenCheck() {
    const frames = api.popouts;
    if (!frames) return;
    clearTimeout(this.fsTimer);
    this.fsTimer = setTimeout(() => {
      if (this.closed || performance.now() - this.fsAt < FULLSCREEN_SETTLE_MS) return;
      void frames.isFullscreen(this.label).then((on) => {
        if (this.closed || on === this.fullscreen || performance.now() - this.fsAt < FULLSCREEN_SETTLE_MS) return;
        if (on) this.applyFullscreenFlag(true);
        else void this.setFullscreen(false);
      });
    }, FULLSCREEN_CHECK_MS);
  }

  /** 关掉窗口（之后调用 onClosed）。可以重复调用 */
  close() {
    if (this.closed) return;
    this.closed = true;
    opened.delete(this);
    clearInterval(this.closedTimer);
    clearTimeout(this.fsTimer);
    clearTimeout(this.userResizeTimer);
    this.abort.abort();
    if (!this.win.closed) {
      if (api.popouts) void api.popouts.close(this.label).catch(() => this.win.close());
      else this.win.close();
    }
    this.onClosed?.();
  }
}
