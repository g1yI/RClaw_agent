import contextlib
import io
import json
import re
import sys
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

import fund_fallback


class FundFallbackTests(unittest.TestCase):
    def test_dynamic_nav_rejects_oversized_json_but_not_default_rows(self):
        root = Path(__file__).resolve().parents[1]
        manifest = tomllib.loads((root / "skill.toml").read_text(encoding="utf-8"))
        entry = next(e for e in manifest["entrypoints"] if e["name"] == "nav")
        argv = ["fund", *entry["fixed_args"], "--code", "000001"]
        row = {"净值日期": "2024-01-02", "累计净值": 1.5}
        with patch.object(sys, "argv", argv), patch.object(fund_fallback, "_import_akshare"), \
                patch.object(fund_fallback, "_retry_call"), patch.object(fund_fallback, "_df_records", return_value=[row] * 2000):
            with contextlib.redirect_stdout(io.StringIO()) as out:
                fund_fallback.main()
            self.assertEqual(len(json.loads(out.getvalue())["rows"]), 500)
            argv.extend(["--rows", "2000"])
            with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit) as error:
                fund_fallback.main()
            self.assertEqual(error.exception.code, 2)
            self.assertIn("rows", json.loads(out.getvalue())["error"])
            argv.remove("--skill-output")
            with contextlib.redirect_stdout(io.StringIO()) as out:
                fund_fallback.main()
            self.assertEqual(len(json.loads(out.getvalue())["rows"]), 2000)

    def test_empty_profile_and_nav_fields_are_not_valid_data(self):
        for args, rows in (
            (["profile"], [[{"item": "基金名称", "value": None}], [{"净值日期": "2025-01-01", "单位净值": None}]]),
            (["nav"], [[{"净值日期": "2025-01-01", "累计净值": None}]]),
        ):
            with self.subTest(args=args), patch.object(sys, "argv", ["fund", *args, "--code", "000001"]), \
                    patch.object(fund_fallback, "_import_akshare"), patch.object(fund_fallback, "_retry_call"), \
                    patch.object(fund_fallback, "_df_records", side_effect=rows), \
                    patch.object(fund_fallback, "_emit"), self.assertRaises(SystemExit):
                fund_fallback.main()

    def test_rank_manifest_filters_only_when_requested(self):
        rows = [{"基金简称": name, "近1年": score}
                for name, score in [("甲混合", 3), ("乙债券", 2), ("丙指数", 1)]]
        with patch.object(fund_fallback, "_import_akshare"), patch.object(fund_fallback, "_emit") as emit, \
                patch.object(fund_fallback, "_retry_call"), patch.object(fund_fallback, "_df_records", return_value=rows):
            for options, expected in [
                (["--skill-output", "rank", "--type", "债"], ["乙债券"]),
                (["--skill-output", "rank"], ["甲混合", "乙债券", "丙指数"]),
                (["--skill-output", "rank", "--exclude-words", "混合, 指数,"], ["乙债券"]),
                (["rank"], ["甲混合"]),
            ]:
                with patch.object(sys, "argv", ["fund", *options]):
                    fund_fallback.main()
                self.assertEqual([r["基金简称"] for r in emit.call_args.args[0]["rows"]], expected)

    def test_empty_source_differs_from_no_rank_matches(self):
        with patch.object(fund_fallback, "_import_akshare"), patch.object(fund_fallback, "_emit") as emit, \
                patch.object(fund_fallback, "_retry_call"), patch.object(fund_fallback, "_df_records", return_value=[]) as records:
            for args in (["rank"], ["nav", "--code", "000001"]):
                with patch.object(sys, "argv", ["fund", *args]), self.assertRaises(SystemExit):
                    fund_fallback.main()
                self.assertIn("error", emit.call_args.args[0])
            records.return_value = [{"基金简称": "A", "近1年": 1}]
            with patch.object(sys, "argv", ["fund", "rank", "--type", "B"]):
                fund_fallback.main()
            self.assertEqual(emit.call_args.args[0]["rows"], [])

    def test_profile_requires_one_source_and_preserves_source_errors(self):
        with patch.object(sys, "argv", ["fund", "profile", "--code", "000001"]), \
                patch.object(fund_fallback, "_import_akshare"), patch.object(fund_fallback, "_emit") as emit, \
                patch.object(fund_fallback, "_retry_call", side_effect=TimeoutError()) as request, \
                patch.object(fund_fallback, "_df_records", return_value=[{"item": "名称", "value": "F"}]):
            with self.assertRaises(SystemExit) as error:
                fund_fallback.main()
            self.assertNotEqual(error.exception.code, 0)
            self.assertIn("basic_info_error", emit.call_args.args[0]["result"])
            self.assertIn("nav_error", emit.call_args.args[0]["result"])
            request.side_effect = [object(), TimeoutError()]
            fund_fallback.main()
            self.assertEqual(emit.call_args.args[0]["result"]["basic_info"], {"名称": "F"})
            self.assertIn("nav_error", emit.call_args.args[0]["result"])

    def test_rank_example_parses_through_manifest(self):
        root = Path(__file__).resolve().parents[1]
        doc = (root / "pick-funds.md").read_text(encoding="utf-8")
        example = re.search(r"`skill__pick_funds__rank`\s+`(.+?)`", doc)
        manifest = tomllib.loads((root / "skill.toml").read_text(encoding="utf-8"))
        entry = next(item for item in manifest["entrypoints"] if item["name"] == "rank")
        flags = {item["name"]: item["flag"] for item in entry["arguments"]}
        argv = [entry["script"], *entry["fixed_args"]]
        for name, value in json.loads(example[1]).items():
            argv.extend([flags[name], str(value)])
        with patch.object(sys, "argv", argv), patch.object(fund_fallback, "_cmd_rank") as rank:
            fund_fallback.main()
        rank.assert_called_once()
