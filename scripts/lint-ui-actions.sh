#!/bin/sh
# Ensure every interactive UI button / control in Slint is wired to a real action
# and every exported Slint callback is bound in Rust.
#
# Checks:
#   1. Every callback on `export global ...` / `export component MainWindow` has
#      a matching `on_<name>` binding in crates/tide-app/src/*.rs.
#   2. No callback handler has an empty body (`cb => { }`).
#   3. Every `TouchArea` with `mouse-cursor: ...pointer...` (unless `enabled: false`)
#      binds `clicked`, `double-clicked`, `pointer-event`, or `moved`.
#   4. Every `SectionHeader` / `Carousel` without `view-all: false` binds `show-all`,
#      and every `SectionHeader` with `arrows` (not `false`) binds `prev` and `next`.
#   5. Every instantiation of an interactive/button component binds its required
#      action callback(s) (unless `enabled: false` or `interactive: false`).
#
#   sh scripts/lint-ui-actions.sh [ui-dir] [src-dir]
#
# Defaults to crates/tide-app/ui and crates/tide-app/src. Exit 1 on any hit.
set -eu

root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
cd "$root"

ui_dir="${1:-crates/tide-app/ui}"
src_dir="${2:-crates/tide-app/src}"

python3 - "$ui_dir" "$src_dir" <<'PY'
import os
import re
import sys

ui_dir, src_dir = sys.argv[1], sys.argv[2]

PRIMARY_ACTIONS = {
    "clicked",
    "activated",
    "activate",
    "toggled",
    "play",
    "chosen",
    "seek",
    "read-more",
    "quality-picked",
    "open",
    "picked",
    "slid",
    "typed",
}

EXTRA_REQUIRED = {
    "Slider": ["changed"],
    "ItemTouch": ["clicked"],
    "MenuItem": ["activated"],
    "KeyBinding": ["activated"],
}

# Components whose action callback is conditional on another property.
CONDITIONAL_CALLBACKS = {
    ("PlayerLink", "clicked"): ("clickable", lambda v: v is not None and v != "false"),
    ("ChoiceButton", "toggled"): ("toggle-label", lambda v: v is not None and v not in ('""', "''")),
}


def strip_comments_keep_lines(text: str) -> str:
    """Replace // and /* */ comments with spaces while preserving newlines and strings."""
    out = []
    i = 0
    n = len(text)
    in_str = False
    while i < n:
        ch = text[i]
        if in_str:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(text[i + 1])
                i += 2
                continue
            if ch == '"':
                in_str = False
            i += 1
        elif ch == '"':
            in_str = True
            out.append(ch)
            i += 1
        elif ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
        elif ch == "/" and i + 1 < n and text[i + 1] == "*":
            out.append("  ")
            i += 2
            while i < n and not (text[i] == "*" and i + 1 < n and text[i + 1] == "/"):
                out.append("\n" if text[i] == "\n" else " ")
                i += 1
            if i < n:
                out.append("  ")
                i += 2
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def find_matching_brace(text: str, open_idx: int) -> int:
    depth = 0
    in_str = False
    i = open_idx
    n = len(text)
    while i < n:
        ch = text[i]
        if in_str:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
            elif ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    return i
        i += 1
    return -1


def line_of(text: str, pos: int) -> int:
    return text.count("\n", 0, pos) + 1


def top_level_statements(body: str):
    """Yield (kind, name, value_or_body, rel_pos) for direct statements in a block body."""
    i = 0
    n = len(body)
    in_str = False
    while i < n:
        # Skip whitespace and semicolons.
        while i < n and body[i] in " \t\r\n;":
            i += 1
        if i >= n:
            break
        start = i
        # Scan until top-level `;` or `{ ... }` block.
        depth_brace = 0
        depth_paren = 0
        depth_brack = 0
        block_open = -1
        while i < n:
            ch = body[i]
            if in_str:
                if ch == "\\" and i + 1 < n:
                    i += 2
                    continue
                if ch == '"':
                    in_str = False
                i += 1
                continue
            if ch == '"':
                in_str = True
            elif ch == "(":
                depth_paren += 1
            elif ch == ")":
                depth_paren -= 1
            elif ch == "[":
                depth_brack += 1
            elif ch == "]":
                depth_brack -= 1
            elif ch == "{":
                if depth_brace == 0 and depth_paren == 0 and depth_brack == 0:
                    block_open = i
                    close = find_matching_brace(body, i)
                    if close == -1:
                        i = n
                    else:
                        i = close + 1
                    break
                depth_brace += 1
            elif ch == "}":
                depth_brace -= 1
            elif ch == ";" and depth_brace == 0 and depth_paren == 0 and depth_brack == 0:
                i += 1
                break
            i += 1

        stmt = body[start:i].strip()
        if not stmt:
            continue

        if block_open != -1:
            header = body[start:block_open].strip()
            inner = body[block_open + 1 : i - 1]
            # Callback handler: `name(...) => { ... }` or `name => { ... }`
            m_cb = re.match(r"^([a-z][a-z0-9-]*)\s*(?:\([^)]*\))?\s*=>\s*$", header)
            if m_cb:
                yield ("handler", m_cb.group(1), inner, start)
            else:
                yield ("block", header, inner, start)
        else:
            stmt_no_semi = stmt[:-1].strip() if stmt.endswith(";") else stmt
            m_cb_decl = re.match(r"^(?:pure\s+)?callback\s+([a-z][a-z0-9-]*)\b", stmt_no_semi)
            if m_cb_decl:
                yield ("callback-decl", m_cb_decl.group(1), stmt_no_semi, start)
                continue
            m_prop = re.match(r"^([a-z][a-z0-9-]*)\s*:\s*(.+)$", stmt_no_semi, re.S)
            if m_prop:
                yield ("prop", m_prop.group(1), m_prop.group(2).strip(), start)
                continue
            m_cb_expr = re.match(r"^([a-z][a-z0-9-]*)\s*(?:\([^)]*\))?\s*=>\s*(.+)$", stmt_no_semi, re.S)
            if m_cb_expr:
                yield ("handler", m_cb_expr.group(1), m_cb_expr.group(2).strip(), start)
                continue


def collect_files(base_dir: str, ext: str):
    paths = []
    for dirpath, dirnames, filenames in os.walk(base_dir):
        dirnames[:] = sorted(d for d in dirnames if d not in ("target", ".git"))
        for name in sorted(filenames):
            if name.endswith(ext):
                paths.append(os.path.join(dirpath, name))
    return paths


slint_files = collect_files(ui_dir, ".slint")
rs_files = collect_files(src_dir, ".rs")

errors = []

# Pass 1: parse all .slint files, discover component action callbacks and exported callbacks.
cleaned_files = {}
component_actions = {k: list(v) for k, v in EXTRA_REQUIRED.items()}
exported_callbacks = []  # (path, line, owner, cb_name)

DECL_RE = re.compile(
    r"(?:export\s+)?(component|global)\s+([A-Za-z_][A-Za-z0-9_-]*)\b[^{;]*\{"
)

for path in slint_files:
    with open(path, "r", encoding="utf-8") as f:
        raw = f.read()
    clean = strip_comments_keep_lines(raw)
    cleaned_files[path] = clean

    pos = 0
    while True:
        m = DECL_RE.search(clean, pos)
        if not m:
            break
        brace_idx = m.end() - 1
        end_idx = find_matching_brace(clean, brace_idx)
        if end_idx == -1:
            break
        full_header = m.group(0)
        kind = m.group(1)
        name = m.group(2)
        body = clean[brace_idx + 1 : end_idx]

        is_export = full_header.lstrip().startswith("export")
        for skind, sname, sval, rel_pos in top_level_statements(body):
            if skind == "callback-decl":
                if is_export and (kind == "global" or name == "MainWindow"):
                    exported_callbacks.append(
                        (path, line_of(clean, brace_idx + 1 + rel_pos), name, sname)
                    )
                if kind == "component" and sname in PRIMARY_ACTIONS:
                    component_actions.setdefault(name, [])
                    if sname not in component_actions[name]:
                        component_actions[name].append(sname)

        pos = end_idx + 1

# Rule 1: every exported global / MainWindow callback must be bound in Rust.
rs_corpus = []
for path in rs_files:
    with open(path, "r", encoding="utf-8") as f:
        rs_corpus.append(f.read())
rs_all = "\n".join(rs_corpus)

for path, ln, owner, cb in exported_callbacks:
    rust_fn = "on_" + cb.replace("-", "_")
    if not re.search(rf"\b{re.escape(rust_fn)}\b", rs_all):
        errors.append(
            f"{path}:{ln}: exported callback `{owner}.{cb}` has no `{rust_fn}` binding in {src_dir}"
        )

# Rule 2-5: walk every element instantiation block in every .slint file.
ELEMENT_RE = re.compile(
    r"(?:^|[\s;:}])(?:[a-z][a-z0-9-]*\s*:=\s*)?([A-Z][A-Za-z0-9_-]*)\s*\{"
)
EMPTY_HANDLER_RE = re.compile(
    r"\b([a-z][a-z0-9-]*)\s*(?:\([^)]*\))?\s*=>\s*\{\s*\}"
)


def is_declaration_header(clean: str, match_start: int) -> bool:
    line_start = clean.rfind("\n", 0, match_start) + 1
    prefix = clean[line_start:match_start]
    return bool(re.search(r"\b(component|global|struct|enum|inherits)\s*$", prefix.strip()))


for path, clean in cleaned_files.items():
    # Rule 2: empty callback handlers anywhere.
    for m in EMPTY_HANDLER_RE.finditer(clean):
        errors.append(
            f"{path}:{line_of(clean, m.start(1))}: empty callback handler `{m.group(1)} => {{}}`"
        )

    # Rules 3-5: inspect every component/element instantiation.
    for m in ELEMENT_RE.finditer(clean):
        name = m.group(1)
        if is_declaration_header(clean, m.start(1)):
            continue
        brace_idx = m.end() - 1
        end_idx = find_matching_brace(clean, brace_idx)
        if end_idx == -1:
            continue
        body = clean[brace_idx + 1 : end_idx]
        ln = line_of(clean, m.start(1))

        props = {}
        handlers = set()
        for skind, sname, sval, _ in top_level_statements(body):
            if skind == "prop":
                props[sname] = sval
            elif skind == "handler":
                if sval.strip():
                    handlers.add(sname)

        if props.get("enabled") == "false" or props.get("interactive") == "false":
            continue

        # Rule 3: TouchArea with pointer cursor must handle interaction.
        if name == "TouchArea":
            cursor = props.get("mouse-cursor", "")
            if "pointer" in cursor:
                if not (handlers & {"clicked", "double-clicked", "pointer-event", "moved"}):
                    errors.append(
                        f"{path}:{ln}: `TouchArea` has pointer cursor but no click/pointer handler"
                    )
            continue

        # Rule 4: SectionHeader / Carousel view-all and arrows.
        if name in ("SectionHeader", "Carousel"):
            if props.get("view-all") != "false" and "show-all" not in handlers:
                errors.append(
                    f"{path}:{ln}: `{name}` shows `View all` (view-all is not false) but has no `show-all` handler"
                )
            if name == "SectionHeader":
                arrows = props.get("arrows")
                if arrows is not None and arrows != "false":
                    for arrow_cb in ("prev", "next"):
                        if arrow_cb not in handlers:
                            errors.append(
                                f"{path}:{ln}: `SectionHeader` enables `arrows` but has no `{arrow_cb}` handler"
                            )
            continue

        # Rule 5: Interactive / button component instantiations.
        if name in component_actions:
            for cb in component_actions[name]:
                cond = CONDITIONAL_CALLBACKS.get((name, cb))
                if cond is not None:
                    prop_name, pred = cond
                    if not pred(props.get(prop_name)):
                        continue
                if cb not in handlers:
                    errors.append(
                        f"{path}:{ln}: `{name}` is missing required `{cb}` handler"
                    )

if errors:
    for err in errors:
        print(err)
    print(
        "ui-actions: every visible button/control must wire a non-empty action "
        "(or explicitly hide/disable it, e.g. `view-all: false`)",
        file=sys.stderr,
    )
    sys.exit(1)

print("ui-actions: ok")
PY
