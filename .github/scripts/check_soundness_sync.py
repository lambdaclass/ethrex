#!/usr/bin/env python3
"""Check that the soundness harnesses still match the code (.github/soundness-map.toml).

    check_soundness_sync.py self-test
    check_soundness_sync.py patches
    check_soundness_sync.py paths  [--base REF] [--head REF] [--files PATH...]
                                   [--labels L,...] [--body TEXT] [--pr N]
    check_soundness_sync.py matrix [--base REF] [--head REF] [--files PATH...] [--all]

`self-test`: the manifest is consistent with the tree. Every planted patch on disk
(`**/planted/*.patch`) is listed by exactly one harness, every listed glob matches a
tracked file, every harness has a covered glob, every patch has an `Expect:` line
and mutates only code its harness covers, each `run` command appears in the workflow
it names, and each harness with planted patches names a must-fail workflow that the
weekly job in pr-soundness-sync.yaml calls.

`patches`: `git apply --check` on every planted patch. A PR that moves the code a
patch mutates regenerates the patch, or the must-fail runs rot silently.

`paths`: fails if the PR changes code a harness covers without changing that
harness (its files, its planted patches or its manifest entry). Exempt: changes to
comments only or only inside a `#[cfg(test)] mod` block of a Rust file, harnesses
with `require_harness_change = false`, and PRs with the `no-harness-change` label AND
a body line `Harness: no change because <reason>`. Labels and body come from
`--labels`/`--body`, `GITHUB_EVENT_PATH` in Actions, or `--pr N` (gh CLI). In a
merge queue (`GITHUB_EVENT_NAME=merge_group`) it passes: the PR run enforced it.

`matrix`: prints, as JSON, the exhaustiveness tests to run in this workflow: those
of every harness whose covered code, files or patches changed (all of them with
`--all`, or when the manifest, this script or the workflow changed).

Standard library only; Python 3.11+ (tomllib).
"""
import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MAP = ".github/soundness-map.toml"
SCRIPT = ".github/scripts/check_soundness_sync.py"
WORKFLOW = ".github/workflows/pr-soundness-sync.yaml"
LABEL = "no-harness-change"
REASON = re.compile(r"^[ \t]*Harness:[ \t]*no change because[ \t]+(?!<reason>)\S", re.I | re.M)


def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def show(rev, path):
    r = subprocess.run(["git", "show", f"{rev}:{path}"], cwd=ROOT, capture_output=True, text=True)
    return r.stdout if r.returncode == 0 else None


def yaml_code(path):
    """A workflow's text without YAML comments, so a command kept only in a comment, or a
    `uses:` that is commented out, does not count as run."""
    lines = []
    for line in (ROOT / path).read_text().splitlines():
        if line.lstrip().startswith("#"):
            continue
        lines.append(re.sub(r"\s+#.*$", "", line))
    return "\n".join(lines)


DISABLED = re.compile(r"^\s*(?:-\s*)?if:\s*(?:false|\$\{\{\s*false\s*\}\})\s*$", re.M)


def jobs(text):
    return re.split(r"^  (?=[A-Za-z0-9_-]+:\s*$)", text, flags=re.M)[1:]


def steps(job):
    return re.split(r"^(?=\s*- (?:name|uses|run|id|if|env|with|shell|working-directory):)", job, flags=re.M)


def runs_command(text, cmd):
    """Whether a step of the comment-stripped workflow `text` runs `cmd`: a `run:` or `uses:`
    value, or a line of a `run: |` block, that starts with it, in a job and step not disabled
    by a constant-false `if:`. `echo cmd` does not count."""
    for job in jobs(text):
        head = job.split("steps:", 1)[0]
        if DISABLED.search(head):
            continue
        for step in steps(job):
            if DISABLED.search(step):
                continue
            for line in step.splitlines():
                line = re.sub(r"^\s*(?:-\s*)?(?:run|uses):\s*", "", line).strip()
                if line == cmd or line.startswith((cmd + " ", cmd + "@")):
                    return True
    return False


def job_calls(text, workflow):
    """Whether a job of `text` calls the reusable `workflow` on the weekly schedule: no
    `if:`, or one that names the `schedule` event."""
    for job in jobs(text):
        if re.search(rf"^\s*uses:\s*\./{re.escape(workflow)}\s*$", job, re.M):
            # The job's `if:`, with any folded (`>-`, `|`) continuation lines.
            cond = re.search(r"^    if:(.*(?:\n      .*)*)", job, re.M)
            if cond is None or re.search(r"""==\s*['"]schedule['"]""", cond.group(1)):
                return True
    return False


def load_map(text=None):
    data = tomllib.loads(text if text is not None else (ROOT / MAP).read_text())
    return data.get("harness", {})


def glob_regex(pattern):
    """`*` stays within a path segment, `**` crosses segments."""
    regex, k = "", 0
    while k < len(pattern):
        if pattern.startswith("**", k):
            regex, k = regex + ".*", k + 2
        elif pattern[k] == "*":
            regex, k = regex + "[^/]*", k + 1
        elif pattern[k] == "?":
            regex, k = regex + "[^/]", k + 1
        else:
            regex, k = regex + re.escape(pattern[k]), k + 1
    return re.compile(regex)


def matches(path, globs):
    return any(glob_regex(g).fullmatch(path) for g in globs)


def tracked():
    """Tracked and untracked files, and planted patches even where `*.patch` is ignored."""
    files = git("ls-files", "--cached", "--others", "--exclude-standard").splitlines()
    files += git("ls-files", "--others", "--ignored", "--exclude-standard",
                 "--", ":(glob)**/planted/*.patch").splitlines()
    return sorted(set(files))


def planted_patches(h, files):
    return sorted(f for f in files if matches(f, h.get("planted", [])))


# --------------------------------------------------------------------------
# Rust: what counts as a production change

def strip_comments(src, fold=False):
    """src without `//` and (nested) `/* */` comments; string and char literals kept, or with
    `fold` replaced by a one-line token of their exact text: two folded sources then differ
    in a literal exactly when the literal's bytes (whitespace included) differ, and no brace,
    quote or newline inside a literal is left to confuse the module scan."""
    out, i, n = [], 0, len(src)
    while i < n:
        if src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
        elif src.startswith("/*", i):
            out.append(" ")  # a comment separates tokens: `a&/**/&b` is not `a&&b`
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
        else:
            m = re.compile(r'[bc]?r(#*)"').match(src, i)
            if m and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
                j = src.find('"' + m.group(1), m.end())
                j = n if j < 0 else j + 1 + len(m.group(1))
            elif src[i] == '"':
                j = i + 1
                while j < n and src[j] != '"':
                    j += 2 if src[j] == "\\" else 1
                j += 1
            elif src.startswith("'\\", i):
                j = src.find("'", i + 3) + 1 or n
            elif i + 2 < n and src[i] == "'" and src[i + 2] == "'":
                j = i + 3
            else:
                out.append(src[i])
                i += 1
                continue
            text = src[i:j]
            if fold:
                text = '"#' + hashlib.sha256(text.encode()).hexdigest()[:20] + '"'
            out.append(text)
            i = j
    return "".join(out)


def production_lines(src):
    """Non-blank code lines, comments removed, outside `#[cfg(test)] mod` blocks."""
    code = strip_comments(src, fold=True)
    skip = []
    for m in re.finditer(r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{", code):
        depth, j = 0, m.end() - 1
        while j < len(code):
            depth += {"{": 1, "}": -1}.get(code[j], 0)
            if depth == 0:
                break
            j += 1
        else:
            return normalized_lines(code)  # unbalanced: no exemption
        if skip and m.start() < skip[-1][1]:
            continue  # nested in a module already skipped
        skip.append((m.start(), j + 1))
    for a, b in reversed(skip):
        code = code[:a] + code[b:]
    return normalized_lines(code)


def normalized_lines(code):
    """Non-blank lines with whitespace runs collapsed (literals are folded, so this only
    touches the spacing between tokens)."""
    return [" ".join(l.split()) for l in code.splitlines() if l.strip()]


def exempt_change(base, head, path):
    """'comments' or 'tests' if the Rust file's production code is unchanged, else None."""
    if not path.endswith(".rs") or base is None:
        return None
    return exempt_text(show(base, path), show(head, path))


def exempt_text(old, new):
    if old is None or new is None or production_lines(old) != production_lines(new):
        return None
    plain = lambda s: normalized_lines(strip_comments(s, fold=True))
    return "comments" if plain(old) == plain(new) else "tests"


# --------------------------------------------------------------------------
# The PR's change

def changed_files(args):
    """(changed paths, base, head, base manifest or None)."""
    if args.files is not None:
        return list(args.files), None, None, None
    head = args.head
    ref = args.base or "origin/main"
    try:
        base = git("merge-base", ref, head).strip()
    except subprocess.CalledProcessError:
        sys.exit(f"soundness-sync: no merge base between {ref} and {head}; fetch it or pass --base")
    changed = git("diff", "--name-only", "--no-renames", f"{base}...{head}").split()
    return changed, base, head, show(base, MAP)


def touched_harnesses(harnesses, changed, base_map_text):
    """Harnesses whose files, planted patches or manifest entry changed."""
    old = {}
    if base_map_text is not None:
        try:
            old = load_map(base_map_text)
        except tomllib.TOMLDecodeError:
            old = {}
    touched = set()
    for name, h in harnesses.items():
        own = h.get("harness", []) + h.get("planted", [])
        if any(matches(p, own) for p in changed):
            touched.add(name)
        elif MAP in changed and old.get(name) != h:
            touched.add(name)
    return touched


def pr_context(args):
    """(labels, body, event name) from flags, the Actions event file or gh."""
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    labels = [l for l in args.labels.split(",") if l] if args.labels is not None else None
    body = args.body
    if (labels is None or body is None) and os.environ.get("GITHUB_EVENT_PATH"):
        with open(os.environ["GITHUB_EVENT_PATH"]) as f:
            pr = json.load(f).get("pull_request") or {}
        labels = [l["name"] for l in pr.get("labels", [])] if labels is None else labels
        body = (pr.get("body") or "") if body is None else body
    if (labels is None or body is None) and args.pr:
        info = json.loads(subprocess.check_output(
            ["gh", "pr", "view", str(args.pr), "--json", "labels,body"], text=True))
        labels = [l["name"] for l in info["labels"]] if labels is None else labels
        body = (info["body"] or "") if body is None else body
    return labels or [], body or "", event


# --------------------------------------------------------------------------
# Commands

def check_paths(args):
    labels, body, event = pr_context(args)
    if event == "merge_group":
        print("soundness-sync: merge queue run; the pull_request run already enforced the check")
        return 0
    harnesses = load_map()
    changed, base, head, base_map = changed_files(args)
    touched = touched_harnesses(harnesses, changed, base_map)
    missing = {}
    for path in changed:
        stale = []
        for name, h in sorted(harnesses.items()):
            own = h.get("harness", []) + h.get("planted", [])
            if not matches(path, h["covers"]) or matches(path, own):
                continue
            if name in touched:
                print(f"ok      {path}: harness {name} updated")
            elif h.get("require_harness_change", True):
                stale.append(name)
        if not stale:
            continue
        kind = exempt_change(base, head, path)
        if kind:
            print(f"ok      {path}: {kind} only")
            continue
        missing[path] = stale
    if not missing:
        print("soundness-sync: every changed covered file has its harness updated (or is exempt)")
        return 0
    has_label, reason = LABEL in labels, REASON.search(body)
    for path, names in missing.items():
        print(f"{'waived' if has_label and reason else 'MISSING'} {path}: covered by "
              f"{', '.join(names)}, none of its files changed")
    if has_label and reason:
        print(f"soundness-sync: waived by the `{LABEL}` label and: "
              f"{body[reason.start():].strip().splitlines()[0]}")
        return 0
    print(f"""
soundness-sync: this PR changes code a soundness harness covers without changing
the harness. Update the harness (its files, planted patches or {MAP} entry) in this
PR so it keeps testing the code as it now is, or, if it needs no change, add the
`{LABEL}` label AND a PR body line `Harness: no change because <reason>`.
Missing now: {'' if has_label else f'the `{LABEL}` label; '}{'' if reason else 'the `Harness: no change because ...` line'}
Mapping: {MAP} (docs/developers/ci/soundness_sync.md)""")
    return 1


def check_patches(_args):
    files = tracked()
    failed = 0
    for name, h in sorted(load_map().items()):
        for patch in planted_patches(h, files):
            r = subprocess.run(["git", "apply", "--check", patch], cwd=ROOT, capture_output=True, text=True)
            if r.returncode:
                print(f"::error file={patch}::no longer applies; regenerate it against this tree "
                      f"(harness {name})\n{r.stderr.strip()}")
                failed = 1
            else:
                print(f"applies {patch}")
    return failed


def matrix(args):
    harnesses = load_map()
    if args.all:
        selected = set(harnesses)
    else:
        changed, _, _, base_map = changed_files(args)
        if any(p in (MAP, SCRIPT, WORKFLOW) for p in changed):
            selected = set(harnesses)
        else:
            selected = touched_harnesses(harnesses, changed, base_map) | {
                name for name, h in harnesses.items() if any(matches(p, h["covers"]) for p in changed)}
    out = []
    for name in sorted(selected):
        for t in harnesses[name].get("exhaustiveness", []):
            if t.get("runs_in") and not args.all:
                continue  # run by the workflow it names, on the same paths; weekly, here too
            workdir = t.get("workdir", ".")
            out.append({
                "harness": name,
                "name": t["name"],
                "workdir": workdir,
                "run": t["run"],
                "rust": bool(t.get("rust", True)),
                "requires": " ".join(t.get("requires", [])),
                "toolchain_file": next((str(Path(d) / "rust-toolchain.toml")
                                        for d in (workdir, ".")
                                        if (ROOT / d / "rust-toolchain.toml").exists()), ""),
            })
    print(json.dumps(out))
    return 0


def self_test(_args):
    errors = []
    files = tracked()
    try:
        harnesses = load_map()
    except tomllib.TOMLDecodeError as e:
        print(f"{MAP}: {e}")
        return 1
    if not harnesses:
        errors.append(f"{MAP} lists no harness")
    workflow = yaml_code(WORKFLOW)
    listed = {}
    for name, h in sorted(harnesses.items()):
        where = f"{MAP} [harness.{name}]"
        if not h.get("covers"):
            errors.append(f"{where}: no `covers` glob")
        if not h.get("harness"):
            errors.append(f"{where}: no `harness` glob")
        if not h.get("require_harness_change", True) and not h.get("why_no_change", "").strip():
            errors.append(f"{where}: require_harness_change = false needs `why_no_change`")
        for key in ("covers", "harness", "planted"):
            for g in h.get(key, []):
                if not any(glob_regex(g).fullmatch(f) for f in files):
                    errors.append(f"{where}: {key} glob {g!r} matches no tracked file")
        patches = planted_patches(h, files)
        for p in patches:
            listed.setdefault(p, []).append(name)
            text = (ROOT / p).read_text()
            if not re.search(r"^Expect: \S", text, re.M):
                errors.append(f"{p}: no `Expect:` line naming what the harness must report")
            targets = re.findall(r"^(?:\+\+\+ b|--- a)/(\S+)", text, re.M)
            for line in re.findall(r'^(?:---|\+\+\+) ".*$', text, re.M):
                errors.append(f"{p}: cannot read the path of `{line}`; regenerate it with plain paths")
            for line in re.findall(r"^diff --git .*$", text, re.M):
                m = re.fullmatch(r"diff --git a/(\S+) b/(\S+)", line)
                if m:
                    targets += m.groups()
                else:
                    errors.append(f"{p}: cannot read the paths of `{line}`; regenerate it with plain paths")
            for target in sorted(set(targets)):
                if not matches(target, h["covers"]):
                    errors.append(f"{p}: mutates {target}, which harness {name} does not cover")
        run, runs_in = h.get("run"), h.get("runs_in")
        if not run or not runs_in:
            errors.append(f"{where}: needs `run` and `runs_in` (the command that proves it runs, and where)")
        elif not (ROOT / runs_in).exists():
            errors.append(f"{where}: runs_in {runs_in} does not exist")
        elif not runs_command(yaml_code(runs_in), run):
            errors.append(f"{where}: {runs_in} no longer runs `{run}`")
        must_fail = h.get("must_fail")
        if patches and not must_fail:
            errors.append(f"{where}: has planted patches but no `must_fail` workflow")
        if must_fail:
            if not (ROOT / must_fail).exists():
                errors.append(f"{where}: must_fail {must_fail} does not exist")
            else:
                text = yaml_code(must_fail)
                if "workflow_call:" not in text or "planted_only" not in text:
                    errors.append(f"{where}: {must_fail} has no workflow_call with a planted_only input")
                if not job_calls(workflow, must_fail):
                    errors.append(f"{where}: the weekly job in {WORKFLOW} does not call {must_fail}")
                if h.get("must_fail_lists_patches"):
                    for p in patches:
                        if not re.search(rf"^\s*-\s*{re.escape(Path(p).stem)}\s*$", text, re.M):
                            errors.append(f"{p}: not in {must_fail}'s planted matrix")
        for t in h.get("exhaustiveness", []):
            if not t.get("name") or not t.get("run"):
                errors.append(f"{where}: an exhaustiveness test needs `name` and `run`")
            elif t.get("runs_in"):
                path = ROOT / t["runs_in"]
                if not path.exists() or not runs_command(yaml_code(t["runs_in"]), t["run"]):
                    errors.append(f"{where}: {t['runs_in']} no longer runs `{t['run']}`")
            elif not (ROOT / t.get("workdir", ".")).is_dir():
                errors.append(f"{where}: workdir {t.get('workdir')} does not exist")
            if t.get("rust", True) and not t.get("requires"):
                errors.append(f"{where}: Rust exhaustiveness test {t.get('name')!r} needs `requires`")
            workdir = t.get("workdir", ".")
            sources = [f for f in files if f.endswith(".rs")
                       and (workdir == "." or f.startswith(workdir.rstrip("/") + "/"))]
            for name in t.get("requires", []):
                if not re.fullmatch(r"\w+", name) or not any(
                        re.search(rf"\bfn {name}\s*\(", (ROOT / f).read_text(errors="replace"))
                        for f in sources):
                    errors.append(f"{where}: required test {name} is not a function under {workdir}")
    for p in files:
        if re.search(r"(^|/)planted/[^/]+\.patch$", p) and p not in listed:
            errors.append(f"{p}: planted patch no harness in {MAP} lists")
    for p, names in listed.items():
        if len(names) > 1:
            errors.append(f"{p}: listed by more than one harness ({', '.join(names)})")
    # The comment-only exemption, on a fixed example.
    old = "fn f() {\n    a();\n}\n#[cfg(test)]\nmod tests {\n    fn t() { \"}\"; }\n}\n"
    if production_lines(old) != production_lines(old.replace("a();", "a(); // why")):
        errors.append("self-test: a comment changed production lines")
    if production_lines(old) != production_lines(old.replace("fn t()", "fn u()")):
        errors.append("self-test: a test-module change changed production lines")
    if production_lines(old) == production_lines(old.replace("a();", 'a("//");')):
        errors.append("self-test: a string literal change was taken for a comment")
    nested = old.replace("    fn t()", "    #[cfg(test)]\n    mod inner {\n        fn i() {}\n    }\n    fn t()") + "fn g() {\n    b();\n}\n"
    if production_lines(nested) == production_lines(nested.replace("b();", "c();")):
        errors.append("self-test: a production change after a nested test module was taken as test-only")
    raw = old.replace("    fn t()", "    #[cfg(test)]\n    mod inner {\n        fn i() { r#\"\"{\"#; }\n    }\n    fn t()") + "fn g() {\n    b();\n}\n"
    if production_lines(raw) == production_lines(raw.replace("b();", "c();")):
        errors.append("self-test: a brace in a raw string hid a production change")
    multi = 'fn f() {\n    let s = "a\n  b";\n}\n'
    if exempt_text(multi, multi.replace("  b", "    b")):
        errors.append("self-test: a whitespace change inside a string literal was exempt")
    if exempt_text(old, old.replace("a();", "x&/**/&a();")) or exempt_text(old.replace("a();", "x&/**/&a();"), old.replace("a();", "x&&a();")):
        errors.append("self-test: a block comment between tokens was dropped without a gap")
    if runs_command("jobs:\n  a:\n    steps:\n      - run: echo cargo test\n", "cargo test") or not runs_command("jobs:\n  a:\n    steps:\n      - name: t\n        run: cargo test -p x\n", "cargo test -p x"):
        errors.append("self-test: runs_command misreads a step")
    if runs_command("jobs:\n  a:\n    steps:\n      - name: x\n        if: false\n        run: cargo test\n", "cargo test"):
        errors.append("self-test: runs_command counted a disabled step")
    if (job_calls("  a:\n    if: false\n    uses: ./w.yaml\n", "w.yaml")
            or job_calls("  a:\n    if: github.event_name == 'workflow_dispatch'\n    uses: ./w.yaml\n", "w.yaml")
            or job_calls("  a:\n    if: github.event_name != 'schedule'\n    uses: ./w.yaml\n", "w.yaml")
            or not job_calls("  a:\n    uses: ./w.yaml\n", "w.yaml")
            or not job_calls("  a:\n    if: >-\n      github.event_name == 'schedule'\n    uses: ./w.yaml\n", "w.yaml")):
        errors.append("self-test: job_calls misreads a job")
    if REASON.search("Harness: no change because\n## Heading"):
        errors.append("self-test: a waiver line with no reason was accepted")
    for e in errors:
        print(f"::error::{e}")
    if not errors:
        print(f"soundness-sync self-test: {len(harnesses)} harnesses, {len(listed)} planted patches, "
              f"manifest consistent with the tree")
    return 1 if errors else 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("self-test")
    sub.add_parser("patches")
    for name in ("paths", "matrix"):
        p = sub.add_parser(name)
        p.add_argument("--base", help="base revision (default: merge-base with origin/main)")
        p.add_argument("--head", default="HEAD")
        p.add_argument("--files", nargs="*", help="changed files instead of a git diff (no comment/test exemption)")
        if name == "paths":
            p.add_argument("--labels", help="comma-separated PR labels")
            p.add_argument("--body", help="PR body")
            p.add_argument("--pr", type=int, help="read labels and body with gh")
        else:
            p.add_argument("--all", action="store_true", help="every harness's tests")
    args = parser.parse_args(argv)
    return {"self-test": self_test, "patches": check_patches, "paths": check_paths, "matrix": matrix}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
