"""
Milestone 1 Empirical Stress Test Suite (Challenger 1)

Checks:
1. All internal markdown links and anchor links across all tracked .md files in the repository.
2. Absence of CRLF (\\r\\n) in any tracked .sh shell scripts.
3. Genuine absence of all 6 legacy status files.
4. Presence, CFF 1.2.0 required fields, LF endings, and Cargo.toml workspace parity for CITATION.cff.
5. Absence of real machine hostnames (Windows DESKTOP-/LAPTOP- + 7 alnum, macOS <name>s-MacBook)
   in tracked files outside a short synthetic allowlist, plus pre-push diff comparison against
   the local machine hostname without writing the hostname anywhere (TEST-140).
"""

import datetime
import os
import platform
import re
import socket
import subprocess
import sys
import tempfile
import unittest
import urllib.parse

try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11 fallback
    tomllib = None

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))

FENCE_CHARS = ("```", "~~~")


def tracked_files_all(repo_root: str):
    """Returns all git-tracked files in `repo_root`, falling back to os.walk."""
    try:
        out = subprocess.check_output(
            ["git", "ls-files"],
            cwd=repo_root,
            text=True,
            stderr=subprocess.DEVNULL,
        )
        paths = []
        for rel in out.splitlines():
            rel = rel.strip()
            if not rel:
                continue
            full = os.path.join(repo_root, rel)
            if os.path.isfile(full):
                paths.append(full)
        if paths:
            return paths
    except Exception:
        pass

    result = []
    for root, dirs, files in os.walk(repo_root):
        dirs[:] = [
            d
            for d in dirs
            if not d.startswith(".") and d not in ("target", "node_modules", ".agents")
        ]
        for file in files:
            result.append(os.path.join(root, file))
    return result


# Short explicit allowlist of invented synthetic machine names used in privacy/redaction tests
# and docs (compared case-insensitively). Never add a real workstation hostname here.
ALLOWED_SYNTHETIC_HOSTNAMES = frozenset({
    "desktop-ab12cd3",
    "desktop-ef45gh6",
    "alexs-macbook-pro",
})

# Matches default Windows hostnames (`DESKTOP-` or `LAPTOP-` + 7 letters/digits; lowercase form
# requires at least one digit so ordinary prose like `desktop-healthy` or `laptop-battery` is
# unaffected) and default macOS hostnames (`<name>s-MacBook` or localized
# `MacBook(-Air|-Pro)?-<connector>-<Name>`).
REAL_MACHINE_NAME_PATTERNS = (
    re.compile(r"(?<![A-Za-z0-9])(?:DESKTOP|LAPTOP)-[A-Z0-9]{7}(?![A-Za-z0-9])"),
    re.compile(
        r"(?<![A-Za-z0-9])(?:DESKTOP|LAPTOP)-(?=[A-Za-z0-9]{7}(?![A-Za-z0-9]))"
        r"(?=[A-Za-z]*[0-9])[A-Za-z0-9]{7}",
        re.IGNORECASE,
    ),
    re.compile(
        r"(?<![A-Za-z0-9])[A-Za-z0-9][A-Za-z0-9_-]*s-MacBook(?:-[A-Za-z0-9]+)?(?![A-Za-z0-9])",
        re.IGNORECASE,
    ),
    re.compile(
        r"(?<![A-Za-z0-9])MacBook(?:-(?:Air|Pro))?-(?:cua|de|von|van|di|da|do|af)-"
        r"[A-Za-z0-9][A-Za-z0-9_-]*(?![A-Za-z0-9])",
        re.IGNORECASE,
    ),
)

GENERIC_HOSTNAMES = frozenset({
    "localhost",
    "localhost.localdomain",
    "ip6-localhost",
    "ubuntu",
    "debian",
    "fedora",
    "docker",
    "linux",
    "macos",
    "windows",
    "runner",
    "github",
    "server",
    "master",
    "worker",
    "desktop",
    "laptop",
})


def find_machine_name_violations_in_text(
    text: str,
    allowlist=ALLOWED_SYNTHETIC_HOSTNAMES,
):
    """Returns `(line_number, matched_name)` tuples for unlisted machine names in `text`."""
    allowed = {name.lower() for name in allowlist}
    violations = []
    for line_no, line in enumerate(text.splitlines(), start=1):
        seen_on_line = set()
        for pat in REAL_MACHINE_NAME_PATTERNS:
            for match in pat.finditer(line):
                token = match.group(0)
                key = token.lower()
                if key in allowed or (match.start(), key) in seen_on_line:
                    continue
                seen_on_line.add((match.start(), key))
                violations.append((line_no, token))
    return violations


def scan_files_for_machine_names(
    repo_root: str,
    file_paths=None,
    allowlist=ALLOWED_SYNTHETIC_HOSTNAMES,
):
    """Scans tracked text files for unlisted Windows/macOS machine names."""
    paths = tracked_files_all(repo_root) if file_paths is None else list(file_paths)
    violations = []
    for path in paths:
        try:
            with open(path, "rb") as f:
                raw = f.read()
        except OSError:
            continue
        if b"\x00" in raw:
            continue
        text = raw.decode("utf-8", errors="ignore")
        hits = find_machine_name_violations_in_text(text, allowlist=allowlist)
        if hits:
            rel_path = os.path.relpath(path, repo_root)
            for line_no, token in hits:
                violations.append((rel_path, line_no, token))
    return violations


def local_hostname_candidates(raw_hostnames=None):
    """Collects non-generic local machine hostname tokens without persisting or printing them."""
    if raw_hostnames is None:
        raw_hostnames = (
            socket.gethostname(),
            platform.node(),
            os.environ.get("COMPUTERNAME", ""),
            os.environ.get("HOSTNAME", ""),
        )
    candidates = []
    seen = set()
    for raw in raw_hostnames:
        if not raw:
            continue
        host = str(raw).strip()
        if not host:
            continue
        variants = [host]
        if "." in host and not host.replace(".", "").isdigit():
            variants.append(host.split(".", 1)[0])
        for candidate in variants:
            low = candidate.lower()
            if (
                len(candidate) < 5
                or low in GENERIC_HOSTNAMES
                or low in ALLOWED_SYNTHETIC_HOSTNAMES
                or low in seen
            ):
                continue
            seen.add(low)
            candidates.append(candidate)
    return candidates


def find_hostname_leaks_in_diff(diff_text: str, hostnames):
    """
    Scans added lines in a unified git diff for any candidate hostname.

    Returns `(rel_path, line_number)` pairs only — never returns the hostname itself.
    """
    patterns = [
        re.compile(
            r"(?<![A-Za-z0-9])" + re.escape(name) + r"(?![A-Za-z0-9])",
            re.IGNORECASE,
        )
        for name in hostnames
        if name
    ]
    if not patterns:
        return []

    leaks = []
    seen = set()
    current_file = "<unknown>"
    current_line = 0
    hunk_re = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@")

    for line in diff_text.splitlines():
        if line.startswith("+++ "):
            target = line[4:].strip()
            if target.startswith("b/"):
                target = target[2:]
            current_file = target
            continue
        if line.startswith("--- "):
            continue
        hunk = hunk_re.match(line)
        if hunk:
            current_line = int(hunk.group(1))
            continue
        if line.startswith("+"):
            added = line[1:]
            if any(pat.search(added) for pat in patterns):
                key = (current_file, current_line)
                if key not in seen:
                    seen.add(key)
                    leaks.append(key)
            current_line += 1
        elif line.startswith(" "):
            current_line += 1
    return leaks


def format_hostname_leak_error(leaks):
    """Formats a redacted error message for local-hostname diff leaks without naming the host."""
    locations = ", ".join(f"{path}:{line_no}" for path, line_no in leaks)
    return (
        "Outgoing git diff introduces the local machine hostname at: "
        f"{locations} (hostname omitted for privacy)"
    )


def _git_output_if_ok(repo_root: str, args):
    try:
        proc = subprocess.run(
            ["git", *args],
            cwd=repo_root,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError:
        return None
    if proc.returncode != 0:
        return None
    return proc.stdout


def collect_outgoing_diff(repo_root: str, base_ref=None) -> str:
    """Collects outgoing branch commits (vs base/upstream/origin/master), staged, and unstaged diffs."""
    chunks = []
    bases = []
    if base_ref is not None:
        bases.append(base_ref)
    else:
        seen_shas = set()
        for candidate in ("@{upstream}", "origin/master"):
            sha = _git_output_if_ok(repo_root, ["rev-parse", "--verify", "--quiet", candidate])
            if sha is not None:
                sha = sha.strip()
                if sha and sha not in seen_shas:
                    seen_shas.add(sha)
                    bases.append(candidate)

    for base in bases:
        branch_diff = _git_output_if_ok(
            repo_root, ["diff", "--unified=0", "--no-color", f"{base}...HEAD"]
        )
        if branch_diff:
            chunks.append(branch_diff)

    for diff_args in (
        ["diff", "--cached", "--unified=0", "--no-color"],
        ["diff", "--unified=0", "--no-color"],
    ):
        part = _git_output_if_ok(repo_root, diff_args)
        if part:
            chunks.append(part)

    return "\n".join(chunks)


def check_diff_against_local_hostname(repo_root: str, base_ref=None):
    """Compares outgoing git diff against the current machine's hostname without exposing it."""
    diff_text = collect_outgoing_diff(repo_root, base_ref=base_ref)
    if not diff_text:
        return []
    return find_hostname_leaks_in_diff(diff_text, local_hostname_candidates())


def tracked_files_with_suffix(repo_root: str, suffix: str):
    """Returns tracked files ending with `suffix` via `git ls-files`, falling back to os.walk."""
    try:
        out = subprocess.check_output(
            ["git", "ls-files"],
            cwd=repo_root,
            text=True,
            stderr=subprocess.DEVNULL,
        )
        paths = []
        for rel in out.splitlines():
            rel = rel.strip()
            if rel.endswith(suffix):
                full = os.path.join(repo_root, rel)
                if os.path.isfile(full):
                    paths.append(full)
        if paths:
            return paths
    except Exception:
        pass

    result = []
    for root, dirs, files in os.walk(repo_root):
        dirs[:] = [
            d
            for d in dirs
            if not d.startswith(".") and d not in ("target", "node_modules", ".agents")
        ]
        for file in files:
            if file.endswith(suffix):
                result.append(os.path.join(root, file))
    return result


def is_fence(line):
    s = line.strip()
    return any(s.startswith(fc) for fc in FENCE_CHARS)


def slugify_variants(text):
    """Returns GitHub-compatible markdown header slug variants (preserving per-space hyphens and collapsed hyphens)."""
    t = text.strip().lower()
    # Remove markdown link formatting e.g. [text](url) -> text
    t = re.sub(r"\[([^\]]+)\]\([^\)]+\)", r"\1", t)
    # Remove backticks and inline code formatting
    t = t.replace("`", "")
    # Remove HTML tags if present e.g. <code>...</code>
    t = re.sub(r"<[^>]+>", "", t)
    # Remove characters that are not alphanumeric, whitespace, or hyphen
    t = re.sub(r"[^\w\s-]", "", t)
    # GitHub replaces each space with '-' after stripping punctuation (so ' / ' or ' — ' becomes '--')
    github_slug = t.replace(" ", "-")
    collapsed_slug = re.sub(r"\s+", "-", t)
    return [s for s in (github_slug, collapsed_slug) if s]


def extract_markdown_headers(content):
    """
    Extracts all header slugs from markdown content, respecting code fences
    and GitHub duplicate header suffixing (-1, -2, etc.).
    """
    slug_counts = {}
    valid_slugs = set()
    in_fence = False

    for line in content.splitlines():
        if is_fence(line):
            in_fence = not in_fence
            continue
        if in_fence:
            continue

        # Check for ATX headers (# Header)
        m = re.match(r"^(#{1,6})\s+(.*)$", line)
        if m:
            header_raw = m.group(2).strip()
            # Strip trailing hashes (e.g. '## Header ##')
            header_raw = re.sub(r"\s+#+$", "", header_raw)
            variants = slugify_variants(header_raw)
            if not variants:
                continue

            base_slug = variants[0]
            count = slug_counts.get(base_slug, 0)
            slug_counts[base_slug] = count + 1
            for v in variants:
                valid_slugs.add(v if count == 0 else f"{v}-{count}")
                valid_slugs.add(v)

    return valid_slugs

def parse_markdown_links(content):
    """
    Extracts all [text](target) links from markdown content,
    ignoring links inside fenced code blocks.
    Yields (line_number, link_text, link_target).
    """
    in_fence = False
    link_pattern = re.compile(r'!?\[([^\]]*)\]\(([^)]+)\)')

    for line_num, line in enumerate(content.splitlines(), start=1):
        if is_fence(line):
            in_fence = not in_fence
            continue
        if in_fence:
            continue

        for m in link_pattern.finditer(line):
            text = m.group(1)
            target = m.group(2).strip()
            yield (line_num, text, target)


REQUIRED_CFF_KEYS = (
    "cff-version",
    "message",
    "title",
    "abstract",
    "authors",
    "version",
    "date-released",
    "license",
    "repository-code",
    "keywords",
)


def _strip_yaml_comment(line: str) -> str:
    in_single = False
    in_double = False
    for idx, ch in enumerate(line):
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "#" and not in_single and not in_double:
            if idx == 0 or line[idx - 1].isspace():
                return line[:idx].rstrip()
    return line.rstrip()


def _unquote_yaml_scalar(value: str) -> str:
    v = value.strip()
    if len(v) >= 2 and ((v[0] == '"' and v[-1] == '"') or (v[0] == "'" and v[-1] == "'")):
        return v[1:-1]
    return v


def parse_top_level_cff(content: str) -> dict:
    """Pure-stdlib YAML-subset parser for top-level keys, scalars, and lists in CITATION.cff."""
    data = {}
    current_list_key = None

    for raw_line in content.splitlines():
        line = _strip_yaml_comment(raw_line)
        if not line.strip():
            continue

        # Top-level key (no leading whitespace)
        if not line[0].isspace():
            if ":" not in line:
                continue
            key, rest = line.split(":", 1)
            key = key.strip()
            val = rest.strip()
            current_list_key = None
            if not val:
                data[key] = []
                current_list_key = key
            elif val.startswith("[") and val.endswith("]"):
                inner = val[1:-1].strip()
                items = [_unquote_yaml_scalar(part) for part in inner.split(",") if part.strip()]
                data[key] = items
            else:
                data[key] = _unquote_yaml_scalar(val)
        elif current_list_key is not None:
            stripped = line.lstrip()
            if stripped.startswith("- "):
                raw_item = stripped[2:].strip()
                mapping_match = None
                if not raw_item.startswith(("'", '"')):
                    mapping_match = re.match(r"^([A-Za-z0-9_-]+)\s*:\s*(.*)$", raw_item)
                if mapping_match:
                    sub_key = mapping_match.group(1)
                    sub_val = _unquote_yaml_scalar(mapping_match.group(2))
                    data[current_list_key].append({sub_key: sub_val})
                else:
                    data[current_list_key].append(_unquote_yaml_scalar(raw_item))
            elif stripped == "-":
                data[current_list_key].append({})
            else:
                # Continuation mapping line under a list item (e.g., author subfields)
                if data[current_list_key]:
                    last = data[current_list_key][-1]
                    if isinstance(last, dict):
                        mapping_match = re.match(r"^([A-Za-z0-9_-]+)\s*:\s*(.*)$", stripped)
                        if mapping_match:
                            last[mapping_match.group(1)] = _unquote_yaml_scalar(mapping_match.group(2))
                    else:
                        data[current_list_key][-1] = f"{last} {stripped}".strip()

    return data


def load_workspace_package(cargo_toml_path: str) -> dict:
    """Reads [workspace.package] fields from Cargo.toml using stdlib tomllib or a <3.11 fallback."""
    if tomllib is not None:
        with open(cargo_toml_path, "rb") as f:
            parsed = tomllib.load(f)
        return dict(parsed.get("workspace", {}).get("package", {}))

    with open(cargo_toml_path, "r", encoding="utf-8") as f:
        lines = f.read().splitlines()

    pkg = {}
    in_section = False
    for raw_line in lines:
        stripped = raw_line.split("#", 1)[0].strip()
        if not stripped:
            continue
        if stripped.startswith("[") and stripped.endswith("]"):
            in_section = stripped == "[workspace.package]"
            continue
        if in_section and "=" in stripped:
            key, val = stripped.split("=", 1)
            pkg[key.strip()] = _unquote_yaml_scalar(val.strip())
    return pkg


class TestMilestone1EmpiricalStress(unittest.TestCase):

    def setUp(self):
        self.repo_root = REPO_ROOT

    def test_no_crlf_in_shell_scripts(self):
        """Verify that NO tracked shell script (.sh) in the repo contains CRLF or CR bytes."""
        sh_files = tracked_files_with_suffix(self.repo_root, ".sh")

        self.assertGreater(len(sh_files), 0, "Expected at least one .sh script in the repository.")
        
        crlf_violators = []
        for path in sh_files:
            rel_path = os.path.relpath(path, self.repo_root)
            with open(path, 'rb') as f:
                raw = f.read()
            if b'\r\n' in raw:
                crlf_violators.append((rel_path, "Contains CRLF (\\r\\n)"))
            elif b'\r' in raw:
                crlf_violators.append((rel_path, "Contains solitary CR (\\r)"))

        self.assertEqual(
            crlf_violators, [],
            f"Found shell scripts with carriage returns: {crlf_violators}"
        )
        print(f"\n[PASS] Verified {len(sh_files)} shell scripts are 100% free of CRLF/CR.")

    def test_all_6_legacy_files_genuinely_absent(self):
        """Verify that all 6 legacy/redundant files are absent from disk."""
        legacy_files = [
            "ORIGINAL_REQUEST.md",
            "TEST_READY.md",
            "TEST_INFRA.md",
            "upgrade_and_optimization_plan.md",
            os.path.join("docs", "WHAT_WAS_DONE.md"),
            os.path.join("scripts", "sync_network", "SUCCESS_CONFIRMED.md"),
        ]

        found_legacy = []
        for rel_path in legacy_files:
            full_path = os.path.join(self.repo_root, rel_path)
            if os.path.exists(full_path):
                found_legacy.append(rel_path)

        self.assertEqual(
            found_legacy, [],
            f"The following legacy files still exist on disk: {found_legacy}"
        )
        print(f"\n[PASS] Verified all {len(legacy_files)} legacy files are absent from disk.")

    def test_all_markdown_links_and_anchors(self):
        """
        Verify all internal markdown links and anchor links across all tracked .md files.
        Asserts 0 broken links.
        """
        md_files = tracked_files_with_suffix(self.repo_root, ".md")

        self.assertGreater(len(md_files), 0, "No markdown files found to verify.")

        # Precompute file headers and contents
        file_headers = {}
        file_contents = {}
        for path in md_files:
            norm_key = os.path.normcase(os.path.abspath(path))
            with open(path, 'r', encoding='utf-8') as f:
                c = f.read()
            file_contents[norm_key] = c
            file_headers[norm_key] = extract_markdown_headers(c)

        broken_links = []
        total_links = 0
        internal_links = 0

        for path in md_files:
            norm_key = os.path.normcase(os.path.abspath(path))
            content = file_contents[norm_key]
            rel_source = os.path.relpath(path, self.repo_root)
            dir_path = os.path.dirname(os.path.abspath(path))

            for line_num, link_text, link_target in parse_markdown_links(content):
                total_links += 1

                # Clean target (strip title attribute if present: e.g., 'target.md "title"')
                clean_target = link_target.split()[0] if link_target.split() else link_target
                # Remove enclosing angle brackets if present: e.g., '<#anchor>'
                if clean_target.startswith('<') and clean_target.endswith('>'):
                    clean_target = clean_target[1:-1]

                # Ignore external URLs
                if re.match(r'^[a-zA-Z][a-zA-Z0-9+-.]*:', clean_target):
                    continue

                internal_links += 1

                if clean_target.startswith('#'):
                    # Intra-document anchor link
                    anchor = clean_target[1:]
                    current_headers = file_headers[norm_key]
                    if anchor not in current_headers:
                        broken_links.append({
                            'source': rel_source,
                            'line': line_num,
                            'link_text': link_text,
                            'target': clean_target,
                            'reason': f"Anchor '#{anchor}' does not exist in '{rel_source}'"
                        })
                else:
                    # Target is a file path with optional #anchor
                    if '#' in clean_target:
                        target_file_part, target_anchor_part = clean_target.split('#', 1)
                    else:
                        target_file_part, target_anchor_part = clean_target, None

                    # Unquote URL encoding
                    target_file_part = urllib.parse.unquote(target_file_part)

                    # Resolve target path relative to source directory
                    target_abs_path = os.path.normpath(os.path.join(dir_path, target_file_part))

                    if not os.path.exists(target_abs_path):
                        broken_links.append({
                            'source': rel_source,
                            'line': line_num,
                            'link_text': link_text,
                            'target': clean_target,
                            'reason': f"Referenced file does not exist: '{target_file_part}' (resolved to '{target_abs_path}')"
                        })
                    elif target_anchor_part:
                        target_norm_key = os.path.normcase(os.path.abspath(target_abs_path))
                        if target_norm_key in file_headers:
                            target_headers = file_headers[target_norm_key]
                            if target_anchor_part not in target_headers:
                                broken_links.append({
                                    'source': rel_source,
                                    'line': line_num,
                                    'link_text': link_text,
                                    'target': clean_target,
                                    'reason': f"Anchor '#{target_anchor_part}' not found in '{target_file_part}'"
                                })

        error_message = "\n".join([
            f"  {b['source']}:{b['line']} -> [{b['link_text']}]({b['target']}) : {b['reason']}"
            for b in broken_links
        ])

        print(f"\n[INFO] Evaluated {total_links} total links across {len(md_files)} markdown files.")
        print(f"[INFO] Evaluated {internal_links} internal file and anchor links.")

        self.assertEqual(
            len(broken_links), 0,
            f"Found {len(broken_links)} broken internal markdown link(s):\n{error_message}"
        )
        print(f"[PASS] 0 broken internal links or anchors detected.")

    def test_citation_cff_matches_cargo_workspace(self):
        """Verify CITATION.cff exists with LF endings, required CFF 1.2.0 keys, and Cargo.toml parity."""
        cff_path = os.path.join(self.repo_root, "CITATION.cff")
        cargo_path = os.path.join(self.repo_root, "Cargo.toml")
        self.assertTrue(os.path.isfile(cff_path), "CITATION.cff must exist at repository root.")

        with open(cff_path, "rb") as f:
            raw = f.read()
        self.assertNotIn(b"\r\n", raw, "CITATION.cff must use LF endings, not CRLF.")
        self.assertNotIn(b"\r", raw, "CITATION.cff must use LF endings, not solitary CR.")

        content = raw.decode("utf-8")
        cff = parse_top_level_cff(content)

        for key in REQUIRED_CFF_KEYS:
            self.assertIn(key, cff, f"CITATION.cff missing required key '{key}'.")
            self.assertTrue(cff[key], f"CITATION.cff key '{key}' must be non-empty.")

        self.assertEqual(cff["cff-version"], "1.2.0")
        self.assertIsInstance(cff["date-released"], str)
        self.assertRegex(cff["date-released"], r"^\d{4}-\d{2}-\d{2}$")
        try:
            datetime.date.fromisoformat(cff["date-released"])
        except ValueError as exc:
            self.fail(f"CITATION.cff date-released is not a valid calendar date: {cff['date-released']!r} ({exc})")

        self.assertIsInstance(cff["repository-code"], str)
        self.assertTrue(
            cff["repository-code"].startswith("https://"),
            f"repository-code must start with https://, got {cff['repository-code']!r}",
        )
        self.assertIsInstance(cff["authors"], list)
        self.assertGreaterEqual(len(cff["authors"]), 1)
        for author in cff["authors"]:
            self.assertIsInstance(
                author,
                dict,
                f"CITATION.cff authors entries must be CFF 1.2.0 entity/person mappings, got {author!r}",
            )
            has_entity_name = isinstance(author.get("name"), str) and bool(author["name"].strip())
            has_person_name = (
                isinstance(author.get("family-names"), str) and bool(author["family-names"].strip())
            ) or (
                isinstance(author.get("given-names"), str) and bool(author["given-names"].strip())
            )
            self.assertTrue(
                has_entity_name or has_person_name,
                f"CITATION.cff author mapping must define non-empty 'name' or 'family-names'/'given-names', got {author!r}",
            )

        self.assertIsInstance(cff["keywords"], list)
        self.assertGreaterEqual(len(cff["keywords"]), 1)
        for kw in cff["keywords"]:
            self.assertIsInstance(kw, str)
            self.assertTrue(kw.strip(), "CITATION.cff keywords entries must be non-empty strings.")

        cargo_pkg = load_workspace_package(cargo_path)
        self.assertEqual(
            cff["version"],
            cargo_pkg.get("version"),
            "CITATION.cff version must match Cargo.toml [workspace.package].version.",
        )

        cargo_license = cargo_pkg.get("license", "")
        expected_licenses = {part.strip() for part in cargo_license.split(" OR ") if part.strip()}
        cff_licenses_raw = cff["license"]
        if len(expected_licenses) > 1:
            self.assertIsInstance(
                cff_licenses_raw,
                list,
                "CITATION.cff license must be a YAML list when Cargo.toml specifies multiple licenses.",
            )
        if isinstance(cff_licenses_raw, list):
            for item in cff_licenses_raw:
                self.assertIsInstance(item, str, "CITATION.cff license entries must be strings.")
                self.assertTrue(item.strip(), "CITATION.cff license entries must be non-empty.")
                self.assertNotIn(
                    " OR ",
                    item,
                    f"CITATION.cff license entry must be a single SPDX identifier, not an expression: {item!r}",
                )
            actual_licenses = set(cff_licenses_raw)
        elif isinstance(cff_licenses_raw, str):
            self.assertNotIn(
                " OR ",
                cff_licenses_raw,
                f"CITATION.cff license must be a single SPDX identifier, not an expression: {cff_licenses_raw!r}",
            )
            actual_licenses = {cff_licenses_raw}
        else:
            self.fail(
                f"CITATION.cff license must be a string or list of strings, got {type(cff_licenses_raw).__name__}"
            )
        self.assertEqual(
            actual_licenses,
            expected_licenses,
            "CITATION.cff license set must match Cargo.toml [workspace.package].license.",
        )
        print(f"\n[PASS] CITATION.cff valid (CFF 1.2.0, version {cff['version']}, licenses {sorted(actual_licenses)}).")

    def test_gitattributes_pins_cff_eol_lf(self):
        """Verify .gitattributes pins *.cff / CITATION.cff to text eol=lf for Windows checkouts."""
        gitattributes_path = os.path.join(self.repo_root, ".gitattributes")
        self.assertTrue(os.path.isfile(gitattributes_path), ".gitattributes must exist at repository root.")
        with open(gitattributes_path, "r", encoding="utf-8") as f:
            lines = f.read().splitlines()
        cff_rules = [
            ln for ln in lines
            if not ln.lstrip().startswith("#")
            and re.match(r"^(?:\*\.cff|CITATION\.cff)\s+.*\beol=lf\b", ln.strip())
        ]
        self.assertTrue(
            cff_rules,
            ".gitattributes must pin *.cff (or CITATION.cff) with text eol=lf.",
        )
        out = subprocess.check_output(
            ["git", "check-attr", "text", "eol", "--", "CITATION.cff"],
            cwd=self.repo_root,
            text=True,
        )
        self.assertIn("text: set", out)
        self.assertIn("eol: lf", out)

    def test_no_real_machine_names_in_tracked_files(self):
        """Refuse unlisted Windows DESKTOP-/LAPTOP- + 7 alnum and macOS <name>s-MacBook names."""
        violations = scan_files_for_machine_names(self.repo_root)
        details = "\n".join(
            f"  {rel}:{line_no}: {token}" for rel, line_no, token in violations
        )
        self.assertEqual(
            violations,
            [],
            f"Found unlisted machine hostname(s) in tracked files:\n{details}",
        )
        print("\n[PASS] Verified tracked files contain no unlisted machine hostnames.")

    def test_outgoing_diff_does_not_contain_local_hostname(self):
        """Compare outgoing git diff against this machine's hostname without writing it anywhere."""
        leaks = check_diff_against_local_hostname(self.repo_root)
        self.assertEqual(leaks, [], format_hostname_leak_error(leaks))

    def test_machine_name_detector_refuses_unlisted_invented_names(self):
        """Verify invented hostnames off the allowlist are caught while synthetic examples pass."""
        # Build unlisted synthetic names dynamically so this test file stays clean under the scanner.
        unlisted_desktop = "DESKTOP" + "-ZZ99YY1"
        unlisted_laptop = "LAPTOP" + "-QX12RT9"
        unlisted_lower = "desktop" + "-ab12cd9"
        unlisted_mac = "Jordan" + "s-MacBook-Air"
        unlisted_mac_bare = "Taylor" + "s-MacBook"
        unlisted_mac_vi = "MacBook-Air-" + "cua" + "-Minh"
        unlisted_mac_fr = "MacBook-Pro-" + "de" + "-Claire"

        allowed_text = "\n".join([
            "worker=worker-DESKTOP-AB12CD3 slot=DESKTOP-AB12CD3_0",
            "other=DESKTOP-EF45GH6.local mdns=Alexs-MacBook-Pro.local:8088",
            "ordinary labels: desktop-healthy laptop-battery-worker MacBook-Pro DESKTOP-123",
        ])
        self.assertEqual(find_machine_name_violations_in_text(allowed_text), [])

        bad_text = "\n".join([
            f"win={unlisted_desktop}",
            f"lap={unlisted_laptop}",
            f"low={unlisted_lower}",
            f"mac={unlisted_mac}.local",
            f"bare={unlisted_mac_bare}",
            f"vi={unlisted_mac_vi}.local",
            f"fr={unlisted_mac_fr}",
        ])
        hits = find_machine_name_violations_in_text(bad_text)
        found_tokens = [token for _, token in hits]
        self.assertEqual(
            found_tokens,
            [
                unlisted_desktop,
                unlisted_laptop,
                unlisted_lower,
                unlisted_mac,
                unlisted_mac_bare,
                unlisted_mac_vi,
                unlisted_mac_fr,
            ],
        )

        # Generic machine hostnames (e.g. "worker", "master", "debian") are skipped so everyday
        # repo diffs do not trip on common words.
        self.assertEqual(
            local_hostname_candidates(
                ["worker", "master", "server", "desktop", "laptop", "debian", "fedora", "docker"]
            ),
            [],
        )

        # End-to-end file scan refuses an unlisted invented name written to a temporary file.
        with tempfile.TemporaryDirectory() as tmpdir:
            sample_path = os.path.join(tmpdir, "sample_report.md")
            with open(sample_path, "w", encoding="utf-8") as f:
                f.write(f"Observed on {unlisted_desktop} and {unlisted_mac}\n")
            file_hits = scan_files_for_machine_names(tmpdir, file_paths=[sample_path])
            self.assertEqual(
                [(rel, ln, tok) for rel, ln, tok in file_hits],
                [
                    ("sample_report.md", 1, unlisted_desktop),
                    ("sample_report.md", 1, unlisted_mac),
                ],
            )

        # Diff check catches an added machine hostname (including .local short form), ignores
        # removed lines, and never includes the hostname in its formatted error output.
        synthetic_host = "workstation-qx74"
        candidates = local_hostname_candidates([f"{synthetic_host}.local"])
        self.assertIn(synthetic_host, candidates)
        diff_sample = "\n".join([
            "diff --git a/docs/note.md b/docs/note.md",
            "--- a/docs/note.md",
            "+++ b/docs/note.md",
            "@@ -1,2 +1,3 @@",
            f"-removed old line mentioning {synthetic_host}",
            " unchanged line",
            f"+added line mentioning {synthetic_host.upper()}.local",
            "+clean line",
        ])
        leaks = find_hostname_leaks_in_diff(diff_sample, candidates)
        self.assertEqual(leaks, [("docs/note.md", 2)])
        err_msg = format_hostname_leak_error(leaks)
        self.assertIn("docs/note.md:2", err_msg)
        self.assertNotIn(synthetic_host, err_msg.lower())

        # End-to-end git diff collection in a scratch repository catches a staged/committed
        # hostname leak without printing the hostname.
        with tempfile.TemporaryDirectory() as git_tmp:
            env = {
                **os.environ,
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.invalid",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.invalid",
            }
            subprocess.check_call(
                ["git", "init", "-q"], cwd=git_tmp, env=env, stdout=subprocess.DEVNULL
            )
            note = os.path.join(git_tmp, "report.md")
            with open(note, "w", encoding="utf-8") as f:
                f.write("initial clean line\n")
            subprocess.check_call(["git", "add", "report.md"], cwd=git_tmp, env=env)
            subprocess.check_call(["git", "commit", "-q", "-m", "base"], cwd=git_tmp, env=env)
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=git_tmp, text=True
            ).strip()
            with open(note, "a", encoding="utf-8") as f:
                f.write(f"leaked host {synthetic_host}\n")
            subprocess.check_call(["git", "add", "report.md"], cwd=git_tmp, env=env)
            subprocess.check_call(["git", "commit", "-q", "-m", "leak"], cwd=git_tmp, env=env)
            collected = collect_outgoing_diff(git_tmp, base_ref=base_sha)
            git_leaks = find_hostname_leaks_in_diff(collected, candidates)
            self.assertEqual(git_leaks, [("report.md", 2)])
            self.assertNotIn(synthetic_host, format_hostname_leak_error(git_leaks).lower())


def _run_push_diff_cli(argv):
    base_ref = None
    if "--base-ref" in argv:
        idx = argv.index("--base-ref")
        if idx + 1 >= len(argv):
            sys.stderr.write("--base-ref requires an argument\n")
            return 2
        base_ref = argv[idx + 1]
    leaks = check_diff_against_local_hostname(REPO_ROOT, base_ref=base_ref)
    if leaks:
        sys.stderr.write(format_hostname_leak_error(leaks) + "\n")
        return 1
    return 0


if __name__ == '__main__':
    if "--check-push-diff" in sys.argv[1:]:
        sys.exit(_run_push_diff_cli(sys.argv[1:]))
    unittest.main()
