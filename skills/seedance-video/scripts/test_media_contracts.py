"""视频和图片生成脚本的离线回归测试，不连接服务或读取 API Key。"""

import importlib.util
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock


def load_cli(skill):
    scripts = Path(__file__).resolve().parents[2] / skill / "scripts"
    path = scripts / (skill.replace("-", "_") + "_cli.py")
    spec = importlib.util.spec_from_file_location(skill, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


seedance = load_cli("seedance-video")
seedream = load_cli("seedream-image")
MP4 = b"\x00\x00\x00\x18ftypmp42"
JPEG = b"\xff\xd8\xffimage"
DOWNLOADS = [
    (seedance.download_media, MP4, ("video",), seedance.DownloadError),
    (seedance.download_media, JPEG, ("image",), seedance.DownloadError),
    (seedream.download_image, JPEG, (), seedream.DownloadError),
    (load_cli("happyhorse-t2v").download_video, MP4, (), SystemExit),
    (load_cli("happyhorse-i2v").download_video, MP4, (), SystemExit),
    (load_cli("happyhorse-r2v").download_video, MP4, (), SystemExit),
]


class MediaTests(unittest.TestCase):
    def test_seedream_checks_single_and_group_names_before_generation(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(
            seedream, "load_api_key", return_value="unused"
        ), mock.patch.object(seedream, "generate") as generate:
            save = Path(tmp) / "user.jpg"
            for name, extra in (("user.png", []), ("user.png", ["--max-images", "2"]),
                                ("user_002.png", ["--max-images", "2"])):
                image = Path(tmp) / name
                image.write_bytes(b"original")
                output = io.StringIO()
                argv = ["cli", "--image", str(image), "--save", str(save), "--prompt", "test",
                        "--output-format", "png", *extra]
                with self.subTest(argv=argv), mock.patch.object(sys, "argv", argv), redirect_stdout(output):
                    with self.assertRaises(SystemExit):
                        seedream.main()
                    generate.assert_not_called()
                    self.assertEqual(json.loads(output.getvalue())["error"]["code"], "INVALID_PARAMS")
                    self.assertEqual(image.read_bytes(), b"original")

    def test_seedream_zero_height_is_a_structured_error(self):
        output = io.StringIO()
        with redirect_stdout(output), self.assertRaises(SystemExit):
            seedream.validate_size_value("2000x000")
        self.assertEqual(json.loads(output.getvalue())["error"]["code"], "INVALID_SIZE")

    def test_seedance_tail_cannot_replace_reference(self):
        config = seedance.load_config(seedance.DEFAULT_CONFIG_PATH)
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(
            seedance, "request_json"
        ) as submit, redirect_stdout(io.StringIO()) as output:
            source = Path(tmp) / "clip_last_frame.jpg"
            source.write_bytes(JPEG)
            argv = ["cli", "generate", "--prompt", "test", "--first-frame", str(source),
                    "--return-last-frame", "--save", str(Path(tmp) / "clip.mp4")]
            with mock.patch.object(sys, "argv", argv), self.assertRaises(SystemExit):
                seedance.run_generate(seedance.parse_args(), config)
            submit.assert_not_called()
            self.assertEqual(json.loads(output.getvalue())["error"]["code"], "INVALID_PARAMS")
            self.assertEqual(source.read_bytes(), JPEG)

    def test_seedance_preserves_task_id_when_main_or_frame_download_fails(self):
        config = seedance.load_config(seedance.DEFAULT_CONFIG_PATH)
        result = {"status": "succeeded", "content": {"video_url": "https://example.invalid/video",
                                                     "last_frame_url": "https://example.invalid/frame"}}
        for main_ok in (False, True):
            with (
                self.subTest(main_ok=main_ok),
                tempfile.TemporaryDirectory() as tmp,
                mock.patch.object(seedance, "request_json", return_value={"id": "paid-task"}) as submit,
                mock.patch.object(seedance, "poll_task", return_value=result),
                mock.patch("urllib.request.urlopen") as open_url,
                redirect_stdout(io.StringIO()) as output,
                redirect_stderr(io.StringIO()),
            ):
                target = Path(tmp) / "clip.mp4"
                old_frame = Path(tmp) / "clip_last_frame.jpg"
                old_frame.write_bytes(b"old")
                response = open_url.return_value.__enter__.return_value
                response.read.side_effect = [MP4, b"", b"bad"] if main_ok else [b"bad"]
                response.length = None
                argv = ["cli", "generate", "--prompt", "test", "--return-last-frame", "--save", str(target)]
                with mock.patch.object(sys, "argv", argv):
                    if main_ok:
                        seedance.run_generate(seedance.parse_args(), config)
                    else:
                        with self.assertRaises(SystemExit):
                            seedance.run_generate(seedance.parse_args(), config)
                submit.assert_called_once()
                data = json.loads(output.getvalue())
                self.assertEqual(data["task_id"], "paid-task")
                self.assertEqual(data["ok"], main_ok)
                self.assertEqual(old_frame.read_bytes(), b"old")
                if main_ok:
                    self.assertEqual(data["saved_file"], str(target))
                    self.assertEqual(target.read_bytes(), MP4)
                    self.assertEqual(data["last_frame_error"]["code"], "DOWNLOAD_FAILED")
                else:
                    self.assertEqual(data["error"]["code"], "DOWNLOAD_FAILED")

    def test_download_replaces_only_after_validation(self):
        for download, valid, args, error in DOWNLOADS:
            for case, chunks in (
                ("bad format", [b"invalid", b""]),
                ("empty", [b""]),
                ("too large", [valid * 2, b""]),
                ("interrupted", [valid, ConnectionResetError()]),
                ("truncated", [valid, b""]),
                ("success", [valid, b""]),
            ):
                with (
                    self.subTest(skill=download.__module__, kind=args, case=case),
                    tempfile.TemporaryDirectory() as tmp,
                    redirect_stdout(io.StringIO()),
                    mock.patch("urllib.request.urlopen") as open_url,
                ):
                    target = Path(tmp) / ("result.mp4" if valid == MP4 else "result.jpg")
                    target.write_bytes(b"previous")
                    response = open_url.return_value.__enter__.return_value
                    response.read.side_effect = chunks
                    response.length = len(valid) + 1 if case == "truncated" else None
                    params = ("https://example.invalid", target, 1, len(valid), *args)
                    if case == "success":
                        self.assertEqual(download(*params), target)
                        self.assertEqual(target.read_bytes(), valid)
                    else:
                        with self.assertRaises(error):
                            download(*params)
                        self.assertEqual(target.read_bytes(), b"previous")
                    self.assertEqual(list(Path(tmp).iterdir()), [target])

    def test_seedance_audio_defaults_and_mute(self):
        config = seedance.load_config(seedance.DEFAULT_CONFIG_PATH)
        for default in (False, True):
            for mute in (False, True):
                config["generate_audio"] = default
                argv = ["cli", "generate", "--prompt", "test", "--save", "test.mp4"]
                if mute:
                    argv.append("--mute")
                with self.subTest(default=default, mute=mute), mock.patch.object(sys, "argv", argv):
                    payload = seedance.build_request(seedance.parse_args(), config)["payload"]
                    self.assertEqual(payload["generate_audio"], default and not mute)


if __name__ == "__main__":
    unittest.main()
