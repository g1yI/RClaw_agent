"""离线检查多媒体技能文档中的单行 JSON / JSONL 调用示例。"""

import json
import re
import tomllib
import unittest
from pathlib import Path

SKILLS = Path(__file__).resolve().parents[2]


def entrypoints(skill):
    return tomllib.loads((skill / "skill.toml").read_text(encoding="utf-8"))["entrypoints"]


def accepts(entry, example):
    args = {arg["name"]: arg for arg in entry.get("arguments", [])}
    required = {name for name, arg in args.items() if arg.get("required")}
    if not required <= example.keys() <= args.keys():
        return False
    for name, value in example.items():
        arg = args[name]
        if arg["type"].endswith("_array") != isinstance(value, list):
            return False
        if "values" in arg and value not in arg["values"]:
            return False
    constraints = entry.get("constraints", {})
    for group in constraints.get("exactly_one", []):
        if len(example.keys() & set(group)) != 1:
            return False
    return all(example.keys() & set(group) for group in constraints.get("at_least_one", []))


class SkillExampleTests(unittest.TestCase):
    def test_media_examples_match_manifest(self):
        checked = set()
        for path in SKILLS.glob("*/skill.toml"):
            skill = path.parent
            if not skill.name.startswith(("glm", "seed", "happyhorse")):
                continue
            entries = entrypoints(skill)
            if skill.name.startswith("glmv-pdf-to-"):
                # 两个 PDF 工作流都借用 GLM-5V 分析页面图片。
                vision = entrypoints(SKILLS / "glm5v-multimodal")
                entries.extend(e for e in vision if e["name"] == "analyze-images")
            doc = (skill / "SKILL.md").read_text(encoding="utf-8")
            for block in re.findall(r"```jsonl?\n(.*?)\n```", doc, re.DOTALL):
                for line in block.splitlines():
                    if not line.startswith("{") or not line.endswith("}"):
                        continue
                    example = json.loads(line)
                    if example.keys() & {"ok", "questions", "split_reason"}:
                        continue  # 服务响应、ask_user 和 Agent 的参数不属于本技能。
                    with self.subTest(skill=skill.name, fields=list(example)):
                        self.assertTrue(any(accepts(entry, example) for entry in entries), line)
                        checked.add(skill.name)
        self.assertIn("happyhorse-r2v", checked)
        self.assertIn("glmocr-table", checked)


if __name__ == "__main__":
    unittest.main()
