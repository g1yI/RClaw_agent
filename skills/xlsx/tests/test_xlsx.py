from contextlib import redirect_stderr, redirect_stdout
import importlib.util
from io import StringIO
import json
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile

from openpyxl import load_workbook, Workbook


ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("xlsx", ROOT / "xlsx.py")
xlsx = importlib.util.module_from_spec(spec)
spec.loader.exec_module(xlsx)


class WorkbookTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / "data.xlsx"
        self.output = self.root / "output.xlsx"
        self.write_data(20)

    def write_data(self, second):
        book = Workbook()
        sheet = book.active
        sheet.title = "Data"
        sheet.append(["Region", "Value", "Quarter"])
        sheet.append(["A", 10, "Q1"])
        sheet.append(["A", second, "Q1"])
        book.save(self.source)
        book.close()

    def invoke(self, handler, *args):
        with redirect_stdout(StringIO()) as output:
            code = handler([str(self.source), *args])
        return code, json.loads(output.getvalue())

    def pivot(self, *args):
        return self.invoke(xlsx.cmd_pivot, str(self.output), "--source", "Data!A1:C3",
                           "--rows", "Region", "--values", "Value:sum,Value:count", *args)

    def check_summaries(self):
        for args in ([], ["--cols", "Quarter"]):
            code, report = self.pivot(*args)
            self.assertEqual(code, 0, report)
            wb = load_workbook(self.output)
            self.assertEqual(list(wb["PivotTable"].values)[3], ("A", 30, 2))
            wb.close()

    def test_documented_quick_start_pivot(self):
        book = load_workbook(self.source)
        book["Data"]["B1"] = "Revenue"
        book.save(self.source)
        book.close()
        lines = (ROOT / "SKILL.md").read_text(encoding="utf8").splitlines()
        args = shlex.split(next(line for line in lines if line.startswith("python3 ") and " pivot " in line))
        self.assertEqual(args[2:5], ["pivot", "data.xlsx", "output.xlsx"])
        code, report = self.invoke(xlsx.cmd_pivot, str(self.output), *args[5:])
        self.assertEqual(code, 0, report)
        self.assertEqual(load_workbook(self.output)["PivotTable"]["B4"].value, 30)

    def test_two_aggregations_on_one_field(self):
        self.check_summaries()

    def set_formula_cache(self, old, new):
        with ZipFile(self.source) as z:
            contents = {name: z.read(name) for name in z.namelist()}
        name = "xl/worksheets/sheet1.xml"
        self.assertIn(old, contents[name])
        contents[name] = contents[name].replace(old, new)
        with ZipFile(self.source, "w") as z:
            for name, data in contents.items():
                z.writestr(name, data)

    def test_uses_cached_formula_without_dropping_input_formula(self):
        self.write_data("=10+10")
        self.set_formula_cache(b"<f>10+10</f><v></v>", b"<f>10+10</f><v>20</v>")
        self.check_summaries()
        self.assertEqual(load_workbook(self.output)["Data"]["B3"].value, "=10+10")

    def test_cached_empty_string_is_not_a_missing_result(self):
        self.write_data('=IF(D3="","",D3)')
        self.set_formula_cache(b'<c r="B3">', b'<c r="B3" t="str">')
        for handler in (xlsx.cmd_recalc, xlsx.cmd_audit):
            code, report = self.simulate_office(0, handler)
            self.assertEqual(code, 0, report)
            self.assertEqual(report["total_formulas"], 1)
        code, report = self.pivot()
        self.assertEqual(code, 0, report)
        self.assertEqual(list(load_workbook(self.output)["PivotTable"].values)[3], ("A", 10, 1))

    def test_missing_cached_value(self):
        self.write_data("=10+10")
        for args in ([], ["--cols", "Quarter"]):
            code, report = self.pivot(*args)
            self.assertNotEqual(code, 0)
            self.assertEqual(report["status"], "unverified")
            self.assertIn("Data!B3", report["error"])
            self.assertFalse(self.output.exists())

    def test_chart_failure_preserves_existing_output(self):
        self.output.write_bytes(b"previous")
        with patch.object(xlsx, "_find_soffice", return_value=None):
            code, report = self.pivot("--chart", "bar")
        self.assertNotEqual(code, 0)
        self.assertEqual(report["status"], "unverified")
        self.assertEqual(self.output.read_bytes(), b"previous")

    def test_chart_must_survive_recalculation(self):
        def drop_chart(path):
            book = load_workbook(path)
            book["PivotTable"]._charts.clear()
            book.save(path)
            book.close()
            return {"status": "success"}

        self.output.write_bytes(b"previous")
        with patch.object(xlsx, "_libreoffice_recalc", side_effect=drop_chart):
            code, report = self.pivot("--chart", "bar")
        self.assertNotEqual(code, 0)
        self.assertEqual(report["status"], "unverified")
        self.assertEqual(self.output.read_bytes(), b"previous")
        with patch.object(xlsx, "_libreoffice_recalc", return_value={"status": "success"}):
            code, report = self.pivot("--chart", "bar")
        self.assertEqual(code, 0, report)
        self.assertEqual(len(load_workbook(self.output)["PivotTable"]._charts), 1)

    def test_chart_requires_data(self):
        book = load_workbook(self.source)
        book["Data"].delete_rows(2, 2)
        book.save(self.source)
        book.close()
        with patch.object(xlsx, "_libreoffice_recalc") as recalc:
            code, report = self.pivot("--chart", "bar")
        recalc.assert_not_called()
        self.assertNotEqual(code, 0)
        self.assertEqual(report["status"], "unverified")
        self.assertFalse(self.output.exists())

    def test_chart_verify_publishes_only_after_cache_check(self):
        from openpyxl.chart import BarChart, Reference
        from openpyxl.chart.data_source import NumData, NumVal

        book = load_workbook(self.source)
        chart = BarChart()
        chart.add_data(Reference(book.active, min_col=2, min_row=2, max_row=3))
        book.active.add_chart(chart, "E1")
        book.save(self.source)
        book.close()
        before = self.source.read_bytes()

        def recalc(path):
            work = load_workbook(path)
            if outcome == "lost":
                work.active._charts.clear()
            else:
                points = [] if outcome == "empty" else [NumVal(idx=0, v=10), NumVal(idx=1, v=20)]
                work.active._charts[0].series[0].val.numRef.numCache = NumData(ptCount=2, pt=points)
            work.save(path)
            work.close()
            return {"status": "success"}

        for outcome in ("lost", "empty", "filled"):
            with self.subTest(outcome=outcome), patch.object(xlsx, "_libreoffice_recalc", side_effect=recalc):
                self.source.write_bytes(before)
                code, report = self.invoke(xlsx.cmd_chart_verify)
                if outcome == "filled":
                    self.assertEqual(code, 0, report)
                    self.assertEqual(report["charts_with_data"], 1)
                    self.assertEqual(self.invoke(xlsx.cmd_chart_verify, "--no-auto-recalc")[0], 0)
                else:
                    self.assertNotEqual(code, 0, report)
                    self.assertEqual(self.source.read_bytes(), before)

    def test_typed_labels_in_rows_and_columns(self):
        book = load_workbook(self.source)
        sheet = book["Data"]
        sheet.delete_rows(2, 2)
        expected = {5: None, 15: "None", 25: 1, 35: "1", 45: "=1+1"}
        for amount, label in expected.items():
            sheet.append([label, amount, "Q1"])
        sheet["A6"].data_type = "s"
        book.save(self.source)
        book.close()
        for rows, cols in (("Region", ""), ("Region", "Quarter"), ("Quarter", "Region")):
            with self.subTest(rows=rows, cols=cols):
                code, report = self.invoke(xlsx.cmd_pivot, str(self.output), "--source", "Data!A1:C6",
                                           "--rows", rows, "--cols", cols, "--values", "Value:sum")
                self.assertEqual(code, 0, report)
                wb = load_workbook(self.output)
                result = wb["PivotTable"]
                pairs = (zip(result[3][1:], result[4][1:]) if cols == "Region"
                         else result.iter_rows(min_row=4))
                labels = {amount.value: label for label, amount in pairs}
                self.assertEqual({n: cell.value for n, cell in labels.items()}, expected)
                self.assertEqual(labels[45].data_type, "s")
                wb.close()
        code, report = self.pivot("--source", "Data!A1:C6", "--rows", "Quarter", "--cols", "Region")
        self.assertEqual(code, 0, report)
        wb = load_workbook(self.output)
        headers = [cell.value for cell in wb["PivotTable"][3]]
        self.assertEqual(len(set(headers)), 11)
        wb.close()

    def test_summary_keeps_precision_and_empty_groups(self):
        book = load_workbook(self.source)
        book["Data"]["B2"] = 0.004
        book["Data"]["A3"] = "B"
        book["Data"]["B3"] = None
        book.save(self.source)
        book.close()
        for args in ([], ["--cols", "Quarter"]):
            code, report = self.pivot(*args)
            self.assertEqual(code, 0, report)
            wb = load_workbook(self.output)
            self.assertEqual(list(wb["PivotTable"].values)[3:],
                             [("A", 0.004, 1), ("B", 0, 0)])
            wb.close()

    def test_macro_workbooks_are_not_rewritten(self):
        self.source = self.source.rename(self.root / "source.xlsm")
        before = self.source.read_bytes()
        self.output = self.root / "output.xlsm"
        code, report = self.pivot()
        self.assertNotEqual(code, 0)
        self.assertIn(".xlsx", report["error"])
        self.assertFalse(self.output.exists())
        with patch.object(xlsx.subprocess, "run") as run:
            self.assertNotEqual(self.invoke(xlsx.cmd_recalc)[0], 0)
            run.assert_not_called()
        self.assertEqual(self.source.read_bytes(), before)

    def test_unsupported_filter_is_rejected(self):
        with redirect_stderr(StringIO()), self.assertRaises(SystemExit) as error:
            self.pivot("--filters", "Quarter")
        self.assertEqual(error.exception.code, 2)

    def test_missing_office_never_touches_user_profile(self):
        self.write_data("=1/0")
        macro = self.root / "Module1.xba"
        macro.write_text("personal")
        with patch.object(xlsx, "_find_soffice", return_value=None), \
             patch.object(xlsx.os.path, "expanduser", return_value=str(self.root)):
            for handler in (xlsx.cmd_recalc, xlsx.cmd_audit):
                code, report = self.invoke(handler)
                self.assertNotEqual(code, 0)
                self.assertEqual(report["status"], "unverified")
                self.assertEqual(macro.read_text(), "personal")

    def simulate_office(self, outcome, handler=xlsx.cmd_recalc):
        macro = self.root / "Module1.xba"
        macro.write_text("personal")
        calls = []
        before = self.source.read_bytes()

        def run(argv, **options):
            calls.append(argv)
            self.assertGreater(options["timeout"], 0)
            if "--terminate_after_init" in argv:
                return subprocess.CompletedProcess(argv, 0)
            self.assertEqual(argv[1], calls[0][1])
            work = Path(argv[-2])
            self.assertEqual(argv[1], "-env:UserInstallation=" + (work.parent / "profile").as_uri())
            self.assertTrue((work.parent / "profile/user/basic/Standard/Module1.xba").is_file())
            if outcome == "timeout":
                raise subprocess.TimeoutExpired(argv, options["timeout"])
            if outcome == "errors":
                book = load_workbook(work)
                book.active["B3"] = "#DIV/0!"
                book.save(work)
                book.close()
            elif outcome != "no-save":
                work.touch()
            return subprocess.CompletedProcess(argv, outcome if isinstance(outcome, int) else 0)

        with patch.object(xlsx, "_find_soffice", return_value="mock"), \
             patch.object(xlsx.os.path, "expanduser", return_value=str(self.root)), \
             patch.object(xlsx.subprocess, "run", side_effect=run):
            code, report = self.invoke(handler)
        self.assertEqual(macro.read_text(), "personal")
        self.assertFalse(Path(calls[-1][-2]).parent.exists())
        self.assertEqual(self.source.read_bytes(), before)
        return code, report

    def test_recalc_isolated_and_checks_exit_status(self):
        self.assertEqual(self.simulate_office(0)[0], 0)
        for outcome in ("timeout", "no-save", 124, 1):
            code, report = self.simulate_office(outcome)
            self.assertNotEqual(code, 0)
            self.assertEqual(report["status"], "unverified")

    def test_detected_errors_do_not_publish_bad_workbook(self):
        for handler in (xlsx.cmd_recalc, xlsx.cmd_audit):
            code, report = self.simulate_office("errors", handler)
            self.assertNotEqual(code, 0)
            self.assertEqual(report["status"], "errors_found")
            self.assertEqual(report["error_summary"]["#DIV/0!"]["locations"], ["Data!B3"])

    def test_successful_exit_without_formula_cache_is_unverified(self):
        self.write_data("=1/0")
        code, report = self.simulate_office(0)
        self.assertNotEqual(code, 0)
        self.assertEqual(report["status"], "unverified")
        self.assertEqual(report["missing"], ["Data!B3"])


if __name__ == "__main__":
    unittest.main()
