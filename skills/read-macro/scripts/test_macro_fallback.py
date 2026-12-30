import contextlib
import io
import json
import re
import sys
import tomllib
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

import macro_fallback


class MacroFallbackTests(unittest.TestCase):
    def test_dynamic_index_history_checks_window_and_size(self):
        root = Path(__file__).resolve().parents[1]
        manifest = tomllib.loads((root / "skill.toml").read_text(encoding="utf-8"))
        entry = next(e for e in manifest["entrypoints"] if e["name"] == "index-hist")
        argv = ["macro", *entry["fixed_args"], "--symbol", "000300", "--start", "2024-01-01", "--end", "2026-12-31"]
        with patch.object(sys, "argv", argv), patch.object(macro_fallback, "_tencent_klines") as req:
            with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit):
                macro_fallback.main()
            self.assertIn("分段", json.loads(out.getvalue())["error"])
            req.assert_not_called()
            argv[-1] = "2024-12-31"
            req.return_value = [{"日期": "2024-01-02", "收盘": 10}]
            with contextlib.redirect_stdout(io.StringIO()) as out:
                macro_fallback.main()
            self.assertEqual(json.loads(out.getvalue())["rows"], req.return_value)
            req.return_value = [{"字段": "中" * 22000}]
            with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit):
                macro_fallback.main()
            self.assertIn("分段", json.loads(out.getvalue())["error"])

    def test_rate_rejects_an_empty_source(self):
        with patch.object(sys, "argv", ["macro", "rate"]), patch.object(macro_fallback, "_import_akshare"), \
                patch.object(macro_fallback, "_retry_call"), patch.object(macro_fallback, "_df_records", return_value=[]), \
                patch.object(macro_fallback, "_emit") as emit, self.assertRaises(SystemExit):
            macro_fallback.main()
        self.assertIn("error", emit.call_args.args[0])

    def test_null_measurements_are_not_successful_queries(self):
        for args, row in (
            (["macro", "--series", "cpi"], {"日期": "2025-01-01", "今值": None, "前值": 1}),
            (["rate"], {"日期": "2025-01-01", "中国国债收益率2年": None}),
        ):
            with self.subTest(args=args), patch.object(sys, "argv", ["macro", *args]), \
                    patch.object(macro_fallback, "_import_akshare"), patch.object(macro_fallback, "_retry_call"), \
                    patch.object(macro_fallback, "_df_records", return_value=[row]), \
                    patch.object(macro_fallback, "_emit"), self.assertRaises(SystemExit):
                macro_fallback.main()

    def test_index_history_rejects_nonfinite_close(self):
        requests = MagicMock()
        requests.get.return_value.json.return_value = {"data": {"sh000300": {"day": [["2025-01-01", 1, "NaN"]]}}}
        with patch.dict(sys.modules, requests=requests), patch.object(macro_fallback.time, "sleep"), \
                self.assertRaises(ValueError):
            macro_fallback._tencent_klines("sh000300", "2025-01-01", "2025-01-02")

    def test_pe_summary_uses_dates_of_finite_observations(self):
        pe = MagicMock(columns=["日期", "滚动市盈率"])
        dates = ["2024-12-31"] + [f"2025-01-{day:02d}" for day in range(1, 32)]
        values = [float("inf")] + list(range(1, 31)) + [float("nan")]
        dates.extend(["NaT", None, "2025-02-30", "", float("nan")])
        values.extend([99] * 5)
        pe.__getitem__.return_value.tolist.side_effect = [dates, values]
        result = macro_fallback._pe_summary(pe, "滚动市盈率")
        self.assertEqual(result["数据起点"], "2025-01-01")
        self.assertEqual(result["最新日期"], "2025-01-30")
        self.assertEqual(result["windows"]["full"]["当前值"], 30)
        self.assertEqual(result["windows"]["full"]["样本数"], 30)
        json.dumps(result, allow_nan=False)

    def test_index_value_needs_30_finite_samples_when_pb_unavailable(self):
        pe = MagicMock(columns=["日期", "滚动市盈率"])
        pe.__getitem__.return_value.tolist.side_effect = [["2025-01-01"] * 30, list(range(29)) + [float("nan")]]
        with patch.object(sys, "argv", ["macro", "index-value"]), patch.object(macro_fallback, "_import_akshare"), \
                patch.object(macro_fallback, "_retry_call", side_effect=[pe, MagicMock()]), \
                patch.object(macro_fallback, "_df_records", return_value=[{"日期": "2025-01-01", "市净率": None}]), \
                patch.object(macro_fallback, "_emit") as emit, self.assertRaises(SystemExit) as error:
            macro_fallback.main()
        self.assertEqual(error.exception.code, 2)
        self.assertIn("29", emit.call_args.args[0]["result"]["pe"]["windows"]["full"]["error"])
        self.assertIn("error", emit.call_args.args[0]["result"]["pb"])

    def test_pb_requires_a_real_date_and_a_finite_valuation(self):
        rows = [
            {"日期": "NaT", "市净率": 7},
            {"日期": None, "PB": 3},
            {"日期": "2025-02-30", "市净率": 2},
            {"日期": "2025-02-03", "市净率": float("inf")},
            {"日期": "2025-02-02", "指数": 3000, "市净率": None},
            {"日期": "2025-02-01", "市净率": False},
        ]
        with patch.object(sys, "argv", ["macro", "index-value"]), patch.object(macro_fallback, "_import_akshare"), \
                patch.object(macro_fallback, "_retry_call", side_effect=[TimeoutError(), MagicMock()] * 2), \
                patch.object(macro_fallback, "_df_records", return_value=rows), \
                patch.object(macro_fallback, "_emit") as emit:
            with self.assertRaises(SystemExit) as error:
                macro_fallback.main()
            self.assertEqual(error.exception.code, 2)
            self.assertIn("error", emit.call_args.args[0]["result"]["pb"])
            rows[:0] = [
                {"日期": "2025-01-30T00:00:00.000", "市净率": 1.8},
                {"日期": "2025-01-28", "市净率": 1.5},
            ]
            macro_fallback.main()
            result = emit.call_args.args[0]["result"]["pb"]
            self.assertEqual(result["数据起点"], "2025-01-28")
            self.assertEqual(result["最新日期"], "2025-01-30")
            self.assertEqual(result["最新"], {"日期": "2025-01-30", "市净率": 1.8})
            json.dumps(result, allow_nan=False)

    def test_index_value_preserves_pb_if_pe_fails(self):
        with patch.object(sys, "argv", ["macro", "index-value"]), patch.object(macro_fallback, "_import_akshare"), \
                patch.object(macro_fallback, "_retry_call", side_effect=TimeoutError("timeout")) as request, \
                patch.object(macro_fallback, "_emit") as emit, \
                patch.object(macro_fallback, "_df_records", return_value=[{"日期": "2025-01-01", "PB": 2}]):
            with self.assertRaises(SystemExit) as error:
                macro_fallback.main()
            self.assertNotEqual(error.exception.code, 0)
            self.assertIn("error", emit.call_args.args[0]["result"]["pe"])
            self.assertIn("error", emit.call_args.args[0]["result"]["pb"])
            for failure in (TimeoutError("timeout"), MagicMock(columns=["日期"])):
                request.side_effect = [failure, MagicMock()]
                macro_fallback.main()
                self.assertEqual(emit.call_args.args[0]["result"]["pb"]["最新"]["PB"], 2)
                self.assertIn("error", emit.call_args.args[0]["result"]["pe"])
            pe = MagicMock(columns=["日期", "滚动市盈率"])
            pe.__getitem__.return_value.tolist.side_effect = [["2025-01-01"] * 30, list(range(30))]
            request.side_effect = [pe, TimeoutError("timeout")]
            macro_fallback.main()
            self.assertEqual(emit.call_args.args[0]["result"]["pe"]["windows"]["full"]["样本数"], 30)
            self.assertIn("error", emit.call_args.args[0]["result"]["pb"])

    def test_macro_requires_one_series_and_preserves_source_errors(self):
        with patch.object(sys, "argv", ["macro", "macro", "--series", "cpi,ppi"]), \
                patch.object(macro_fallback, "_import_akshare"), patch.object(macro_fallback, "_emit") as emit, \
                patch.object(macro_fallback, "_retry_call", side_effect=TimeoutError()) as request, \
                patch.object(macro_fallback, "_df_records", return_value=[{"今值": 1.0}]):
            with self.assertRaises(SystemExit) as error:
                macro_fallback.main()
            self.assertNotEqual(error.exception.code, 0)
            self.assertIn("error", emit.call_args.args[0]["series"]["cpi"])
            request.side_effect = [MagicMock(), TimeoutError()]
            macro_fallback.main()
            self.assertEqual(emit.call_args.args[0]["series"]["cpi"]["latest"], {"今值": 1.0})
            self.assertIn("error", emit.call_args.args[0]["series"]["ppi"])

    def test_documented_series_are_supported(self):
        doc = (Path(__file__).resolve().parents[1] / "read-macro.md").read_text(encoding="utf-8")
        example = re.search(r"`skill__read_macro__macro`\s+`(.+?)`", doc)
        series = json.loads(example[1])["series"].split(",")
        self.assertEqual(set(series), set(macro_fallback.MACRO_SERIES))

    def test_unsupported_series_fails_before_any_requests(self):
        with patch.object(sys, "argv", ["macro", "macro", "--series", "cpi,fx"]), \
                patch.object(macro_fallback, "_import_akshare") as provider, \
                patch.object(macro_fallback, "_emit"), self.assertRaises(SystemExit):
            macro_fallback.main()
        provider.assert_not_called()
