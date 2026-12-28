# 多端同步：部署与使用

[← 返回 README](../README.md)

你可以在自己的几台设备之间同步对话、项目分组、记忆与每日笔记、人格、技能、智能体、文档状态、任务记录和 [gbrain 知识库](gbrain.md#多端同步)。每台设备保留完整本地库，离线照常可用。服务端只需要支持列目录、读、写和删除，不运行 RClaw。

## 1. 它是怎么工作的

- **本地优先**：每台设备照常运行完整的 agent，断网或关闭同步不影响使用。
- **只追加的操作日志**：本机变更写成只追加、**端到端加密**的操作记录，按设备上传到存储；其他设备拉取解密后按规则合入。
- **不做实时镜像**：设备不同时在线也能同步，不要求公网 IP，不监听端口。
- **并发不交错**：两台设备离线续写同一会话时自动分成两支，不把消息交错合并；删除走回收站。
- **服务端看不到内容**：同步对象都是密文；`space.json` / `space-closed.json` 是明文 JSON，只含 `format`、`space_id`、`check`、`closed`。服务端仍能看到对象名、大小和时间。

| 存储 | 说明 |
|---|---|
| S3 兼容对象存储 | 阿里云 OSS / 腾讯 COS / Cloudflare R2 / MinIO |
| WebDAV | 坚果云 / Nextcloud / 群晖 / 自建 Apache、Caddy、rclone |
| 本机文件夹 | 由网盘客户端或 Syncthing 负责传输（手机一般不可用） |

## 同步范围与恢复

每台设备在「设置 → 多端同步」独立选择范围。默认勾选会话、记忆和人格。请先升级所有设备，再开启所需范围。关闭范围会停止对应内容的收发，已下载的本机副本会保留。重新开启后会补收历史，包括这期间发生的删除。

| 范围 | 新增、修改、删除与恢复 |
| --- | --- |
| 会话 | 同步空会话、消息、标题、归档、置顶等属性。离线续写可能分支。对已同步的用户或助手消息可更正显示、撤回或恢复原文，原文仍在模型上下文、导出和分支中。 |
| 附件 | 依赖会话。保存的是发消息时引用的文件版本。文件后来改变时会提示内容变化。需要跟随源文件更新时另开「工作区文件」。 |
| 记忆 | 主控长期记忆、画像和每日笔记。追加按块合并，编辑按日期替换，支持删除、批量清空和同日重建。两端同时改写同一天时，较新版本生效。每日笔记没有独立回收站。 |
| 人格、技能 | 人格库、当前人格、清空、启停，用户安装或自建的技能及启停、固定状态。人格变更和脚本授权仍按本机确认流程处理。 |
| 智能体定义 | 放宽工具限制需本机确认。打开记忆后同步智能体记忆、画像和每日笔记。移除智能体前若需备份而写入失败，会保留原件并重试。关闭记忆时保留本机记忆目录。 |
| 智能体私聊与群聊 | 依赖会话和智能体定义。同步私聊、群设置、发言及显示更正。删群时，删除端尚未收到的离线发言会在发言端保留独立副本。群成员的内部编排会话仅在本机。 |
| 项目分组、会话摘要副本 | 均依赖会话。项目名称、排序、置顶、移除、恢复和会话归属可同步。主控及开启私聊同步的智能体支持 Markdown 摘要新增、编辑、删除和重建。无对应会话的独立摘要也能同步，接收时不会新建聊天。 |
| 多会话 | 分组、总结及旧版对比记录。成员的独立聊天记录按「会话」范围同步。 |
| 文档状态 | 同名同内容共享收藏、隐藏和最近查看时间。开启会话后可显示已映射的来源。来源不授予编辑权限。移除最后一份登记时其他端隐藏对应版本并取消收藏，可在「已隐藏」中恢复显示。 |
| 工作区文件 | 同步普通文件的创建、覆盖、改名、移动、删除和恢复。范围和备份规则见下文。 |
| 定时任务、定时任务执行结果 | 默认原设备执行。单独打开执行结果后可补发已留存回执，来源设备可撤回和恢复。删除任务会撤回关联回执。 |
| 工作流历史、工作流文件 | 历史包含已结束的运行、步骤状态和输出，原端删除后撤回。文件依赖历史，包含项目脚本、快照、草稿、制品和可用检查点。 |
| 个人偏好 | 主题、字体、标题滚动、侧栏和面板、标语、已忽略的工作流卡片，以及已同步会话的模型、思考档位和联网搜索开关。付费模型的搜索服务仍须在本机配置。附件另存位置只传工作区相对路径，本机核对内容后才显示「已保存」。 |
| 备份和使用记录 | 跟随相应主范围共享人格备份、技能历史、使用次数、学习信号及群成员阅读位置。记忆正文条目一致后才应用排版。 |
| 共享回收站 | 共享会话和记忆条目副本及保留期。恢复、清除和过期会影响其他开启该范围的设备。保留天数设为 0 的设备不参与回收站副本交换。 |
| 通道资料 | 默认会话通道为 `desktop`。追加 `wxbot` 并开启会话和通道资料后，可查阅微信联系人和已建立索引的消息历史。不会登录、代发或迁移路由权限。 |
| gbrain 知识库 | Windows 桌面版和 Android APK 可选。支持库设置、脑页、文档、历史、解析图片、评测和反馈，详见[知识库多端同步](gbrain.md#多端同步)。 |

### 文件和回收站

- 工作区文件包含 `agent/` 根目录支持的普通文件和 `workspace/`、`documents/`、`files/`、`uploads/`、`media/`、`output/` 中的常见文档、表格、图片、音视频及压缩包。排除隐藏项、链接、数据库、可执行程序、根目录的 JSON 和 JSONL、已识别的敏感配置、微信原生数据目录 `media/wxbot/` 和导出目录 `output/exports/`。单文件受附件大小上限约束，默认 50 MiB。移出支持范围相当于移除原路径。
- 工作区覆盖和删除前保留可用的旧版本，可从同步回收站恢复。文件旧版本留在持有该版本的设备上，恢复后作为一次新写入传播。会话恢复会建立新线程，尽可能重新关联原项目和摘要。原线程的文件回滚检查点和未传输的附件不随会话包自动重建。
- 工作流文件来自 `workflows/`、`workflow-drafts/` 和 `workflow-artifacts/`，接收区位于 `sync/received/<来源设备>/`。在「工作流历史与接收的脚本」核对代码、参数和检查点，确认后创建本机已停止的运行。无匹配检查点时会从头开始。续跑需本机授权，检查点中的写操作需重新裁决。不会复制进程、租约、已授予的权限或通知目标。
- 历史结果最多展示 256 KiB 文本和前 512 步。标记「仅本机」会阻止相关会话、可识别的附件、工作流和定时回执继续发布。另行保存的普通文件、手动复制的内容及已写入脑页的资料可能独立同步，开启前请检查目录和内容。已封装上传或已另存的历史副本无法保证远程抹除。
- 配置文件、API Key、通道凭据、设备全局权限、项目目录路径和 gbrain 的连接配置留在本机。接收端使用自己的模型服务地址。选择同步范围不能替代设备授权，空间内所有配对设备都持有解密密钥。

**配对码 / 二维码等同于同步空间的钥匙**：内含空间密钥，带存储设置时也含存储地址与凭据；不设过期时间、可重复使用。不要截图、不要经聊天软件转发，粘贴后清空剪贴板。怀疑泄露时用「重置同步空间」换密钥，其余设备用新配对码重新加入。

## 2. 存储要求

### 2.1 共同原则

- 公网地址必须 **HTTPS**；局域网 `http://` 要在 RClaw 里显式勾选「允许不加密的 http 连接」（账号和密码会明文过网）。
- 一个**专用目录 / 桶前缀**和一个权限仅覆盖它的专用账号；不要和别的数据混放。
- 反向代理必须保留 S3 / WebDAV 方法、`Authorization`、`Depth`、`If-None-Match` 和请求体；同步路径绕过缓存（含读缓存）。
- 请求体上限按**密文对象**计：默认单附件 50 MiB 原文，且要覆盖汇总包。
- 各设备启用操作系统自动校时；S3 签名和「后写者胜」都依赖本机时间。
- 云服务器要放行**两处**：云平台安全组 + 机内 firewalld / ufw。

### 2.2 S3 兼容后端

RClaw 固定使用 **AWS SigV4**、**ListObjectsV2**、GetObject / PutObject / DeleteObject，以及创建空间用的条件 `PutObject`（`If-None-Match: *`）。账号权限至少：桶级列举（`s3:ListBucket`，若限前缀要放行 `selftest/` 和空间目录）以及对象读写删（`s3:GetObject` / `s3:PutObject` / `s3:DeleteObject`）。

- **阿里云 OSS**：标准条件头会被拒绝（400 `NotImplemented`），需要在 S3 表单里勾选「阿里云 OSS（用 x-oss-forbid-overwrite 防覆盖）」；桶必须**从未开启过版本控制**，不要勾路径风格；服务地址用 S3 兼容端点、区域填区域 ID。详见第 3 节。
- **腾讯 COS**：2024-01-01 之后创建的桶必须关闭路径式寻址，更早的桶也推荐关闭。
- 自检通过不等于条件写可用：先用同一套配置实际创建并加入一个空空间，再做双写读回验收。

### 2.3 WebDAV 后端

需要支持这些操作：

| 操作 | 用途 |
|---|---|
| `PROPFIND`（`Depth: 1` / `Depth: 0`） | 列目录 / 取对象长度（写后核对） |
| `GET` / `PUT` / `DELETE` | 读写、删除对象 |
| `MKCOL` | 创建目录（客户端会按需补建） |
| `If-None-Match: *`（条件 PUT） | 「仅创建」空间标记 |

目录列表要能通过，DAV XML 里每个文件要带 `getcontentlength`；只支持 `PROPFIND` 一半的实现会在写后核对处失败。

**条件创建的真实语义**（客户端创建 `space.json` 时总带 `If-None-Match: *`）：

- 服务端实现：对象已存在时返回 **412**，原内容保持。
- 服务端忽略、按普通 PUT 覆盖：客户端靠独立的 `space-closed.json` 保留关闭判定；旧版客户端仍可能受迟到创建影响。
- 服务端直接拒绝条件请求：客户端读回核对已有标记；目标不存在且请求被拒时创建失败。
- 需要服务端防覆盖时，用手动双写验收：第一次 `PUT If-None-Match: *` 成功，第二次返回 412、读回仍是第一次的内容。「测试连接」不覆盖这一步。

目录与账号：给 RClaw 一个专用 WebDAV 根（如 `/srv/rclaw-sync/`）；账号要能列目录、读取、建目录、写入、删除。点「读取证书」会对同源 `/` 发不带凭据的 `OPTIONS`，只用于取 TLS 握手证书。

### 2.4 本机文件夹

填一个本机绝对路径，由网盘客户端 / Syncthing 等外部工具负责传输。要求各设备看到的是同一个逻辑目录，且不要与其它数据混放；手机一般无法使用这种方式。

## 3. 阿里云 OSS：ROS 模板一键创建

[`scripts/aliyun-oss-rclaw-stack.yml`](../scripts/aliyun-oss-rclaw-stack.yml) 是阿里云**资源编排 ROS** 模板，一个资源栈创建：私有 OSS 桶（不开启版本控制、阻止公共访问）、最小权限 RAM 子账号（桶级 `ListObjects` 用 `oss:Prefix` 限制到桶内目录，目录下对象可读写删）和该子账号的 AccessKey。模板已在真实阿里云账号验证过建桶、RAM、AccessKey 与输出；创建前仍建议在 ROS 预览 / 校验，创建后到 OSS / RAM 控制台核对。

前置条件：

- OSS 的 **S3 兼容 API（AWS Signature V4）**当前已默认支持；若请求报 `0002-00000033`，先检查 Endpoint 是否为 S3 兼容端点、账号状态是否正常，仍失败可改用 Apache WebDAV。
- 2025-03-20 之后开通 OSS 的账号，访问中国内地桶的默认公网域名可能被拒（`400 PublicEndpointForbidden`）；这时用自定义域名或同地域 VPC 内网端点。
- 执行资源栈的身份（或栈执行角色）要有建 OSS 桶、设置桶级阻止公共访问、创建 RAM 用户 / 自定义策略 / 策略关联与 AccessKey 的权限。

### 3.1 创建资源栈

1. 进入 ROS 控制台，选好**目标地域**（桶建在该地域）→「资源栈 → 创建资源栈 → 选择已有模板 → 输入模板」，粘贴模板内容。
2. 填资源栈名称与 `BucketName`（全局唯一）；`Prefix` / `UserName` / `PolicyName` 默认 `rclaw` / `rclaw-oss` / `rclaw-oss-sync`（同账号重名就换一个）。
3. 先点「预览模板资源」校验，再创建。

### 3.2 复制输出并填进 RClaw

创建完成后在资源栈「输出」页拿到 `Endpoint`、`Region`、`Bucket`、`Prefix`、`AccessKeyId`、`AccessKeySecret`。

桌面 / 安卓「设置 → 多端同步 → 创建同步空间」，存储类型选 **S3 兼容对象存储**：

- 服务地址填 `Endpoint`（S3 兼容端点，不是 OSS 控制台的普通访问域名，也不带桶名 / 路径）。
- 区域填区域 ID（如 `cn-hangzhou`，不是端点里的 `oss-cn-hangzhou`）。
- 其余按表填：

| ROS 输出 | RClaw 表单字段 |
|---|---|
| `Endpoint` | 服务地址（Endpoint） |
| `Region` | 区域（Region） |
| `Bucket` | 存储桶（Bucket） |
| `Prefix` | 桶内目录（界面标「可不填」，但本模板必须填） |
| `AccessKeyId` | Access Key ID |
| `AccessKeySecret` | Secret Access Key |

勾选「阿里云 OSS（用 x-oss-forbid-overwrite 防覆盖）」，**不要勾**「路径风格的地址（path-style）」；点「测试连接」，六项（建目录并写入、列目录、读回比对、覆盖写、删除、上传 2 MB 的对象——实际 2 MiB）全过后再点「创建同步空间」。

### 3.3 硬约束与注意事项

- **`Prefix` 必须与资源栈一致**：RAM 策略的列举与对象权限都限制在这个前缀下，留空会与授权范围不一致。
- **桶必须从未开启过版本控制**：一旦开启 / 暂停过版本控制，`x-oss-forbid-overwrite` 会失效，「仅创建」语义不成立。
- **配置落在哪里**：Endpoint / Region / Bucket / Prefix / Access Key ID 写进 `rclaw.toml` 的 `[sync.s3]`；`Secret Access Key` 只存数据根下的 `sync/secrets.json`，不写进 `rclaw.toml`，也不随同步上传。
- **密钥轮换**：资源栈输出里的 AccessKey Secret 能读取该资源栈的 RAM 身份都能看到。创建完成后在 RAM 控制台另建一对密钥并切换；**所有使用旧密钥的设备都切换并确认同步正常后**，再禁用旧密钥。之后加入的新设备也要用新密钥。
- **自定义域名**：RClaw 会按虚拟主机式在填写域名前再拼桶名（填 `https://oss.example.com`、桶 `rclaw-sync`，实际请求 `https://rclaw-sync.oss.example.com`），DNS、OSS 域名绑定、证书都要按这个主机名配置（内地还需备案）；同地域 VPC 内客户端可用模板输出的 `OssInternalEndpoint`。
- **一致性验收**：需要防覆盖时，在授权前缀下做双写读回：第一次成功，第二次返回 409 `FileAlreadyExists`，读回仍是第一次的内容。
- **版本**：所有设备都要用包含「阿里云 OSS」开关的构建；v2.8.34 及更早的正式包没有这个选项。

## 4. WebDAV 部署

公共步骤只有一次：建专用目录与专用账号（能列目录 / 读 / 建目录 / 写 / 删），记下**最终客户端地址**和账号密码，然后到 [第 5 节](#5-rclaw-端创建与加入) 创建 / 加入空间并跑「测试连接」。下面先给一键脚本，再按方案只写差异。

### 4.1 阿里云 ECS 一键脚本（推荐）

仓库的 [`scripts/deploy-rclaw-webdav-aliyun.sh`](../scripts/deploy-rclaw-webdav-aliyun.sh) 面向阿里云 ECS（Debian / Ubuntu 与 Alibaba Cloud Linux / CentOS / RHEL），以 root 运行（`--print-only` 只打印配置，不需要 root），自动完成：装 Apache + mod_dav + mod_ssl、建专用目录与 Basic 账号、配置 HTTPS（默认自签 10 年，SAN 含主机名 / 公网 IP），并按需处理 SELinux 与 firewalld/ufw；首次创建账号或提供 `RCLAW_PASS` 时，还会用 curl 实测 PROPFIND 与条件创建（`If-None-Match`）。脚本幂等：未显式提供 `RCLAW_PASS` / 证书时，重跑沿用已有账号密码与证书，不会悄悄换掉已固定的指纹。

```bash
# 最简：自动生成密码，结束时只显示一次
sudo bash scripts/deploy-rclaw-webdav-aliyun.sh

# 指定密码（重跑时也用它重置）
sudo RCLAW_PASS='你自己定的密码' bash scripts/deploy-rclaw-webdav-aliyun.sh

# 有域名和受信任证书
sudo RCLAW_DOMAIN=sync.example.com RCLAW_CERT=/path/fullchain.pem RCLAW_KEY=/path/privkey.pem bash scripts/deploy-rclaw-webdav-aliyun.sh

# 只打印将写入的 Apache 配置，不落盘（不需要 root）
bash scripts/deploy-rclaw-webdav-aliyun.sh --print-only
```

| 环境变量 | 默认 | 说明 |
|---|---|---|
| `RCLAW_PORT` | `8443` | 监听端口 |
| `RCLAW_USER` | `rclaw` | Basic 用户名 |
| `RCLAW_PASS` | 自动生成 | 不填则生成并只打印一次；重跑沿用已存密码 |
| `RCLAW_DIR` | `/srv/rclaw-sync` | 同步目录 |
| `RCLAW_HOST` | 自动探测公网 IP | 客户端填写的主机名 / IP |
| `RCLAW_DOMAIN` | 空 | 有域名时填；配合下面两项证书 |
| `RCLAW_CERT` / `RCLAW_KEY` | 自签 | 已有证书 / 私钥路径（两者需同时提供）；脚本不代办 ACME |
| `RCLAW_ALLOW_IPS` | 不限制 | 只允许这些来源（空格分隔 IP/CIDR）；本机回环自动放行 |
| `RCLAW_REGENERATE_CERT` | `0` | 设为 1 强制重签自签证书；会让所有设备已固定的指纹失效 |

跑完后按输出做三件事：

1. 阿里云控制台 → 该 ECS → 安全组 → 入方向，放行 TCP 8443（或你设置的 `RCLAW_PORT`），来源填各客户端的可信出口 IP/CIDR。
2. RClaw → 多端同步 → 创建同步空间 → WebDAV：填脚本打印的地址 / 用户名 / 密码；自签证书先点「读取证书」，核对界面指纹与脚本输出一致，再点「核对过了，信任这张证书」。
3. 「测试连接」六项全过 → 创建空间。其他设备用配对码加入；配对码不带存储设置时，各自填写相同的地址 / 账号。使用自签证书时，**每台设备都要读取证书、核对指纹后再信任**。

如果账号是沿用的、脚本不知道密码，会跳过自检并明确提示；带 `RCLAW_PASS='原密码'` 重跑即可补自检。

### 4.2 rclone serve webdav（最快上手）

```bash
htpasswd -cB /etc/rclaw-webdav.htpasswd rclaw     # 交互输入密码；以后改密码去掉 -c
mkdir -p /srv/rclaw-sync
rclone serve webdav /srv/rclaw-sync \
  --addr 0.0.0.0:8443 \
  --htpasswd /etc/rclaw-webdav.htpasswd \
  --cert /etc/letsencrypt/live/sync.example.com/fullchain.pem \
  --key  /etc/letsencrypt/live/sync.example.com/privkey.pem
```

systemd 单元把同样的命令放进 `ExecStart`，加 `Restart=always`；用专用系统用户运行，给它同步目录的读写权限，以及证书（含私钥）、认证文件的读权限。客户端地址填 `https://sync.example.com:8443/`。

**限制**：rclone 的 `PUT` 把 `If-None-Match` 当普通覆盖（不实现条件创建）。RClaw 用关闭墓碑兜底，正常使用不受影响；对一致性要求高的场景用 Apache 或通过双写验收的对象存储。证书续期后要重启服务（rclone 不会自己重读）。

### 4.3 Apache httpd + mod_dav（条件创建完整）

```apache
LoadModule dav_module      modules/mod_dav.so
LoadModule dav_fs_module   modules/mod_dav_fs.so
LoadModule ssl_module      modules/mod_ssl.so

DavLockDB /var/lib/rclaw-dav/DavLock

<VirtualHost *:443>
    ServerName sync.example.com
    SSLEngine on
    SSLCertificateFile    /etc/letsencrypt/live/sync.example.com/fullchain.pem
    SSLCertificateKeyFile /etc/letsencrypt/live/sync.example.com/privkey.pem

    Alias /rclaw /srv/rclaw-sync
    <Directory /srv/rclaw-sync>
        Dav On
        Options Indexes FollowSymLinks
        AuthType Basic
        AuthName "RClaw Sync"
        AuthUserFile /etc/apache2/rclaw.htpasswd
        Require valid-user
    </Directory>
</VirtualHost>
```

先让 Apache 运行用户可写 `/var/lib/rclaw-dav` 和 `/srv/rclaw-sync`；`htpasswd -c /etc/apache2/rclaw.htpasswd rclaw` 建账号；客户端地址填 `https://sync.example.com/rclaw/`。Apache 2.4 的 mod_dav 实现条件创建，是这里语义最完整的方案。

阿里云 ECS 还要在控制台安全组放行**实际使用的端口**（本示例是 443；仓库 `scripts/deploy-rclaw-webdav-aliyun.sh` 默认 8443，按其端口填），授权对象填各客户端的可信公网 IP/CIDR；只开机器内防火墙不够。

### 4.4 Caddy + webdav 插件

```bash
xcaddy build --with github.com/mholt/caddy-webdav
caddy hash-password --algorithm bcrypt
```

```caddyfile
sync.example.com {
    root * /srv/rclaw-sync
    route {
        basic_auth {
            rclaw BCRYPT_HASH
        }
        webdav
    }
}
```

`BCRYPT_HASH` 用上一条命令的完整输出整行替换，不要保留占位符或额外空格。预建 `/srv/rclaw-sync` 并给 Caddy 运行用户读写权限。需要正确的 A/AAAA 记录与 ACME 入口；不方便开放 80/443 时用 DNS-01（还要加对应 `caddy-dns` 模块）。**限制**：该插件同样把 `If-None-Match` 当普通覆盖，与 rclone 相同；一致性要求高时用 Apache 或对象存储。

### 4.5 现成网盘 / NAS

| 服务 | 客户端填的地址 | 备注 |
|---|---|---|
| 坚果云 | `https://dav.jianguoyun.com/dav/<目录>/` | 用应用专用密码；先查套餐的请求频率、流量、列表条数与上传上限 |
| Nextcloud | `https://host/remote.php/dav/files/<用户名>/<目录>/` | 用应用密码；部署在子路径时保留安装路径 |
| AList | `https://host/dav/<挂载路径>/` | 确认驱动支持相关操作，并开放 WebDAV 读取 / 管理、建目录 / 上传、删除权限 |
| 群晖 WebDAV Server | `https://host:5006/<共享文件夹>/` | 套件里开启 HTTPS；账号要能使用套件并读写共享文件夹 |

## 5. RClaw 端创建与加入

第一台设备（创建）：

1. 「设置 → 多端同步」→「创建同步空间」。
2. 选存储类型并填连接参数；「测试连接」六项全过后创建。
3. 「添加设备」里点「显示配对码」（可显示二维码）。

其余设备（加入）：

1. 「多端同步」→「加入同步空间」，粘贴配对码或扫码。
2. 配对码自带存储设置时，先核对界面显示的地址 / 桶是不是你要连的那个；不带存储设置时按创建时的字段手填。
3. 加入后先拉取并合入远端内容，再发布本机存量；新设备首次发布可能先等约 10 分钟，防止把「别处已有的旧样子」当存量发出去。
4. 首次同步优先用非计费网络；Android 在计费网络上的首次实际同步会要求确认。

各设备在「同步哪些内容」里独立选择范围；附件需要同时开启会话；定时任务默认在原设备执行。CLI 用 `rclaw --sync-join` 粘贴配对码加入，`/sync status` 查看状态。CLI 和 Termux 不同步会话、附件和内嵌知识库。

## 6. TLS 与证书

- 公网用受信任证书（Let's Encrypt / 商业证书），RClaw 走系统与内置公共 CA。
- **自签证书**：先从服务器控制台或可信管理员处**带外取得**叶证书的 SHA-256 指纹，再在 RClaw 点「读取证书」，核对界面指纹与手上的完全一致，才点「核对过了，信任这张证书」。信任后只认这一张，换发后各设备重新核对。
- 对象存储没有 WebDAV 的指纹选项，必须用客户端信任的证书链。
- 明文 HTTP 只允许解析结果全部属于这些地址：IPv4 `10/8`、`172.16/12`、`192.168/16`、`127/8`、`169.254/16`；IPv6 `::1`、`fc00::/7`、`fe80::/10`。`100.64/10`（CGNAT / Tailscale 常用）**不算私网**。
- 即使填私网地址，没勾「允许不加密的 http 连接」也会收到「公网地址必须使用 HTTPS」提示；勾选后 Basic 凭据明文过网，只在可信局域网或受控加密组网里使用。

## 7. 常见问题

| 现象 | 原因与处理 |
|---|---|
| 测试连接 401 / 403 | S3：Access Key / Secret 不对，或 RAM 没有桶级列举与对象读写删权限；WebDAV：用户名 / 应用密码不对，或账号没有该目录权限 |
| 提示「公网地址必须使用 HTTPS」 | 没勾允许明文，或地址的任一 DNS 解析结果超出第 6 节范围 |
| 提示证书错误 | 自签证书没带外核对并信任指纹，或指纹已变；公网证书检查域名 / 有效期 / 证书链 |
| 大附件传不上去 / HTTP 413 | 服务端、反代或隧道的请求体上限按密文对象计（默认单附件 50 MiB 原文），且要覆盖汇总包 |
| 上传停滞或一直等响应 | 建连失败约 20 秒超时；上传进度停滞约 60 秒判超时；请求体交完后等响应最多 15 分钟。分别查网络 / 端口、服务端落盘与代理超时 |
| 同步偶尔慢 / 停 | 服务端不可达会退避重试（普通错误 5 秒起、最长 5 分钟；429/503 按 `Retry-After`，限制在 5 秒至 15 分钟）。恢复后靠后续重试或下一次同步继续 |
| OSS 报 `0002-00000033` | 当前 OSS 默认支持 S3 兼容 API（AWS Signature V4）；先检查 Endpoint 是否为 S3 兼容端点、账号状态是否正常，仍失败可改用 Apache WebDAV |
| OSS 报 `PublicEndpointForbidden` | 2025-03-20 后开通的账号访问内地桶默认公网域名受限：用自定义域名（按 `<bucket>.<域名>` 绑定并配证书），或同地域 VPC 用 `-internal` 端点 |
| OSS 报 `NotImplemented`（400） | 没勾「阿里云 OSS」开关，客户端发的仍是 `If-None-Match` |
| OSS 上第二次写同一对象仍成功 | 桶开启 / 暂停过版本控制，`x-oss-forbid-overwrite` 失效；换一个从未开过版本控制的桶 |
| 测试连接 404，或「列目录里没有刚写入的对象」 | 地址不是刚建的专用目录，或代理没把 DAV 路由到后端；客户端会自动补末尾斜杠 |
| 测试连接 409 /「上级目录不存在」 | 父目录缺失；先在服务端建好存储根与父目录，再确认 `MKCOL` / `PUT` 送到正确后端 |
| 提示「这个地址不支持 WebDAV」或 `PROPFIND` 失败 | 路由不对，或服务端缺 DAV 模块（nginx 自带 dav 不支持 `PROPFIND`，换 Apache / Caddy / rclone） |
| 重置后旧设备还能打开旧空间 | 条件创建被服务端忽略：rclone / Caddy 插件都有这个限制；改用 Apache 或通过双写验收的对象存储，并升级旧设备 |

## 8. 没有公网 IP 怎么办

存储服务器可以是家里的电脑、NAS 甚至手机，只要**同步时**设备能连上它。每台设备都要从它实际使用的网络完成一次「测试连接」。

1. **组网（推荐）**：Tailscale / ZeroTier / WireGuard 把设备放进同一个虚拟局域网，填服务真实可达的虚拟 IP。Tailscale 的 `100.64/10` 不在私网判定里：启用 MagicDNS + HTTPS，用 `Serve` 代理到 `https://<机器>.<tailnet>.ts.net/`，或给 DAV 监听器部署该证书。
2. **隧道**：Cloudflare Tunnel / frp / ngrok 把本机 WebDAV 映射到公网域名。注意请求体大小、超时和并发限制；额外访问控制必须对客户端透明（RClaw 无法完成浏览器登录 / 验证码 / 专用请求头认证），保留专用 Basic Auth，再用私有组网或来源 IP 规则限制。
3. **IPv6**：服务端有公网可路由 IPv6、DAV 监听该地址、客户端实际可达，三点同时满足；配 AAAA + DDNS + 防火墙放行，仍然用 HTTPS。
4. **路由器端口映射**：需要公网 IPv4；先确认 WAN 地址可入站（不少宽带是 CGNAT）。
5. **手机当服务器**：临时可用，受 Doze / 省电 / 后台限制，不适合长期；长期用 NAS / 迷你主机 7×24。

家里电脑睡眠 / 关机时同步暂停（客户端退避重试，恢复后继续）；动态 IP 用 DDNS 或组网工具解决。

## 9. 检查清单与备份

- [ ] 专用目录 / 桶前缀、专用账号；父目录存在；运行用户对目录与 DAV 锁库有写权限
- [ ] 代理保留 S3 / WebDAV 方法、`Depth`、`Authorization`、`If-None-Match` 和请求体；同步路径绕过缓存
- [ ] HTTPS 证书有效，或自签证书已**带外核对**并固定指纹
- [ ] 账号权限：S3 有桶级 `ListBucket` 与对象读写删（限前缀时覆盖 `selftest/` 和空间目录）；WebDAV 能列目录 / 读 / 建目录 / 写 / 删
- [ ] 请求体上限按密文对象核对，并覆盖汇总包；实际传过一个大对象
- [ ] OSS：勾选「阿里云 OSS」、桶从未开启版本控制、未勾 path-style；服务地址是 S3 兼容端点、区域填区域 ID；账号支持 S3 兼容 API 的 AWS Signature V4（当前 OSS 默认支持）；RAM 授权覆盖 `selftest/` 与空间目录；在授权前缀下完成双写验收；资源栈输出的 AK 已轮换（所有设备切到新密钥后再禁用旧密钥）
- [ ] 目录列表与对象长度查询都能通过（`Depth: 1/0`，DAV XML 带 `getcontentlength`）
- [ ] 条件创建已验收（第二次 `PUT If-None-Match: *` 返回 412、读回第一次内容；OSS 模式对应 409 `FileAlreadyExists`），或已知服务端不实现并接受墓碑兜底
- [ ] 防火墙只放行需要的端口；公网暴露时限制来源 IP；云服务器安全组与机内防火墙两处都放行
- [ ] 在 RClaw 里「测试连接」六项全过，并实际创建 / 加入一个空空间
- [ ] 第一台设备创建空间后，配对码只在自己设备之间传递
- [ ] 各设备按需选择同步范围；附件记得同时开启会话
- [ ] 各设备启用操作系统自动校时
- [ ] 服务端有备份策略：
      - **关闭前的空间**：用同一时间点的存储快照，或在所有写入 / 清理暂停时完整复制（普通文件级复制可能跨 `heads/` 更新、漏掉新对象）。按 `space_id` 保存对应配对码（不带存储密码、离线或加密保存）和恢复位置。
      - **已关闭的空间**（`space.json` 的 `closed: true` 或存在 `space-closed.json`）：只作归档，别删标记、别改 `closed`，也别覆盖回生产根。
      - **恢复演练**：在隔离、可写的存储根还原关闭前快照（保留 `<space_id>/` 层级），用空白本机数据根启动客户端，用不带存储设置的配对码加手填地址「加入」，开启「会话」与「附件」，等拉取完成后实际下载并打开一个附件。空间重置会换密钥，旧备份只能用旧配对码恢复。
