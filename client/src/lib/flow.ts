import type { FlowNeighbor, KvmEdge } from "./api";
import type { RemoteSession } from "./session";

export type FlowSessionSnapshot = Pick<
  RemoteSession,
  | "code"
  | "sid"
  | "hostName"
  | "kvmMode"
  | "displays"
  | "currentDisplay"
  | "state"
  | "canSwapCtrlCommand"
  | "swapCtrlCommand"
  | "invertScroll"
>;

/**
 * Build the Flow 2.0 neighbor list from all sessions with `kvmMode !== null`.
 * Peers sharing the same outer edge partition `[0, 1]` evenly (`span = 1 / k`,
 * `align = (idx + 0.5) / k`) so every peer on a shared edge remains reachable.
 */
export function buildFlowPeers(sessions: readonly FlowSessionSnapshot[]): FlowNeighbor[] {
  const active = sessions.filter((sess) => sess.kvmMode !== null);
  const byEdge = new Map<KvmEdge, FlowSessionSnapshot[]>();
  for (const sess of active) {
    const edge = sess.kvmMode!.edge;
    const list = byEdge.get(edge);
    if (list) list.push(sess);
    else byEdge.set(edge, [sess]);
  }

  const peers: FlowNeighbor[] = [];
  for (const sess of active) {
    const edge = sess.kvmMode!.edge;
    const group = byEdge.get(edge)!;
    const idx = group.indexOf(sess);
    const count = group.length;
    const span = 1 / count;
    const align = (idx + 0.5) / count;
    const disp = sess.displays[sess.currentDisplay] ?? sess.displays[0];
    peers.push({
      peerId: sess.code,
      sid: sess.sid ?? 0,
      label: sess.hostName || sess.code,
      edge,
      align,
      span,
      remoteW: Math.max(800, disp?.width ?? 1920),
      remoteH: Math.max(600, disp?.height ?? 1080),
      online: sess.state === "live" && sess.sid !== null,
      clamshell: sess.state === "live" && sess.displays.length === 0,
      swapCtrlCmd: Boolean(sess.canSwapCtrlCommand && sess.swapCtrlCommand),
      invertScroll: Boolean(sess.invertScroll),
    });
  }
  return peers;
}
