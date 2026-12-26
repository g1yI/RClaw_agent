# 长程任务的执行、恢复与复盘

一次长任务可能跨越很多次模型请求、多个子任务和多次用户会话。RClaw 分别保留工具回执、当前清单和阶段检查点。只有执行回执及可核验的交付物可支持外部操作完成的判断。模型自记的清单和恢复提示用于找回工作位置。

## 一个例子

输入 `/goal 先整理会议记录，再撰写纪要，最后核对并列出待办`。主 Agent 可以调用 `update_plan` 列出步骤，用 `glob` 定位文件、`grep` 查相关内容，用 `shell_poll` 等待后台验证。若阶段收尾审计确认已有新进展、下一步获授权且没有待确认事项，系统会保存交接记录并继续。若用户要求逐步确认，或者存在未决工作、重复证据、路由变更或取消，原有阻塞与取消逻辑仍生效。

- 普通任务默认最多 256 次主循环。活动目标每通过一次阶段审计，下一阶段获得最多一个完整窗口，同时受总上限约束。默认最多 768 次主循环。模型重试、审计和一个批次里的多次工具调用不能按这个数字直接计费。
- `[agent] goal_max_windows` 默认 3，运行时限制在 1–8。设为 1 可保持原来的总上限。关闭 `goal_audit_enabled` 后不续期。定时任务、后台唤醒和免费网页模型不因此获得自动阶段授权。
- 上限处若刚好有已验证的阶段交付，先保存进度再停下。重启或中断后，用户在同一会话发“继续”等相关消息才能读取上次的交接提示。系统不会因存在检查点就在启动时自行重放命令。检查点只记录通过继续条件的阶段，不覆盖未完成批次。需要可重放的步骤编排时，使用[工作流](multi-agent.md)。
- `session-goal-checkpoint/<channel>/<chat_id>` 只保留最近一次交接，以会话行号、目标原文、创建时间和单调代次匹配。交接内容包含已完成项、剩余项、下一步和可选清单。保存时事务内复核，换目标或清除时按原值清理。历史摘要不能代替当前授权和新证据。

## 对照源码与取舍

| 关注点 | 参考机制 | RClaw 的实现与限制 |
|---|---|---|
| 执行与续步 | Codex [会话循环](https://github.com/openai/codex/blob/2c3aa99b28a441c46d5ccff3deb0e794d7cef93b/codex-rs/core/src/session/turn.rs)与[目标空闲续步](https://github.com/openai/codex/blob/2c3aa99b28a441c46d5ccff3deb0e794d7cef93b/codex-rs/ext/goal/src/runtime.rs)分层处理 | [主循环](../crates/rclaw-runtime/src/turn.rs)在同一次获授权的执行中延长窗口。保留去重、确认、待办和失败回执。[检查点](../crates/rclaw-runtime/src/turn/goal_checkpoint.rs)跨会话轮次恢复提示。自动推进依赖阶段审计和可验证的新进展。 |
| 计划与工具 | Codex [update_plan](https://github.com/openai/codex/blob/2c3aa99b28a441c46d5ccff3deb0e794d7cef93b/codex-rs/core/src/tools/handlers/plan.rs)、[命令会话](https://github.com/openai/codex/blob/2c3aa99b28a441c46d5ccff3deb0e794d7cef93b/codex-rs/core/src/tools/handlers/unified_exec.rs)，Hermes [TodoStore](https://github.com/NousResearch/hermes-agent/blob/e366b0188e89e0282de9c31873a6ec794eeb6c0d/tools/todo_tool.py)，ZCode [文件查找](https://github.com/zai-org/ZCode/blob/82a618d43999f50b22115cfba5d602ec2c6b9e8b/apps/zcode-cli/packages/core/src/tool/handlers/glob.ts) | [个人清单](../crates/rclaw-tools/src/plan.rs)整表更新，区别于团队任务和 PlanRun。文件工具沿用工作区校验，长命令用有界等待，进程退出后保留日志。没有增加交互式终端写入。 |
| 上下文 | Hermes [工具输出总预算](https://github.com/NousResearch/hermes-agent/blob/e366b0188e89e0282de9c31873a6ec794eeb6c0d/tools/results.py)优先处理大输出。ZCode [轮次分组](https://github.com/zai-org/ZCode/blob/82a618d43999f50b22115cfba5d602ec2c6b9e8b/apps/zcode-cli/packages/core/src/compact/rounds.ts)保护调用关系 | [请求裁剪](../crates/rclaw-runtime/src/turn/request_budget.rs)只操作请求副本。先处理旧批次，再处理最新批次。原有单项落盘、历史压缩和回滚独立工作。估算按字符及媒体成本，固定指令或媒体本身过大时仍可能超窗。 |
| 记忆 | Codex [提取](https://github.com/openai/codex/blob/2c3aa99b28a441c46d5ccff3deb0e794d7cef93b/codex-rs/memories/write/src/phase1.rs)和[合并](https://github.com/openai/codex/blob/2c3aa99b28a441c46d5ccff3deb0e794d7cef93b/codex-rs/memories/write/src/phase2.rs)分开运行。Hermes [结构化记忆操作](https://github.com/NousResearch/hermes-agent/blob/e366b0188e89e0282de9c31873a6ec794eeb6c0d/tools/memory_tool.py)支持批量维护 | [本地检索](../crates/rclaw-store/src/memory/recall.rs)直接扫描当前身份的权威文件，先选跨天候选再进入原有评审。无外部索引，按词匹配，不能自动识别同义改写。 |
| 自我改进 | ZCode [整理调度](https://github.com/zai-org/ZCode/blob/82a618d43999f50b22115cfba5d602ec2c6b9e8b/apps/zcode-cli/packages/core/src/memory/dream.ts)限制执行频率。Hermes 将工作经验与用户偏好分开 | [复盘](../crates/rclaw-runtime/src/turn/review.rs)按会话与开关触发，按技能修订时间过滤旧反馈。只把反馈计数交给评审，具体修订仍须核实原文。沿用经验层、修改台账及回滚。 |

## 使用与边界

在已有 `[agent]` 段中调整需要的键。自动复盘会额外调用配置的模型，并可能修改持久记忆和技能文件。自动记忆与技能进化采用各自的开关，实际值取决于向导或已有配置。此改造不修改用户的实际配置。

```toml
[agent]
goal_audit_enabled = true
goal_max_windows = 3
auto_memory = true
auto_evolve = true
auto_review_tooled = true
```

- [工具调用与参数](tools.md)包括单项上限、查询范围和文件边界。只读工具可整批并发，混合副作用的批次保持原顺序。Bot 子任务在运行及恢复时重新绑定来源身份，并在执行层校验禁用工具。文件权限与 Bot 记忆隔离是不同机制，shell 的权限要求见[安全设计](security.md)。
- [上下文管理](context-management.md)说明持久历史、压缩与回滚。配置项 `[agent] session_compression` 控制会话压缩，嵌入方还可用 `AgentOptions.in_turn_compression_enabled` 关闭轮内裁剪。保留已有落盘路径与未解决错误披露，不为每次请求重新写文件。
- [复盘与技能](self-evolution.md)说明文件、审查、隔离、开关和回滚。自动进化的范围是记忆和技能，程序代码与模型权重不会在运行时自行更新。
