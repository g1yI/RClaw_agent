#!/usr/bin/env python3
"""Termux-friendly batch wrapper for the shared GLM-OCR API script."""

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

MASTER_SCRIPTS = Path(__file__).resolve().parents[2] / "glm-master-skill" / "scripts"
if str(MASTER_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(MASTER_SCRIPTS))

from glm_output import checked_output, open_text_output


def fail(code, message):
    print(json.dumps({"success": False, "error": {"code": code, "message": message}}, ensure_ascii=False))
    raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(
        description="Batch-parse images or PDFs through the shared GLM-OCR script"
    )
    parser.add_argument("files", nargs="+", help="Input image/PDF paths")
    parser.add_argument("--output", "-o", help="Optional UTF-8 JSON output file")
    parser.add_argument("--pretty", action="store_true", help="Pretty-print JSON")
    default_config = (
        Path(__file__).resolve().parents[2] / "glm-master-skill" / "config.toml"
    )
    parser.add_argument(
        "--config",
        default=str(default_config),
        help="Shared GLM TOML configuration file",
    )
    args = parser.parse_args()

    paths = [str(Path(raw).resolve()) for raw in args.files]
    missing = [path for path in paths if not Path(path).is_file()]
    if missing:
        fail("INPUT_ERROR", f"Input file not found: {missing[0]}")
    try:
        output_path = checked_output(args.output, [*paths, args.config])
    except (OSError, ValueError) as exc:
        fail("INPUT_ERROR", str(exc))

    cli = (
        Path(__file__).resolve().parents[2]
        / "glmocr"
        / "scripts"
        / "glm_ocr_cli.py"
    )
    android = os.environ.get("RCLAW_ANDROID") == "1"
    results = []
    for path in paths:
        if android:
            # APK：无独立解释器可 spawn（sys.executable 指向宿主进程），
            # 进程内 runpy 运行目标 CLI，捕获 stdout 供 JSON 解析。
            import io as _io
            import runpy
            from contextlib import redirect_stdout

            argv_backup = sys.argv[:]
            buffer = _io.StringIO()
            sys.argv = [str(cli), "--file", path, "--config", args.config]
            exit_code = 0
            try:
                with redirect_stdout(buffer):
                    try:
                        runpy.run_path(str(cli), run_name="__main__")
                    except SystemExit as exit_error:
                        code = exit_error.code
                        if code in (None, 0):
                            exit_code = 0
                        elif isinstance(code, int):
                            exit_code = code
                        else:
                            # sys.exit("msg") 的字符串退出码：当作失败归一为 1。
                            exit_code = 1
                    except Exception as exc:
                        # 桌面分支经进程隔离，异常只表现为非零退出码；进程内运行
                        # 必须就地转成干净的失败退出，否则异常穿出中断后续文件批次。
                        raise SystemExit(f"glmocr CLI 异常: {path}: {exc}") from exc
            finally:
                sys.argv = argv_backup
            output = buffer.getvalue()
            if exit_code != 0:
                if not output:
                    fail("OCR_ERROR", f"glmocr CLI 失败: {path}")
                print(output.rstrip())
                raise SystemExit(1)
            try:
                results.append(json.loads(output))
            except json.JSONDecodeError as exc:
                raise SystemExit(f"glmocr CLI 输出不是 JSON: {exc}\n{output[:500]}") from exc
            continue
        completed = subprocess.run(
            [
                sys.executable,
                str(cli),
                "--file",
                path,
                "--config",
                args.config,
            ],
            text=True,
            encoding="utf-8",
            capture_output=True,
        )
        if completed.returncode != 0:
            if not completed.stdout:
                fail("OCR_ERROR", completed.stderr)
            print(completed.stdout.rstrip())
            raise SystemExit(1)
        results.append(json.loads(completed.stdout))

    payload = {
        "success": True,
        "backend": "termux-direct-api",
        "results": results,
    }
    text = json.dumps(payload, ensure_ascii=False, indent=2 if args.pretty else None)
    if output_path:
        try:
            with open_text_output(output_path) as handle:
                handle.write(text + "\n")
        except (OSError, UnicodeError) as exc:
            fail("OUTPUT_ERROR", str(exc))
        print(f"Result saved to: {output_path}", file=sys.stderr)
    print(text)


if __name__ == "__main__":
    main()
