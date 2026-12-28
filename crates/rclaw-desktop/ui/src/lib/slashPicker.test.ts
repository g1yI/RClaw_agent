import test from "node:test";
import assert from "node:assert/strict";
import { slashItems, slashMatches, slashQuery } from "./slashPicker.ts";

const extra = slashItems(
  [
    { name: "read", description: "读取文件", enabled: true },
    { name: "web_search", description: "联网查询", enabled: true },
    { name: "write", description: "写文件", enabled: false },
  ],
  [
    { name: "fund", title: "净值分析", description: "查看基金", path: "fund/SKILL.md" },
    { name: "fund", title: "预算", description: "查余额", path: "report/skills/fund.md" },
  ],
);

test("只在开头的斜杠后补全，已有命令参数、路径、多行正文不改写", () => {
  assert.equal(slashQuery("/"), "");
  assert.equal(slashQuery("  / GOal"), "goal");
  assert.equal(slashQuery("/工具 查询"), "工具 查询");
  assert.equal(slashQuery("/ GOAL  pa"), "goal pa");
  assert.equal(slashMatches(slashQuery("/goal res")!, extra)[0].name, "goal resume");
  assert.equal(slashQuery("/goal 检查代码"), null);
  for (const text of [
    "", "介绍 /goal", "/goal ", "/ GOAL 迁移", "/cancel now", "/clear confirm",
    "/workflow\n开始", "//help", "/usr/local", "/foo\\bar", "/文本\n",
  ]) {
    assert.equal(slashQuery(text), null, text);
  }
});

test("可补全内置命令、已启用工具及包内技能，重名时用不同路径引用", () => {
  const items = slashMatches("", extra);
  assert.ok(items.every((item) => item.name && item.description));
  assert.equal(items.find((item) => item.name === "goal pause")?.insert, "/goal pause ");
  assert.equal(items.find((item) => item.name === "web_search")?.insert, "请使用工具「web_search」 ");
  assert.ok(!items.some((item) => item.name === "write" || item.name === "llmodel"));
  const skills = items.filter((item) => item.name === "fund");
  assert.equal(skills.length, 2);
  assert.match(skills.find((item) => item.source === "report")!.insert, /report\/skills\/fund\.md/);
  assert.match(skills[0].insert, /read.*存储区.*绝对路径/);
  assert.notEqual(skills[0].insert, skills[1].insert);
});

test("会话禁用 read 时不推荐无法激活的技能", () => {
  const items = slashItems(
    [{ name: "read", description: "读取", enabled: false }],
    [{ name: "fund", title: "净值", description: "基金", path: "fund/SKILL.md" }],
  );
  assert.deepEqual(items, []);
});

test("命令名精确匹配优先，支持跳字、描述和多个关键词的组合检索", () => {
  assert.equal(slashMatches("SEARCH", extra)[0].name, "search");
  assert.equal(slashMatches("gl", extra)[0].name, "goal");
  assert.equal(slashMatches("wbsr", extra)[0].name, "web_search");
  assert.equal(slashMatches("工具 查询", extra)[0].name, "web_search");
  assert.equal(slashMatches("skill 预算", extra)[0].source, "report");
  assert.equal(slashMatches("暂停 目标", extra)[0].name, "goal pause");
  assert.deepEqual(slashMatches("不存在的关键字", extra), []);
});

test("命令、工具、技能说明和技能标题均可跳字检索，匹配不跨字段", () => {
  assert.equal(slashMatches("暂标", extra)[0]?.name, "goal pause");
  assert.equal(slashMatches("读件", extra)[0]?.name, "read");
  assert.equal(slashMatches("查基", extra)[0]?.name, "fund");
  assert.equal(slashMatches("净析", extra)[0]?.title, "净值分析");
  assert.deepEqual(slashMatches("净基", extra), []);
});

test("名称优先于说明，说明连续匹配优先于跳字匹配", () => {
  const items = slashItems([
    { name: "a", description: "Get a list", enabled: true },
    { name: "b", description: "GL renderer", enabled: true },
    { name: "gl", description: "图形工具", enabled: true },
  ], []);
  const names = slashMatches("gl", items).map((item) => item.name);
  assert.deepEqual(names.slice(0, 2), ["gl", "goal"]);
  assert.deepEqual(names.slice(-2), ["b", "a"]);
});

test("同名且同说明的顶级技能保留各自的标题和显示路径", () => {
  const items = slashItems([{ name: "read", description: "读取", enabled: true }], [
    { name: "fund", title: "净值分析", description: "查看基金", path: "fund/SKILL.md" },
    { name: "fund", title: "交易行情", description: "查看基金", path: "fund.md" },
  ]);
  assert.deepEqual(slashMatches("基金", items).map(({ title, path }) => [title, path]), [
    ["净值分析", "fund/SKILL.md"],
    ["交易行情", "fund.md"],
  ]);
});

test("只有会话可创建工作流时才提供 /workflow", () => {
  const tool = { name: "CreateWorkflow", description: "创建工作流", enabled: true };
  const available = slashItems([tool], []);
  assert.equal(slashMatches("workflow", available)[0]?.insert, "/workflow ");
  assert.deepEqual(slashMatches("workflow", slashItems([{ ...tool, enabled: false }], [])), []);
  assert.deepEqual(slashMatches("workflow", available, true), []);
});

test("网页模型保留本地查看命令，隐藏工具、技能和工作流调用", () => {
  const items = slashMatches("", extra, true);
  assert.ok(items.some((item) => item.name === "skills"));
  assert.ok(items.some((item) => item.name === "tools"));
  assert.ok(items.every((item) => item.kind === "命令" && item.name !== "workflow"));
});
