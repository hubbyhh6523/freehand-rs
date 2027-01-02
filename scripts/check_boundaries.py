#!/usr/bin/env python3
"""Boundary / debt-ratchet checker for freehand-rs (P1, step 1: extraction only).

Mechanism borrowed from openhuman's CI baselines (GPL-3.0; mechanism only,
this implementation is written from scratch, freehand is MIT): a checked-in
baseline JSON records module edges / pub surface / statics / routes, and the
checker fails on any growth. Step 1 implemented the extraction layer and
`--dump`; step 2 added baseline comparison, `--update` (refuses growth) and
the two baseline JSON files; step 3 filled the JS exemption reasons after
verifying each route's real callers (see endpoints.snapshot.json).

Extraction rules (task spec section 3):
- Rust sources are lexically stripped of comments and string/char literals
  (newlines preserved) so mentions in docs do not become fake edges.
- `#[cfg(test)] mod ... { ... }` blocks are removed (test coupling is not
  production debt); a cfg(test) on a single item is left in place.
- A module edge A -> B exists iff A's stripped source references `crate::B`
  (plain path, grouped `use crate::{...}` top-level entry, or `pub use`).
- Routes are extracted from the hand-written dispatch in server.rs /
  workbench.rs; JS references from src/web/*.js string literals plus the
  file-scoped dynamic-name call sites (panels/workbench get/post/request,
  app.js at()).

The SSE contract section (P3 wire-types route C, minimal) snapshots the
event type/field sets Rust emits against the types/fields app.js reads;
see scripts/sse-contract.snapshot.json. REST response fields are not
covered yet.

Known blind spots: macro-generated references are invisible to static
extraction; JS method (GET vs POST) cannot be determined for literal paths;
at() names are checked against the union of GET/POST session actions.
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "src"
WEB = SRC / "web"


class CheckerError(Exception):
    """Exit code 2: the checker itself cannot proceed."""


# --------------------------------------------------------------------------
# Rust lexical stripping
# --------------------------------------------------------------------------

_CHAR_LITERAL = re.compile(r"'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^'\\])'")
_IDENT_CHAR = re.compile(r"[A-Za-z0-9_]")


def _blank(text):
    return "".join("\n" if ch == "\n" else " " for ch in text)


_SPECIAL = re.compile(r'//|/\*|"|(?:[bc]r|r)#*"|[bc]"|\'|b\'')


def strip_rust(src):
    """Remove comments and string/char literals, preserving newlines/length."""
    out = []
    i, n = 0, len(src)
    while i < n:
        m = _SPECIAL.search(src, i)
        if not m:
            out.append(src[i:])
            break
        start = m.start()
        token = m.group(0)
        if token == "'" or token == "b'":
            quote = start if token == "'" else start + 1
            cm = _CHAR_LITERAL.match(src, quote)
            after = src[cm.end()] if cm and cm.end() < n else ""
            if not cm or _IDENT_CHAR.match(after or " "):
                # Lifetime, not a char literal: copy through the quote.
                out.append(src[i : start + len(token)])
                i = start + len(token)
                continue
            out.append(src[i:start])
            out.append(_blank(src[start : cm.end()]))
            i = cm.end()
            continue
        if token.endswith('"') and "r" in token:
            raw = _raw_string_start(src, start)
            if raw is None:  # e.g. identifier ending in r before a string
                out.append(src[i : start + 1])
                i = start + 1
                continue
            hashes, body = raw
            close = '"' + "#" * hashes
            j = src.find(close, body)
            j = n if j == -1 else j + len(close)
        elif token == "//":
            j = src.find("\n", start)
            j = n if j == -1 else j
        elif token == "/*":
            depth, j = 1, start + 2
            while j < n and depth:
                if src[j : j + 2] == "/*":
                    depth += 1
                    j += 2
                elif src[j : j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    j += 1
        else:  # plain / byte / C string
            j = m.end()
            while j < n:
                if src[j] == "\\":
                    j += 2
                elif src[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
        out.append(src[i:start])
        out.append(_blank(src[start:j]))
        i = j
    return "".join(out)


def _raw_string_start(src, i):
    """If a raw string starts at i, return (hash_count, body_index)."""
    if i > 0 and _IDENT_CHAR.match(src[i - 1]):
        return None
    j = i
    if src[j] in "bc":
        j += 1
    if j >= len(src) or src[j] != "r":
        return None
    j += 1
    hashes = 0
    while j < len(src) and src[j] == "#":
        hashes += 1
        j += 1
    if j < len(src) and src[j] == '"':
        return hashes, j + 1
    return None


def _brace_end(text, open_index):
    """Index just past the matching close brace for text[open_index] == '{'."""
    depth = 0
    for j in range(open_index, len(text)):
        if text[j] == "{":
            depth += 1
        elif text[j] == "}":
            depth -= 1
            if depth == 0:
                return j + 1
    return len(text)


_CFG_ATTR = re.compile(r"#\[cfg\((.*?)\)\]", re.S)
_NEXT_ITEM = re.compile(
    r"\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_]\w*\s*([;{])"
)


def _cfg_implies_test(expr):
    expr = expr.strip()
    if expr == "test":
        return True
    if expr.startswith("all(") and expr.endswith(")"):
        inner = expr[4:-1]
        parts, depth, cur = [], 0, ""
        for ch in inner:
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            if ch == "," and depth == 0:
                parts.append(cur)
                cur = ""
            else:
                cur += ch
        parts.append(cur)
        return any(p.strip() == "test" for p in parts)
    return False


def _test_mod_ranges(stripped):
    ranges = []
    for m in _CFG_ATTR.finditer(stripped):
        if not _cfg_implies_test(m.group(1)):
            continue
        item = _NEXT_ITEM.match(stripped, m.end())
        if not item or item.group(1) != "{":
            continue
        ranges.append((m.start(), _brace_end(stripped, item.end() - 1)))
    return ranges


def remove_test_mods(stripped):
    """Blank out #[cfg(test)] mod name { ... } blocks (newlines preserved)."""
    out = list(stripped)
    for start, end in _test_mod_ranges(stripped):
        for j in range(start, end):
            if out[j] != "\n":
                out[j] = " "
    return "".join(out)


def blank_test_mods_raw(raw):
    """Blank #[cfg(test)] mod blocks in raw source (literals elsewhere kept).

    The SSE contract extraction needs string literals, so it cannot work on
    the stripped text; test ranges are located on the stripped twin (same
    length/newlines) and blanked in the raw text.
    """
    out = list(raw)
    for start, end in _test_mod_ranges(strip_rust(raw)):
        for j in range(start, end):
            if out[j] != "\n":
                out[j] = " "
    return "".join(out)


_STRIP_CACHE = {}


def strip_cached(path):
    if path not in _STRIP_CACHE:
        _STRIP_CACHE[path] = strip_rust(path.read_text(encoding="utf-8"))
    return _STRIP_CACHE[path]


def preprocess(src):
    return remove_test_mods(strip_rust(src))


# --------------------------------------------------------------------------
# Modules, edges, pub, statics
# --------------------------------------------------------------------------

def module_names():
    main = (SRC / "main.rs").read_text(encoding="utf-8")
    names = re.findall(r"^(?:pub\s+)?mod\s+([A-Za-z_]\w*);", main, re.M)
    declared = set(names) | {"main"}
    on_disk = {p.stem for p in SRC.glob("*.rs")}
    undeclared = sorted(on_disk - declared)
    if undeclared:
        raise CheckerError(
            "src/*.rs not declared in main.rs (dead files): " + ", ".join(undeclared)
        )
    missing = sorted(declared - on_disk)
    if missing:
        raise CheckerError("modules declared in main.rs but missing: " + ", ".join(missing))
    return names


_GROUPED_USE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?use\s+crate::\{")
_PLAIN_CRATE = re.compile(r"crate::([A-Za-z_]\w*)")
_RULE_SUPER = re.compile(r"\bsuper::([A-Za-z_]\w*)")
_RULE_ROOT_GLOB = re.compile(r"\b(?:crate|super)\s*::\s*\*")
_RULE_GROUPED_SUPER = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?use\s+super::\{")

# These modules have an explicit service boundary. Their `super::` and root
# wildcard imports must be resolved like `crate::` references, not ignored.
GUARDED_MODULES = {
    "model_catalog",
    "repo_ops",
    "workbench_host",
    "workbench_state_rules",
    "config_rules",
    "server",
    "connections",
    "control",
    "gitflow",
    "workbench",
}


def module_edges(name, text, modules):
    targets = set()
    for m in _PLAIN_CRATE.finditer(text):
        if m.group(1) in modules:
            targets.add(m.group(1))
    guarded_module = name in GUARDED_MODULES
    if guarded_module:
        if _RULE_ROOT_GLOB.search(text):
            targets.add("wildcard_root_import")
        for m in _RULE_SUPER.finditer(text):
            if m.group(1) in modules:
                targets.add(m.group(1))
    grouped = list(_GROUPED_USE.finditer(text))
    if guarded_module:
        grouped += list(_RULE_GROUPED_SUPER.finditer(text))
    for m in grouped:
        open_index = m.end() - 1
        end = _brace_end(text, open_index)
        body = text[open_index + 1 : end - 1]
        depth, cur, entries = 0, "", []
        for ch in body:
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
            if ch == "," and depth == 0:
                entries.append(cur)
                cur = ""
            else:
                cur += ch
        entries.append(cur)
        for entry in entries:
            if guarded_module and entry.strip().startswith("*"):
                targets.add("wildcard_root_import")
            head = re.match(r"\s*([A-Za-z_]\w*)", entry)
            if head and head.group(1) in modules:
                targets.add(head.group(1))
    targets.discard(name)
    return targets


_PUB_ITEM = re.compile(
    r"^[ \t]*pub[ \t]+(?:(?:async|unsafe|const)[ \t]+)*"
    r"(?:fn|struct|enum|trait|const|static|type|mod|use)\b",
    re.M,
)
_PUB_FIELD = re.compile(r"^[ \t]*pub[ \t]+[a-z_][A-Za-z0-9_]*[ \t]*:", re.M)
_STATIC = re.compile(
    r"^[ \t]*(?:pub[ \t]+)?static[ \t]+(mut[ \t]+)?([A-Za-z_]\w*)[ \t]*:[ \t]*([^\n=;]+?)[ \t]*=",
    re.M,
)


def extract_rust(modules):
    module_set = set(modules)
    edges = set()
    pub_by_file = {}
    statics = []
    pub_crate = pub_super = thread_local = static_mut = 0
    for fname in sorted(p.stem for p in SRC.glob("*.rs")):
        stripped = strip_cached(SRC / f"{fname}.rs")
        if "include!" in stripped:
            raise CheckerError(
                f"src/{fname}.rs uses include!; extraction cannot see through it, "
                "manual assessment required"
            )
        text = remove_test_mods(stripped)
        if fname != "main":
            for target in module_edges(fname, text, module_set):
                edges.add((fname, target))
        pub_by_file[f"{fname}.rs"] = {
            "item": len(_PUB_ITEM.findall(text)),
            "field": len(_PUB_FIELD.findall(text)),
        }
        pub_crate += text.count("pub(crate)")
        pub_super += text.count("pub(super)")
        thread_local += text.count("thread_local!")
        static_mut += len(re.findall(r"\bstatic\s+mut\b", text))
        for m in _STATIC.finditer(text):
            statics.append(
                {
                    "file": f"{fname}.rs",
                    "name": m.group(2),
                    "type": re.sub(r"\s+", " ", m.group(3)).strip(),
                    "mut": bool(m.group(1)),
                }
            )
    bidirectional = sorted(
        [a, b] for a, b in edges if a < b and (b, a) in edges
    )
    return {
        "modules": sorted(modules),
        "edges": sorted([list(e) for e in edges]),
        "bidirectional": bidirectional,
        "pub": {
            "item_count": sum(v["item"] for v in pub_by_file.values()),
            "field_count": sum(v["field"] for v in pub_by_file.values()),
            "crate_count": pub_crate,
            "super_count": pub_super,
            "by_file": pub_by_file,
        },
        "statics": {
            "count": len(statics),
            "thread_local_count": thread_local,
            "static_mut_count": static_mut,
            "entries": sorted(statics, key=lambda e: (e["file"], e["name"])),
        },
    }


# --------------------------------------------------------------------------
# Routes (Rust dispatch in server.rs / workbench.rs)
# --------------------------------------------------------------------------

def _fn_region(raw, stripped, signature):
    """(start_line, end_line) 0-based inclusive region of a fn, by brace balance."""
    m = re.search(signature, stripped)
    if not m:
        raise CheckerError(f"function not found: {signature}")
    open_index = stripped.index("{", m.end())
    end = _brace_end(stripped, open_index)
    return stripped.count("\n", 0, m.start()), stripped.count("\n", 0, end)


def _action_arms(lines, indent):
    actions = set()
    arm = re.compile(r"^ {%d}((?:\"[a-z0-9-]+\"\s*(?:\|\s*)?)+)\s*=>" % indent)
    for line in lines:
        m = arm.match(line)
        if m:
            actions.update(re.findall(r'"([a-z0-9-]+)"', m.group(1)))
    return sorted(actions)


_PARTS_EQ = re.compile(r'parts == \[((?:"[^"]+"\s*,?\s*)+)\]')
_PARTS_LEN = re.compile(
    r'parts\.len\(\) == (\d+)\s*&&\s*parts\[\.\.2\] == \["api", "(\w+)"\]'
    r'(?:\s*&&\s*parts\[3\] == "([^"]+)")?'
)
_MATCHES = re.compile(r'matches!\(parts\[3\],\s*((?:"[^"]+"\s*\|?\s*)+)\)')
_LEN_BEFORE = re.compile(
    r'parts\.len\(\) == (\d+)\s*&&\s*parts\[\.\.2\] == \["api", "(\w+)"\]'
)


def _routes_in_region(lines, first_line, method, workbench_actions, session_actions):
    routes = {}
    text = "\n".join(lines)

    def line_of(pos):
        return first_line + text.count("\n", 0, pos) + 1  # 1-based

    def add(path, pos, actions=None):
        key = (method, path)
        if key not in routes:
            entry = {"method": method, "path": path, "handler": f"src/server.rs:{line_of(pos)}"}
            if actions is not None:
                entry["actions"] = actions
            routes[key] = entry

    for m in _PARTS_EQ.finditer(text):
        segments = re.findall(r'"([^"]+)"', m.group(1))
        add("/" + "/".join(segments), m.start())
    for m in _PARTS_LEN.finditer(text):
        if re.match(r"\s*&&\s*matches!\(", text[m.end() :]):
            continue  # matches! form, handled below
        length, seg2, tail = int(m.group(1)), m.group(2), m.group(3)
        if seg2 == "workbench" and length == 3:
            add("/api/workbench/{}", m.start(), workbench_actions[method])
        elif seg2 == "sessions" and length == 3:
            add("/api/sessions/{}", m.start())
        elif seg2 == "sessions" and length == 4 and tail is None:
            add("/api/sessions/{}/{}", m.start(), session_actions)
        elif seg2 == "sessions" and length == 5:
            add("/api/sessions/{}/jobs/stop", m.start())
        elif seg2 == "sessions" and length == 6:
            add("/api/sessions/{}/jobs/{}/stop", m.start())
        elif tail is not None:
            add(f"/api/{seg2}/{{}}/{tail}", m.start())
        else:
            raise CheckerError(f"unhandled dispatch shape at server.rs:{line_of(m.start())}")
    for m in _MATCHES.finditer(text):
        before = list(_LEN_BEFORE.finditer(text[: m.start()]))
        if not before:
            raise CheckerError(f"matches! dispatch without len guard at server.rs:{line_of(m.start())}")
        length, seg2 = int(before[-1].group(1)), before[-1].group(2)
        for name in re.findall(r'"([^"]+)"', m.group(1)):
            if length == 5:
                add(f"/api/{seg2}/{{}}/{name}/{{}}", m.start())
            elif length == 4:
                add(f"/api/{seg2}/{{}}/{name}", m.start())
            else:
                raise CheckerError(f"unhandled matches! len {length} at server.rs:{line_of(m.start())}")
    return routes


def extract_routes():
    server_raw = (SRC / "server.rs").read_text(encoding="utf-8")
    server_stripped = strip_cached(SRC / "server.rs")
    server_lines = server_raw.split("\n")
    wb_raw = (SRC / "workbench.rs").read_text(encoding="utf-8")
    wb_stripped = strip_cached(SRC / "workbench.rs")
    wb_lines = wb_raw.split("\n")

    get_lo, get_hi = _fn_region(server_raw, server_stripped, r"fn get\(&self, path: &str")
    post_lo, post_hi = _fn_region(server_raw, server_stripped, r"fn post\(&self, parts:")
    handle_lo, handle_hi = _fn_region(server_raw, server_stripped, r"fn handle_get\(")
    wb_get_lo, wb_get_hi = _fn_region(wb_raw, wb_stripped, r"pub fn get\(&self, action: &str")
    wb_post_lo, wb_post_hi = _fn_region(wb_raw, wb_stripped, r"fn post_inner\(&self, action: &str")

    workbench_actions = {
        "GET": _action_arms(wb_lines[wb_get_lo : wb_get_hi + 1], 12),
        "POST": _action_arms(wb_lines[wb_post_lo : wb_post_hi + 1], 12),
    }
    session_actions = _action_arms(server_lines[post_lo : post_hi + 1], 16)

    routes = {}
    routes.update(
        _routes_in_region(
            server_lines[get_lo : get_hi + 1], get_lo, "GET", workbench_actions, session_actions
        )
    )
    routes.update(
        _routes_in_region(
            server_lines[post_lo : post_hi + 1], post_lo, "POST", workbench_actions, session_actions
        )
    )
    routes.update(
        _routes_in_region(
            server_lines[handle_lo : handle_hi + 1], handle_lo, "GET", workbench_actions, session_actions
        )
    )
    # Hard-coded special case: model-icons SVG by prefix/suffix in handle_get.
    handle_text = "\n".join(server_lines[handle_lo : handle_hi + 1])
    m = re.search(r'starts_with\("/api/model-icons/"\) && [^\n]*ends_with\("\.svg"\)', handle_text)
    if m:
        line = handle_lo + handle_text.count("\n", 0, m.start()) + 1
        routes[("GET", "/api/model-icons/{}.svg")] = {
            "method": "GET",
            "path": "/api/model-icons/{}.svg",
            "handler": f"src/server.rs:{line}",
        }
    ordered = [routes[k] for k in sorted(routes)]
    return {
        "routes": ordered,
        "workbench_actions": workbench_actions,
        "session_actions": session_actions,
    }


# --------------------------------------------------------------------------
# JS references (src/web/*.js)
# --------------------------------------------------------------------------

def _js_literals(src):
    """String/template literal contents, skipping comments and regex literals."""
    literals = []
    i, n = 0, len(src)
    prev = ""  # last significant char/token class in normal code
    while i < n:
        ch = src[i]
        two = src[i : i + 2]
        if two == "//":
            j = src.find("\n", i)
            i = n if j == -1 else j
        elif two == "/*":
            j = src.find("*/", i + 2)
            i = n if j == -1 else j + 2
        elif ch in "\"'":
            j = i + 1
            while j < n:
                if src[j] == "\\":
                    j += 2
                elif src[j] == ch or src[j] == "\n":
                    break
                else:
                    j += 1
            literals.append(src[i + 1 : j])
            i = j + 1
            prev = "str"
        elif ch == "`":
            content, i = _js_template(src, i)
            literals.append(content)
            prev = "str"
        elif ch == "/" and prev in ("", "(", ",", "=", ":", "[", "!", "&", "|", "?", "{", "}", ";", "+", "-", "*", "%", "<", ">", "^", "~", "return"):
            j, in_class = i + 1, False
            while j < n:
                c = src[j]
                if c == "\\":
                    j += 2
                    continue
                if c == "[":
                    in_class = True
                elif c == "]":
                    in_class = False
                elif c == "/" and not in_class:
                    break
                elif c == "\n":
                    break
                j += 1
            i = j + 1
            while i < n and src[i].isalpha():  # regex flags
                i += 1
            prev = "regex"
        else:
            if not ch.isspace():
                if ch.isalnum() or ch in "_$":
                    j = i
                    while j < n and (src[j].isalnum() or src[j] in "_$"):
                        j += 1
                    word = src[i:j]
                    prev = "return" if word == "return" else "ident"
                    i = j
                    continue
                prev = ch
            i += 1
    return literals


def _js_template(src, i):
    """Template literal at src[i] == '`'; returns (content, index past close).

    ${...} expressions are kept verbatim in the content so normalization can
    replace them with {}.
    """
    n = len(src)
    j = i + 1
    parts = []
    while j < n:
        if src[j] == "\\":
            parts.append(src[j : j + 2])
            j += 2
        elif src[j] == "`":
            return "".join(parts), j + 1
        elif src[j : j + 2] == "${":
            k = _js_expr_end(src, j + 2)
            parts.append(src[j:k])
            j = k
        else:
            parts.append(src[j])
            j += 1
    return "".join(parts), j


def _js_expr_end(src, i):
    """Index just past the } closing a template ${...} starting content at i."""
    n, depth, j = len(src), 1, i
    while j < n and depth:
        ch = src[j]
        if ch in "\"'":
            j += 1
            while j < n and src[j] != ch:
                j += 2 if src[j] == "\\" else 1
            j += 1
        elif ch == "`":
            _content, j = _js_template(src, j)
        elif src[j : j + 2] == "//":
            k = src.find("\n", j)
            j = n if k == -1 else k
        elif src[j : j + 2] == "/*":
            k = src.find("*/", j + 2)
            j = n if k == -1 else k + 2
        elif ch == "{":
            depth += 1
            j += 1
        elif ch == "}":
            depth -= 1
            j += 1
        else:
            j += 1
    return j


def _normalize_js_route(raw):
    # ${...} first: an expression may itself contain '?' (ternary).
    out, i = [], 0
    while i < len(raw):
        if raw[i : i + 2] == "${":
            out.append("{}")
            i = _js_expr_end(raw, i + 2)
        else:
            out.append(raw[i])
            i += 1
    path = "".join(out).split("?", 1)[0]
    # Partial-segment rule (step 3, crui-confirmed): a segment with a literal
    # prefix before an embedded ${...} is truncated at the {} — the embedded
    # expression is a query/suffix splice, not part of the route name
    # (app.js exportSession: `/api/sessions/${id}/export${format ? ...}`
    # -> /api/sessions/{}/export). A segment *starting* with {} keeps its
    # suffix and must match a Rust pattern verbatim ({}.svg for model-icons).
    segments = []
    for seg in path.split("/"):
        at = seg.find("{}")
        if at > 0:
            seg = seg[:at]
        segments.append(seg)
    path = "/".join(segments)
    if len(path) > 1 and path.endswith("/"):
        path = path[:-1]
    return path


_DYNAMIC = {
    "panels.js": {"get": "GET", "post": "POST"},
    "workbench.js": {"request": "GET", "post": "POST"},
}


def extract_js():
    hits = []
    for path in sorted(WEB.glob("*.js")):
        src = path.read_text(encoding="utf-8")
        for literal in _js_literals(src):
            at = literal.find("/api/")
            if at == -1:
                continue
            # A route may be embedded in a larger literal (CSS url("...")
            # in app.js modelLogo, <script src="..."> in auth.js): take the
            # /api/... substring up to the first delimiter that cannot be
            # part of a path, skipping over ${...} expressions (which may
            # contain parentheses, e.g. encodeURIComponent(slug)).
            route, i = literal[at:], 0
            while i < len(route):
                if route[i : i + 2] == "${":
                    i = _js_expr_end(route, i + 2)
                elif route[i] in " \t\"'<>`)":
                    break
                else:
                    i += 1
            hits.append(route[:i])
    dynamic = {"GET": set(), "POST": set()}
    for fname, mapping in _DYNAMIC.items():
        src = (WEB / fname).read_text(encoding="utf-8")
        for fn, method in mapping.items():
            for name in re.findall(r"\b%s\(\"([a-z0-9-]+)\"" % fn, src):
                dynamic[method].add(name)
    app = (WEB / "app.js").read_text(encoding="utf-8")
    at_names = sorted(set(re.findall(r'\bat\("([a-z0-9-]+)"\)', app)))
    return {
        "literal_hits": len(hits),
        "distinct_raw": len(set(hits)),
        "distinct_normalized": len({_normalize_js_route(h) for h in hits}),
        "normalized": sorted({_normalize_js_route(h) for h in hits}),
        "workbench_dynamic": {k: sorted(v) for k, v in dynamic.items()},
        "session_at_names": at_names,
    }


# --------------------------------------------------------------------------
# SSE contract (P3 wire-types, route C minimal: SSE only, no REST fields)
# --------------------------------------------------------------------------
#
# Rust side, anchored on the emit channel so provider-wire "type" values
# (input_text, function_call, ...) never enter the set:
# - typed event constructions `obj(json!({"type": "...", ...}))` in
#   control.rs / server.rs: the type value plus the object's top-level keys;
# - `.insert("type", json!("..."))` and `.insert("field", ...)` on
#   event-shaped receivers (event/entry/last/
#   idle/stopped/hello/ordered) in the same two files;
# - agent.rs `observe("retry"|"transport_fallback", json!({...}))` payloads,
#   which control.rs extends verbatim into the emitted event;
# - the envelope fields Inner::emit stamps (seq/boot/session/turn), which
#   appear in no construction literal.
# JS side (src/web/app.js, the only file reading ev.*):
# - `switch (ev.type)` case names, `ev.type === "..."`, string lists tested
#   with `.includes(ev.type)`, and the CALL_THROUGH / FOLDS_LIVE sets;
# - `ev.<field>` reads.
# Comparison mirrors the route snapshot: the Rust sets must match the
# snapshot exactly (growth is a manual snapshot edit, --update only locks
# in shrinkage), and every JS type/field must exist on the Rust side or
# carry a js_exemptions entry with a reason.

_SSE_ENVELOPE_FIELDS = {"seq", "boot", "session", "turn"}
_SSE_INSERT_RECEIVERS = ("event", "entry", "last", "idle", "stopped", "hello", "ordered")


def _json_object_end(src, open_index):
    """Index just past the } matching src[open_index], string-aware."""
    depth, j, n = 0, open_index, len(src)
    while j < n:
        ch = src[j]
        if ch == '"':
            j += 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            j += 1
            continue
        if ch in "{[(":
            depth += 1
        elif ch in "}])":
            depth -= 1
            if depth == 0:
                return j + 1
        j += 1
    return n


def _json_top_keys(body):
    """Top-level "key": names of a json! object literal body (braces incl.)."""
    keys, depth, i, n = [], 0, 0, len(body)
    while i < n:
        ch = body[i]
        if ch == '"':
            j = i + 1
            while j < n and body[j] != '"':
                j += 2 if body[j] == "\\" else 1
            k = j + 1
            while k < n and body[k] in " \t\n":
                k += 1
            if depth == 1 and k < n and body[k] == ":":
                keys.append(body[i + 1 : j])
            i = j + 1
            continue
        if ch in "{[(":
            depth += 1
        elif ch in "}])":
            depth -= 1
        i += 1
    return keys


def _sse_inserted_types(raw):
    """Literal event types assigned to event-shaped maps, not provider maps."""
    pattern = re.compile(
        r'\b(?:%s)\.insert\(\s*"type"\.into\(\),\s*json!\(\s*"([a-z_][a-z0-9_]*)"\s*\)' % "|".join(_SSE_INSERT_RECEIVERS)
    )
    return set(pattern.findall(blank_test_mods_raw(raw)))


def _sse_optional_copy_fields(raw):
    """Fields explicitly copied onto event-shaped maps, including history rows."""
    pattern = re.compile(
        r'\bcopy_optional_fields\(\s*\w+\s*,\s*&mut\s+(?:%s)\s*,\s*&\s*\[([^]]*)\]\s*,?\s*\)' % "|".join(_SSE_INSERT_RECEIVERS),
        re.DOTALL,
    )
    return {field for m in pattern.finditer(blank_test_mods_raw(raw))
            for field in re.findall(r'"([a-z_][a-z0-9_]*)"', m.group(1))}


def extract_sse():
    rust_types, rust_fields = set(), set(_SSE_ENVELOPE_FIELDS)
    for fname in ("control.rs", "server.rs"):
        raw = blank_test_mods_raw((SRC / fname).read_text(encoding="utf-8"))
        for m in re.finditer(r"obj\(\s*json!\(\{", raw):
            open_index = m.end() - 1
            body = raw[open_index : _json_object_end(raw, open_index)]
            keys = _json_top_keys(body)
            type_match = re.search(r'"type"\s*:\s*"([^"]+)"', body)
            if type_match and "type" in keys:
                rust_types.add(type_match.group(1))
                rust_fields.update(keys)
        insert = re.compile(
            r"\b(?:%s)\.insert\(\"([a-z_][a-z0-9_]*)\"" % "|".join(_SSE_INSERT_RECEIVERS)
        )
        rust_fields.update(insert.findall(raw))
        # Some events are built by extending an existing payload rather than
        # an obj(json!(...)) literal. Only inspect event-shaped receivers and
        # literal type values, not arbitrary internal maps.
        rust_types.update(_sse_inserted_types(raw))
        rust_fields.update(_sse_optional_copy_fields(raw))
    agent = blank_test_mods_raw((SRC / "agent.rs").read_text(encoding="utf-8"))
    for m in re.finditer(
        r'observe\(\s*"(?:retry|transport_fallback)"\s*,\s*&?json!\(\{', agent
    ):
        open_index = m.end() - 1
        body = agent[open_index : _json_object_end(agent, open_index)]
        rust_fields.update(_json_top_keys(body))

    app = (WEB / "app.js").read_text(encoding="utf-8")
    js_types = set(re.findall(r'\bev\.type\s*===\s*"([^"]+)"', app))
    switch = re.search(r"switch \(ev\.type\) \{", app)
    if not switch:
        raise CheckerError("app.js switch (ev.type) not found; SSE extraction anchor moved")
    open_index = switch.end() - 1
    block = app[open_index : _json_object_end(app, open_index)]
    js_types.update(re.findall(r'\bcase "([^"]+)":', block))
    for lst in re.findall(r"\[([^\]]*)\]\.includes\(ev\.type\)", app):
        js_types.update(re.findall(r'"([^"]+)"', lst))
    for name in ("CALL_THROUGH", "FOLDS_LIVE"):
        m = re.search(r"const %s = new Set\(\[([^\]]*)\]\)" % name, app)
        if m:
            js_types.update(re.findall(r'"([^"]+)"', m.group(1)))
    js_fields = set(re.findall(r"\bev\.([A-Za-z_]\w*)", app))
    return {
        "rust_types": sorted(rust_types),
        "rust_fields": sorted(rust_fields),
        "js_types": sorted(js_types),
        "js_fields": sorted(js_fields),
    }


def sse_uncovered(sse):
    """(unknown_types, unknown_fields): JS reads with no Rust counterpart."""
    return (
        sorted(set(sse["js_types"]) - set(sse["rust_types"])),
        sorted(set(sse["js_fields"]) - set(sse["rust_fields"])),
    )


def build_sse_snapshot(sse, old_snapshot):
    unknown_types, unknown_fields = sse_uncovered(sse)
    old_reasons = {}
    if old_snapshot:
        for entry in old_snapshot.get("js_exemptions", []):
            key = ("type", entry["type"]) if "type" in entry else ("field", entry.get("field"))
            old_reasons[key] = entry.get("reason", "TODO")
    exemptions = [
        {"type": name, "reason": old_reasons.get(("type", name), "TODO")}
        for name in unknown_types
    ] + [
        {"field": name, "reason": old_reasons.get(("field", name), "TODO")}
        for name in unknown_fields
    ]
    return {
        "schema_version": 1,
        "generated_by": "scripts/check_boundaries.py --update",
        "event_types": sse["rust_types"],
        "event_fields": sse["rust_fields"],
        "js_exemptions": exemptions,
    }


def compare_sse(sse, snapshot):
    fails = []
    for label, new, old in (
        ("event type", set(sse["rust_types"]), set(snapshot["event_types"])),
        ("event field", set(sse["rust_fields"]), set(snapshot["event_fields"])),
    ):
        for name in sorted(new - old):
            fails.append(
                f"FAIL sse: new {label} {name} not in snapshot. "
                "Update scripts/sse-contract.snapshot.json in this PR with justification."
            )
        for name in sorted(old - new):
            fails.append(
                f"FAIL sse: snapshot {label} {name} no longer emitted (stale); "
                "run --update to lock in the shrinkage"
            )
    unknown_types, unknown_fields = sse_uncovered(sse)
    exemptions = {}
    for entry in snapshot.get("js_exemptions", []):
        key = ("type", entry["type"]) if "type" in entry else ("field", entry.get("field"))
        exemptions[key] = entry.get("reason", "")
    needed = {("type", n) for n in unknown_types} | {("field", n) for n in unknown_fields}
    for kind, name in sorted(needed):
        if (kind, name) not in exemptions:
            fails.append(
                f"FAIL sse: JS reads event {kind} {name} but Rust never emits it "
                "and no js_exemptions entry covers it"
            )
        elif exemptions[(kind, name)].strip() in ("", "TODO"):
            fails.append(
                f"FAIL sse: exemption for event {kind} {name} reason is TODO; "
                "fill in why the page reads a field Rust does not emit"
            )
    for kind, name in sorted(set(exemptions) - needed):
        fails.append(
            f"FAIL sse: exemption for event {kind} {name} is stale "
            "(Rust emits it now or JS stopped reading it); run --update"
        )
    return fails


def sse_growth_reasons(sse, snapshot):
    reasons = []
    for name in sorted(set(sse["rust_types"]) - set(snapshot["event_types"])):
        reasons.append(f"new SSE event type {name}")
    for name in sorted(set(sse["rust_fields"]) - set(snapshot["event_fields"])):
        reasons.append(f"new SSE event field {name}")
    return reasons


# --------------------------------------------------------------------------
# Dump
# --------------------------------------------------------------------------

def extract_all():
    modules = module_names()
    rust = extract_rust(modules)
    routes = extract_routes()
    js = extract_js()
    sse = extract_sse()
    return rust, routes, js, sse


def dump(rust, routes, js, sse):
    edges = rust["edges"]
    out_degree = {}
    for a, _b in edges:
        out_degree[a] = out_degree.get(a, 0) + 1
    get_routes = [r for r in routes["routes"] if r["method"] == "GET"]
    post_routes = [r for r in routes["routes"] if r["method"] == "POST"]
    lines = [
        f"modules: {len(rust['modules'])}",
        f"edges: {len(edges)} (bidirectional {len(rust['bidirectional'])})",
        "bidirectional pairs: " + ", ".join(f"{a}<->{b}" for a, b in rust["bidirectional"]),
        "host out-degree: "
        + ", ".join(f"{h} {out_degree.get(h, 0)}" for h in ("server", "cli", "ui", "acp", "tui")),
        f"pub: item {rust['pub']['item_count']} + field {rust['pub']['field_count']}"
        f" (pub(crate) {rust['pub']['crate_count']}, pub(super) {rust['pub']['super_count']})",
        "pub item top: "
        + ", ".join(
            f"{f} {v['item']}"
            for f, v in sorted(
                rust["pub"]["by_file"].items(), key=lambda kv: -kv[1]["item"]
            )[:5]
        ),
        f"statics: {rust['statics']['count']} (thread_local! {rust['statics']['thread_local_count']},"
        f" static mut {rust['statics']['static_mut_count']})",
        "static entries: "
        + ", ".join(f"{e['file']}/{e['name']}" for e in rust["statics"]["entries"]),
        f"routes: GET {len(get_routes)} patterns, POST {len(post_routes)} patterns",
        "GET routes: " + ", ".join(r["path"] for r in get_routes),
        "POST routes: " + ", ".join(r["path"] for r in post_routes),
        f"workbench actions: GET {len(routes['workbench_actions']['GET'])},"
        f" POST {len(routes['workbench_actions']['POST'])}",
        f"session actions: {len(routes['session_actions'])} ({', '.join(routes['session_actions'])})",
        f"JS literal refs: {js['literal_hits']} hits, {js['distinct_raw']} distinct raw,"
        f" {js['distinct_normalized']} distinct normalized",
        f"JS workbench dynamic: GET {len(js['workbench_dynamic']['GET'])},"
        f" POST {len(js['workbench_dynamic']['POST'])}",
        f"JS at() names: {len(js['session_at_names'])} ({', '.join(js['session_at_names'])})",
        f"SSE contract: Rust {len(sse['rust_types'])} types / {len(sse['rust_fields'])} fields,"
        f" JS reads {len(sse['js_types'])} types / {len(sse['js_fields'])} fields",
        "SSE types: " + ", ".join(sse["rust_types"]),
        "SSE fields: " + ", ".join(sse["rust_fields"]),
    ]
    return "\n".join(lines)


# --------------------------------------------------------------------------
# Baselines: generation, comparison, ratchet update (step 2)
# --------------------------------------------------------------------------

BASELINE_PATH = ROOT / "scripts" / "boundaries-baseline.json"
SNAPSHOT_PATH = ROOT / "scripts" / "endpoints.snapshot.json"
SSE_SNAPSHOT_PATH = ROOT / "scripts" / "sse-contract.snapshot.json"


def _head_short():
    try:
        head = (ROOT / ".git" / "HEAD").read_text(encoding="utf-8").strip()
        if head.startswith("ref: "):
            ref = head[5:]
            ref_file = ROOT / ".git" / ref
            if ref_file.exists():
                return ref_file.read_text(encoding="utf-8").strip()[:7]
            packed = ROOT / ".git" / "packed-refs"
            if packed.exists():
                for line in packed.read_text(encoding="utf-8").splitlines():
                    if line.endswith(" " + ref):
                        return line.split()[0][:7]
            return "unknown"
        return head[:7]
    except OSError:
        return "unknown"


def build_baseline(rust):
    return {
        "schema_version": 1,
        "generated_by": "scripts/check_boundaries.py --update",
        "head_at_generation": _head_short(),
        "modules": {"count": len(rust["modules"]), "names": rust["modules"]},
        "edges": {
            "count": len(rust["edges"]),
            "pairs": rust["edges"],
            "bidirectional": rust["bidirectional"],
        },
        "pub": {
            "item_count": rust["pub"]["item_count"],
            "field_count": rust["pub"]["field_count"],
            "crate_count": rust["pub"]["crate_count"],
            "by_file": {k: rust["pub"]["by_file"][k] for k in sorted(rust["pub"]["by_file"])},
        },
        "statics": {
            "count": rust["statics"]["count"],
            "thread_local_count": rust["statics"]["thread_local_count"],
            "entries": [
                {"file": e["file"], "name": e["name"], "type": e["type"]}
                for e in rust["statics"]["entries"]
            ],
        },
    }


def _pattern_matches(pattern, path):
    """{} wildcards a whole segment. A JS segment that merely contains {}
    does NOT match a wildcard: literal-prefix partial segments are already
    truncated by _normalize_js_route, and a {}-prefixed segment ({}.svg)
    must match the Rust pattern verbatim."""
    pat, seg = pattern.split("/"), path.split("/")
    if len(pat) != len(seg):
        return False
    for p, s in zip(pat, seg):
        if p == "{}":
            if "{}" in s and s != "{}":
                return False
        elif p != s:
            return False
    return True


def route_coverage(routes, js):
    """Return (unmatched_js, uncovered) where uncovered is a sorted list of
    "METHOD path" strings (action endpoints spelled out) with no JS ref."""
    patterns = sorted({r["path"] for r in routes["routes"]})
    unmatched_js = [
        p for p in js["normalized"] if not any(_pattern_matches(pat, p) for pat in patterns)
    ]
    # Session subpaths reachable via at("name"): GET session routes + POST actions.
    session_get_sub = {
        r["path"].rsplit("/", 1)[1]
        for r in routes["routes"]
        if r["method"] == "GET" and re.fullmatch(r"/api/sessions/\{\}/[a-z0-9-]+", r["path"])
    }
    at_ok = session_get_sub | set(routes["session_actions"])
    bad_at = [n for n in js["session_at_names"] if n not in at_ok]
    bad_dynamic = {
        m: sorted(set(js["workbench_dynamic"][m]) - set(routes["workbench_actions"][m]))
        for m in ("GET", "POST")
    }

    uncovered = []
    for r in routes["routes"]:
        method, path = r["method"], r["path"]
        if "actions" in r:
            if path == "/api/workbench/{}":
                covered = set(js["workbench_dynamic"][method])
                for action in r["actions"]:
                    if action not in covered:
                        uncovered.append(f"{method} /api/workbench/{action}")
            else:  # POST /api/sessions/{}/{}
                literal_sub = {
                    p.rsplit("/", 1)[1]
                    for p in js["normalized"]
                    if re.fullmatch(r"/api/sessions/\{\}/[a-z0-9-]+", p)
                }
                covered = set(js["session_at_names"]) | literal_sub
                for action in r["actions"]:
                    if action not in covered:
                        uncovered.append(f"{method} /api/sessions/{{}}/{action}")
            continue
        if any(_pattern_matches(path, p) for p in js["normalized"]):
            continue
        m = re.fullmatch(r"/api/sessions/\{\}/([a-z0-9-]+)", path)
        if m and m.group(1) in js["session_at_names"]:
            continue
        uncovered.append(f"{method} {path}")
    return unmatched_js, bad_at, bad_dynamic, sorted(uncovered)


def build_snapshot(routes, js, old_snapshot):
    _unmatched, _bad_at, _bad_dyn, uncovered = route_coverage(routes, js)
    old_reasons = {}
    if old_snapshot:
        for entry in old_snapshot.get("js_exemptions", []):
            old_reasons[entry.get("route")] = entry.get("reason", "TODO")
    return {
        "schema_version": 1,
        "generated_by": "scripts/check_boundaries.py --update",
        "rust_routes": routes["routes"],
        "js_exemptions": [
            {"route": route, "reason": old_reasons.get(route, "TODO")}
            for route in uncovered
        ],
    }


def _load_json(path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        raise CheckerError(f"{path.relative_to(ROOT)} missing; run --update to generate it")
    except (OSError, json.JSONDecodeError) as exc:
        raise CheckerError(f"cannot read {path.relative_to(ROOT)}: {exc}")


def _counter(items):
    counts = {}
    for item in items:
        counts[item] = counts.get(item, 0) + 1
    return counts


def compare_layers(rust):
    """Hard boundaries for extracted services; baselines cannot waive these rules."""
    fails = []
    catalog_dependencies = {"connections", "present", "session"}
    config_rules_dependencies = {"repo_ops"}
    forbidden = {
        ("connections", "workbench"),
        ("daemon", "server"),
        ("present", "session"),
        ("control", "workbench"),
        ("gitflow", "workbench"),
        ("workbench", "server"),
    }
    repo_ops_forbidden = {"server", "workbench", "control", "gitflow", "connections"}
    host_forbidden = {"server", "workbench"}
    for source, target in rust["edges"]:
        if source == "server" and target == "ui":
            fails.append("FAIL layers: server must use model_catalog, not terminal ui")
        if source == "model_catalog" and target not in catalog_dependencies:
            fails.append(
                f"FAIL layers: model_catalog -> {target} crosses its service boundary; "
                "only connections, present and session are allowed"
            )
        if (source, target) in forbidden:
            fails.append(f"FAIL layers: {source} -> {target} reverses the extracted boundary")
        if source == "repo_ops" and target in repo_ops_forbidden:
            fails.append(
                f"FAIL layers: repo_ops -> {target} crosses its service boundary; "
                "repo_ops must stay independent of server/workbench/control/gitflow"
            )
        if source == "workbench_state_rules":
            fails.append(
                f"FAIL layers: workbench_state_rules -> {target} crosses its rule boundary; "
                "state rules must not depend on project modules"
            )
        if source == "config_rules" and target not in config_rules_dependencies:
            fails.append(
                f"FAIL layers: config_rules -> {target} crosses its rule boundary; "
                "only repo_ops is allowed"
            )
        if source in GUARDED_MODULES and target == "wildcard_root_import":
            fails.append(
                f"FAIL layers: {source} uses a root wildcard import; "
                "guarded modules must name their dependencies explicitly"
            )
        if source == "workbench_host" and target in host_forbidden:
            fails.append(
                f"FAIL layers: workbench_host -> {target} crosses its service boundary; "
                "the host port must not depend on server or workbench"
            )
    return fails


def compare(rust, routes, js, baseline, snapshot):
    """Return list of failure lines; empty means green."""
    fails = compare_layers(rust)
    if rust["statics"]["static_mut_count"]:
        fails.append(
            f"FAIL static mut: {rust['statics']['static_mut_count']} occurrence(s); "
            "static mut is a hard ban, no baseline exemption"
        )

    old_modules, new_modules = set(baseline["modules"]["names"]), set(rust["modules"])
    for name in sorted(new_modules - old_modules):
        fails.append(f"FAIL modules: new module {name} not in baseline")
    for name in sorted(old_modules - new_modules):
        fails.append(f"FAIL modules: baseline module {name} no longer exists (stale)")

    old_edges = {tuple(e) for e in baseline["edges"]["pairs"]}
    new_edges = {tuple(e) for e in rust["edges"]}
    for a, b in sorted(new_edges - old_edges):
        fails.append(
            f"FAIL edges: new edge {a} -> {b} not in baseline (src/{a}.rs). "
            "Remove the dependency or update the baseline in this PR with justification."
        )
    for a, b in sorted(old_edges - new_edges):
        fails.append(
            f"FAIL edges: baseline edge {a} -> {b} no longer exists. "
            "Run scripts/check_boundaries.py --update to lock in the improvement."
        )

    old_pub, new_pub = baseline["pub"], rust["pub"]
    for key in ("item_count", "field_count"):
        if new_pub[key] != old_pub[key]:
            fails.append(
                f"FAIL pub: {key} is {new_pub[key]}, baseline {old_pub[key]}"
            )
    for fname in sorted(set(old_pub["by_file"]) | set(new_pub["by_file"])):
        old = old_pub["by_file"].get(fname, {"item": 0, "field": 0})
        new = new_pub["by_file"].get(fname, {"item": 0, "field": 0})
        if old != new:
            fails.append(
                f"FAIL pub: {fname} item {old['item']}->{new['item']} "
                f"field {old['field']}->{new['field']} (baseline->actual)"
            )

    def static_keys(entries):
        return _counter((e["file"], e["name"], e["type"]) for e in entries)

    old_statics = static_keys(baseline["statics"]["entries"])
    new_statics = static_keys(
        [
            {"file": e["file"], "name": e["name"], "type": e["type"]}
            for e in rust["statics"]["entries"]
        ]
    )
    for key in sorted(set(old_statics) | set(new_statics)):
        delta = new_statics.get(key, 0) - old_statics.get(key, 0)
        if delta > 0:
            fails.append(
                f"FAIL statics: new static {key[0]}/{key[1]}: {key[2]} not in baseline"
                + (f" (x{delta} extra)" if delta > 1 else "")
            )
        elif delta < 0:
            fails.append(
                f"FAIL statics: baseline static {key[0]}/{key[1]}: {key[2]} "
                "no longer exists (stale); run --update to lock in the improvement"
            )
    if rust["statics"]["thread_local_count"] != baseline["statics"]["thread_local_count"]:
        fails.append(
            f"FAIL statics: thread_local! count is {rust['statics']['thread_local_count']}, "
            f"baseline {baseline['statics']['thread_local_count']}"
        )

    def route_keys(route_list):
        return {
            (r["method"], r["path"]): tuple(r.get("actions", [])) for r in route_list
        }

    old_routes = route_keys(snapshot["rust_routes"])
    new_routes = route_keys(routes["routes"])
    for key in sorted(set(new_routes) - set(old_routes)):
        fails.append(f"FAIL routes: new route {key[0]} {key[1]} not in snapshot")
    for key in sorted(set(old_routes) - set(new_routes)):
        fails.append(f"FAIL routes: snapshot route {key[0]} {key[1]} no longer exists (stale)")
    for key in sorted(set(old_routes) & set(new_routes)):
        for action in sorted(set(new_routes[key]) - set(old_routes[key])):
            fails.append(f"FAIL routes: new action {action} on {key[0]} {key[1]} not in snapshot")
        for action in sorted(set(old_routes[key]) - set(new_routes[key])):
            fails.append(
                f"FAIL routes: snapshot action {action} on {key[0]} {key[1]} "
                "no longer exists (stale)"
            )

    unmatched_js, bad_at, bad_dynamic, uncovered = route_coverage(routes, js)
    for path in unmatched_js:
        fails.append(f"FAIL routes: JS references {path} but no Rust route pattern matches it")
    for name in bad_at:
        fails.append(f'FAIL routes: JS at("{name}") is not a session subpath/action')
    for method in ("GET", "POST"):
        for name in bad_dynamic[method]:
            fails.append(
                f'FAIL routes: JS workbench {method} "{name}" is not a Rust workbench action'
            )
    exemptions = {e["route"]: e.get("reason", "") for e in snapshot.get("js_exemptions", [])}
    for route in uncovered:
        if route not in exemptions:
            fails.append(
                f"FAIL routes: {route} has no JS reference and no js_exemptions entry"
            )
        elif exemptions[route].strip() in ("", "TODO"):
            fails.append(
                f"FAIL routes: {route} exemption reason is TODO; "
                "fill in why the Web page does not call it"
            )
    for route in sorted(set(exemptions) - set(uncovered)):
        fails.append(
            f"FAIL routes: exemption for {route} is stale "
            "(route is JS-referenced or gone); run --update"
        )
    return fails


def growth_reasons(rust, routes, baseline, snapshot):
    """Reasons --update must refuse: any set addition or count increase."""
    reasons = []
    for name in sorted(set(rust["modules"]) - set(baseline["modules"]["names"])):
        reasons.append(f"new module {name}")
    old_edges = {tuple(e) for e in baseline["edges"]["pairs"]}
    for a, b in sorted({tuple(e) for e in rust["edges"]} - old_edges):
        reasons.append(f"new edge {a} -> {b}")
    old_pub, new_pub = baseline["pub"], rust["pub"]
    for key in ("item_count", "field_count"):
        if new_pub[key] > old_pub[key]:
            reasons.append(f"pub {key} {old_pub[key]} -> {new_pub[key]}")
    for fname in sorted(new_pub["by_file"]):
        old = old_pub["by_file"].get(fname, {"item": 0, "field": 0})
        new = new_pub["by_file"][fname]
        for key in ("item", "field"):
            if new[key] > old[key]:
                reasons.append(f"pub {fname} {key} {old[key]} -> {new[key]}")
    old_statics = _counter(
        (e["file"], e["name"], e["type"]) for e in baseline["statics"]["entries"]
    )
    new_statics = _counter(
        (e["file"], e["name"], e["type"]) for e in rust["statics"]["entries"]
    )
    for key in sorted(new_statics):
        if new_statics[key] > old_statics.get(key, 0):
            reasons.append(f"new static {key[0]}/{key[1]}: {key[2]}")
    if rust["statics"]["thread_local_count"] > baseline["statics"]["thread_local_count"]:
        reasons.append(
            f"thread_local! {baseline['statics']['thread_local_count']} -> "
            f"{rust['statics']['thread_local_count']}"
        )
    old_routes = {
        (r["method"], r["path"]): set(r.get("actions", []))
        for r in snapshot["rust_routes"]
    }
    for r in routes["routes"]:
        key = (r["method"], r["path"])
        if key not in old_routes:
            reasons.append(f"new route {key[0]} {key[1]}")
        else:
            for action in sorted(set(r.get("actions", [])) - old_routes[key]):
                reasons.append(f"new action {action} on {key[0]} {key[1]}")
    return reasons


def _write_json(path, data):
    text = json.dumps(data, indent=2, ensure_ascii=False) + "\n"
    if path.exists() and path.read_text(encoding="utf-8") == text:
        return False
    path.write_text(text, encoding="utf-8")
    return True


def run_update(rust, routes, js, sse):
    if rust["statics"]["static_mut_count"]:
        print(
            "FAIL static mut: hard ban, refusing to write it into the baseline",
            file=sys.stderr,
        )
        return 1
    old_baseline = _load_json(BASELINE_PATH) if BASELINE_PATH.exists() else None
    old_snapshot = _load_json(SNAPSHOT_PATH) if SNAPSHOT_PATH.exists() else None
    old_sse_snapshot = (
        _load_json(SSE_SNAPSHOT_PATH) if SSE_SNAPSHOT_PATH.exists() else None
    )
    if old_baseline is not None and old_snapshot is not None:
        reasons = growth_reasons(rust, routes, old_baseline, old_snapshot)
        if old_sse_snapshot is not None:
            reasons += sse_growth_reasons(sse, old_sse_snapshot)
        if reasons:
            print("Refusing baseline growth:", file=sys.stderr)
            for reason in reasons:
                print(f"  {reason}", file=sys.stderr)
            print(
                "Debt growth must be a manual baseline edit in the PR "
                "with justification; --update only locks in shrinkage.",
                file=sys.stderr,
            )
            return 1
    baseline = build_baseline(rust)
    snapshot = build_snapshot(routes, js, old_snapshot)
    sse_snapshot = build_sse_snapshot(sse, old_sse_snapshot)
    changed = [
        str(p.relative_to(ROOT))
        for p, data in (
            (BASELINE_PATH, baseline),
            (SNAPSHOT_PATH, snapshot),
            (SSE_SNAPSHOT_PATH, sse_snapshot),
        )
        if _write_json(p, data)
    ]
    print("updated: " + (", ".join(changed) if changed else "baselines already up to date"))
    fails = compare(rust, routes, js, baseline, snapshot) + compare_sse(sse, sse_snapshot)
    for line in fails:
        print(line, file=sys.stderr)
    return 1 if fails else 0


def run_check(rust, routes, js, sse):
    baseline = _load_json(BASELINE_PATH)
    snapshot = _load_json(SNAPSHOT_PATH)
    sse_snapshot = _load_json(SSE_SNAPSHOT_PATH)
    fails = compare(rust, routes, js, baseline, snapshot) + compare_sse(sse, sse_snapshot)
    if fails:
        for line in fails:
            print(line, file=sys.stderr)
        print(
            f"boundaries FAIL: {len(fails)} problem(s); see task spec section 4",
            file=sys.stderr,
        )
        return 1
    get_n = sum(1 for r in routes["routes"] if r["method"] == "GET")
    post_n = sum(1 for r in routes["routes"] if r["method"] == "POST")
    print(
        f"boundaries OK: {len(rust['edges'])} edges ({len(rust['bidirectional'])} bidirectional), "
        f"pub {rust['pub']['item_count']}+{rust['pub']['field_count']}, "
        f"statics {rust['statics']['count']}, routes GET {get_n}/POST {post_n} patterns, "
        f"JS refs {js['literal_hits']}, "
        f"SSE {len(sse['rust_types'])} types/{len(sse['rust_fields'])} fields"
    )
    return 0


def main(argv):
    known = {"--dump", "--json", "--update"}
    unknown = [a for a in argv if a not in known]
    if unknown or len(argv) > 1:
        print(f"usage: check_boundaries.py [--dump|--json|--update]", file=sys.stderr)
        return 2
    try:
        rust, routes, js, sse = extract_all()
        if argv == ["--json"]:
            print(json.dumps({"rust": rust, "routes": routes, "js": js, "sse": sse}, indent=2, sort_keys=True))
            return 0
        if argv == ["--dump"]:
            print(dump(rust, routes, js, sse))
            return 0
        if argv == ["--update"]:
            return run_update(rust, routes, js, sse)
        return run_check(rust, routes, js, sse)
    except CheckerError as exc:
        print(f"check_boundaries: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
