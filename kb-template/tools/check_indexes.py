"""Zero-dependency structural validator for the Markdown KB repository."""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict, deque
from pathlib import Path
import re
from urllib.parse import unquote

ACTIVE_STATUSES = {"pending", "in_progress", "scheduled", "waiting", "recurring"}
CLOSED_STATUSES = {"completed", "terminated", "cancelled"}
TOPIC_RE = re.compile(r"[a-z][a-z0-9_-]*")
LINK_RE = re.compile(r"(?<!!)\[[^\]\n]*\]\((<[^>\n]+>|(?:[^()\n]|\([^()\n]*\))+)\)")
FRONT_RE = re.compile(r"\A\ufeff?---[ \t]*\n(.*?)^---[ \t]*(?:\n|\Z)", re.M | re.S)
FIXED_EVENTS = {"events/profile.md"}


def _clean(value: str) -> str:
    return re.sub(r"\s+#.*$", "", value).strip().strip("'\"")


def parse_frontmatter_summary(text: str, warn) -> dict:
    """Inspect unindented top-level YAML keys without external dependencies."""
    block = FRONT_RE.match(text)
    if not block:
        warn("missing-header")
        return {}
    data: dict = {}
    lines = block[1].splitlines()
    for i, line in enumerate(lines):
        match = re.fullmatch(
            r"(id|type|title|scope|indexes|workspaces|status|schedule|merged_into):[ \t]*(.*)",
            line,
        )
        if not match:
            continue
        key, raw = match.groups()
        if key in data:
            warn(f"duplicate-field:{key}")
        value = _clean(raw)
        if key in ("indexes", "workspaces"):
            if value.startswith("[") and value.endswith("]"):
                inner = value[1:-1].strip()
                values = [_clean(v) for v in inner.split(",") if _clean(v)] if inner else []
            elif not value:
                values = []
                for item in lines[i + 1:]:
                    stripped = item.strip()
                    if not stripped or stripped.startswith("#"):
                        continue
                    if stripped.startswith("- "):
                        values.append(_clean(stripped[2:]))
                    else:
                        break
                if not values:
                    warn(f"empty-{key}-use-[]")
            else:
                warn(f"unsupported-{key}")
                values = []
            if key == "indexes":
                if any(not TOPIC_RE.fullmatch(v) or v in {"todo", "done"} for v in values):
                    warn("invalid-topic-id")
            if len(set(values)) != len(values):
                warn(f"duplicate-{key}-id")
            data[key] = set(values)
        else:
            data[key] = value
    if not data.get("id"):
        warn("missing-id")
    return data


def _markdown_lines(text: str):
    block = FRONT_RE.match(text)
    body = text[block.end():] if block else text
    fence = None
    for line in re.sub(r"<!--.*?-->", "", body, flags=re.S).splitlines():
        if fence:
            if line.strip().startswith(fence):
                fence = None
            continue
        start = re.match(r"^ {0,3}(`{3,}|~{3,})", line)
        if start:
            fence = start[1]
            continue
        yield re.sub(r"`+[^`]*`+", "", line)


def check_repo(root: Path | str) -> list[str]:
    """Return sorted structural findings; empty list means structurally valid."""
    root = Path(root).resolve()
    errors: list[str] = []
    texts: dict[str, str] = {}

    def issue(path: str, code: str) -> None:
        errors.append(f"{code}  {path}")

    def load(rel: str) -> None:
        f = root / rel
        if f.is_symlink() or not f.resolve().is_relative_to(root):
            issue(rel, "unsafe-path")
            return
        if not f.is_file():
            issue(rel, "missing-file")
            return
        try:
            texts[rel] = f.read_text(encoding="utf-8")
        except (OSError, UnicodeError):
            issue(rel, "unreadable")

    load("INDEX.md")
    for folder in ("events", "indexes", "journal"):
        base = root / folder
        if base.is_symlink() or not base.is_dir():
            issue(folder, "unsafe-or-missing-folder")
            continue
        for f in sorted(base.rglob("*")):
            rel = f.relative_to(root).as_posix()
            if f.is_symlink():
                issue(rel, "unsafe-path")
            elif f.suffix == ".md" and f.is_file():
                load(rel)

    todo, done = "indexes/todo.md", "indexes/done.md"
    for req in (todo, done):
        if req not in texts:
            issue(req, "missing-list")

    events: dict[str, dict] = {}
    topics: dict[str, str] = {}
    workspaces: dict[str, str] = {}
    annual: set[str] = set()
    event_ids: dict[str, str] = {}
    topic_ids: dict[str, str] = {}
    workspace_ids: dict[str, str] = {}

    for path, text in texts.items():
        if path.startswith("events/"):
            record = parse_frontmatter_summary(text, lambda code, p=path: issue(p, code))
            events[path] = record
            if not record.get("type"):
                issue(path, "missing-type")
            eid = record.get("id")
            if eid:
                if eid in event_ids:
                    issue(path, "duplicate-event-id")
                event_ids[eid] = path
        elif path.startswith("indexes/done/"):
            if not re.fullmatch(r"indexes/done/(?:[0-9]{4}|undated)\.md", path):
                issue(path, "invalid-done-path")
            annual.add(path)
        elif path.startswith("indexes/workspaces/"):
            info = parse_frontmatter_summary(text, lambda code, p=path: issue(p, code))
            wid = info.get("id", "")
            if not wid:
                issue(path, "invalid-workspace-id")
            if wid in workspace_ids:
                issue(path, "duplicate-workspace-id")
            workspace_ids[wid] = path
            workspaces[path] = wid
        elif path.startswith("indexes/") and path not in {todo, done}:
            info = parse_frontmatter_summary(text, lambda code, p=path: issue(p, code))
            scope = info.get("scope") or re.search(
                r"^## +(?:收录范围|Scope)\s*\n(?!#)\S", text, re.M | re.I
            )
            if not info.get("title") or not scope:
                issue(path, "missing-topic-description")
            tid = info.get("id", "")
            if not TOPIC_RE.fullmatch(tid) or tid in {"todo", "done"}:
                issue(path, "invalid-topic-id")
            if tid in topic_ids:
                issue(path, "duplicate-topic-id")
            topic_ids[tid] = path
            topics[path] = tid

    links: dict[str, list[str]] = defaultdict(list)
    tree: dict[str, list[str]] = defaultdict(list)
    registrations: Counter[str] = Counter()

    for path, text in texts.items():
        cache: dict[str, str] = {}
        for line in _markdown_lines(text):
            for match in LINK_RE.finditer(line):
                raw = match[1].strip()
                if re.match(r"^(?:[a-zA-Z][\w+.-]*:|#|//)", raw):
                    continue
                raw = raw[1:-1] if raw.startswith("<") else re.split(r'\s+["\']', raw)[0]
                raw = unquote(re.split(r"[?#]", raw)[0])
                if not raw or not raw.endswith((".md", "/")):
                    continue
                if raw not in cache:
                    try:
                        resolved = (root / path).parent.joinpath(raw).resolve()
                    except (ValueError, RuntimeError, OSError):
                        issue(path, "unsafe-link")
                        continue
                    if not resolved.is_relative_to(root):
                        issue(path, "unsafe-link")
                        continue
                    cache[raw] = resolved.relative_to(root).as_posix()
                dest = cache[raw]
                if not (root / dest).exists():
                    issue(path, "broken-link")
                    continue
                if (root / dest).is_symlink():
                    issue(path, "unsafe-link")
                    continue
                links[path].append(dest)
                if path != "INDEX.md" and path not in topics:
                    continue
                cells = [c.strip() for c in line.strip().strip("|").split("|")]
                if len(cells) != 4 or match[0] not in cells[3]:
                    continue
                if dest in workspaces:
                    continue
                if dest not in topics or cells[0] != topics[dest] or not all(cells):
                    issue(path, "bad-registration")
                    continue
                tree[path].append(dest)
                registrations[dest] += 1

    if "INDEX.md" in texts:
        for req in (todo, done):
            if req not in links["INDEX.md"]:
                issue(req, "missing-fixed-link")
        for wpath in workspaces:
            if wpath not in links["INDEX.md"]:
                issue(wpath, "unregistered-workspace")

    for tpath in topics:
        if registrations[tpath] != 1:
            issue(tpath, "missing-or-duplicate-parent")

    reachable: set[str] = set()
    q = deque(["INDEX.md"])
    while q:
        node = q.popleft()
        if node not in reachable:
            reachable.add(node)
            q.extend(tree[node])
    for tpath in topics.keys() - reachable:
        issue(tpath, "unreachable-topic")

    in_deg = {node: registrations[node] for node in topics}
    q = deque(["INDEX.md"])
    q.extend(node for node in topics if in_deg[node] == 0)
    while q:
        for child in tree[q.popleft()]:
            in_deg[child] -= 1
            if in_deg[child] == 0:
                q.append(child)
    if any(in_deg.values()):
        issue("INDEX.md", "topic-cycle")

    reverse: dict[str, set[str]] = defaultdict(set)
    reverse_ws: dict[str, set[str]] = defaultdict(set)
    tasks: dict[str, list[str]] = defaultdict(list)

    for path in sorted(set(topics) | set(workspaces) | {todo, done} | annual):
        if path in annual and links[done].count(path) != 1:
            issue(path, "missing-or-duplicate-year")
        for dest, count in Counter(links[path]).items():
            if dest not in events:
                continue
            if count > 1:
                issue(path, "duplicate-reference")
            if path == done:
                issue(path, "use-year-for-done")
            elif path in topics:
                reverse[dest].add(topics[path])
            elif path in workspaces:
                reverse_ws[dest].add(workspaces[path])
            else:
                tasks[dest].append(path)

    for path, info in events.items():
        actual = reverse[path]
        expected = info.get("indexes")
        actual_ws = reverse_ws[path]
        expected_ws = info.get("workspaces")
        merged = info.get("merged_into")
        status = info.get("status")
        if merged:
            seen = {info.get("id")}
            target = merged
            while target:
                if target not in event_ids or target in seen:
                    issue(path, "bad-merge-target")
                    break
                seen.add(target)
                target = events[event_ids[target]].get("merged_into")
        if expected is None:
            if actual or (not merged and path not in FIXED_EVENTS):
                issue(path, "missing-indexes-field")
        else:
            if expected - topic_ids.keys():
                issue(path, "unknown-topic")
            if expected - actual:
                issue(path, "missing-reference")
            if actual - expected:
                issue(path, "undeclared-reference")
        if expected_ws is not None:
            if expected_ws - workspace_ids.keys():
                issue(path, "unknown-workspace")
            if expected_ws - actual_ws:
                issue(path, "missing-workspace-reference")
            if actual_ws - expected_ws:
                issue(path, "undeclared-workspace-reference")
        if status in ACTIVE_STATUSES:
            valid = tasks[path] == [todo]
        elif status in CLOSED_STATUSES:
            valid = len(tasks[path]) == 1 and tasks[path][0] in annual
        else:
            valid = not status and not tasks[path]
        if not valid:
            issue(path, "task-mismatch")

    return sorted(errors)


def main() -> int:
    parser = argparse.ArgumentParser(description="Read-only structural check for KB repo.")
    parser.add_argument("root", type=Path, nargs="?", default=Path.cwd())
    args = parser.parse_args()
    errors = check_repo(args.root)
    for err in errors:
        print(err)
    print(f"{len(errors)} structural finding(s).")
    return int(bool(errors))


if __name__ == "__main__":
    raise SystemExit(main())
