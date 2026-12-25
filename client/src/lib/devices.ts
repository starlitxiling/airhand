// "我的设备"的列表操作（纯函数）。保存在 config.toml 的 [[device]] 里（见 Rust 端 devices.rs），
// 每次变化都把整个列表交给 api.saveDevices（见 actions.ts）。
import type { MouseMode, QualitySettings, ResumeToken, SavedDevice, SystemStatusReply } from "./api";

/** 最多保存多少台（与 Rust 端 devices::MAX 相同） */
export const MAX_DEVICES = 50;

/** 控制码显示成 "123 456" */
export const fmtCode = (code: string) => (code.length === 6 ? `${code.slice(0, 3)} ${code.slice(3)}` : code);

/** 6 位数字、不以 0 开头（与 airhand_proto::parse_code 相同） */
export function validControlCode(code: string): boolean {
  return /^[1-9]\d{5}$/.test(code);
}

/** 判断已保存设备的系统是否支持远程应用单窗口采集（Windows / macOS，排除 Android / Linux） */
export function supportsRemoteAppOs(os: string): boolean {
  return /windows|mac|darwin|os\s*x/i.test(os);
}

/** 显示的名字：自己起的名字 > 对方的设备名 > 控制码 */
export const deviceTitle = (d: SavedDevice) => d.alias?.trim() || d.name.trim() || fmtCode(d.code);

/** 最近连过的在前面 */
export const sortDevices = (list: SavedDevice[]) => [...list].sort((a, b) => b.lastUsed - a.lastUsed);

/** 规范化 MAC 地址为大写 AA:BB:CC:DD:EE:FF；支持冒号、连字符、点分（Cisco）及纯 12 位十六进制，非法返回 null */
export function normalizeMac(raw: string): string | null {
  const s = raw.trim();
  if (
    !/^([0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}$/.test(s) &&
    !/^([0-9a-fA-F]{2}-){5}[0-9a-fA-F]{2}$/.test(s) &&
    !/^([0-9a-fA-F]{4}\.){2}[0-9a-fA-F]{4}$/.test(s) &&
    !/^[0-9a-fA-F]{12}$/.test(s)
  ) {
    return null;
  }
  const hex = s.replace(/[:.-]/g, "").toUpperCase();
  return `${hex.slice(0, 2)}:${hex.slice(2, 4)}:${hex.slice(4, 6)}:${hex.slice(6, 8)}:${hex.slice(8, 10)}:${hex.slice(10, 12)}`;
}

/** 连上了：记下（或更新）这台电脑。自己起的名字保留，对方的名字、系统、凭证、画质、鼠标模式用这次的 */
export function remember(
  list: SavedDevice[],
  seen: {
    code: string;
    server?: string;
    name: string;
    os: string;
    resume: ResumeToken | null;
    quality: QualitySettings | null;
    hostKey?: string | null;
    mouse?: MouseMode | null;
    swapCtrlCommand?: boolean;
    invertScroll?: boolean;
    autoPrivacy?: boolean;
    lockOnDisconnect?: boolean;
    muteHostAudio?: boolean;
    autoUnlock?: boolean;
    mac?: string;
  },
  now: number,
): SavedDevice[] {
  const old = list.find((d) => d.code === seen.code);
  const swapCtrlCommand = seen.swapCtrlCommand ?? old?.swapCtrlCommand;
  const invertScroll = seen.invertScroll ?? old?.invertScroll;
  const autoPrivacy = seen.autoPrivacy ?? old?.autoPrivacy;
  const lockOnDisconnect = seen.lockOnDisconnect ?? old?.lockOnDisconnect;
  const muteHostAudio = seen.muteHostAudio ?? old?.muteHostAudio;
  const autoUnlock = seen.autoUnlock ?? old?.autoUnlock;
  const rawMac = seen.mac !== undefined ? seen.mac : old?.mac;
  const mac = rawMac !== undefined ? (normalizeMac(rawMac) ?? undefined) : undefined;
  const server = seen.server ?? old?.server;
  const d: SavedDevice = {
    code: seen.code,
    ...(server !== undefined ? { server } : {}),
    alias: old?.alias ?? null,
    name: seen.name.trim() || old?.name || "",
    os: seen.os.trim() || old?.os || "",
    resume: seen.resume ?? old?.resume ?? null,
    lastUsed: now,
    quality: seen.quality ?? old?.quality ?? null,
    mouse: seen.mouse ?? old?.mouse ?? null,
    ...(swapCtrlCommand !== undefined ? { swapCtrlCommand } : {}),
    ...(invertScroll !== undefined ? { invertScroll } : {}),
    ...(autoPrivacy !== undefined ? { autoPrivacy } : {}),
    ...(lockOnDisconnect !== undefined ? { lockOnDisconnect } : {}),
    ...(muteHostAudio !== undefined ? { muteHostAudio } : {}),
    ...(autoUnlock !== undefined ? { autoUnlock } : {}),
    ...(mac !== undefined ? { mac } : {}),
    // 对方的公钥：连上时确认过的（第一次连上、或者用户信任了新的身份）代替旧的
    hostKey: seen.hostKey ?? old?.hostKey ?? null,
  };
  return sortDevices([d, ...list.filter((x) => x.code !== seen.code)]).slice(0, MAX_DEVICES);
}

/** 更新设备名或会话偏好（列表里没有就什么也不变） */
export function patchDevice(
  list: SavedDevice[],
  code: string,
  patch: Partial<Pick<SavedDevice, "alias" | "quality" | "mouse" | "swapCtrlCommand" | "invertScroll" | "autoPrivacy" | "lockOnDisconnect" | "muteHostAudio" | "autoUnlock" | "mac">>,
) {
  if (!list.some((d) => d.code === code)) return list;
  return list.map((d) => (d.code === code ? { ...d, ...patch } : d));
}

/** 设置或清除设备的 WOL MAC 地址（空串 / undefined 表示清除；格式不合法时保持不变并返回 ok: false） */
export function setDeviceMac(
  list: SavedDevice[],
  code: string,
  raw: string | undefined,
): { list: SavedDevice[]; ok: boolean } {
  if (!list.some((d) => d.code === code)) return { list, ok: false };
  const trimmed = raw?.trim() ?? "";
  if (!trimmed) {
    return {
      list: list.map((d) => {
        if (d.code !== code) return d;
        const next = { ...d };
        delete next.mac;
        return next;
      }),
      ok: true,
    };
  }
  const mac = normalizeMac(trimmed);
  if (!mac) return { list, ok: false };
  return { list: patchDevice(list, code, { mac }), ok: true };
}

/** 判断规范化后的 MAC 地址是否为有效单播物理地址（排除全零、广播与多播） */
export function isUnicastMac(normalized: string): boolean {
  if (normalized === "00:00:00:00:00:00" || normalized === "FF:FF:FF:FF:FF:FF") return false;
  return (parseInt(normalized.slice(0, 2), 16) & 1) === 0;
}

/** 自动保存被控端上报的主物理网卡 MAC：仅当设备已保存且尚未设置 mac 时写入，不覆盖用户手动配置 */
export function autoSaveDeviceMac(list: SavedDevice[], code: string, raw: string | undefined): SavedDevice[] {
  if (!raw) return list;
  const mac = normalizeMac(raw);
  if (!mac || !isUnicastMac(mac)) return list;
  const existing = list.find((d) => d.code === code);
  if (!existing || existing.mac) return list;
  return patchDevice(list, code, { mac });
}

/** 重命名：和对方的设备名一样、或者清空，就是不另起名字 */
export function renameDevice(list: SavedDevice[], code: string, name: string) {
  const d = list.find((x) => x.code === code);
  if (!d) return list;
  const n = name.trim();
  return patchDevice(list, code, { alias: n && n !== d.name ? n : null });
}

export const forgetDevice = (list: SavedDevice[], code: string) => list.filter((d) => d.code !== code);

/** 撤销移除：放回原来的位置（按最后连接时间） */
export const restoreDevice = (list: SavedDevice[], d: SavedDevice) =>
  sortDevices([d, ...list.filter((x) => x.code !== d.code)]).slice(0, MAX_DEVICES);

/** 搜索：名字（不分大小写）或控制码（可以带空格） */
export function matchDevice(d: SavedDevice, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  const digits = q.replace(/\s/g, "");
  return (
    deviceTitle(d).toLowerCase().includes(q) ||
    d.name.toLowerCase().includes(q) ||
    (/^\d+$/.test(digits) && d.code.includes(digits))
  );
}

/** "刚刚" / "5 分钟前" / "3 天前" / 很久以前的写日期 */
export function relativeTime(ms: number, now: number, locale: string): string {
  if (!ms) return "";
  const s = Math.max(0, (now - ms) / 1000);
  const rtf = new Intl.RelativeTimeFormat(locale, { numeric: "auto" });
  if (s < 60) return rtf.format(0, "second");
  if (s < 3600) return rtf.format(-Math.floor(s / 60), "minute");
  if (s < 86400) return rtf.format(-Math.floor(s / 3600), "hour");
  if (s < 86400 * 30) return rtf.format(-Math.floor(s / 86400), "day");
  return new Date(ms).toLocaleDateString(locale);
}

/** 判定活跃设备“使用中 / 空闲”的本机无输入阈值（毫秒） */
export const ACTIVE_IDLE_THRESHOLD_MS = 60_000;

export type DevicePresenceKind = "locked" | "uac" | "active" | "idle";

export interface DevicePresence {
  kind: DevicePresenceKind;
  tone: "amber" | "green" | "muted";
  idleMs?: number;
}

/** 从活跃会话的 `systemStatus` 推导设备实时使用/锁屏状态徽章（无可用遥测时返回 null，交由调用方回退）。 */
export function classifyDevicePresence(
  systemStatus: Pick<SystemStatusReply, "locked" | "uacPrompt" | "sasRequired" | "localIdleMs"> | null | undefined,
): DevicePresence | null {
  if (!systemStatus) return null;
  if (systemStatus.uacPrompt || systemStatus.sasRequired) {
    return { kind: "uac", tone: "amber" };
  }
  if (systemStatus.locked) {
    return { kind: "locked", tone: "amber" };
  }
  if (typeof systemStatus.localIdleMs === "number" && Number.isFinite(systemStatus.localIdleMs)) {
    const idleMs = Math.max(0, systemStatus.localIdleMs);
    if (idleMs < ACTIVE_IDLE_THRESHOLD_MS) {
      return { kind: "active", tone: "green", idleMs };
    }
    return { kind: "idle", tone: "muted", idleMs };
  }
  return null;
}
