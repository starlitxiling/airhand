// 本机的手柄：用浏览器的 Gamepad API 读，变成发给被控端的手柄输入（见 airhand_proto::session 的"手柄"）。
// 被控端为每个手柄插上一个虚拟的 Xbox 360 手柄，游戏让它震动时这里的手柄跟着震。
//
// * 整个网页一个 GamepadHub（navigator.getGamepads 是全局的），手柄交给当前在操作的会话（正在查看、画面可以操作，
//   见 session.ts 的 syncGamepads）：同一时刻只有一个会话收到手柄。不再交给一个会话之前，先让它把按着的手柄放回原位
//   （之后这里的变化它收不到；控制端服务还会把按着的隔一会儿再告诉它一次，见 airhand_link 的 controller::queue）。
//   换了会话时，新的会话先收到一遍所有手柄的完整状态，以及空着的编号的"拔掉了"（它可能还以为插着）；
// * 手柄的编号（pad，0..MAX_PADS-1）：先接上的用小的，拔掉之后它的编号空出来给下一个；
// * 按 W3C 的标准布局（mapping "standard"）对应到 XInput：按钮的顺序、扳机是按钮 6 和 7 的 value、摇杆 Y 向下为正
//   （XInput 向上为正，要反过来）。不是标准布局的手柄照同样的顺序猜；
// * 只在变了的时候发，摇杆的变化不到 STICK_STEP 不算（摇杆放着不动时读数也在跳，不然就会一直发）。按钮变了马上发；
//   只是摇杆、扳机变了和鼠标移动一样合并着发（见 input.ts 的 enqueue）。浏览器只在网页可见时更新手柄，
//   每 POLL_MS 读一次（标签页在后台时定时器慢下来，那时也不是在操作的会话）；
// * 震动：vibrationActuator.playEffect("dual-rumble")。网页的震动要给时长（Chrome 最多 5 秒），XInput 的震动一直持续到
//   下一次设置，所以震着的时候每 RUMBLE_REFRESH_MS 重新放一次；换了会话、拔掉手柄时停下。
import type { InputEvent } from "./api";

/** 最多同时接几个手柄（airhand_proto::session::MAX_GAMEPADS） */
export const MAX_PADS = 4;
/** 多久读一次手柄（毫秒） */
const POLL_MS = 4;
/** 摇杆变化不到这么多（-32768..32767 里）不算变了：约 0.2%，比手柄自己的噪声大，游戏也看不出 */
export const STICK_STEP = 64;
/** 网页的一次震动放多久（毫秒；Chrome 最多 5000） */
const RUMBLE_MS = 5000;
/** 震着的时候隔多久重新放一次（赶在上一次放完之前） */
const RUMBLE_REFRESH_MS = 4000;

/** XInput 的按钮位（airhand_proto::session::gamepad_buttons） */
export const BUTTONS = {
  dpadUp: 0x0001,
  dpadDown: 0x0002,
  dpadLeft: 0x0004,
  dpadRight: 0x0008,
  start: 0x0010,
  back: 0x0020,
  leftThumb: 0x0040,
  rightThumb: 0x0080,
  leftShoulder: 0x0100,
  rightShoulder: 0x0200,
  guide: 0x0400,
  a: 0x1000,
  b: 0x2000,
  x: 0x4000,
  y: 0x8000,
} as const;

/** 标准布局里第 i 个按钮是 XInput 的哪个按钮（6、7 是扳机，不是按钮） */
const STANDARD: (number | null)[] = [
  BUTTONS.a, BUTTONS.b, BUTTONS.x, BUTTONS.y,
  BUTTONS.leftShoulder, BUTTONS.rightShoulder,
  null, null,
  BUTTONS.back, BUTTONS.start,
  BUTTONS.leftThumb, BUTTONS.rightThumb,
  BUTTONS.dpadUp, BUTTONS.dpadDown, BUTTONS.dpadLeft, BUTTONS.dpadRight,
  BUTTONS.guide,
];

/** 一个手柄现在的样子（XInput 的格式，同 InputEvent 的 gamepad） */
export interface PadState {
  buttons: number;
  leftTrigger: number;
  rightTrigger: number;
  leftX: number;
  leftY: number;
  rightX: number;
  rightY: number;
}

/** 原位：什么也没按，摇杆在正中 */
const REST: PadState = { buttons: 0, leftTrigger: 0, rightTrigger: 0, leftX: 0, leftY: 0, rightX: 0, rightY: 0 };

const atRest = (s: PadState) => (Object.keys(REST) as (keyof PadState)[]).every((k) => s[k] === 0);

type ButtonLike = Pick<GamepadButton, "pressed" | "value">;

/** -1..1 → -32768..32767 */
function stick(v: number | undefined): number {
  const x = Math.max(-1, Math.min(1, Number.isFinite(v) ? (v as number) : 0));
  // 不要 -0（JSON 里一样，比较时却不一样）
  return Math.round(x < 0 ? x * 32768 : x * 32767) || 0;
}

/** 扳机：0..1 → 0..255（只报按下没有、没有 value 的当作按到底） */
function trigger(b: ButtonLike | undefined): number {
  if (!b) return 0;
  const v = Number.isFinite(b.value) && b.value > 0 ? b.value : b.pressed ? 1 : 0;
  return Math.round(Math.max(0, Math.min(1, v)) * 255);
}

/** 按标准布局读一个手柄（见文件开头） */
export function readPad(gp: { buttons: readonly ButtonLike[]; axes: readonly number[] }): PadState {
  let buttons = 0;
  STANDARD.forEach((bit, i) => {
    if (bit !== null && gp.buttons[i]?.pressed) buttons |= bit;
  });
  return {
    buttons,
    leftTrigger: trigger(gp.buttons[6]),
    rightTrigger: trigger(gp.buttons[7]),
    leftX: stick(gp.axes[0]),
    // 网页的 Y 向下为正，XInput 向上为正；-(-32768) 超出范围，stick 里会截到 32767
    leftY: stick(-(gp.axes[1] ?? 0)),
    rightX: stick(gp.axes[2]),
    rightY: stick(-(gp.axes[3] ?? 0)),
  };
}

const AXES = ["leftX", "leftY", "rightX", "rightY"] as const;

/** 和上次发的比，值不值得再发一次：按钮、扳机变了，或者摇杆动了至少 STICK_STEP（回到正中间也算） */
export function changed(prev: PadState | null, next: PadState): boolean {
  if (!prev) return true;
  if (prev.buttons !== next.buttons || prev.leftTrigger !== next.leftTrigger || prev.rightTrigger !== next.rightTrigger) {
    return true;
  }
  return AXES.some((k) => Math.abs(prev[k] - next[k]) >= STICK_STEP || ((prev[k] === 0) !== (next[k] === 0)));
}

/** 发给被控端的手柄输入（是 0 的字段不写） */
export function padEvent(pad: number, s: PadState): InputEvent {
  const e: InputEvent & { type: "gamepad" } = { type: "gamepad", pad };
  if (s.buttons) e.buttons = s.buttons;
  if (s.leftTrigger) e.leftTrigger = s.leftTrigger;
  if (s.rightTrigger) e.rightTrigger = s.rightTrigger;
  for (const k of AXES) if (s[k]) e[k] = s[k];
  return e;
}

/** 收手柄输入的会话 */
export interface GamepadTarget {
  /** 手柄的输入。urgent：按钮变了（马上发）；不然和鼠标移动一样合并着发 */
  gamepadInput(events: InputEvent[], urgent: boolean): void;
}

/** 这里接着的一个手柄（界面列出来） */
export interface LocalPad {
  /** 发给对方的编号 */
  pad: number;
  /** 浏览器给的名字（多半带着厂商和型号） */
  name: string;
  /** 能震动 */
  rumble: boolean;
}

/** 浏览器的手柄（测试里是假的） */
export interface Source {
  getGamepads(): readonly (Gamepad | null)[];
}

type Actuator = {
  playEffect?: (type: string, params: Record<string, number>) => Promise<unknown>;
  reset?: () => Promise<unknown>;
};

export class GamepadHub {
  private readonly source: Source | null;
  private target: GamepadTarget | null = null;
  /** 每个编号的手柄是浏览器的第几个（Gamepad.index）；null = 空着 */
  private readonly slots: (number | null)[] = Array(MAX_PADS).fill(null);
  /** 最近发给 target 的状态（换了 target 时清掉：重新发完整的） */
  private readonly sent: (PadState | null)[] = Array(MAX_PADS).fill(null);
  /** 对方要的震动（large、small 0-255）和上次放的时刻 */
  private readonly rumbles: ({ large: number; small: number; at: number } | null)[] = Array(MAX_PADS).fill(null);
  private timer: ReturnType<typeof setInterval> | undefined;
  private readonly listeners = new Set<() => void>();
  /** 接着的手柄变了的计数（React useSyncExternalStore） */
  version = 0;

  constructor(source: Source | null = browserGamepads()) {
    this.source = source;
    if (typeof window !== "undefined" && source) {
      // 浏览器在手柄上按过键之后才说它接上了
      // 拔掉了的要马上告诉正在收手柄的会话（poll 里会说）
      const onChange = () => (this.target ? this.poll() : this.scan());
      window.addEventListener("gamepadconnected", onChange);
      window.addEventListener("gamepaddisconnected", onChange);
    }
  }

  /** 这里接着的手柄（按编号） */
  get pads(): LocalPad[] {
    const out: LocalPad[] = [];
    const all = this.gamepads();
    this.slots.forEach((index, pad) => {
      const gp = index === null ? undefined : all.find((g) => g.index === index);
      if (gp) out.push({ pad, name: gp.id, rumble: !!this.actuator(gp)?.playEffect });
    });
    return out;
  }

  subscribe = (fn: () => void) => {
    this.listeners.add(fn);
    return () => void this.listeners.delete(fn);
  };
  getVersion = () => this.version;

  /** `t` 开始收手柄（同一时刻只有一个）：它先收到所有手柄的完整状态，和空着的编号的"拔掉了" */
  claim(t: GamepadTarget) {
    if (this.target === t) return;
    this.stopRumble();
    this.target = t;
    this.sent.fill(null);
    this.scan();
    const removed: InputEvent[] = [];
    this.slots.forEach((index, pad) => {
      if (index === null) removed.push({ type: "gamepadRemoved", pad });
    });
    if (removed.length) t.gamepadInput(removed, true);
    this.poll();
    this.syncTimer();
  }

  /**
   * `t` 不再收手柄（不在前台了、断开了）：先让对方把按着的手柄放回原位（之后这里的变化它收不到）。
   * 不能只靠画面失去焦点时的 releaseAll：会话不在前台时画面不一定失去了焦点，而且 releaseAll 之后紧接着会重新发
   * 手柄现在的样子（resync）
   */
  release(t: GamepadTarget) {
    if (this.target !== t) return;
    const rest: InputEvent[] = [];
    this.sent.forEach((s, pad) => {
      if (s && !atRest(s)) rest.push(padEvent(pad, REST));
    });
    if (rest.length) t.gamepadInput(rest, true);
    this.stopRumble();
    this.target = null;
    this.syncTimer();
  }

  /** 读手柄的定时器只在有会话收手柄、这里也接着手柄时跑：没有手柄时不用每 POLL_MS 醒一次 */
  private syncTimer() {
    const want = this.target !== null && this.source !== null && this.slots.some((s) => s !== null);
    if (want && this.timer === undefined) {
      this.timer = setInterval(() => this.poll(), POLL_MS);
      // Node（测试）里不要因为它不退出
      (this.timer as { unref?: () => void }).unref?.();
    } else if (!want && this.timer !== undefined) {
      clearInterval(this.timer);
      this.timer = undefined;
    }
  }

  /**
   * 对方把手柄放回了原位（releaseAll）、刚能接手柄了：下次读的时候把所有手柄的完整状态再发一遍（按着不动的不会自己变）
   */
  resync(t: GamepadTarget) {
    if (this.target !== t) return;
    this.slots.forEach((index, pad) => {
      if (index !== null) this.sent[pad] = null;
    });
  }

  /** 被控端让第 pad 个手柄震动（只认现在收手柄的会话的） */
  rumble(from: GamepadTarget, pad: number, large: number, small: number) {
    if (from !== this.target || pad < 0 || pad >= MAX_PADS) return;
    this.rumbles[pad] = large || small ? { large, small, at: -Infinity } : null;
    this.applyRumble(pad, performance.now());
  }

  /** 读一次所有手柄，变了的发给 target */
  poll() {
    if (!this.target) return;
    if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
    const all = this.gamepads();
    const events: InputEvent[] = [];
    let urgent = false;
    this.scan(all);
    // 拔掉了的（这一次、或者浏览器的 gamepaddisconnected 时收回的）：告诉对方
    this.slots.forEach((index, pad) => {
      if (index === null && this.sent[pad]) {
        this.sent[pad] = null;
        this.rumbles[pad] = null;
        events.push({ type: "gamepadRemoved", pad });
        urgent = true;
      }
    });
    const now = performance.now();
    this.slots.forEach((index, pad) => {
      const gp = index === null ? undefined : all.find((g) => g.index === index);
      if (!gp) return;
      const state = readPad(gp);
      const prev = this.sent[pad];
      if (changed(prev, state)) {
        if (!prev || prev.buttons !== state.buttons) urgent = true;
        this.sent[pad] = state;
        events.push(padEvent(pad, state));
      }
      const r = this.rumbles[pad];
      if (r && now - r.at >= RUMBLE_REFRESH_MS) this.applyRumble(pad, now);
    });
    if (events.length) this.target.gamepadInput(events, urgent);
  }

  private gamepads(): Gamepad[] {
    let list: readonly (Gamepad | null)[] = [];
    try {
      list = this.source?.getGamepads() ?? [];
    } catch {
      // 权限策略不允许（例如 iframe 里）
    }
    return list.filter((g): g is Gamepad => !!g && g.connected !== false);
  }

  /** 给新接上的手柄分配编号、收回拔掉的。返回有没有变化 */
  private scan(all = this.gamepads()): boolean {
    let changedAny = false;
    this.slots.forEach((index, pad) => {
      if (index !== null && !all.some((g) => g.index === index)) {
        this.slots[pad] = null;
        changedAny = true;
      }
    });
    for (const gp of all) {
      if (this.slots.includes(gp.index)) continue;
      const free = this.slots.indexOf(null);
      if (free < 0) break;
      this.slots[free] = gp.index;
      changedAny = true;
    }
    if (changedAny) {
      this.version++;
      for (const l of this.listeners) l();
      this.syncTimer();
    }
    return changedAny;
  }

  private actuator(gp: Gamepad): Actuator | null {
    return ((gp as unknown as { vibrationActuator?: Actuator | null }).vibrationActuator ?? null);
  }

  private applyRumble(pad: number, now: number) {
    const index = this.slots[pad];
    const gp = index === null ? undefined : this.gamepads().find((g) => g.index === index);
    const act = gp && this.actuator(gp);
    if (!act?.playEffect) return;
    const r = this.rumbles[pad];
    if (!r) {
      void (act.reset?.() ?? act.playEffect("dual-rumble", { duration: 0, strongMagnitude: 0, weakMagnitude: 0 })).catch(() => {});
      return;
    }
    r.at = now;
    // 新的一次会打断上一次（Chrome 让上一次的 Promise 以 preempted 结束）
    void act
      .playEffect("dual-rumble", { startDelay: 0, duration: RUMBLE_MS, strongMagnitude: r.large / 255, weakMagnitude: r.small / 255 })
      .catch(() => {});
  }

  private stopRumble() {
    this.rumbles.forEach((r, pad) => {
      if (!r) return;
      this.rumbles[pad] = null;
      this.applyRumble(pad, 0);
    });
  }
}

/** 浏览器的手柄（没有 Gamepad API 时为 null） */
function browserGamepads(): Source | null {
  if (typeof navigator === "undefined") return null;
  const nav = navigator as Partial<Source>;
  return typeof nav.getGamepads === "function" ? (navigator as Source) : null;
}

/** 整个网页一个（见文件开头） */
export const gamepads = new GamepadHub();
