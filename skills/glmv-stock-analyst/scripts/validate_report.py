#!/usr/bin/env python3
"""Check completed report files locally. No model calls or file writes."""

import argparse
import hashlib
import json
import math
import re
import sys
from datetime import date
from io import BytesIO
from pathlib import Path


META_DEFAULTS = {
    "投资观点": None,
    "行动建议": None,
    "风险等级": None,
    "观点置信度": None,
    "数据截至": None,
    "币种": None,
    "现价": None,
    "目标价": None,
    "目标期限月": None,
    "上行空间_pct": None,
    "估值方法": None,
    "止损位": None,
    "支撑位": [],
    "压力位": [],
    "PE_ttm": None,
    "PB": None,
    "股息率_pct": None,
}
META_ENUMS = {
    "投资观点": {"看多", "中性", "看空"},
    "行动建议": {"买入", "观望", "回避"},
    "风险等级": {"低", "中", "高"},
}
META_TEXT_LIMITS = {"数据截至": 128, "币种": 16, "估值方法": 80}
META_CURRENCIES = {"CNY", "HKD", "USD"}
META_NUMBER_KEYS = {
    "观点置信度",
    "现价",
    "目标价",
    "目标期限月",
    "上行空间_pct",
    "止损位",
    "PE_ttm",
    "PB",
    "股息率_pct",
}


def _empty_meta():
    return {
        key: ([] if isinstance(default, list) else default)
        for key, default in META_DEFAULTS.items()
    }


def _is_number(value):
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def validate_meta_with_issues(parsed, expected_currency):
    """严格校验并规范化 META；返回规范化结果、状态和全部问题。"""
    meta = _empty_meta()
    issues = []
    expected = set(META_DEFAULTS)
    actual = set(parsed)
    missing = sorted(expected - actual)
    extra = sorted(actual - expected)
    if missing:
        issues.append("缺少键: " + ",".join(missing))
    if extra:
        issues.append("包含未定义键: " + ",".join(extra))

    for key, allowed in META_ENUMS.items():
        value = parsed.get(key)
        if isinstance(value, str) and value in allowed:
            meta[key] = value
        else:
            issues.append(f"{key} 枚举无效")

    if meta["投资观点"] == "看空" and meta["行动建议"] == "买入":
        issues.append("投资观点为看空时，行动建议不能为买入")

    for key, max_len in META_TEXT_LIMITS.items():
        value = parsed.get(key)
        if value is None:
            continue
        if isinstance(value, str) and value.strip() and len(value.strip()) <= max_len:
            meta[key] = value.strip()
        else:
            issues.append(f"{key} 必须为短字符串或 null")

    currency = meta["币种"]
    if currency not in META_CURRENCIES:
        issues.append("币种必须为 CNY、HKD 或 USD")
        meta["币种"] = None
    if expected_currency in META_CURRENCIES and meta["币种"] != expected_currency:
        issues.append(f"币种与输入市场不一致，应为 {expected_currency}")
        meta["币种"] = expected_currency
    if meta["数据截至"] is None:
        issues.append("数据截至不能为空")
    else:
        date_match = re.search(
            r"(?<!\d)\d{4}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01])(?!\d)",
            meta["数据截至"],
        )
        try:
            if date_match is None:
                raise ValueError
            date.fromisoformat(date_match.group(0))
        except ValueError:
            issues.append("数据截至必须包含 YYYY-MM-DD 格式的实际日期")
            meta["数据截至"] = None

    for key in META_NUMBER_KEYS:
        value = parsed.get(key)
        if value is None:
            continue
        if _is_number(value):
            meta[key] = value
        else:
            issues.append(f"{key} 必须为 number 或 null")

    for key in ("支撑位", "压力位"):
        value = parsed.get(key)
        if not isinstance(value, list):
            issues.append(f"{key} 必须为 number 数组")
            continue
        valid_levels = [item for item in value if _is_number(item) and item > 0]
        if len(valid_levels) != len(value):
            issues.append(f"{key} 含非正数或非 number")
        meta[key] = valid_levels

    confidence = meta["观点置信度"]
    if confidence is None or not 0 <= confidence <= 1:
        issues.append("观点置信度必须在 0.0 到 1.0 之间")
        meta["观点置信度"] = None

    for key in ("现价", "目标价", "止损位", "PE_ttm", "PB"):
        value = meta[key]
        if value is not None and value <= 0:
            issues.append(f"{key} 必须为正数或 null")
            meta[key] = None

    divy = meta["股息率_pct"]
    if divy is not None and divy < 0:
        issues.append("股息率_pct 必须为非负数或 null")
        meta["股息率_pct"] = None

    horizon = meta["目标期限月"]
    if horizon is not None:
        if not float(horizon).is_integer() or not 6 <= horizon <= 12:
            issues.append("目标期限月必须为 6-12 的整数或 null")
            meta["目标期限月"] = None
        else:
            meta["目标期限月"] = int(horizon)

    current, target = meta["现价"], meta["目标价"]
    if target is not None and current is None:
        issues.append("目标价非空时必须提供有效现价")
        meta["目标价"] = None
        target = None
    if target is not None:
        if meta["目标期限月"] is None:
            issues.append("目标价非空时必须提供目标期限月")
        if meta["估值方法"] is None:
            issues.append("目标价非空时必须提供估值方法")
    elif meta["目标期限月"] is not None:
        issues.append("目标价为空时，目标期限月必须为 null")
        meta["目标期限月"] = None

    if current is not None and target is not None:
        calculated = round((target / current - 1) * 100, 2)
        supplied = meta["上行空间_pct"]
        if supplied is None or not math.isclose(supplied, calculated, abs_tol=0.05):
            issues.append("上行空间_pct 与现价/目标价不一致，已按公式重算")
        meta["上行空间_pct"] = calculated
    elif meta["上行空间_pct"] is not None:
        issues.append("缺少有效现价或目标价时，上行空间_pct 必须为 null")
        meta["上行空间_pct"] = None

    if current is not None:
        invalid_support = [value for value in meta["支撑位"] if value >= current]
        invalid_resistance = [value for value in meta["压力位"] if value <= current]
        if invalid_support:
            issues.append("支撑位必须低于现价")
            meta["支撑位"] = [value for value in meta["支撑位"] if value < current]
        if invalid_resistance:
            issues.append("压力位必须高于现价")
            meta["压力位"] = [value for value in meta["压力位"] if value > current]
        for key in ("支撑位", "压力位"):
            meta[key].sort(key=lambda value: abs(value - current))
        stop = meta["止损位"]
        if stop is not None and stop >= current:
            issues.append("止损位必须低于现价")
            meta["止损位"] = None
    else:
        if meta["支撑位"] or meta["压力位"] or meta["止损位"] is not None:
            issues.append("支撑位、压力位或止损位非空时必须提供现价")
            meta["支撑位"] = []
            meta["压力位"] = []
            meta["止损位"] = None

    issues = list(dict.fromkeys(issues))
    if issues:
        print("WARNING: META schema 校验失败: " + "; ".join(issues), file=sys.stderr)
    return meta, not issues, issues


def _unique_fields(pairs):
    fields = {}
    for key, value in pairs:
        if key in fields:
            raise ValueError(f"meta.json 包含重复字段 {key}")
        fields[key] = value
    return fields


def validate_report(directory: Path) -> dict:
    files = {}
    data = {}
    for name in ("summary.json", "meta.json", "report.md", "webchat_summary.md"):
        path = directory / name
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"缺少常规文件 {name}")
        raw = path.read_bytes()
        text = raw.decode("utf-8-sig")
        # read 按 LF 分行，单独的 CR 不能把超长行拆成多个可回读的窗口。
        if name != "summary.json" and any(len(line) > 256 * 1024 for line in BytesIO(raw)):
            raise ValueError(f"{name} 包含无法完整回读的超长行，请分行")
        if name.endswith(".json"):
            # JSON 由解析器识别合法空白，与渲染脚本保持一致。
            data[name] = json.loads(text, object_pairs_hook=_unique_fields if name == "meta.json" else None)
            if not isinstance(data[name], dict):
                raise ValueError(f"{name} 必须是 JSON 对象")
        else:
            text = text.strip()
            end = "<!-- report-end -->"
            if (
                not text.endswith("\n" + end)
                or text.count(end) != 1
                or "<!-- report-next -->" in text
                or not text[:-len(end)].strip()
            ):
                raise ValueError(f"{name} 为空、写入未完成或结束标记重复")
        if name != "summary.json":
            files[name] = {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}
    currency = data["summary.json"].get("currency")
    if not isinstance(currency, str) or currency not in META_CURRENCIES:
        raise ValueError("summary.json 缺少有效市场币种")
    _, valid, issues = validate_meta_with_issues(data["meta.json"], currency)
    if not valid:
        raise ValueError("、".join(issues))
    return files


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_dir", type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(validate_report(args.output_dir), ensure_ascii=False))
    except (ValueError, OSError) as error:
        sys.exit(f"报告校验失败：{error}")
