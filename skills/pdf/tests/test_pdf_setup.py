from contextlib import redirect_stderr, redirect_stdout
from io import BytesIO, StringIO
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
PDF = runpy.run_path(str(ROOT / "scripts/pdf.py"))


class SetupTest(unittest.TestCase):
    def test_stats_never_install_a_dependency(self):
        with patch.dict(sys.modules, {"pypdf": None}), patch.object(subprocess, "run") as run:
            self.assertEqual(PDF["_pdf_stats"](Path("unused.pdf")), (None, None, None))
            run.assert_not_called()

    def test_no_implicit_install(self):
        with patch.object(subprocess, "run") as run, redirect_stderr(StringIO()), self.assertRaises(SystemExit) as exit:
            PDF["env_fix"]([])
        run.assert_not_called()
        self.assertNotEqual(exit.exception.code, 0)

    def test_failed_install_cannot_report_success(self):
        with patch.dict(PDF["env_fix"].__globals__, _probe_python_module=lambda name: ("missing", "")), \
             patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 1)), \
             redirect_stderr(StringIO()) as errors, redirect_stdout(StringIO()), self.assertRaises(SystemExit) as exit:
            PDF["env_fix"](["--install"])
        self.assertNotEqual(exit.exception.code, 0)
        self.assertIn("InstallFailed", errors.getvalue())

    def test_documented_script_paths(self):
        doc = (ROOT / "SKILL.md").read_text(encoding="utf8")
        self.assertTrue((ROOT / "scripts/setup.sh").is_file())
        self.assertIn("skills/pdf/scripts/setup.sh", doc)
        self.assertNotIn("skills/pdf/setup.sh", doc)
        self.assertIn("pages.merge", PDF["_COMMANDS"])

    def test_merge_missing_dependency_is_reported(self):
        with patch.dict(sys.modules, {"pikepdf": None}), redirect_stderr(StringIO()) as errors, \
             self.assertRaises(SystemExit) as exit:
            PDF["pages_merge"]([str(ROOT / "SKILL.md"), "-o", "ignored.pdf"])
        self.assertNotEqual(exit.exception.code, 0)
        self.assertIn("DependencyMissing", errors.getvalue())

    def test_merge_rejects_alias_before_loading_dependencies(self):
        with tempfile.TemporaryDirectory() as temp:
            src = Path(temp) / "input.pdf"
            src.write_bytes(b"original")
            alias = Path(temp) / "alias.pdf"
            alias.hardlink_to(src)
            with redirect_stderr(StringIO()) as errors, self.assertRaises(SystemExit) as exit:
                PDF["pages_merge"]([str(src), "-o", str(alias)])
            self.assertNotEqual(exit.exception.code, 0)
            self.assertIn("InvalidOutput", errors.getvalue())
            self.assertEqual(src.read_bytes(), b"original")

    def test_office_conversion_publishes_only_fresh_pdf(self):
        from pypdf import PdfWriter

        writer = PdfWriter()
        empty = BytesIO()
        writer.write(empty)
        writer.add_blank_page(width=100, height=100)
        valid = BytesIO()
        writer.write(valid)
        convert = PDF["convert_office"]
        with tempfile.TemporaryDirectory() as temp:
            src = Path(temp) / "data.docx"
            src.write_bytes(b"input")
            old = src.with_suffix(".pdf")
            old.write_bytes(b"old")
            dest = Path(temp) / "result.pdf"

            def simulate(argv, **kwargs):
                folder = Path(argv[argv.index("--outdir") + 1])
                self.assertNotEqual(folder, src.parent)
                if content is not None:
                    (folder / old.name).write_bytes(content)
                return subprocess.CompletedProcess(argv, 0)

            for content in (None, b"invalid", b"%PDF-1.4", empty.getvalue(), valid.getvalue()):
                dest.write_bytes(b"existing")
                with patch.dict(convert.__globals__, _locate_soffice=lambda: "mock"), \
                     patch.object(subprocess, "run", side_effect=simulate), \
                     redirect_stdout(StringIO()), redirect_stderr(StringIO()), self.assertRaises(SystemExit) as exit:
                    convert([str(src), "-o", str(dest)])
                self.assertEqual(old.read_bytes(), b"old")
                if content == valid.getvalue():
                    self.assertEqual(exit.exception.code, 0)
                    self.assertEqual(dest.read_bytes(), content)
                else:
                    self.assertNotEqual(exit.exception.code, 0)
                    self.assertEqual(dest.read_bytes(), b"existing")

    def test_office_uses_resolved_name_only_for_staging(self):
        from pypdf import PdfWriter

        convert = PDF["convert_office"]
        with tempfile.TemporaryDirectory() as temp:
            actual = Path(temp) / "actual.docx"
            actual.write_bytes(b"office")
            alias = Path(temp) / "alias.docx"
            try:
                alias.symlink_to(actual)
            except OSError:  # Windows can require special permissions for symbolic links.
                alias.hardlink_to(actual)
                resolve = Path.resolve
                self.enterContext(patch.object(Path, "resolve", lambda p: actual if p == alias else resolve(p)))

            def simulate(argv, **kwargs):
                self.assertEqual(Path(argv[-1]), actual.resolve())
                folder = Path(argv[argv.index("--outdir") + 1])
                writer = PdfWriter()
                writer.add_blank_page(width=100, height=100)
                writer.write(str(folder / "actual.pdf"))
                return subprocess.CompletedProcess(argv, 0)

            with patch.dict(convert.__globals__, _locate_soffice=lambda: "mock"), \
                 patch.object(subprocess, "run", side_effect=simulate) as run, \
                 redirect_stdout(StringIO()), redirect_stderr(StringIO()):
                with self.assertRaises(SystemExit) as exit:
                    convert([str(alias)])
                self.assertEqual(exit.exception.code, 0)
                self.assertTrue(alias.with_suffix(".pdf").is_file())
                self.assertFalse(actual.with_suffix(".pdf").exists())
                with self.assertRaises(SystemExit) as exit:
                    convert([str(alias)])
                self.assertNotEqual(exit.exception.code, 0)
                run.assert_called_once()
                default = alias.with_suffix(".pdf")
                default.unlink()

                def create_during_conversion(argv, **kwargs):
                    default.write_bytes(b"personal")
                    return simulate(argv, **kwargs)

                run.side_effect = create_during_conversion
                with self.assertRaises(SystemExit) as exit:
                    convert([str(alias)])
                self.assertNotEqual(exit.exception.code, 0)
                self.assertEqual(default.read_bytes(), b"personal")

    def test_html_uses_bundled_script(self):
        convert = PDF["convert_html"]
        with patch.dict(convert.__globals__, _find_node=lambda: "node"), \
             patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 0)) as run, \
             self.assertRaises(SystemExit) as exit:
            convert(["example.html", "-o", "example.pdf"])
        self.assertEqual(exit.exception.code, 0)
        self.assertEqual(Path(run.call_args.args[0][1]), ROOT / "scripts/html2pdf-next.js")

    def test_blueprint_rejects_output_alias(self):
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "input.md"
            source.write_text("{}")
            alias = Path(temp) / "alias.pdf"
            alias.hardlink_to(source)
            with patch.object(subprocess, "run") as run, redirect_stderr(StringIO()), \
                 redirect_stdout(StringIO()), self.assertRaises(SystemExit) as exit:
                PDF["convert_blueprint"]([str(source), "-o", str(alias)])
            self.assertNotEqual(exit.exception.code, 0)
            run.assert_not_called()

    def test_failed_blueprint_preserves_existing_files(self):
        convert = PDF["convert_blueprint"]
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            source = folder / "input.md"
            source.write_text("{}")
            dest = folder / "result.pdf"
            for item in (dest, folder / "input_rendered.html", folder / "input_pure_blueprint.json"):
                item.write_bytes(b"previous")
            before = {item: item.read_bytes() for item in folder.iterdir()}
            with patch.dict(convert.__globals__, _find_node=lambda: "node"), \
                 patch.object(subprocess, "run", side_effect=[None, subprocess.CalledProcessError(1, "node")]), \
                 redirect_stderr(StringIO()), redirect_stdout(StringIO()), self.assertRaises(SystemExit) as exit:
                convert([str(source), "-o", str(dest)])
            self.assertNotEqual(exit.exception.code, 0)
            self.assertEqual({item: item.read_bytes() for item in folder.iterdir()}, before)

    def test_unknown_command_fails(self):
        with patch.object(sys, "argv", ["pdf.py", "no.such.command"]), \
             redirect_stderr(StringIO()), self.assertRaises(SystemExit) as exit:
            PDF["main"]()
        self.assertNotEqual(exit.exception.code, 0)


@unittest.skipUnless(shutil.which("node"), "Node.js required for HTML conversion tests")
class HtmlConversionTest(unittest.TestCase):
    def setUp(self):
        from pypdf import PdfWriter

        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.script = shutil.copy(ROOT / "scripts/html2pdf-next.js", self.root)
        self.src = self.root / "input.html"
        self.src.write_text("<head></head><body>Test</body>")
        self.old = self.root / "input.html.tmp.html"
        self.old.write_text("personal")
        self.css = self.root / "extra.css"
        self.css.write_text("body { color: red }")
        self.dest = self.root / "output.pdf"
        self.dest.write_bytes(b"previous")
        writer = PdfWriter()
        writer.add_blank_page(width=100, height=100)
        writer.write(str(self.root / "fixture.pdf"))
        # Run the converter CLI with offline substitutes for the browser and PDF engine.
        modules = self.root / "node_modules"
        modules.mkdir()
        (modules / "playwright.js").write_text("""
const fs = require('fs');
const page = {
  goto(url) {
    const html = fs.readFileSync(new URL(url), 'utf8');
    if (process.argv.includes('--css') && !html.includes('color: red')) throw Error('missing CSS');
  },
  evaluate(fn) {
    const source = String(fn);
    if (source.includes("querySelectorAll('.mermaid')") ||
        source.includes("querySelector('.continuous-canvas')") || source.includes("text.match(/@page")) return null;
    return { fixes: [], length: 0, wordCount: 1 };
  },
  pdf(opts) {
    if (fs.existsSync('during-render')) fs.writeFileSync(fs.readFileSync('during-render', 'utf8'), 'personal');
    fs.copyFileSync('fixture.pdf', opts.path);
  }
};
exports.chromium = { executablePath: () => process.execPath,
  launch: () => ({ newPage: () => page, close() {} }) };
""")
        (modules / "pdf-lib.js").write_text("""
exports.PDFDocument = { load(bytes) {
  if (!bytes.toString().startsWith('%PDF-')) throw Error('bad PDF');
  return {setProducer() {}, setCreationDate() {}, getPageCount: () => 1, save: () => bytes};
}};
""")

    def convert(self, *args):
        return subprocess.run(["node", self.script, self.src, *args], cwd=self.root,
                              capture_output=True, timeout=30)

    def test_default_output_requires_explicit_overwrite(self):
        py = shutil.copy(ROOT / "scripts/pdf.py", self.root)
        blueprint = self.root / "input.md"
        blueprint.write_text("{}")
        (self.root / "design_engine.py").write_text("""
import sys
from pathlib import Path
Path(sys.argv[-1]).write_text('<body>Test</body>')
""")
        for action, source, target in (("convert.html", self.src, self.src.with_suffix(".pdf")),
                                       ("convert.blueprint", blueprint, self.dest)):
            with self.subTest(action=action):
                cmd = [sys.executable, "-B", "-X", "utf8", py, action, source]
                target.write_bytes(b"personal")
                result = subprocess.run(cmd, cwd=self.root, capture_output=True, timeout=30)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(target.read_bytes(), b"personal")
                result = subprocess.run([*cmd, "--output", target], cwd=self.root, capture_output=True, timeout=30)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(target.read_bytes(), (self.root / "fixture.pdf").read_bytes())
                target.unlink()
                result = subprocess.run(cmd, cwd=self.root, capture_output=True, timeout=30)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(target.read_bytes(), (self.root / "fixture.pdf").read_bytes())
                target.unlink()
                during = self.root / "during-render"
                during.write_text(target.name)
                result = subprocess.run(cmd, cwd=self.root, capture_output=True, timeout=30)
                during.unlink()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(target.read_bytes(), b"personal")
                self.assertFalse(list(self.root.glob(".html2pdf-*")))

    def test_missing_output_value_does_not_fall_back_to_default(self):
        result = self.convert("-o")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.src.with_suffix(".pdf").exists())

    def test_existing_temp_html_survives_with_and_without_css(self):
        files = set(self.root.iterdir())
        for args in ([], ["--css", self.css]):
            with self.subTest(args=args):
                result = self.convert("-o", self.dest, *args)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.dest.read_bytes(), (self.root / "fixture.pdf").read_bytes())
                self.assertEqual(self.old.read_text(), "personal")
                self.assertEqual(set(self.root.iterdir()), files)

    def test_output_cannot_alias_a_source(self):
        alias = self.root / "alias.pdf"
        alias.hardlink_to(self.src)
        for target, options in ((self.src, []), (alias, []), (self.css, ["--css", self.css]),
                                (self.dest, ["--merge", self.dest])):
            with self.subTest(target=target):
                before = target.read_bytes()
                result = self.convert(*options, "-o", target)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"output", result.stderr.lower())
                self.assertEqual(target.read_bytes(), before)

    def test_failed_merge_preserves_output_and_cleans_up(self):
        invalid = self.root / "bad.pdf"
        invalid.write_bytes(b"invalid")
        files = set(self.root.iterdir())
        result = self.convert("-o", self.dest, "--css", self.css, "--merge", invalid)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"bad PDF", result.stderr)
        self.assertEqual(self.dest.read_bytes(), b"previous")
        self.assertEqual(self.old.read_text(), "personal")
        self.assertEqual(set(self.root.iterdir()), files)


if __name__ == "__main__":
    unittest.main()
