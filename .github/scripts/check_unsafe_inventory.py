#!/usr/bin/env python3
"""Compare the `unsafe` code under crates/ with .github/unsafe-inventory.txt.

New `unsafe` code fails CI until it is listed there, so Miri coverage cannot silently
fall behind.

The count per file is the number of `unsafe` keyword tokens: blocks, `unsafe fn`,
`unsafe impl`, `unsafe extern` and `unsafe trait` alike. A small Rust lexer skips
comments (line, doc and nested block comments), string literals (plain, byte, C and
raw strings with any number of `#`), character literals and lifetimes, so text inside
them neither counts nor hides code after it.

Every file with a nonzero count must be listed with exactly that count and a status:

  miri    run under Miri by .github/scripts/miri.sh: the file's crate must appear
          there with `-p <crate>`, either without a test filter or with a filter that
          names the file's module
  exempt  not run under Miri; the rest of the line says why (FFI, asm, ...)

Usage: check_unsafe_inventory.py           check, exit 1 on any mismatch
       check_unsafe_inventory.py --counts  print the current per-file counts
"""

import re
import shlex
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
INVENTORY = ".github/unsafe-inventory.txt"
MIRI_SCRIPT = ".github/scripts/miri.sh"

IDENT_START = re.compile(r"[A-Za-z_]")
IDENT_CHAR = re.compile(r"[A-Za-z0-9_]")


def count_unsafe(src: str) -> int:
    """Number of `unsafe` keyword tokens in Rust source `src`."""
    n = len(src)
    i = 0
    count = 0
    while i < n:
        c = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":  # line comment (incl. doc comments)
            end = src.find("\n", i)
            i = n if end < 0 else end
        elif c == "/" and nxt == "*":  # block comment, nestable
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    i += 1
        elif c == '"':
            i = skip_string(src, i + 1)
        elif c == "'":
            i = skip_char_or_lifetime(src, i)
        elif IDENT_START.match(c):
            j = i
            while j < n and IDENT_CHAR.match(src[j]):
                j += 1
            word = src[i:j]
            if word == "r" and j < n and src[j] == "#" and j + 1 < n and IDENT_START.match(src[j + 1]):
                # Raw identifier `r#unsafe` is an identifier, not the keyword.
                k = j + 1
                while k < n and IDENT_CHAR.match(src[k]):
                    k += 1
                i = k
            # Raw strings and prefixed literals: r"..", r#".."#, b"..", br#".."#, c"..", b'x'.
            elif word in ("r", "br", "cr") and j < n and src[j] in '#"':
                i = skip_raw_string(src, j)
            elif word in ("b", "c") and j < n and src[j] == '"':
                i = skip_string(src, j + 1)
            elif word == "b" and j < n and src[j] == "'":
                i = skip_char_or_lifetime(src, j)
            else:
                if word == "unsafe":
                    count += 1
                i = j
        else:
            i += 1
    return count


def skip_string(src: str, i: int) -> int:
    """`i` is just past the opening quote; return the index past the closing one."""
    n = len(src)
    while i < n:
        if src[i] == "\\":
            i += 2
        elif src[i] == '"':
            return i + 1
        else:
            i += 1
    return n


def skip_raw_string(src: str, i: int) -> int:
    """`i` is at the `#`s or quote after `r`; return the index past the literal."""
    hashes = 0
    while i < len(src) and src[i] == "#":
        hashes, i = hashes + 1, i + 1
    if i >= len(src) or src[i] != '"':
        return i  # not actually a raw string
    end = src.find('"' + "#" * hashes, i + 1)
    return len(src) if end < 0 else end + 1 + hashes


def skip_char_or_lifetime(src: str, i: int) -> int:
    """`i` is at a `'`: skip a char literal, or just the quote of a lifetime/label."""
    n = len(src)
    if i + 1 < n and src[i + 1] == "\\":  # escaped char: '\n', '\'', '\u{..}'
        end = src.find("'", i + 3)
        return n if end < 0 else end + 1
    if i + 2 < n and src[i + 2] == "'":  # 'x'
        return i + 3
    # Multi-byte char such as 'é': the closing quote follows one code point.
    if i + 1 < n and not IDENT_CHAR.match(src[i + 1]) and i + 2 < n and src[i + 2] == "'":
        return i + 3
    return i + 1  # a lifetime or label: the identifier after it is lexed normally


def current_counts() -> dict:
    files = subprocess.run(
        ["git", "ls-files", "crates/*.rs"], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout.split()
    counts = {}
    for f in sorted(files):
        n = count_unsafe((ROOT / f).read_text(encoding="utf-8"))
        if n:
            counts[f] = n
    return counts


def read_inventory():
    entries = {}
    errors = []
    for lineno, line in enumerate((ROOT / INVENTORY).read_text().splitlines(), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        parts = line.split(None, 3)
        if len(parts) < 3 or not parts[0].isdigit():
            errors.append(f"{INVENTORY}:{lineno}: expected '<count> <path> <status> <reason>'")
            continue
        count, path, status = int(parts[0]), parts[1], parts[2]
        reason = parts[3] if len(parts) > 3 else ""
        if status not in ("miri", "exempt"):
            errors.append(f"{INVENTORY}:{lineno}: {path}: status must be 'miri' or 'exempt'")
        if status == "exempt" and not reason:
            errors.append(f"{INVENTORY}:{lineno}: {path}: an exempt entry needs a reason")
        entries[path] = (count, status)
    return entries, errors


def miri_runs():
    """(crate, filters) for every `run ... cargo miri test` line in miri.sh."""
    runs = []
    for line in (ROOT / MIRI_SCRIPT).read_text().splitlines():
        line = line.strip()
        if not line.startswith("run "):
            continue
        args = shlex.split(line)[2:]  # drop `run` and the MIRIFLAGS argument
        crate, filters, k = None, [], 0
        while k < len(args):
            a = args[k]
            if a in ("-p", "--package", "--target", "--skip", "--features", "-F", "--manifest-path"):
                if a in ("-p", "--package"):
                    crate = args[k + 1]
                k += 2
            elif a.startswith("-") or a.startswith("$"):
                k += 1
            else:
                filters.append(a)
                k += 1
        if crate:
            runs.append((crate, filters))
    return runs


def crate_of(path: str):
    """(package name, module path) of a source file, from the nearest Cargo.toml."""
    p = ROOT / path
    for d in p.parents:
        manifest = d / "Cargo.toml"
        if manifest.is_file():
            text = manifest.read_text()
            name = re.search(r'^\[package\][^\[]*?^name\s*=\s*"([^"]+)"', text, re.M | re.S)
            lib = re.search(r'^\[lib\][^\[]*?^path\s*=\s*"([^"]+)"', text, re.M | re.S)
            lib_root = (d / (lib.group(1) if lib else "src/lib.rs")).resolve()
            src_dir = lib_root.parent
            rel = p.resolve().relative_to(src_dir).with_suffix("")
            parts = [] if p.resolve() == lib_root else list(rel.parts)
            if parts and parts[-1] == "mod":
                parts = parts[:-1]
            return (name.group(1) if name else None), "::".join(parts)
    return None, ""


def miri_covers(path: str, runs) -> bool:
    crate, module = crate_of(path)
    for run_crate, filters in runs:
        if run_crate != crate:
            continue
        if not filters:
            return True
        for f in filters:
            f = f.rstrip(":")
            # A filter selects tests whose path contains it; a test of this file's
            # module (or of a submodule of it) has the module path as a prefix.
            if module and (f == module or f.startswith(module + "::") or module.startswith(f + "::")):
                return True
    return False


def main() -> int:
    counts = current_counts()
    if sys.argv[1:] == ["--counts"]:
        for f, n in counts.items():
            print(f"{n} {f}")
        return 0

    entries, errors = read_inventory()
    for f, n in counts.items():
        if f not in entries:
            errors.append(
                f"{f} has {n} unsafe keyword(s) but is not in {INVENTORY}. Add a SAFETY "
                "comment and a test Miri runs (status 'miri'), or list it as 'exempt' "
                "with the reason Miri cannot cover it."
            )
        elif entries[f][0] != n:
            errors.append(
                f"{f} has {n} unsafe keyword(s); {INVENTORY} lists {entries[f][0]}. "
                "Review the change and update the inventory (and its Miri coverage)."
            )
    for f in entries:
        if f not in counts:
            errors.append(f"{f} is listed in {INVENTORY} but has no unsafe code; remove the entry.")

    runs = miri_runs()
    for f, (_, status) in entries.items():
        if status == "miri" and not miri_covers(f, runs):
            crate, module = crate_of(f)
            errors.append(
                f"{f} is marked 'miri' but {MIRI_SCRIPT} runs no tests of {crate} "
                f"module '{module or '(crate root)'}'."
            )

    for e in errors:
        print(f"::error::{e}")
    if errors:
        return 1
    print(f"ok  unsafe inventory matches ({len(entries)} files, {sum(counts.values())} unsafe)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
