<h1 align="center">
  <img src="crates/rclaw-desktop/icons/128x128.png" width="48" align="absmiddle" alt="RClaw 图标"> RClaw
</h1>

<p align="center">
  运行在电脑和安卓手机上的个人 AI 助手
</p>
<p align="center">
  <a href="https://github.com/sky6776/RClaw_agent/releases"><strong>下载</strong></a> ·
  <a href="#安装与首次使用">首次使用</a> ·
  <a href="#功能演示">功能演示</a> ·
  <a href="#文档导航">文档</a>
</p>

你可以在应用或命令行里交代任务，也可以接入微信和 QQ。RClaw 能读取文件、整理资料、生成文档，还能定期执行这些工作。

> 帮我整理本周的 36 条试用反馈，找出最影响新用户的两个问题。把改进建议和验收标准写进 `周报/改进清单.md`。

![桌面端按项目组织会话，中间展示读取反馈、写入改进清单的过程，右侧显示三项任务的进度](docs/images/desktop.png)

## 安装与首次使用

从 [GitHub Releases](https://github.com/sky6776/RClaw_agent/releases) 选择对应的文件，文件名中的 `vX.Y.Z` 代表版本号。

| 平台 | 下载与运行 |
| --- | --- |
| Windows x64 | `RClaw-desktop-win64-vX.Y.Z.exe`，双击运行，需 WebView2 运行时 |
| Android arm64 | `RClaw-android-arm64-vX.Y.Z.apk`，安装后打开应用 |
| Termux aarch64 | `RClaw-termux-aarch64-vX.Y.Z.zip`，在 Termux 主目录解压，按[命令行步骤](#命令行快速开始)配置 |

**第一次使用桌面版或安卓版**

1. 打开应用，在向导中选择模型服务商，填写 API Key，核对接口地址和模型名。安卓也可以导入已有的 `rclaw.toml`。
2. 新建对话，发一条简短消息确认模型能正常回复。想试试文件处理，可以用回形针按钮附上一份测试用的 CSV，请助手按问题类型统计条数。
3. 展开回复上方的「已工作」，就能看到助手读取或写入了哪些文件。如果模型返回了思考内容，点「思考过程」可查看详情。

<details>
<summary>查看首次配置向导</summary>

<p align="center">
  <img src="docs/images/setup.png" alt="配置向导中的服务商、API 端点、模型、API Key 和上下文窗口" width="540">
</p>

</details>

<details>
<summary>查看思考过程、工具调用和文件卡片</summary>

![展开工作过程后，可以查看读取试用反馈和写入改进清单两次操作，并打开生成的文件](docs/images/work-details.png)

</details>

Windows 版关闭窗口后会留在系统托盘。Linux、macOS 和 Windows 也可以[从源码编译 CLI](#命令行快速开始)。

<details>
<summary>在应用里检查更新</summary>

打开「设置 → 关于」，点击「检查更新」。使用 v2.8.64 或更早版本的用户，需要先从 [Releases](https://github.com/sky6776/RClaw_agent/releases) 手动更新一次。

![关于页面中的检查更新按钮](docs/images/updates.png)

</details>

Android 通知沿用主应用图标的纯白圆角底。会话运行时循环播放「嫩芽抽枝」，约 9 秒一轮。所有会话结束后，常驻通知恢复为完整的大树，完成提醒也使用完整的大树。息屏显示时会低频更新，部分系统只显示单色或静态图标。每个会话保留一条最新完成提醒。点通知可进入对应会话，从桌面进入也只会在看到新回复后清除该会话的提醒。待应答通知不受影响。

## 功能演示

### 同时向多个会话提问

1. 在侧栏打开「并行对话」，选择 2–8 个会话，输入可选的分组名，点击「创建并配置」。
2. 逐个点模型按钮，选择具体模型和思考强度。可以让两个会话都用 GLM-5.4，一个深入思考，另一个快速回答。支持联网的网页模型使用厂商搜索，付费模型使用已配置的搜索工具。关闭搜索只影响该会话的搜索工具，不会断开其他工具的网络访问。
3. 输入一次问题，确认接收方后同时发送。各会话使用自己的历史和工具权限，付费请求可能分别计费。列表只显示状态和简短预览。点击某行可单独追问、调整设置或停止任务，点击「返回并行对话」查看其他会话。侧栏按分组显示，点分组名可直接进入并行对话。
4. 点击「总结」，选择总结模型和综合总结、精简要点、深入分析或对比表格。预览中可检查每个会话最新的本机问答和实际发送内容，再决定是否发送。单独追问过的会话以最新问答为准。每次总结都会单独保存。「总结记录」支持查看、复制和删除单份总结，也可点「选择」多选或全选后删除。

「全部分组」可以切换、新建和删除分组，包括最后一组。删除分组会移除它的总结，也可勾选部分或全部子会话一起删除。未勾选的会话会保留。旧版对比记录可查阅和删除。

跨设备使用时，请同时同步「并行对话」和「会话」。再开启「个人偏好」可同步各会话的模型、思考档位和联网搜索开关。账号、密钥和搜索服务需在各设备上配置。若提示「无效选择」，可重新选择同名模型，使用本机可用的账号。

### 引用其他对话的回答

在输入框下方点附件旁的「引用对话」，切换「普通对话」和「并行对话」选择来源。可以引用整条回复，也可以点「查看并选段」，拖动或长按选中文字。可连续加入多个对话的回复和并行对话总结。

点「已选」核对摘录，点「完成」后在输入框写下问题。例如「请核对引用 1 和引用 2 的依据，结合引用 3 给出更好的方案」。发送时，只有选中的文字、编号和来源类型会随问题一起发给当前会话的模型。

### 按项目整理会话

同一项工作往往会分散在几次对话里。比如，整理试用反馈时，可以把「试用反馈周报」「访谈提纲」和「下周迭代安排」都放进「产品体验」项目。

1. 在侧栏打开「筛选视图」，选择「按项目」。
2. 点击「项目」旁的 **＋**，输入项目名称，点击「创建」。
3. 点击项目名称旁的 **⋯**，选择「编辑项目」。在「添加会话」中选中相关会话，点击「保存」。

在桌面版中，你还可以为项目指定工作目录。项目里的各个会话共用这个目录，方便助手读取资料、保存结果。项目分组和工作目录设置仅保存在本机。

<p align="center">
  <img src="docs/images/project.png" alt="编辑产品体验项目，选择工作目录、查看成员会话或添加尚未归类的会话" width="448">
</p>

### 查找和收藏文档

点击回复中的文件卡片，就能打开刚生成的「改进清单」。下次想再看这份清单，直接打开侧栏的「文档」，按「最近查看」排序即可。

你也可以按名称、来源会话或修改时间排序。桌面版会显示完整文件名，名称过长时自动换行。

![桌面文档列表显示文件全名、格式、大小、来源会话、修改时间和最近查看时间](docs/images/desktop-documents.png)

<details>
<summary>查看收藏夹和文档阅读器</summary>

点击文件名前的星标即可收藏文档。下次打开「收藏夹」，点击文件名就能查看内容。

![收藏夹中显示已加星的改进清单、导入流程走查表和新手指南](docs/images/favorites.png)

![在内置阅读器中查看改进清单里的验收标准和回访计划](docs/images/document-reader.png)

</details>

### 在手机上查看文档和安排定时任务

在手机上也能打开对话里的文件卡片、查看收藏的文档。想把周报变成[定时任务](docs/cron.md)，直接告诉助手「每周五下午 4 点，汇总本周试用反馈，生成改进清单」。

<p align="center">
  <a href="docs/images/mobile-chat.png"><img src="docs/images/mobile-chat.png" alt="手机对话中查看工具调用和生成的改进清单" width="31%"></a>
  <a href="docs/images/mobile-documents.png"><img src="docs/images/mobile-documents.png" alt="手机文档列表中按最近查看排序并收藏文件" width="31%"></a>
  <a href="docs/images/mobile-schedule.png"><img src="docs/images/mobile-schedule.png" alt="手机定时任务列表中的每周五反馈周报" width="31%"></a>
</p>

在「设置 → 定时任务」中核对执行时间和任务内容。到点时，执行设备需要保持 RClaw 运行，并能访问所需文件和模型。

### 在电脑和手机之间同步

要在手机上继续电脑里的对话，打开「设置 → 多端同步」，用自己的 S3 兼容存储、WebDAV 或共享文件夹[创建同步空间](docs/multi-device-sync-deploy.md)。在另一台设备上加入同一空间，两边都勾选「会话」。需要一起传对话里的文件时，再勾选「附件」。

默认同步会话、记忆和人格。主控的每日笔记可按日新增、修改、删除、清空和重建，智能体的笔记还需勾选「智能体定义」。会话更正、撤回和恢复只改变聊天显示，原消息和模型上下文会保留。打开「会话摘要副本」和「项目分组」后，可以随会话找回摘要和项目归属。独立的 Markdown 摘要也可同步，接收时不会新建聊天。

| 还想同步什么 | 两端需要开启的范围 |
| --- | --- |
| 其他设备也跟着改名、移动或删除文件 | **工作区文件**。只选「附件」会保留发消息时的版本。只选「文档状态」则共享收藏、隐藏和查看信息。 |
| 在另一端找回已删的会话或记忆条目 | **共享回收站**及对应内容范围。恢复会话会新建线程，彻底移除也会同步。 |
| 更换设备后继续工作流 | **工作流历史**和**工作流文件**。核对收到的脚本和检查点后手动导入，再决定是否续跑。 |
| 外观、模型选择、备份和统计 | 按需打开**个人偏好**、**备份和使用记录**。浏览微信联系人和历史还需打开**通道资料**，并选择 `wxbot` 通道。 |

请先升级所有设备，再按需开启这些范围。工作区和工作流文件可能含有私人内容，开启前请检查[同步目录和删除规则](docs/multi-device-sync-deploy.md#同步范围与恢复)。

**[知识库同步](docs/gbrain.md#多端同步)默认关闭。** 在 Windows 桌面版和 Android APK 上，分别打开「设置 → 多端同步」，点击「gbrain 知识库」旁的「范围与下载」。默认选中全部库，包括以后新增的库。选好范围后，再在两端勾选「gbrain 知识库」。受管原件会上传到同步空间，另一端按需下载。分块和检索设置随库同步，解析图片和检索辅助数据可单独开启。关闭「同步删除」也会暂停包含子项移除的更新。

<details>
<summary>查看已加入的设备和可选的同步内容</summary>

![同步设置列出工作电脑和安卓手机，可分别选择会话、记忆、附件、技能和定时任务](docs/images/sync.png)

</details>

同步数据采用端到端加密。定时任务默认由原设备执行。CLI 和 Termux 可以同步记忆、人格、技能等内容，不同步会话、附件和内嵌知识库。

## 更多功能

<details>
<summary><strong>微信和 QQ</strong> · 从聊天窗口发起任务</summary>

在「设置 → 模型与配置」中找到对应的通道。微信 iLink 对应 `[weixin]`，个人微信 wxbot 对应 `[wxbot]`，QQ 通过 NapCat 接入，对应 `[napcat]`。各个聊天的会话记录独立保存。启用前请按[通道配置说明](docs/channels.md)设置连接信息和访问范围。

![模型与配置页面中的 NapCat、微信 iLink 和 wxbot 配置项，展开了微信 iLink](docs/images/channels.png)

</details>

<details>
<summary><strong>长期任务</strong> · 设定目标，分阶段完成工作</summary>

输入 `/goal` 加上目标，助手会立即开始执行。单独输入 `/goal` 可查看当前目标，`/goal clear` 可清除目标。

![在会话中用目标命令安排反馈核对和验收清单，助手先返回分类统计表](docs/images/goal.png)

用 `/context` 查看上下文占用，`/export` 导出会话。使用 `/fork` 或 `/rewind` 指定回滚位置时，可能同时回滚文件改动，详见[会话管理](docs/context-management.md)。

</details>

<details>
<summary><strong>分工协作</strong> · 跟踪子任务，邀请多个智能体讨论</summary>

可以让助手把数据清洗、反馈归类和验收检查分给不同的子代理。打开「活动 → Agent 执行」，查看各项任务的状态、耗时和进度。

![活动面板中三项任务的目标、状态和进度](docs/images/agents.png)

在「设置 → 智能体」中为不同角色指定服务商、具体模型和思考档位，也可以沿用默认模型。侧栏选择「发起群聊」后，从已配置的智能体中选择 2–6 位成员。群名留空会按成员名称生成。模型不能直接入群，旧版含网页模型成员的房间保留只读历史。详见[多智能体协作](docs/multi-agent.md)。

<p align="center">
  <img src="docs/images/group.png" alt="新建产品体验评审群聊，选择访谈整理、数据分析和产品经理三个智能体" width="448">
</p>

</details>

<details>
<summary><strong>工作流</strong> · 把多步任务按顺序执行</summary>

输入 `/workflow` 并描述操作顺序。例如，先合并重复反馈，再按问题分类，最后生成周报。展开工作流卡片可以查看当前进度。

![对话中的工作流卡片显示清洗反馈和归类统计已完成，正在生成周报](docs/images/workflow.png)

</details>

<details>
<summary><strong>技能和工具</strong> · 处理表格、文档和图片</summary>

先从[技能目录](docs/skills-catalog.md)选择需要的技能，按说明安装依赖并配置密钥。在「设置 → 技能」里可以搜索、启用或停用已安装的技能。

`glmv-stock-analyst` 使用独立的多模态子智能体读图和撰写研报。可以在提问中直接指定模型。未指定时会弹窗询问，超时默认使用 `glm-5.3-flash`。等待时间沿用 `agent.ask_user_wait_secs`，默认 30 分钟。选择「停止本次研报」可终止任务，收起弹窗后仍可在会话中回答。模型凭据沿用应用配置，技能配置只保留 Tushare 数据令牌。长报告分段写入文件并校验，便于完整回读。

工具失败会作为执行结果交给模型。只读查询失败不会在回答末尾追加内部回执。文件修改、消息发送等操作仍会核验成功记录，未能确认时会给出简短提示。

![技能列表中可查看 OCR、表格、演示文稿和文档处理技能的说明与开关](docs/images/skills.png)

在「设置 → 工具」里可以控制助手能调用哪些工具。下图按名称筛选出知识库的文档状态和 OCR 工具。更多扩展方式见 [MCP 配置](docs/mcp.md)。

![工具面板按名称筛选知识库工具，右侧开关控制每个工具能否使用](docs/images/tools.png)

</details>

<details>
<summary><strong>知识库</strong> · 从历史资料里查找证据</summary>

Windows 桌面版和 Android APK 集成了 [gbrain 知识库](docs/gbrain.md)。配置好知识库并导入资料后，可以让助手查找相关段落，列出出处，方便回到原文核对。支持 PDF、Word、表格和 Markdown 等格式，还可按需开启 OCR。

开启知识库同步后，可在手机上复用电脑已生成的解析结果、摘要、OCR 文字和兼容的向量。接收时不会自动调用模型。同步脑页和对应文档后，还能查看来源、审核记录和历史版本，并回滚已应用的变更。

默认同步删除和恢复，电脑上的外部源文件会保留。关闭「同步删除」后，本机暂停收发删除操作，重新开启时会补齐。

![调用知识库查询工具，从两份访谈记录中找出与首次导入有关的反馈和出处](docs/images/knowledge.png)

</details>

<details>
<summary><strong>记忆与自进化</strong> · 记录偏好，回顾使用情况</summary>

打开「设置 → 记忆与自进化」，可以直接编辑长期记忆和用户画像。例如，把周报的存放位置写进长期记忆，把「先给结论，再列数据」写进用户画像。

在「每日工作笔记」中，选择日期查看或修改当天的记录，也可以点「新建笔记」补记其他日期的进展。下方的会话摘要也可以编辑，开启「会话摘要副本」同步后，改动会传到同步该会话的设备。下次压缩同一会话时，助手会重新生成这份副本。

![长期记忆、用户画像、每日工作笔记和会话摘要副本各有独立的编辑和清空入口](docs/images/memory.png)

这四类内容可以分别清空。只想删除几天的工作笔记时，点「按日期清理」，勾选一个或多个日期，核对数量后确认。点「清空全部」会预选所有日期，确认前仍能取消勾选。开启「记忆与每日笔记」同步后，对应日期的修改、删除和清空都会同步到其他设备。

<p align="center">
  <img src="docs/images/memory-clear.png" alt="按日期清理工作笔记，已勾选两个不连续的日期，另外三天的记录将保留" width="424">
</p>

「学习回顾」显示近期活动、记忆占用以及常用的工具和技能。后台评审会额外调用模型，可按[记忆与自进化说明](docs/self-evolution.md)设置预算。

![记忆与自进化页面中的功能开关、近两周活动和工具使用统计](docs/images/review.png)

</details>

<details>
<summary><strong>人格设置</strong> · 调整助手的表达风格</summary>

RClaw 默认不使用 SOUL 人格。想让助手采用特定的表达风格，可以在「设置 → 模型与配置 → 人格（SOUL）」中打开开关，点击「保存到 rclaw.toml」。

保存后可以选用内置风格，也可以导入自己编写的人格文件。重启应用后生效。随时可以关闭开关，保存并重启，原有文件和选择都会保留。

![SOUL 默认关闭，已保留的人格文件不会加载](docs/images/persona.png)

</details>

<details>
<summary><strong>数据与隐私</strong> · 查看运行目录，了解数据去向</summary>

「设置 → 运行目录」可以查看助手的工作文件。Windows 桌面版默认把数据放在用户主目录下的 `.rclaw` 文件夹中，Android 使用应用私有目录，CLI 默认在启动目录下创建 `agent/`。

![运行目录中可以查看会话导出、记忆、媒体和技能等文件夹](docs/images/workspace.png)

脑页和文档库可以分别选择。已写入脑页的内容会随脑页同步，即使它来自未选中的库或「仅本机」会话。开启前请检查脑页中是否有不想共享的资料。

使用远程模型、搜索、向量化或 OCR 服务时，相关内容可能发送给对应服务商。请妥善保管 API Key 和同步配对码。详见[数据目录与备份](docs/storage.md)和[安全设计](docs/security.md)。

</details>

## 命令行快速开始

### 1. 准备程序

在 Windows、Linux 或 macOS 上，从源码构建需要 Rust 1.91 及以上版本和 C 编译器。在仓库根目录运行以下命令，只编译 CLI，无需构建前端。

```bash
cargo build --release --locked -p rclaw-cli
```

已下载 Termux 压缩包的用户可以跳过编译，在解压后的目录执行 `chmod +x ./rclaw`。

### 2. 配置模型

在**准备启动程序的目录**新建 UTF-8 编码的 `rclaw.toml`。已有配置时请先备份。下面用向导里的智谱 GLM 普通 API 配置举例，请替换 `api_key`，并核对账号可用的模型和上下文长度。

```toml
[llm]
provider = "zhipu"
stream = true

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/paas/v4"
model = "glm-5.3-flash"
context_length = 1000000
api_key = "your-zhipu-api-key"
auth = "bearer"
```

使用智谱 Coding Plan 时，将上面的 `base_url` 换成 `https://open.bigmodel.cn/api/coding/paas/v4`。其他服务商的设置见[模型接入与配置](docs/llm.md)。

> **CLI 和 Termux 请从最小配置开始。** [完整配置示例](rclaw.toml.example)包含图形版内嵌的 gbrain 设置，直接复制会导致启动失败。若看到 `MCP[gbrain]: 无法推断传输类型`，请移除 `[mcp.servers.gbrain]` 和 `[mcp.servers.gbrain.env]` 两节，或按 [MCP 文档](docs/mcp.md)配置外部服务的 `command` 或 `url`。

### 3. 启动并验证

将 `rclaw.toml` 放在仓库根目录，使用 Termux 预编译包时放在解压目录。在同一目录下启动程序。

- Windows PowerShell 运行 `.\target\release\rclaw.exe`
- Linux 或 macOS 运行 `./target/release/rclaw`
- Termux 运行 `./rclaw`

先输入 `/help` 查看可用命令，再发一句「请只回复已连接」验证模型接口。`/tools` 和 `/skills` 分别列出当前工具与技能。

CLI 和 Windows 桌面版默认从 `agent/skills/` 加载技能。把仓库 [`skills/`](skills/) 中所需的技能及其依赖复制到这个目录，在副本中配置密钥。Android APK 首次启动会解包随附技能。详见[快速开始与配置](docs/getting-started.md)。

## 文档导航

| 主题 | 相关文档 |
| --- | --- |
| 安装与配置 | [快速开始](docs/getting-started.md) · [各平台构建与更新](docs/platforms.md) · [模型接入](docs/llm.md) |
| 日常使用 | [图形界面](docs/gui.md) · [斜杠命令](docs/slash-commands.md) · [外部通道](docs/channels.md) · [定时任务](docs/cron.md) |
| 会话与协作 | [上下文管理](docs/context-management.md) · [多智能体协作](docs/multi-agent.md) · [记忆与自进化](docs/self-evolution.md) |
| 工具与扩展 | [内置工具](docs/tools.md) · [技能目录](docs/skills-catalog.md) · [技能开发](docs/skills.md) · [MCP](docs/mcp.md) · [gbrain](docs/gbrain.md) |
| 数据与权限 | [多端同步](docs/multi-device-sync-deploy.md) · [数据目录与备份](docs/storage.md) · [安全设计](docs/security.md) |
| 参与开发 | [项目架构与目录](docs/architecture.md) · [ReAct 执行流程](docs/react-core.md) · [术语表](CONTEXT.md) |

RClaw 的核心用 Rust 编写，Windows 和 Android 通过 Tauri 共享 React 前端。开发桌面版或在仓库根目录直接运行 `cargo test` 时，先在 `crates/rclaw-desktop/ui` 运行 `npm ci` 和 `npm run build`，生成 Tauri 要嵌入的前端资源。更多命令见[开发说明](docs/architecture.md#开发)。

## 致谢

- RClaw 最初是 [CClaw](https://github.com/sky6776/CClaw) 的 Rust 实现，后来逐步发展为独立项目。
- 长程任务中的上下文压缩、会话分叉、工作流和目标管理等机制移植自 [ZCode](https://github.com/zai-org/ZCode)，详见[移植记录](docs/zcode-port-longhorizon.md)。
- 后台评审、记忆与技能维护、跨会话检索及回滚机制借鉴了 [Hermes Agent](https://github.com/NousResearch/hermes-agent)。
- QQ 的 NapCat 通道参考了 [Blockcell](https://github.com/blockcell-labs/blockcell) 的实现。
- 投研技能包改编自 [ai-berkshire](https://github.com/xbtlin/ai-berkshire)，智谱相关技能移植自 [GLM-skills](https://github.com/zai-org/GLM-skills)。
- 技能目录和按需加载方式参考了 OpenClaw 生态与 Anthropic 的技能设计。
- Android 端的本地语音识别使用 [whisper.cpp](https://github.com/ggml-org/whisper.cpp)。

## License

[MIT](LICENSE)

随仓库分发的第三方技能另有许可条款。[docx](skills/docx/LICENSE.txt)、[pdf](skills/pdf/LICENSE.txt)、[pptx](skills/pptx/LICENSE.txt) 与 [xlsx](skills/xlsx/LICENSE.txt) 的随包许可限制商业使用。使用或分发这些组件前请核对相应许可和授权。
