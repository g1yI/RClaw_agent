"""GLM 命令行输出保护：请求前检查冲突，完整写入后再替换结果。"""

import tempfile
from contextlib import contextmanager
from pathlib import Path


def checked_output(output, inputs):
    if not output:
        return None
    target = Path(output).resolve()
    if target.is_dir():
        raise ValueError("--output must be a file")
    for raw in inputs:
        if not raw or str(raw).strip().lower().startswith(("http://", "https://", "data:")):
            continue
        source = Path(raw).expanduser().resolve()
        if target == source or (target.exists() and source.exists() and target.samefile(source)):
            raise ValueError("--output must differ from all input files")
    return target


@contextmanager
def open_text_output(target):
    target.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target.parent) as tmp:
        staged = Path(tmp) / "result"
        with staged.open("w", encoding="utf-8") as handle:
            yield handle
        staged.replace(target)
