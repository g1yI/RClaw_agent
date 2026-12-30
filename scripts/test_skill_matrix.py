"""No device, network or credential files needed."""
import hashlib
import io
import json
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from subprocess import CompletedProcess
from unittest.mock import patch

if __package__:
    from . import skill_assets, skill_matrix_test as matrix
else:
    import skill_assets
    import skill_matrix_test as matrix


class SkillMatrixTests(unittest.TestCase):
    def test_installed_apk_must_match(self):
        apk = Path(__file__)
        digest = hashlib.sha256(apk.read_bytes()).hexdigest()
        for actual in (digest, "old"):
            results = [
                CompletedProcess([], 0, "package:/data/app/~~demo==/base.apk\n", ""),
                CompletedProcess([], 0, actual + "  /data/app/~~demo==/base.apk", ""),
            ]
            with patch.object(matrix, "sh", side_effect=results):
                if actual == digest:
                    matrix.check_installed_apk(apk)
                else:
                    with self.assertRaises(ValueError):
                        matrix.check_installed_apk(apk)

    def test_exit_codes_and_stale_results(self):
        for code, stderr, result_id, expected in [
            (0, "", "run", 0),
            (1, "Module not found", "run", 1),
            (2, "usage: script", "run", 1),
            (1, "Traceback", "run", 1),
            (0, "", "old", 1),
        ]:
            with self.subTest(code=code, stderr=stderr, result_id=result_id):
                body = json.dumps(dict(
                    script="skills/demo/run.py", result_id=result_id, bundled_only=True,
                    duration_ms=12, exit_code=code, stdout="", stderr=stderr,
                ))
                results = [
                    CompletedProcess([], 0, f"exit_code={code}", ""),
                    CompletedProcess([], 0, body, ""),
                ]
                with (
                    patch.object(matrix, "ADB", __file__),
                    patch.object(matrix, "AUXILIARY", []),
                    patch.object(matrix, "python_scripts", return_value=["demo/run.py"]),
                    patch.object(matrix.uuid, "uuid4") as rid,
                    patch.object(matrix, "sh", side_effect=results),
                    redirect_stdout(io.StringIO()),
                ):
                    rid.return_value.hex = "run"
                    self.assertEqual(matrix.main([]), expected)

    def test_missing_or_broken_instrumentation(self):
        for response in ("", "harness_error=failed", "INSTRUMENTATION_FAILED"):
            with patch.object(matrix, "sh", return_value=CompletedProcess([], 0, response, "")):
                self.assertFalse(matrix.run_one("demo/run.py")[0])

    def test_public_assets_reject_private_data_and_missing_scripts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            skill = root / "demo"
            skill.mkdir()
            (skill / "skill.toml").write_text(
                '[[entrypoints]]\nruntime="python"\nscript="run.py"\n'
                '[[entrypoints]]\nruntime="node"\nscript="absent.mjs"\n'
                '[[entrypoints]]\nruntime="python"\nscript="absent.py"\nexclude_from_apk=true\n'
            )
            with self.assertRaises(ValueError):
                skill_assets.verify(root)
            (skill / "run.py").touch()
            self.assertEqual(skill_assets.python_scripts(root), ["demo/run.py"])
            config = skill / "config.toml"
            for key in ("api_key", "tushare_token", "API_KEY"):
                config.write_text(f'[provider]\n"{key}" = "fake-private-value"')
                with self.assertRaises(ValueError) as failure:
                    skill_assets.verify(root)
                self.assertNotIn("fake-private-value", str(failure.exception))
            config.write_text('[provider]\napi_key=""')
            with redirect_stdout(io.StringIO()):
                skill_assets.verify(root)
            for backup in ("ark_key.toml.bak", "config.toml.tmp", "config.env.old", "config.json.bak"):
                path = skill / backup
                path.write_text("dummy")
                with self.assertRaises(ValueError):
                    skill_assets.verify(root)
                path.unlink()
            (skill / "local").mkdir()
            with self.assertRaises(ValueError):
                skill_assets.verify(root)


if __name__ == "__main__":
    unittest.main()
