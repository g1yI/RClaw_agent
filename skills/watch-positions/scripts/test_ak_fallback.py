import contextlib
import io
import json
import sys
import tomllib
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import ak_fallback as ak


class QuoteTimeTests(unittest.TestCase):
    def test_dynamic_history_checks_window_and_utf8_size_but_cli_stays_unlimited(self):
        root = Path(__file__).resolve().parents[1]
        manifest = tomllib.loads((root / "skill.toml").read_text(encoding="utf-8"))
        for name in ("hist", "index-hist"):
            entry = next(e for e in manifest["entrypoints"] if e["name"] == name)
            code = "600519.SH" if name == "hist" else "000300"
            argv = ["ak", *entry["fixed_args"], "--code", code, "--start", "2024-01-01", "--end", "2026-12-31"]
            with self.subTest(name=name), patch.object(sys, "argv", argv), patch.object(ak, "_tencent_klines") as req:
                with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit) as error:
                    ak.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn("分段", json.loads(out.getvalue())["error"])
                req.assert_not_called()
                argv[-1] = "2024-12-31"
                req.return_value = [{"日期": "2024-01-02", "收盘": 10}]
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    ak.main()
                self.assertEqual(json.loads(out.getvalue())["rows"], req.return_value)
                req.return_value = [{"日期": "2024-01-02", "字段": "中" * 22000}]
                with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit) as error:
                    ak.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn("分段", json.loads(out.getvalue())["error"])
                argv.remove("--skill-output")
                argv[-1] = "2026-12-31"
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    ak.main()
                self.assertEqual(json.loads(out.getvalue())["rows"], req.return_value)

    def test_history_rejects_nonfinite_prices(self):
        requests = Mock()
        requests.get.return_value.json.return_value = {
            "data": {"sh000300": {"day": [["2025-01-01", 1, "NaN", 1, 1]]}}
        }
        with patch.dict(sys.modules, requests=requests), patch.object(ak.time, "sleep"), self.assertRaises(ValueError):
            ak._tencent_klines("sh000300", "2025-01-01", "2025-01-02", "")

    def test_missing_quotes_fail_only_when_no_symbol_returns_data(self):
        for command, code, other in (("quotes", "000001.SZ", "600519.SH"), ("index", "000300", "399001")):
            with self.subTest(command=command), patch.object(ak, "_push2_quote", return_value=None), \
                    patch.object(ak, "_tencent_quote", return_value=None) as fallback, \
                    patch.object(ak, "_emit") as emit, patch.object(sys, "argv", ["ak", command, "--codes", code]):
                with self.assertRaises(SystemExit) as error:
                    ak.main()
                self.assertNotEqual(error.exception.code, 0)
                self.assertEqual(emit.call_args.args[0][command], {code: None})
                sys.argv[-1] += "," + other
                fallback.side_effect = [None, {"最新价": 2}]
                ak.main()
                self.assertEqual(emit.call_args.args[0][command], {code: None, other: {"最新价": 2}})

    def test_events_distinguish_upstream_failure_from_no_releases(self):
        with patch.object(sys, "argv", ["ak", "events", "--code", "000001.SZ"]), \
                patch.object(ak, "_import_akshare"), patch.object(ak, "_emit") as emit, \
                patch.object(ak, "_retry_call", side_effect=TimeoutError("timeout")) as request:
            with self.assertRaises(SystemExit) as error:
                ak.main()
            self.assertNotEqual(error.exception.code, 0)
            self.assertIn("pledge_ratio_error", emit.call_args.args[0])
            self.assertIn("restricted_release_error", emit.call_args.args[0])
            request.side_effect = [TimeoutError(), None]
            ak.main()
            self.assertEqual(emit.call_args.args[0]["restricted_release_upcoming"], [])

    def test_unsupported_beijing_codes_do_not_fall_back_to_sh_or_sz(self):
        for code in ("920001", "830000", "430001"):
            with self.subTest(code=code), patch.object(ak, "_emit") as emit, self.assertRaises(SystemExit):
                ak._norm_code(code)
            self.assertIn("北交所", emit.call_args.args[0]["error"])
        self.assertEqual(ak._norm_code("600398"), ("600398", "SH"))
        self.assertEqual(ak._norm_code("000001"), ("000001", "SZ"))

    def test_tencent_time_survives_fallback(self):
        fields = [""] * 39
        fields[2], fields[3], fields[30] = "600398", "6.30", "20190101100000"
        requests = Mock()
        requests.get.return_value.json.return_value = {"data": {"f57": "600398", "f86": 1546308000}}
        requests.get.return_value.text = 'v_sh600398="' + "~".join(fields) + '";'
        with patch.dict(sys.modules, requests=requests), patch.object(ak, "_emit") as emit:
            ak._cmd_quotes(SimpleNamespace(codes="600398.SH"))
        result = emit.call_args.args[0]
        quote = result["quotes"]["600398.SH"]
        self.assertEqual(quote["quote_time"], "2019-01-01T10:00:00+08:00")
        self.assertIn("腾讯", quote["source"])
        self.assertEqual(quote["最新价"], 6.3)
        self.assertIn("retrieved_at", result)
        self.assertNotIn("as_of", result)

    def test_index_rejects_quotes_without_a_valid_last_price(self):
        requests = Mock()
        for eastmoney, tencent in (("-", "-"), (float("nan"), "NaN"), (0, "0"), (True, "inf")):
            fields = [""] * 39
            fields[2], fields[3], fields[30] = "000300", tencent, "20190101100000"
            requests.get.return_value.json.return_value = {"data": {"f57": "000300", "f43": eastmoney}}
            requests.get.return_value.text = 'v_sh000300="' + "~".join(fields) + '";'
            with self.subTest(price=eastmoney), patch.dict(sys.modules, requests=requests), \
                    patch.object(ak, "_emit") as emit:
                with self.assertRaises(SystemExit) as error:
                    ak._cmd_index(SimpleNamespace(codes="000300"))
                self.assertEqual(error.exception.code, 2)
                self.assertEqual(emit.call_args.args[0]["index"], {"000300": None})

    def test_push2_times_are_per_symbol_and_can_be_missing(self):
        requests = Mock()
        requests.get.return_value.json.side_effect = [
            {"data": {"f57": "000300", "f43": 3205.1, "f86": 1546308000}},
            {"data": {"f57": "000001", "f43": 2704.2, "f86": "-"}},
        ]
        with patch.dict(sys.modules, requests=requests), patch.object(ak, "_emit") as emit:
            ak._cmd_index(SimpleNamespace(codes="000300,000001"))
        result = emit.call_args.args[0]
        self.assertIn("f86", requests.get.call_args.args[0])
        self.assertEqual(result["index"]["000300"]["quote_time"], "2019-01-01T10:00:00+08:00")
        self.assertIsNone(result["index"]["000001"]["quote_time"])
        self.assertIn("retrieved_at", result)
        self.assertNotIn("as_of", result)
