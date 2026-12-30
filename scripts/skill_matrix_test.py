"""用真机 Chaquopy 桥探测 APK 清单的 Python 脚本及辅助模块。"""
import argparse
import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import uuid
from pathlib import Path

if __package__:
    from .skill_assets import python_scripts
else:
    from skill_assets import python_scripts

ADB = os.environ.get("ADB") or os.path.join(
    os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT") or "",
    "platform-tools",
    "adb.exe" if os.name == "nt" else "adb",
)
INSTR = "ai.rclaw.app.test/ai.rclaw.app.SkillScriptInstrumentation"
ARGS_B64 = base64.b64encode(b'["--help"]').decode()
AUXILIARY = [
    "glm-master-skill/scripts/glm_config.py",
    "glm-master-skill/scripts/glm_ocr.py",
    "glm-master-skill/scripts/glm_output.py",
    "glm5v-multimodal/scripts/glm5v_stream.py",
    "glmv-pdf-to-ppt/scripts/generate_slide.py",
    "glmv-stock-analyst/scripts/text_chart.py",
]


def sh(args, timeout):
    return subprocess.run(
        args, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout
    )


def check_installed_apk(apk):
    package = sh([ADB, "shell", "pm", "path", "ai.rclaw.app"], timeout=30)
    path = package.stdout.strip().removeprefix("package:")
    if package.returncode or not re.fullmatch(r"/[a-zA-Z0-9_./~+=-]+/base\.apk", path):
        raise ValueError("未找到已安装的单文件 APK")
    device = sh([ADB, "shell", "sha256sum", path], timeout=120)
    with apk.open("rb") as file:
        expected = hashlib.file_digest(file, "sha256").hexdigest()
    if device.returncode or device.stdout.split()[:1] != [expected]:
        raise ValueError("设备 APK 与本次构建不一致或无法校验，请安装对应 debug APK 后重测")


def run_one(script):
    rel = f"skills/{script}"
    rid = uuid.uuid4().hex
    try:
        proc = sh(
            [
                ADB, "shell", "am", "instrument", "-w",
                "-e", "script", rel,
                "-e", "args_b64", ARGS_B64,
                "-e", "result_id", rid,
                "-e", "bundled_only", "1",
                INSTR,
            ],
            timeout=240,
        )
        text = proc.stdout + proc.stderr
        match = re.search(r"\bexit_code=(-?\d+)\b", text)
        if proc.returncode or "harness_error=" in text or not match:
            return False, f"instrumentation 失败: {text[:180]}"
        res = sh(
            [ADB, "shell", "run-as", "ai.rclaw.app", "cat",
             f"files/agent/tmp/skill-test-results/{rid}.json"],
            timeout=30,
        )
        if res.returncode:
            return False, f"读取真机结果失败: {res.stderr[:120]}"
        result = json.loads(res.stdout)
        if result["result_id"] != rid or result["script"] != rel or result.get("bundled_only") is not True:
            return False, "真机结果与本次请求不匹配"
        code = result["exit_code"]
        if type(code) is not int or code != int(match[1]):
            return False, "退出码不一致"
        note = (result["stderr"] or result["stdout"]).replace("\n", " ")[:160]
        return code == 0, f"exit={code} {result['duration_ms']}ms | {note}"
    except (OSError, subprocess.TimeoutExpired, KeyError, TypeError, ValueError, AttributeError) as exc:
        return False, str(exc)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apk", type=Path, help="校验设备安装包与指定 APK 内容相同")
    args = parser.parse_args(argv)
    if not os.path.isfile(ADB):
        sys.exit("找不到 adb：请设置 ADB 或 ANDROID_HOME/ANDROID_SDK_ROOT")
    if args.apk:
        try:
            check_installed_apk(args.apk)
        except (ValueError, OSError, subprocess.TimeoutExpired) as exc:
            sys.exit(str(exc))
    matrix = python_scripts(Path(__file__).resolve().parents[1] / "skills") + AUXILIARY
    failed = []
    for idx, script in enumerate(matrix, 1):
        ok, note = run_one(script)
        if not ok:
            failed.append(script)
        print(f"[{idx}/{len(matrix)}] {'PASS' if ok else 'FAIL'} {script}: {note}", flush=True)
    print(f"== SUMMARY: {len(matrix)} runs, PASS={len(matrix) - len(failed)}, FAIL={len(failed)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
