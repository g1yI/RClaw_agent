---
name: pptx
metadata:
  author: Z.AI
  version: "1.1"
description: 制作、编辑和预览 PPTX 幻灯片，按模板生成演示文稿。桌面需对应工具，APK 无 shell。
license: Proprietary. LICENSE.txt has complete terms
---

# PPTX · RClaw

原技能来自 Z.AI 生产力技能包 v1.1，随附 `LICENSE.txt` 含商用限制。

- 桌面用 shell 和文件工具。`<skill_directory>` 指本文件所在的绝对目录，默认位于 agent 存储根下的 `skills/pptx`。项目模式下 shell 相对路径指向当前项目，先核实技能根和输入文件。
- APK 没有 shell。可以提供文本方案，或用当前已授权且可用的工具完成支持的步骤。需要本地脚本、Office 转换或渲染时说明限制，不声称已生成或检查文件。
- 只检查本次需要的依赖。安装软件、下载字体、修改系统配置前确认已有对应授权，未授权先说明用途和影响并征得同意。缺少工具时可以使用已授权的等效方案，说明差异和未验证项。
- 新文件放在工作区 `pptx_output/`，编辑默认另存为输入旁的 `<stem>_updated.pptx`。选用未占用的文件名。只有明确要求原地修改时才先在输入旁备份。不要写回技能目录。

## 选择流程

| 任务 | 按需读取与执行 |
|---|---|
| 只读或提取文字 | 用 `python3 -m markitdown deck.pptx` 或 python-pptx 检查内容和页码，保持源文件不变 |
| 只改一页文字、数字或调整页序 | 只读 `references/edit.md`，限定目标页和形状。保留段落与 run 的样式，递归检查组合对象 |
| 用现有模板制作新稿 | 先读 `references/template.md`，继承母版、版式和主题；按实际编辑方式再查 `references/edit.md` |
| 从头制作或重新设计 | 读 `references/design.md`。使用 Node.js 时加读 `references/pptxgenjs.md`，也可用 python-pptx |
| 转 PDF、生成预览 | 直接按下方步骤，检查 LibreOffice 和生成图片所需的 pdftoppm |

先用 `python3 -c "import pptx"`、`node -e "require('pptxgenjs')"` 或 `soffice --version` 等确认对应工具可用。仅在获授权后安装缺失的依赖。

## 交付检查

保存后重开副本，确认页数、顺序和目标文字。抽查未编辑页无意外变化，检查模板占位符、文字溢出、图形重叠及中文字体。使用用户给出的事实和来源，不虚构数据。对修改过的版面渲染核验，涉及全稿设计时逐页检查。

## 10. QA (recommended)

**Content QA:** check for missing content, typos, wrong order; when using a template, grep for leftover placeholders (`xxx`, `lorem`, `TODO`, `[insert`, etc.).

**Code QA:** run a short `python-pptx` script over the finished deck to flag text overflow (estimated text height/width vs. the shape box, plus boxes outside the slide) and overlap (bounding-box intersection between two text-bearing shapes), then fix the real hits and re-run.

**Visual QA** once only: render the deck to images and read them into context for visual inspection when necessary. Do not call an external VLM to check slides for visual QA.

**Output QA (before handing the deck over):** the user's original input file is untouched at its original path (unless the user explicitly asked for in-place editing); any backup you created stays next to it — these are NOT temp/retry artifacts. The deliverable is a new file (`<stem>_updated.pptx`), and intermediate renders (the PDF and per-slide PNGs from the commands below) are cleaned up.

PPTX → images is **two steps** — `pdftoppm` reads PDF, not `.pptx`, so LibreOffice must convert first:

```bash
# Step 1: PPTX → PDF (LibreOffice; also the command for any "export deck as PDF" request)
soffice --headless --convert-to pdf --outdir <out_dir> deck.pptx

# Step 2: PDF → per-slide PNGs
pdftoppm -png -r 150 <out_dir>/deck.pdf <out_dir>/slide
# Generates slide-1.png, slide-2.png, ...
```

可使用 soffice 已有的绝对路径。并行转换需独立的临时用户配置目录，用 `-env:UserInstallation=<临时目录的 file URI>` 指定。预览只作检查时清理本次生成的中间文件，保留用户要求的交付格式。

## Code Style Guidelines

**IMPORTANT**: When generating code for PPTX operations:

- Write concise code
- Avoid verbose variable names and redundant operations
- Avoid unnecessary print statements

## Final response conventions（RClaw 版）

RClaw 不渲染 `::zcode-file-citation` 指令，按以下约定报告结果：

- 交付 / 引用文件一律给出【工作区相对路径】的普通 Markdown 链接（如 `pptx_output/report.pptx`），内联在正文里，不要堆成结尾清单；每个最终文件只报一次。
- 汇报代表性改动与结论本身；不要逐页 / 逐张罗列，也不要把中间产物（渲染 PNG、临时脚本、QA 报告）当交付物报出，除非用户点名要。
- 问答类任务（不改文件）不要顺手重导出或改写源文件。
- 源文件保持只读：非就地编辑时另存副本交付（`<stem>_updated.<ext>` 放在源文件旁），不经确认不覆盖用户原文件。
