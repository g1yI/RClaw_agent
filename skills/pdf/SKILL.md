---
name: pdf
metadata:
  author: Z.AI
  version: "1.1"
description: 合并、拆分、提取、填写或生成 PDF，Office、HTML 转 PDF。桌面需对应工具，APK 无 shell。
license: Proprietary. LICENSE.txt has complete terms
---

# PDF · RClaw

原技能来自 Z.AI 生产力技能包 v1.1，随附 `LICENSE.txt` 含商用限制。

- 桌面用 shell 和文件工具。`<skill_directory>` 指本文件所在的绝对目录，默认位于 agent 存储根下的 `skills/pdf`。项目模式下 shell 相对路径指向当前项目，先核实技能根和输入文件。
- APK 没有 shell。可以提供文本方案，或用当前已授权且可用的工具完成支持的步骤。需要本地脚本、Office 转换或渲染时说明限制，不声称已生成或检查文件。
- 只检查本次需要的依赖。安装软件、下载字体、修改系统配置前确认已有对应授权，未授权先说明用途和影响并征得同意。缺少工具时可以使用已授权的等效方案，说明差异和未验证项。
- 新文件放在工作区 `pdf_output/`，编辑默认另存为输入旁的 `<stem>_updated.pdf`。选用未占用的文件名。只有明确要求原地修改时才先在输入旁备份。不要写回技能目录。

## Script Path Setup

设置 `PDF_SKILL_DIR="<skill_directory>"`。以下 Bash 示例可在 Windows 用实际 Python 可执行文件和绝对路径运行。`python3 "$PDF_SKILL_DIR/scripts/pdf.py" env.check` 只检查环境；缺少非本次所需依赖时仍可继续。已获授权后再按 `env_setup/setup.md` 安装，交互式安装脚本路径是 `skills/pdf/scripts/setup.sh`。

## 选择流程

**只合并 PDF** 时检查 `pikepdf`，按用户要求的文件顺序执行下方命令。确认源文件完整、产物能打开、总页数等于各输入页数之和且顺序无误。无需加载排版说明。

```bash
python3 "$PDF_SKILL_DIR/scripts/pdf.py" pages.merge a.pdf b.pdf -o merged.pdf
```

其他任务先读对应说明。只有需要设计或排版时才加载相关细则。

| 目标 | 使用说明 |
|---|---|
| 提取、拆分、填表、Office 转 PDF、现有 PDF 重排 | `briefs/process.md`，加密、OCR、批处理另查 `briefs/process-advanced.md` |
| 报告、合同、试卷、普通简历 | `briefs/report.md`，用 ReportLab |
| 海报、邀请函、视觉作品、需保留 emoji 或特殊页面尺寸 | `briefs/creative.md`，海报加读 `briefs/poster.md` |
| 论文、LaTeX、复杂公式、学术简历 | `briefs/academic.md` |
| 输入模板需重新设计 | 先按 `briefs/process.md` 提取样式和内容，再选对应设计流程 |
| 混合需求、路由选择不清楚 | `references/routing.md` |
| 查询 CLI、脚本和素材索引 | `references/tooling.md` |

- 报告和学术封面遵循 `typesetting/cover.md` 与 `scripts/cover_render.py`，创意封面在 HTML 内完成。
- 含图表或流程图时查 `references/figures.md` 和 `typesetting/charts.md`。任何 HTML→PDF 路线都先读 `references/html.md`，按渲染前检查执行。
- 保留用户原文、专名及特殊字符，用支持相应语言的字体并核实显示效果，不自动翻译或改写。

## Content Rules

- **Language**: Match user's query language. Chinese query → Chinese PDF.
- **Page/word count**: Respect explicit constraints (±20%). Unspecified → completeness over brevity.
- **Outline**: User-provided outlines are sacred. No reordering without asking.
- **Citations**: No fabrication. Chinese → GB/T 7714, English → APA. Search to verify.
- **Multi-part requests**: Generate ALL parts - never silently drop a component.
- **Original file preserved**: User-provided input files are read-only by default. Deliverables go to new files (`<stem>_updated.pdf` next to the input); edit an original in place only when the user explicitly asks — and then copy it to `<stem>_backup.pdf` next to it (never `/tmp`) first. Every `-o` target must be a new path; never pass the input path to `-o`. See `briefs/process.md`.

## 交付检查

对新排版、重排或生成的 PDF，按 `references/quality.md` 完成自动检测和对应版面检查。核对页面顺序、空页、字体、溢出、插图和表格。报告实际执行的检查和仍未验证的内容。对提取等只读任务核对来源与范围，不重写原文件。

### PDF Metadata (all briefs)
ALL PDFs must have: Title, Author (default "Z.ai"), Creator, Subject.

### Delivery Summary (all briefs)
Report to user: file path, size, page count. Academic adds word/image count. Creative adds per-page verification.

**HTML→PDF route deliverables (MANDATORY — applies to ALL briefs that use Playwright/HTML to generate PDF):**
Whenever the HTML→PDF pipeline is used (Creative route, Report cover bypass, Direct HTML Flow posters, or any Playwright `page.pdf()` path), you MUST deliver **both files** to the user:
1. **HTML** — the source HTML file, so the user can edit and reuse the design
2. **PDF** — the final vector PDF (`page.pdf()` output)

Optionally also provide:
3. **Image** — a full-page screenshot/preview image (PNG or JPG) for quick sharing on chat/social media

All file paths must be reported to the user. **Never deliver only the PDF without the HTML source.**

## Final response conventions（RClaw 版）

RClaw 不渲染 `::zcode-file-citation` 指令，按以下约定报告结果：

- 交付 / 引用文件一律给出【工作区相对路径】的普通 Markdown 链接（如 `pdf_output/report.pdf`），内联在正文里，不要堆成结尾清单；每个最终文件只报一次。
- 汇报代表性改动与结论本身；不要逐页 / 逐张罗列，也不要把中间产物（渲染 PNG、临时脚本、QA 报告）当交付物报出，除非用户点名要。
- 问答类任务（不改文件）不要顺手重导出或改写源文件。
- 源文件保持只读：非就地编辑时另存副本交付（`<stem>_updated.<ext>` 放在源文件旁），不经确认不覆盖用户原文件。
