#!/usr/bin/env python3
"""GLM-OCR 命令行入口，配置与实现共享同一份 GLM 依赖。"""

import sys
from pathlib import Path

MASTER_SCRIPTS = Path(__file__).resolve().parents[2] / "glm-master-skill" / "scripts"
if str(MASTER_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(MASTER_SCRIPTS))

try:
    from glm_ocr import extract_text, main
except ModuleNotFoundError as exc:
    if exc.name != "requests":
        raise
    print(
        "Error: 'requests' is required. Please install it:\n"
        "  pip install requests\n"
        "Or install all dependencies: pip install -r requirements.txt",
        file=sys.stderr,
    )
    sys.exit(1)

if __name__ == "__main__":
    main()
