"""Validate the actual public APK skill assets before packaging (Python 3.12)."""
import sys
import tomllib
from pathlib import Path


def python_scripts(root: Path) -> list[str]:
    scripts = set()
    for manifest in root.glob("*/skill.toml"):
        for entry in tomllib.loads(manifest.read_text(encoding="utf-8-sig"))["entrypoints"]:
            if entry["runtime"] != "python" or entry.get("exclude_from_apk", False):
                continue
            script = manifest.parent / entry["script"]
            if not script.is_file() or not script.resolve().is_relative_to(manifest.parent.resolve()):
                raise ValueError(f"缺少或越界的 APK 技能脚本: {script}")
            scripts.add(script.relative_to(root).as_posix())
    if not scripts:
        raise ValueError(f"找不到 APK 技能入口: {root}")
    return sorted(scripts)


def check_config(value, path):
    if isinstance(value, dict):
        for key, child in value.items():
            if key.lower().endswith(("api_key", "token", "password", "secret", "access_key")) and child:
                raise ValueError(f"公共 APK 技能配置中存在非空凭据: {path} [{key}]")
            check_config(child, path)
    elif isinstance(value, list):
        for item in value:
            check_config(item, path)


def verify(root: Path):
    for path in root.rglob("*"):
        name = path.name.lower()
        if (name in {"local", "config.env", "config.json"}
                or name.startswith((".env", "config.env.", "config.json.", "config.toml."))
                or "_key.toml." in name):
            raise ValueError(f"公共 APK 含有本地技能配置: {path}")
        if path.is_file() and name.endswith(".toml") and name != "skill.toml":
            check_config(tomllib.loads(path.read_text(encoding="utf-8-sig")), path)
    print(f"Public APK skill assets verified: {len(python_scripts(root))} Python scripts")


if __name__ == "__main__":
    verify(Path(sys.argv[1]))
