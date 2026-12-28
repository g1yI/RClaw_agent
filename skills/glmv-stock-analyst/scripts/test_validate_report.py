#!/usr/bin/env python3
"""Offline checks for the report handoff from an independent agent."""

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

import validate_report


def valid_meta() -> dict[str, object]:
    return {
        "投资观点": "中性",
        "行动建议": "观望",
        "风险等级": "中",
        "观点置信度": 0.6,
        "数据截至": "2026-07-31",
        "币种": "CNY",
        "现价": 10.0,
        "目标价": None,
        "目标期限月": None,
        "上行空间_pct": None,
        "估值方法": None,
        "止损位": 9.0,
        "支撑位": [9.5],
        "压力位": [11.0],
        "PE_ttm": 15.0,
        "PB": 2.0,
        "股息率_pct": 1.5,
    }


class ReportHandoffTests(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.directory = Path(folder.name)
        self.report = self.directory / "report.md"
        self.meta = self.directory / "meta.json"
        self.chat = self.directory / "webchat_summary.md"
        (self.directory / "summary.json").write_text('{"currency":"CNY"}', encoding="utf-8")
        self.meta.write_text(json.dumps(valid_meta()), encoding="utf-8")
        self.chat.write_text("聊天报告\n<!-- report-end -->", encoding="utf-8")
        self.report.write_text("正文\n<!-- report-end -->", encoding="utf-8")

    def test_large_report_is_checked_in_full(self) -> None:
        raw = ("含图表的报告\n" * 100_000 + "结论\n<!-- report-end -->").encode()
        self.report.write_bytes(raw)
        files = validate_report.validate_report(self.directory)
        self.assertEqual(files["report.md"]["bytes"], len(raw))
        self.assertEqual(files["report.md"]["sha256"], hashlib.sha256(raw).hexdigest())
        self.assertEqual(self.report.read_bytes(), raw)

    def test_missing_or_partial_output_is_not_deliverable(self) -> None:
        self.report.write_text("只有开头", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "report.md"):
            validate_report.validate_report(self.directory)
        self.report.write_text("正文\n<!-- report-end -->", encoding="utf-8")
        self.chat.unlink()
        with self.assertRaisesRegex(ValueError, "webchat_summary.md"):
            validate_report.validate_report(self.directory)

    def test_meta_must_be_complete_and_match_market(self) -> None:
        for field, value in [("现价", None), ("数据截至", "2026-02-30"), ("币种", "USD")]:
            meta = valid_meta()
            if value is None:
                del meta[field]
            else:
                meta[field] = value
            self.meta.write_text(json.dumps(meta), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, field):
                validate_report.validate_report(self.directory)

    def test_incomplete_and_unreadable_markdown_is_rejected(self) -> None:
        end = "<!-- report-end -->"
        for body in ["结论", "正文\n<!-- report-next -->\n", f"开头\n{end}\n", "字" * 90_000 + "\n",
                     ("字" * 50_000 + "\r") * 2 + "\n"]:
            self.chat.write_bytes((body + end).encode())
            with self.assertRaisesRegex(ValueError, "webchat_summary.md"):
                validate_report.validate_report(self.directory)

    def test_conflicting_duplicate_kpi_is_rejected(self) -> None:
        text = json.dumps(valid_meta(), ensure_ascii=False)
        self.meta.write_text('{"现价": 99,' + text[1:], encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "现价"):
            validate_report.validate_report(self.directory)

    def test_json_whitespace_matches_renderer_with_bom(self) -> None:
        text = json.dumps(valid_meta(), ensure_ascii=False)
        self.meta.write_text(" \t" + text + "\n", encoding="utf-8-sig")
        validate_report.validate_report(self.directory)
        for space in ("\u3000", "\u00a0", "\f"):
            with self.subTest(space=space):
                self.meta.write_text(space + text, encoding="utf-8-sig")
                with self.assertRaises(json.JSONDecodeError):
                    validate_report.validate_report(self.directory)

    def test_market_must_come_from_fetch_summary(self) -> None:
        (self.directory / "summary.json").write_text("{}", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "summary.json"):
            validate_report.validate_report(self.directory)


if __name__ == "__main__":
    unittest.main()
