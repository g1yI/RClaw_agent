---
name: extract-archive
description: ZIP、tar、gz 等压缩包。查看包里有什么只用 list；明确要求解压才用 extract，保留已有文件。
---

# 解压压缩包（extract-archive）

桌面和 APK 均可通过 Python 动态工具处理，无需 shell。

## 何时使用

- 用户发来压缩包（常落在 `uploads/`）并要求解压、查看内容或取出其中文件
- 需要把某个 tar.gz / zip 展开到指定目录继续处理

## 如何使用

先 read 本 SKILL.md 激活 Manifest。只问“包里有什么”、查看目录或列文件时，仅调用只读工具，不解压：

```
skill__extract_archive__list(archive="uploads/pkg.zip")
```

明确要求解压或取出文件时才调用：

```
skill__extract_archive__extract(archive="uploads/pkg.tar.gz")
skill__extract_archive__extract(archive="uploads/pkg.zip", dest="work/pkg")
```

- `archive` 和 `dest` 相对 agent 存储根解析。项目模式下先核对输入位置，不能假定项目目录下的同名路径指向同一文件。
- `dest`（仅解压可选）：新目录或空目录；缺省解到压缩包同目录下以主干命名的子目录
  （`uploads/pkg.tar.gz` → `uploads/pkg/`）

## 支持格式

- zip
- tar / tar.gz / tgz / tar.bz2 / tbz2 / tar.xz / txz
- 单文件 .gz / .bz2 / .xz（解包到目标目录）
- **不支持**：7z / rar / cab / iso / dmg（会明确报错，请让用户在电脑解压后再传）

## 安全与乱码

- 解压前做路径穿越防护（zip slip / tar 成员含 `..`、绝对路径、盘符的条目会被跳过并警告）
- tar 只解压普通文件和目录，跳过链接和设备文件
- Windows 产出的中文 zip 尝试按 GBK 等编码修正名字

## 注意事项

- 目标目录非空时停止，改用新目录并告知用户。不要删除旧文件来重试。
- 解压完成后依据目标目录路径与顶层条目清单继续处理文件。
