import assert from "node:assert/strict";
import test from "node:test";
import { buildFlowPeers, type FlowSessionSnapshot } from "../src/lib/flow.ts";

function makeSession(overrides: Partial<FlowSessionSnapshot> = {}): FlowSessionSnapshot {
  return {
    code: "100001",
    sid: 1,
    hostName: "Peer",
    kvmMode: { edge: "right", wakeHostInternal: false, pauseVideo: false, captured: false },
    displays: [{ index: 0, name: "Main", width: 1920, height: 1080, primary: true, x: 0, y: 0 }],
    currentDisplay: 0,
    state: "live",
    canSwapCtrlCommand: true,
    swapCtrlCommand: false,
    invertScroll: false,
    ...overrides,
  };
}

test("buildFlowPeers partitions peers sharing the same edge evenly without overlap", () => {
  const peers = buildFlowPeers([
    makeSession({
      code: "111111",
      hostName: "MacMini",
      kvmMode: { edge: "right", wakeHostInternal: false, pauseVideo: false, captured: false },
    }),
    makeSession({
      code: "222222",
      hostName: "WinPC",
      kvmMode: { edge: "right", wakeHostInternal: false, pauseVideo: false, captured: false },
    }),
    makeSession({
      code: "333333",
      hostName: "LeftMac",
      kvmMode: { edge: "left", wakeHostInternal: false, pauseVideo: false, captured: false },
    }),
    makeSession({ code: "444444", hostName: "NoKvm", kvmMode: null }),
  ]);

  assert.equal(peers.length, 3);
  assert.equal(peers[0].peerId, "111111");
  assert.equal(peers[0].edge, "right");
  assert.equal(peers[0].span, 0.5);
  assert.equal(peers[0].align, 0.25);

  assert.equal(peers[1].peerId, "222222");
  assert.equal(peers[1].edge, "right");
  assert.equal(peers[1].span, 0.5);
  assert.equal(peers[1].align, 0.75);

  assert.equal(peers[2].peerId, "333333");
  assert.equal(peers[2].edge, "left");
  assert.equal(peers[2].span, 1.0);
  assert.equal(peers[2].align, 0.5);
});

test("buildFlowPeers marks offline and clamshell states accurately", () => {
  const peers = buildFlowPeers([
    makeSession({ code: "555555", sid: null, state: "reconnecting" }),
    makeSession({ code: "666666", sid: 2, state: "live", displays: [] }),
  ]);

  assert.equal(peers[0].online, false);
  assert.equal(peers[0].clamshell, false);
  assert.equal(peers[1].online, true);
  assert.equal(peers[1].clamshell, true);
});
