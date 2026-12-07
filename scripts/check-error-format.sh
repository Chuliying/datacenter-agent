#!/usr/bin/env bash
# 錯誤格式棘輪（mcp-multi-server-refactor T09；refactor-plan.md 第 7 節 T9）。
#
# 在下列檔案的「非測試」程式碼裡，找把錯誤值格式化成文字的寫法：
#   - format 字串裡帶 `#` 的 placeholder（`{e:#}`、`{:#}`、`{err:#?}` …，任何參數）；
#   - format 字串裡帶 `?` 的 placeholder，且對應的參數是錯誤名稱（`e`、`err`、`error`、
#     `*_err`、`*_error`、`source`、`cause`、`rejection`、`panic`、`join` …；具名、隱式捕捉、
#     位置參數都對應）；
#   - tracing 欄位的 Debug 簡寫，參數是錯誤名稱（`error = ?e`）。
# 只有出現在 `seal(…)`、`log_detail(…)`、`log_field(…)` 的引數裡才算過（後兩者是 log 的
# sanitiser：遮 URL、跳脫、限長）。允許清單是空的，而且這支腳本沒有允許清單的機制：
# 要放行一處，只能把它搬到上面三個呼叫裡。
#
# 這是後盾，不是證明（docs/reference/modules/server.md「不保證的事」）：錯誤名稱是啟發式，
# 改個變數名就繞得過；`%e`（Display）不在範圍內；真正擋住錯誤文字的是型別（`ClientFault`、
# `ToolCallError`）。
#
# 用法：bash scripts/check-error-format.sh [repo-root]
#       測試掃描器本身：bash scripts/check-error-format.sh --self-test
set -euo pipefail

ROOT="${1:-$(cd "$(dirname "$0")/.." && pwd)}"

exec python3 - "$ROOT" <<'PY'
import os, re, sys

SCOPE = [
    "src/server",          # 目錄：遞迴
    "src/agent",
    "src/mcp_client.rs",
    "src/mcp_fleet.rs",
    "src/tool_catalog.rs",
    "src/boot.rs",
    "src/fault.rs",
]
SANITISERS = {"seal", "log_detail", "log_field"}
ERROR_NAME = re.compile(
    r"^(?:self\.)?(?:[a-z0-9_]*_)?(?:e|err|errs|error|errors|source|cause|rejection|rej|panic|join)$"
)

def tokenize(src):
    """Yield (kind, text, line, start). Comments are dropped; doc comments too."""
    i, n, line = 0, len(src), 1
    out = []
    while i < n:
        c = src[i]
        if c == "\n":
            line += 1; i += 1; continue
        if c.isspace():
            i += 1; continue
        if src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
            continue
        if src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j): depth += 1; j += 2
                elif src.startswith("*/", j): depth -= 1; j += 2
                else: j += 1
            line += src.count("\n", i, j); i = j; continue
        m = re.match(r'(b?r)(#*)"', src[i:])
        if m:
            hashes = m.group(2)
            end = src.find('"' + hashes, i + len(m.group(0)))
            end = n if end < 0 else end + 1 + len(hashes)
            text = src[i + len(m.group(0)): end - 1 - len(hashes)]
            out.append(("str", text, line, i)); line += src.count("\n", i, end); i = end; continue
        if c == '"' or src.startswith('b"', i):
            j = i + (2 if c == "b" else 1)
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            text = src[i + (2 if c == "b" else 1): j]
            out.append(("str", text, line, i)); line += src.count("\n", i, j + 1); i = j + 1; continue
        if c == "'":
            m = re.match(r"'(\\.[^']*|[^'\\])'", src[i:])
            if m:
                out.append(("char", m.group(0), line, i)); i += len(m.group(0)); continue
            m = re.match(r"'[A-Za-z_][A-Za-z0-9_]*", src[i:])
            out.append(("lifetime", m.group(0) if m else "'", line, i)); i += len(m.group(0)) if m else 1; continue
        m = re.match(r"[A-Za-z_][A-Za-z0-9_]*", src[i:])
        if m:
            out.append(("ident", m.group(0), line, i)); i += len(m.group(0)); continue
        m = re.match(r"[0-9][0-9A-Za-z_.]*", src[i:])
        if m:
            out.append(("num", m.group(0), line, i)); i += len(m.group(0)); continue
        if src.startswith("::", i):
            out.append(("punct", "::", line, i)); i += 2; continue
        out.append(("punct", c, line, i)); i += 1
    return out

OPEN, CLOSE = "([{", ")]}"

def strip_cfg_test(tokens):
    """Drop every item annotated `#[cfg(test)]` (a `mod … { … }`, a fn, a `use …;`)."""
    keep, i, n = [], 0, len(tokens)
    def is_cfg_test(k):
        texts = [t[1] for t in tokens[k:k + 7]]
        return texts == ["#", "[", "cfg", "(", "test", ")", "]"]
    while i < n:
        if is_cfg_test(i):
            i += 7
            while i < n and tokens[i][1] == "#":          # further attributes
                depth = 0
                while i < n:
                    t = tokens[i][1]; i += 1
                    if t == "[": depth += 1
                    elif t == "]":
                        depth -= 1
                        if depth == 0: break
            depth = 0
            while i < n:                                   # the item itself
                t = tokens[i][1]
                if t in "([" : depth += 1
                elif t in ")]": depth -= 1
                elif t == ";" and depth == 0: i += 1; break
                elif t == "{" and depth == 0:
                    braces = 0
                    while i < n:
                        t = tokens[i][1]; i += 1
                        if t == "{": braces += 1
                        elif t == "}":
                            braces -= 1
                            if braces == 0: break
                    break
                i += 1
            continue
        keep.append(tokens[i]); i += 1
    return keep

PLACEHOLDER = re.compile(r"\{\{|\}\}|\{([^{}]*)\}")

def placeholders(text):
    pos = 0
    for m in PLACEHOLDER.finditer(text):
        if m.group(0) in ("{{", "}}"):
            continue
        body = m.group(1)
        arg, _, spec = body.partition(":")
        arg = arg.strip()
        if arg == "":
            yield ("pos", pos, spec, m.group(0)); pos += 1
        elif arg.isdigit():
            yield ("pos", int(arg), spec, m.group(0))
        else:
            yield ("name", arg, spec, m.group(0))

def call_args(tokens, k):
    """Arguments after the string token k up to the close of its group: (named, positional)."""
    named, positional, cur, depth = {}, [], [], 0
    j = k + 1
    if j < len(tokens) and tokens[j][1] == ",":
        j += 1
    else:
        return named, positional
    while j < len(tokens):
        t = tokens[j][1]
        if t in OPEN: depth += 1
        elif t in CLOSE:
            if depth == 0: break
            depth -= 1
        if t == "," and depth == 0:
            if cur: positional.append(cur)
            cur = []
        else:
            cur.append(t)
        j += 1
    if cur: positional.append(cur)
    pos_only = []
    for arg in positional:
        if len(arg) >= 2 and arg[1] == "=" and (len(arg) < 3 or arg[2] != "="):
            named[arg[0]] = arg[2:]
        else:
            pos_only.append(arg)
    return named, pos_only

def expr_text(parts):
    while parts and parts[0] in ("&", "*"):
        parts = parts[1:]
    return "".join(parts)

def scan(path, src):
    tokens = strip_cfg_test(tokenize(src))
    hits, stack = [], []          # stack of callee names for open groups
    for k, (kind, text, line, _) in enumerate(tokens):
        if text in OPEN:
            callee = tokens[k - 1][1] if text == "(" and k and tokens[k - 1][0] == "ident" else None
            stack.append(callee); continue
        if text in CLOSE:
            if stack: stack.pop()
            continue
        sanitised = any(c in SANITISERS for c in stack)
        if kind == "str":
            named, positional = None, None
            for how, arg, spec, raw in placeholders(text):
                if "#" in spec:
                    bad = True
                elif "?" in spec:
                    if named is None:
                        named, positional = call_args(tokens, k)
                    if how == "pos":
                        expr = expr_text(positional[arg]) if arg < len(positional) else ""
                    else:
                        expr = expr_text(named[arg]) if arg in named else arg
                    bad = bool(ERROR_NAME.match(expr))
                else:
                    bad = False
                if bad and not sanitised:
                    hits.append((line, raw))
        elif text == "?" and k + 1 < len(tokens) and tokens[k - 1][1] in ("=", ",", "("):
            parts, j = [], k + 1
            while j < len(tokens) and tokens[j][1] not in (",", ")"):
                parts.append(tokens[j][1]); j += 1
            expr = expr_text(parts)
            if ERROR_NAME.match(expr) and not sanitised:
                hits.append((line, "?" + expr))
    return [(path, line, raw) for line, raw in hits]

def files(root):
    for entry in SCOPE:
        p = os.path.join(root, entry)
        if os.path.isdir(p):
            for d, _, names in os.walk(p):
                for name in sorted(names):
                    if name.endswith(".rs") and name != "tests.rs":
                        yield os.path.join(d, name)
        else:
            yield p

def self_test():
    cases = [
        ('fn f(e: E) { let _ = format!("x {e:#}"); }', 1),
        ('fn f(e: E) { let _ = format!("x {:#}", e); }', 1),
        ('fn f(err: E) { let _ = format!("x {err:?}"); }', 1),
        ('fn f(err: E) { let _ = format!("x {:?}", err); }', 1),
        ('fn f(err: E) { tracing::warn!(error = ?err, "x"); }', 1),
        ('fn f(e: E) { let _ = seal(C, &format!("{e:#}")); }', 0),
        ('fn f(e: E) { warn!(detail = %log_detail(&format!("{e:?}")), "x"); }', 0),
        ('fn f(k: K) { let _ = format!("{:?}", k.kind()); }', 0),
        ('fn f(x: X) { let _ = format!("{x:?}"); }', 0),
        ('fn f() -> R { g()? }', 0),
        ('/// format!("{e:#}")\nfn f() {}', 0),
        ('#[cfg(test)]\nmod tests { fn t(e: E) { panic!("{e:#}"); } }', 0),
        ('#[cfg(test)]\nfn t(e: E) { panic!("{e:#}"); }\nfn g(e: E) { panic!("{e:#}"); }', 1),
        ('fn f(e: E) { let _ = format!("{{e:#}}"); }', 0),
        ('fn f(e: E) { let _ = format!(r#"{e:#}"#); }', 1),
    ]
    bad = 0
    for src, want in cases:
        got = len(scan("<case>", src))
        if got != want:
            bad += 1; print(f"self-test FAIL: want {want}, got {got}: {src!r}")
    print(f"self-test: {len(cases) - bad}/{len(cases)} ok")
    sys.exit(1 if bad else 0)

root = sys.argv[1]
if root == "--self-test":
    self_test()
hits = []
for path in files(root):
    with open(path, encoding="utf-8") as fh:
        hits += scan(os.path.relpath(path, root), fh.read())
for path, line, raw in hits:
    print(f"{path}:{line}: error formatted outside seal()/log_detail()/log_field(): {raw}")
if hits:
    print(f"error-format ratchet: {len(hits)} hit(s); the allow-list is empty — move each into seal() or the log sanitiser")
    sys.exit(1)
print("error-format ratchet: 0 hits")
PY
