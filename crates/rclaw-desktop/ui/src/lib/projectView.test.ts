import test from "node:test";
import assert from "node:assert/strict";

import { buildProjectsView, isCurrentCreation } from "./projectView.ts";
import type { ChatMeta, ProjectMeta } from "./api.ts";

let seq = 0;
const chat = (overrides: Partial<ChatMeta> & { chat_id: string }): ChatMeta => ({
  record_id: ++seq,
  title: overrides.chat_id,
  updated_at: 0,
  archived: false,
  ...overrides,
});
const project = (
  overrides: Partial<ProjectMeta> & { id: number; members: ProjectMeta["members"] },
): ProjectMeta => ({
  name: `项目${overrides.id}`,
  position: 0,
  pinned: false,
  deleted_at: null,
  created_at: 0,
  updated_at: 0,
  dir: null,
  ...overrides,
});

test("成员按 (chat_id, record_id) 严格 join：失配按会话真实状态回退任务区", () => {
  const member = chat({ chat_id: "a", title: "在项目里" });
  const rebuilt = chat({ chat_id: "b", title: "同键重建" });
  const projects = [
    project({
      id: 1,
      members: [
        { chat_id: "a", record_id: member.record_id as number },
        { chat_id: "b", record_id: 999 }, // chats 里 record_id 已换代
      ],
    }),
  ];
  const view = buildProjectsView({
    projects,
    chats: [member, rebuilt],
    pending: {},
    query: "",
  });
  assert.equal(view.projects[0].members.length, 1);
  assert.equal(view.projects[0].members[0].chat_id, "a");
  // 失配会话不隐藏：进任务区（r3 P1-6）。
  assert.deepEqual(view.tasks.map((c) => c.chat_id), ["b"]);
});

test("软删项目的成员视为无有效归属，回落任务区；恢复后由刷新归队", () => {
  const member = chat({ chat_id: "a" });
  const projects = [
    project({ id: 1, members: [{ chat_id: "a", record_id: member.record_id as number }] }),
    project({ id: 2, deleted_at: 123, members: [{ chat_id: "a", record_id: member.record_id as number }] }),
  ];
  // 传全量（含软删）：活跃 join 仍以 id=1 的行生效——软删行不重复计归属。
  const view = buildProjectsView({ projects: [projects[1]], chats: [member], pending: {}, query: "" });
  assert.deepEqual(view.tasks.map((c) => c.chat_id), ["a"]);
  const restored = buildProjectsView({ projects: [projects[0]], chats: [member], pending: {}, query: "" });
  assert.deepEqual(restored.projects[0].members.map((c) => c.chat_id), ["a"]);
});

test("置顶会话只在置顶区；bot 会话与归档不进项目视图", () => {
  const pinned = chat({ chat_id: "p", pinned: true, title: "置顶" });
  const bot = chat({ chat_id: "bot-x", title: "机器人" });
  const archived = chat({ chat_id: "gone", archived: true, title: "已归档" });
  const normal = chat({ chat_id: "n" });
  const view = buildProjectsView({
    projects: [],
    chats: [pinned, bot, archived, normal],
    pending: {},
    query: "",
  });
  assert.deepEqual(view.pinnedSessions.map((c) => c.chat_id), ["p"]);
  assert.deepEqual(view.tasks.map((c) => c.chat_id), ["n"]);
  assert.equal(view.projects.length, 0);
});

test("前端待归属（pending）把占位渲染进项目；占位无 record_id", () => {
  const placeholder = chat({ chat_id: "fresh-1", record_id: undefined });
  const persisted = chat({ chat_id: "old-1" });
  const projects = [project({ id: 1, members: [{ chat_id: "old-1", record_id: persisted.record_id as number }] })];
  const view = buildProjectsView({
    projects,
    chats: [placeholder, persisted],
    pending: { "fresh-1": { projectId: 1 } },
    query: "",
  });
  assert.deepEqual(view.projects[0].members.map((c) => c.chat_id), ["fresh-1", "old-1"]);
  assert.deepEqual(view.projects[0].placeholders.map((c) => c.chat_id), ["fresh-1"]);
  assert.equal(view.tasks.length, 0);
});

test("项目首发已落库、成员写入尚未完成时，多个运行中的会话仍各归原项目", () => {
  const a = chat({ chat_id: "a" });
  const b = chat({ chat_id: "b" });
  const c = chat({ chat_id: "c" });
  const task = chat({ chat_id: "task" });
  const view = buildProjectsView({
    projects: [project({ id: 1, members: [] }), project({ id: 2, members: [] })],
    chats: [c, b, a, task],
    pending: {
      a: { projectId: 1, recordId: a.record_id },
      b: { projectId: 2, recordId: b.record_id },
      c: { projectId: 1, recordId: c.record_id },
    },
    query: "",
  });
  assert.deepEqual(view.projects[0].members, [c, a]);
  assert.deepEqual(view.projects[1].members, [b]);
  assert.deepEqual(view.projects[0].placeholders, []);
  assert.deepEqual(view.tasks, [task]);
});

test("正式归属优先于待归属，目标已删除或意图已撤销时不留在原项目", () => {
  const moved = chat({ chat_id: "moved" });
  const deleted = chat({ chat_id: "deleted" });
  const removed = chat({ chat_id: "removed" });
  const view = buildProjectsView({
    projects: [
      project({ id: 1, members: [] }),
      project({ id: 2, members: [{ chat_id: "moved", record_id: moved.record_id! }] }),
      project({ id: 3, members: [], deleted_at: 123 }),
    ],
    chats: [moved, deleted, removed],
    pending: {
      moved: { projectId: 1, recordId: moved.record_id },
      deleted: { projectId: 3, recordId: deleted.record_id },
    },
    query: "",
  });
  assert.deepEqual(view.projects[0].members, []);
  assert.deepEqual(view.projects[1].members, [moved]);
  assert.deepEqual(view.tasks, [deleted, removed]);
});

test("实时、后台补领与重试的建行回执须匹配本次提交的会话和代次", () => {
  const sent = new Map([["a#1", 0], ["b#1", 0], ["a#2", 1]]);
  assert.equal(isCurrentCreation("a", "a#1", sent, 0), true);
  assert.equal(isCurrentCreation("a", "b#1", sent, 0), false);
  assert.equal(isCurrentCreation("a", "a#1", sent, 1), false);
  assert.equal(isCurrentCreation("a", "a#2", sent, 1), true);
  assert.equal(isCurrentCreation("a", "a#3", sent, 1), false);
});

test("同键外部建行无回执、换代行与首发回执不匹配时均不继承旧项目", () => {
  const external = chat({ chat_id: "external" });
  const rebuilt = chat({ chat_id: "rebuilt" });
  const view = buildProjectsView({
    projects: [project({ id: 1, members: [] })],
    chats: [external, rebuilt],
    pending: {
      external: { projectId: 1 },
      rebuilt: { projectId: 1, recordId: 999 },
    },
    query: "",
  });
  assert.deepEqual(view.projects[0].members, []);
  assert.deepEqual(view.tasks, [external, rebuilt]);
});

test("搜索先过滤再分页（本模块产出过滤后的清单）", () => {
  const a = chat({ chat_id: "a", title: "写周报" });
  const b = chat({ chat_id: "b", title: "改代码" });
  const view = buildProjectsView({
    projects: [project({ id: 1, members: [{ chat_id: "a", record_id: a.record_id as number }] })],
    chats: [a, b],
    pending: {},
    query: "周报",
  });
  assert.deepEqual(view.projects[0].members.map((c) => c.chat_id), ["a"]);
  assert.equal(view.tasks.length, 0); // b 被搜索过滤掉，不是归属到任务区
});

test("置顶项目与非置顶项目按 position 排序，分区正确拆分", () => {
  const p1 = project({ id: 1, members: [], pinned: true, position: -3 });
  const p2 = project({ id: 2, members: [], position: -2 });
  const p3 = project({ id: 3, members: [], position: -1 });
  const view = buildProjectsView({ projects: [p2, p3, p1], chats: [], pending: {}, query: "" });
  assert.deepEqual(view.pinnedProjects.map((b) => b.project.id), [1]);
  assert.deepEqual(view.projects.map((b) => b.project.id), [2, 3]);
});
