/** workspaceHint 冻结语义的纯函数测试（R7-P2-01：T0 冻结 → T1 归属变更 →
 *  T2 发送，hint 必须仍是冻结版本，从而在开轮侧被拒）。 */
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  nextWorkspaceDirOf,
  parseMembershipVersions,
  workspaceHintOf,
} from "./workspaceHint.ts";

test("T0 冻结（v0）→ T1 归属变更（版本 2）→ T2 发送：hint 仍带冻结版本 0", () => {
  // T0：登记 pending A，目录 D1 与版本同刻冻结。
  const entry = { projectId: 1, dirSnapshot: "D1", dirVersion: 0 };
  // T1：随后 store 版本推进到 2（移入+移出）——live 缓存更新，但条目不动。
  const liveVersions = { chat: 2 };
  // T2：发送派生 hint——必须是冻结值（0），不是 live 值（2）。
  const hint = workspaceHintOf(entry, true);
  assert.deepEqual(hint, { dir: "D1", projectId: 1, version: 0 });
  assert.notEqual(hint!.version, liveVersions.chat, "不得使用发送时刻的 live 版本");
});

test("冻结后目标失效/挂起 → 不携带、面板不显示", () => {
  const entry = { projectId: 1, dirSnapshot: "D1", dirVersion: 3 };
  assert.equal(workspaceHintOf(entry, false), undefined, "目标项目软删/不存在");
  assert.equal(nextWorkspaceDirOf(entry, false), null);
  assert.equal(workspaceHintOf({ ...entry, suspended: true }, true), undefined, "挂起");
  assert.equal(nextWorkspaceDirOf({ ...entry, suspended: true }, true), null);
  assert.equal(workspaceHintOf(undefined, true), undefined, "无 pending 条目");
  assert.equal(workspaceHintOf({ projectId: 1, dirSnapshot: null, dirVersion: 0 }, true), undefined);
});

test("版本表安全解析：原型名 chat 与无记录 chat 都不触原型链（R9-P2-01）", () => {
  // JSON.parse 可产生自有 "__proto__"/"toString" 键；只取自有数字属性入 Map。
  const raw = JSON.parse('{"__proto__": 5, "toString": 7, "chat-1": 3, "bad": "x"}');
  const map = parseMembershipVersions(raw);
  assert.equal(map.get("__proto__"), 5, "自有 __proto__ 键按数据保存");
  assert.equal(map.get("toString"), 7, "自有 toString 键按数据保存");
  assert.equal(map.get("chat-1"), 3);
  assert.equal(map.has("bad"), false, "非数字值丢弃");
  // 无版本的合法 chat（含原型名）→ undefined → 调用方 `?? 0` 得 0，绝不取函数。
  for (const name of ["constructor", "valueOf", "hasOwnProperty"]) {
    assert.equal(map.get(name), undefined, `${name} 不得命中原型链`);
    assert.equal(map.get(name) ?? 0, 0);
  }
  assert.equal(parseMembershipVersions(undefined).size, 0);
  assert.equal(parseMembershipVersions(null).size, 0);
  assert.equal(parseMembershipVersions("oops").size, 0);
});

test("正常条目：hint 与面板同口径（纯分组不携带）", () => {
  const entry = { projectId: 7, dirSnapshot: "D9", dirVersion: 4 };
  assert.deepEqual(workspaceHintOf(entry, true), { dir: "D9", projectId: 7, version: 4 });
  assert.equal(nextWorkspaceDirOf(entry, true), "D9");
});
