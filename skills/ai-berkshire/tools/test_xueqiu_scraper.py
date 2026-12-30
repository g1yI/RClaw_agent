import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class XueqiuCacheTests(unittest.TestCase):
    cmd = [sys.executable, "-S", "-X", "utf8", str(Path(__file__).with_name("xueqiu_scraper.py"))]

    def test_help_and_cache_without_playwright(self):
        subprocess.run([*self.cmd, "--help"], check=True, capture_output=True)
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "cache.json"
            report = Path(tmp) / "filtered.md"
            cache.write_text('[{"id": 1, "text": "测试发言"}, {"id": 2, "text": "其他"}]', encoding="utf-8")
            subprocess.run([*self.cmd, "--from-cache", str(cache), "--keywords", "测试",
                            "--output", str(report)], check=True, capture_output=True)
            text = report.read_text(encoding="utf-8")
            self.assertIn("测试发言", text)
            self.assertNotIn("其他", text)
            self.assertIn("本地缓存 cache.json", text)
            self.assertNotIn("用户 0", text)
            self.assertNotIn("https://xueqiu.com/u/0", text)
            self.assertNotIn("Playwright", text)

    def test_cache_cannot_be_output_even_through_an_alias(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "cache.json"
            original = '[{"id": 1, "text": "hello"}]'
            cache.write_text(original, encoding="utf-8")
            alias = Path(tmp) / "alias.md"
            alias.hardlink_to(cache)
            for output in (cache, alias):
                result = subprocess.run([*self.cmd, "--from-cache", str(cache), "--keywords", "hello",
                                         "--output", str(output)], capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(cache.read_text(encoding="utf-8"), original)

    def test_no_match_replaces_stale_report_with_explicit_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "cache.json"
            report = Path(tmp) / "filtered.md"
            cache.write_text('[{"id": 1, "text": "hello"}]', encoding="utf-8")
            report.write_text("old report", encoding="utf-8")
            subprocess.run([*self.cmd, "--from-cache", str(cache), "--keywords", "missing",
                            "--user-id", "123", "--output", str(report)], check=True, capture_output=True)
            text = report.read_text(encoding="utf-8")
            self.assertIn("用户 123", text)
            self.assertIn("0 条", text)
            self.assertNotIn("old report", text)
