import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from reportlab.pdfgen.canvas import Canvas

from fin_report import verify


class VerifyReportTests(unittest.TestCase):
    def test_help_does_not_need_render_dependencies(self):
        cli = Path(__file__).with_name("verify_report.py")
        proc = subprocess.run([sys.executable, "-I", "-S", str(cli), "--help"],
                              capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("--render", proc.stdout)

    def test_docx_conversion_cannot_reuse_old_pdf(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            old = folder / "report.pdf"
            old.write_bytes(b"old")
            report = verify.Report(path="report.docx", format="docx")
            with (patch.object(verify, "_soffice", return_value="soffice"),
                  patch.object(subprocess, "run",
                               return_value=subprocess.CompletedProcess([], 0, "", "")) as run):
                verify._docx_layout(report, folder / "report.docx", folder, 5)
            self.assertFalse(report.ok)
            self.assertEqual(report.status, verify.STATUS_NO_PAGINATION)
            self.assertEqual(old.read_bytes(), b"old")
            self.assertFalse((folder / "profile").exists())
            cmd = run.call_args.args[0]
            output = Path(cmd[cmd.index("--outdir") + 1])
            self.assertIn(f"-env:UserInstallation={(output / 'profile').as_uri()}", cmd)
            self.assertFalse(output.exists())

    def test_render_refuses_existing_images_before_writing(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            pdf = folder / "input.pdf"
            canvas = Canvas(str(pdf))
            for _ in range(2):
                canvas.drawString(72, 720, "Report")
                canvas.showPage()
            canvas.save()
            existing = folder / "p02.png"
            existing.write_bytes(b"old")
            result = verify.verify(pdf, folder, expect_cjk=False)
            self.assertFalse(result.ok)
            self.assertEqual(existing.read_bytes(), b"old")
            self.assertFalse((folder / "p01.png").exists())
            result = verify.verify(pdf, folder / "fresh", expect_cjk=False)
            self.assertEqual(len(result.rendered), 2)


if __name__ == "__main__":
    unittest.main()
