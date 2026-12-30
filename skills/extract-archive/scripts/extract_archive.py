#!/usr/bin/env python3
"""解压常见格式压缩包（zip / tar 系列 / 单文件 gzip、bz2、xz）。

只用标准库，桌面 CPython 与 APK（Chaquopy）通用：
- zip：zipfile（Windows GBK 文件名修正 + zip-slip 防护）
- tar / tar.gz / tgz / tar.bz2 / tbz2 / tar.xz / txz：只写普通文件和目录
- .gz / .bz2 / .xz（单文件）：gzip / bz2 / lzma 解包
7z / rar 等无标准库支持，明确报错，不做半吊子解压。
"""
from __future__ import annotations

import argparse
import bz2
import gzip
import lzma
import os
import shutil
import sys
import tarfile
import zipfile

TAR_SUFFIXES = (
    ".tar.gz",
    ".tgz",
    ".tar.bz2",
    ".tbz2",
    ".tbz",
    ".tar.xz",
    ".txz",
    ".tar",
)
SINGLE_SUFFIXES = {".gz": gzip, ".bz2": bz2, ".xz": lzma}
# 有专用工具生态、标准库解不了的格式：明确拒绝并告知，而不是误报"格式无法识别"。
KNOWN_UNSUPPORTED = (".7z", ".rar", ".cab", ".iso", ".dmg", ".pkg")


def archive_stem(name: str) -> str:
    """foo.tar.gz → foo：按已知压缩后缀逐层剥（长的优先）。"""
    lower = name.lower()
    suffixes = sorted(
        list(TAR_SUFFIXES) + list(SINGLE_SUFFIXES) + [".zip"],
        key=len,
        reverse=True,
    )
    for suf in suffixes:
        if lower.endswith(suf):
            return name[: -len(suf)]
    return os.path.splitext(name)[0]


def default_dest(archive: str) -> str:
    return os.path.join(
        os.path.dirname(os.path.abspath(archive)),
        archive_stem(os.path.basename(archive)),
    )


def unsafe_parts(name: str) -> list[str] | None:
    """拆路径部件；绝对路径 / .. / Windows 盘符返回 None（zip-slip 防护）。"""
    if name.startswith(("/", "\\")):
        return None
    parts = [p for p in name.replace("\\", "/").split("/") if p not in ("", ".")]
    if not parts or any(p == ".." for p in parts):
        return None
    if any(":" in p for p in parts):
        return None
    return parts


def zip_member_name(info: zipfile.ZipInfo) -> str:
    """未打 UTF-8 旗标的条目名按 cp437 反解后尝试常见中文编码（Windows 压缩包）。"""
    if info.flag_bits & 0x800:
        return info.filename
    try:
        raw = info.filename.encode("cp437")
    except UnicodeEncodeError:
        return info.filename
    for enc in ("gbk", "big5", "shift_jis"):
        try:
            return raw.decode(enc)
        except UnicodeDecodeError:
            continue
    return info.filename


def copy_member(src, target: str):
    # Keep creation outside the cleanup block. A collision must never delete an existing file.
    out = open(target, "xb")
    try:
        with out:
            shutil.copyfileobj(src, out)
    except Exception:
        os.remove(target)
        raise


def process_archive(archive: str, dest: str | None, is_zip: bool):
    """dest=None only enumerates members. Never open a member stream in list mode."""
    files = total = 0
    skipped = []
    tops = set()
    with (zipfile.ZipFile(archive) if is_zip else tarfile.open(archive, "r:*")) as bundle:
        for info in (bundle.infolist() if is_zip else bundle):
            name = zip_member_name(info) if is_zip else info.name
            if dest is None:
                print(name)
                continue
            parts = unsafe_parts(name)
            is_dir = info.is_dir() if is_zip else info.isdir()
            if parts is None or (not is_zip and not is_dir and not info.isfile()):
                skipped.append(name)
                continue
            tops.add(parts[0])
            target = os.path.join(dest, *parts)
            if is_dir:
                os.makedirs(target, exist_ok=True)
                continue
            os.makedirs(os.path.dirname(target), exist_ok=True)
            with (bundle.open(info) if is_zip else bundle.extractfile(info)) as src:
                copy_member(src, target)
            files += 1
            total += info.file_size if is_zip else info.size
    return files, total, sorted(tops), skipped


def extract_single(archive: str, dest: str, kind: str) -> str:
    module = SINGLE_SUFFIXES[kind]
    target = os.path.join(dest, archive_stem(os.path.basename(archive)))
    with module.open(archive, "rb") as src:
        copy_member(src, target)
    return target


def format_size(num: int) -> str:
    if num >= 1024 * 1024:
        return f"{num / 1024 / 1024:.1f} MB"
    if num >= 1024:
        return f"{num / 1024:.1f} KB"
    return f"{num} B"


def main() -> int:
    parser = argparse.ArgumentParser(description="解压常见格式压缩包")
    parser.add_argument("archive", help="压缩包路径")
    parser.add_argument("--dest", default=None, help="目标目录（缺省：压缩包旁同名子目录）")
    parser.add_argument("--list", action="store_true", help="只列成员，不写入磁盘")
    args = parser.parse_args()

    archive = args.archive
    if not os.path.isfile(archive):
        print(f"error: 压缩包不存在: {archive}")
        return 1

    lower = archive.lower()
    if lower.endswith(KNOWN_UNSUPPORTED):
        ext = os.path.splitext(archive)[1]
        print(
            f"error: 暂不支持 {ext} 格式（7z/rar 等需要专用工具，"
            "请在电脑上解压后再发送）"
        )
        return 1

    is_zip = lower.endswith(".zip")
    is_bundle = is_zip or lower.endswith(TAR_SUFFIXES)
    if not is_bundle and not lower.endswith(tuple(SINGLE_SUFFIXES)):
        print("error: 无法识别的压缩格式。支持 zip、tar 系列和单文件 gz/bz2/xz")
        return 1

    try:
        if not is_bundle:
            if os.path.getsize(archive) == 0:
                raise ValueError("压缩文件为空")
            if args.list:
                # A suffix alone cannot establish the file format.
                with SINGLE_SUFFIXES[os.path.splitext(lower)[1]].open(archive, "rb") as src:
                    src.read(1)
        if args.list:
            if is_bundle:
                process_archive(archive, None, is_zip)
            else:
                print(archive_stem(os.path.basename(archive)))
            return 0

        dest = args.dest or default_dest(archive)
        if os.path.lexists(dest):
            if os.path.islink(dest) or not os.path.isdir(dest) or os.listdir(dest):
                print(f"error: 请指定新目录或空目录，已停止解压: {dest}")
                return 1
        else:
            os.makedirs(dest)
        if is_bundle:
            files, total, tops, skipped = process_archive(archive, dest, is_zip)
            kind = "zip" if is_zip else "tar"
        else:
            target = extract_single(archive, dest, os.path.splitext(lower)[1])
            kind = "单文件解包"
            files, total, tops, skipped = 1, os.path.getsize(target), [target], []
    except ModuleNotFoundError as e:
        print(f"error: 当前环境缺少 {e.name} 模块，无法解压该压缩格式")
        return 1
    except (zipfile.BadZipFile, tarfile.TarError, ValueError, OSError, EOFError, RuntimeError, lzma.LZMAError) as e:
        print(f"error: 压缩包读取失败: {e}")
        return 1

    print(f"解压完成（{kind}）")
    print(f"压缩包: {archive}")
    print(f"目标目录: {dest}")
    if kind == "单文件解包":
        print(f"解出文件: {tops[0]}（{format_size(total)}）")
    else:
        print(f"解出文件 {files} 个，共 {format_size(total)}")
        shown = tops[:30]
        print("顶层条目:")
        for name in shown:
            print(f"  - {name}")
        if len(tops) > len(shown):
            print(f"  …另有 {len(tops) - len(shown)} 项")
    for name in skipped:
        print(f"警告: 跳过不安全路径条目: {name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
