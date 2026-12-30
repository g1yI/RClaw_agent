import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from zipfile import ZipFile

import openpyxl

import recalc


class RecalcTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="recalc test ")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source = self.root / "original.xlsx"
        self.result = self.root / "converted.xlsx"
        book = openpyxl.Workbook()
        book.active["A1"] = "=1+1"
        book.save(self.source)
        self.original = self.source.read_bytes()

    def convert(self, cached_value):
        with ZipFile(self.source) as src, ZipFile(self.result, "w") as dst:
            for name in src.namelist():
                data = src.read(name)
                if name == "xl/worksheets/sheet1.xml":
                    if cached_value == "#DIV/0!":
                        data = data.replace(b'<c r="A1"', b'<c r="A1" t="e"')
                    elif cached_value is None:
                        data = data.replace(b'<c r="A1"', b'<c r="A1" t="str"')
                        data = data.replace(b"<f>1+1</f>", b'<f>IF(B1="","",B1)</f>')
                        cached_value = ""
                    data = data.replace(b"<v></v>", f"<v>{cached_value}</v>".encode())
                dst.writestr(name, data)

    def run_tool(self):
        with patch.object(sys, "argv", ["recalc", str(self.source), "--write-back"]), \
                patch.object(recalc, "find_soffice", return_value="soffice"), \
                patch.object(recalc, "libreoffice_recalc", return_value=self.result), \
                contextlib.redirect_stdout(io.StringIO()) as output, self.assertRaises(SystemExit) as exit:
            recalc.main()
        return exit.exception.code, json.loads(output.getvalue())

    def test_failed_validation_preserves_source_and_skips_backup(self):
        for cached, expected in (("", "MISSING_FORMULA_CACHE"), ("#DIV/0!", "#DIV/0!")):
            with self.subTest(cached=cached):
                self.convert(cached)
                code, result = self.run_tool()
                self.assertEqual(code, 2)
                self.assertIn(expected, result["error_summary"])
                self.assertNotIn("wrote_back", result)
                self.assertEqual(self.source.read_bytes(), self.original)
                self.assertEqual(list(self.root.glob("*.bak*")), [])

    def test_cached_empty_string_is_a_valid_formula_result(self):
        self.convert(None)
        cell = openpyxl.load_workbook(self.result, data_only=True).active["A1"]
        self.assertEqual((cell.data_type, cell.value), ("str", None))
        self.assertEqual(recalc.scan_workbook(self.result), (1, {}))

    def test_write_back_keeps_existing_backup(self):
        self.convert("2")
        old = self.root / "original.xlsx.bak"
        old.write_bytes(b"older")
        code, result = self.run_tool()
        self.assertEqual(code, 0)
        self.assertEqual(old.read_bytes(), b"older")
        self.assertEqual(Path(result["backup"]).read_bytes(), self.original)
        self.assertEqual(self.source.read_bytes(), self.result.read_bytes())

    def test_failed_replace_preserves_source(self):
        self.convert("2")
        with patch.object(Path, "replace", side_effect=PermissionError("locked")):
            code, result = self.run_tool()
        self.assertEqual(code, 1)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(self.source.read_bytes(), self.original)
        self.assertEqual(list(self.root.glob("*.tmp")), [])

    def test_profile_uses_a_file_uri(self):
        with patch.object(recalc.subprocess, "run") as run:
            run.return_value.returncode = 1
            with self.assertRaises(RuntimeError):
                recalc.libreoffice_recalc("soffice", self.source, self.root, 30)
        self.assertIn("-env:UserInstallation=" + (self.root / "profile").as_uri(), run.call_args.args[0])
