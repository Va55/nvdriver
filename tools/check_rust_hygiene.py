#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline kernel-Rust hygiene checker for AGENTS.md §1.6 and §4.

Checks production code under `src/nvidia/src/` and `src/nvidia/kernel/`
(excluding `*_tests.rs` files and `#[cfg(test)]` items/modules):
  - `safety` (§1.6): every `unsafe {` block requires a non-empty `// SAFETY:`
    (or `/* SAFETY: ... */`) comment immediately above it (allowing contiguous
    comments and `#[...]` attributes between them).
  - `banned` (§4): flags `memcpy`/`memset`/`memcmp`-lowering patterns
    (`copy_from_slice`, `clone_from_slice`, `.fill(`, `from_le_bytes`,
    `to_le_bytes`, `black_box`, `starts_with`, `ends_with`, string-literal
    comparisons `== "..."` / `!= "..."`, and string-literal match arms
    `"..." =>`), plus repeated `unsafe extern "C"` blocks in the same file.
    Suppress an intentional hit with a non-empty written reason on the same or
    immediately preceding line: `// hygiene-allow: <reason>` or
    `// stock divergence SD-<n>`.
"""
from __future__ import annotations

import argparse
from collections import Counter
from collections.abc import Callable
from dataclasses import asdict, dataclass, field
import json
from pathlib import Path
import os
import re
import subprocess
import sys
import tempfile
from typing import TextIO

DEFAULT_ROOTS = ("src/nvidia/src", "src/nvidia/kernel")

BANNED_PATTERNS: tuple[tuple[str, re.Pattern[str], str], ...] = (
    ("copy_from_slice", re.compile(r"\bcopy_from_slice\b"), "use le::idx::copy"),
    ("clone_from_slice", re.compile(r"\bclone_from_slice\b"), "use le::idx::copy"),
    ("fill", re.compile(r"\.\s*fill\s*\("), "use le::idx::zero or explicit loop"),
    ("from_le_bytes", re.compile(r"\bfrom_le_bytes\b"), "use nv_rs_core::le helpers"),
    ("to_le_bytes", re.compile(r"\bto_le_bytes\b"), "use nv_rs_core::le helpers"),
    ("black_box", re.compile(r"\bblack_box\b"), "avoid black_box in kernel object"),
    ("starts_with", re.compile(r"\bstarts_with\b"), "use le::idx::eq on prefix slice"),
    ("ends_with", re.compile(r"\bends_with\b"), "use le::idx::eq on suffix slice"),
    (
        "str_eq",
        re.compile(r'(?:"#*)\s*(?:==|!=)'),
        "use le::idx::eq instead of string/slice equality",
    ),
    (
        "str_match",
        re.compile(r'"#*\s*=>'),
        "use an if chain over le::idx::eq instead of string match arms",
    ),
)

_ALLOW_LINE_RE = re.compile(r"//\s*hygiene-allow:\s*\S+")
_ALLOW_BLOCK_RE = re.compile(r"/\*\s*hygiene-allow:\s*(.*?)\*/", re.DOTALL)
_DIVERGENCE_CORE = r"stock\s+divergence\s+SD-[1-9]\d*(?-i:[a-z]?)\b"
_DIVERGENCE_RE = re.compile(rf"(?://|/\*)\s*{_DIVERGENCE_CORE}", re.IGNORECASE)
_SAFETY_LINE_RE = re.compile(r"//\s*SAFETY:\s*\S+")
_SAFETY_BLOCK_RE = re.compile(r"/\*\s*(?:\*\s*)?SAFETY:\s*(.*?)\*/", re.DOTALL)
_UNSAFE_BLOCK_RE = re.compile(r"(?<!r#)\bunsafe\s*\{")
_UNSAFE_EXTERN_RE = re.compile(r'(?<!r#)\bunsafe\s+extern\s+"[^"]*"\s*\{')
_HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
_GUARDED_STR_MATCH_START_RE = re.compile(r'"#*\s*\bif\b')


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    rule: str
    check: str
    message: str


def is_production_rust_path(rel_path: str) -> bool:
    norm = os.path.normpath(rel_path)
    if os.sep == "\\":
        norm = norm.replace("\\", "/")
    if norm.startswith("./"):
        norm = norm[2:]
    if norm.startswith("../") or norm == "..":
        return False
    if not norm.endswith(".rs") or norm.endswith("_tests.rs"):
        return False
    return any(norm.startswith(f"{root}/") for root in DEFAULT_ROOTS)


def _raw_string_hashes(src: str, idx: int) -> int | None:
    """If src[idx:] starts with r#*" (caller already handled optional 'b' prefix), return hash count."""
    n = len(src)
    if idx >= n or src[idx] != "r":
        return None
    j = idx + 1
    while j < n and src[j] == "#":
        j += 1
    if j < n and src[j] == '"':
        return j - (idx + 1)
    return None


def _scan_escaped_string(src: str, out: list[str], quote_idx: int) -> int:
    """Mask an escaped string starting at `"` and return index past closing quote."""
    n = len(src)
    out[quote_idx] = '"'
    i = quote_idx + 1
    while i < n:
        c = src[i]
        if c == "\\":
            if i + 1 < n and src[i + 1] == "\n":
                out[i + 1] = "\n"
            i += 2
            continue
        if c == "\n":
            out[i] = "\n"
            i += 1
            continue
        if c == '"':
            out[i] = '"'
            return i + 1
        i += 1
    return i


def _scan_raw_string(src: str, out: list[str], r_idx: int, hashes: int) -> int:
    """Mask a raw string starting at `r` and return index past closing delimiter."""
    n = len(src)
    out[r_idx] = "r"
    for k in range(hashes):
        out[r_idx + 1 + k] = "#"
    qpos = r_idx + 1 + hashes
    out[qpos] = '"'
    i = qpos + 1
    closing = '"' + ("#" * hashes)
    while i < n:
        if src.startswith(closing, i):
            out[i] = '"'
            for k in range(hashes):
                out[i + 1 + k] = "#"
            return i + len(closing)
        if src[i] == "\n":
            out[i] = "\n"
        i += 1
    return i


def mask_comments_and_strings(src: str) -> tuple[str, list[tuple[int, int, str]]]:
    """Return `(masked_src, comment_spans)` preserving length and newlines.

    Comments are replaced with spaces. String literal interiors are replaced
    with spaces while keeping outer `"` delimiters so string-comparison checks
    see real delimiters without matching text inside literals.
    """
    n = len(src)
    out = [" "] * n
    comments: list[tuple[int, int, str]] = []
    i = 0

    while i < n:
        ch = src[i]
        # Line comment
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            start = i
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            comments.append((start, i, "line"))
            continue

        # Nested block comment
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            start = i
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "\n":
                    out[i] = "\n"
                    i += 1
                elif src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            comments.append((start, i, "block"))
            continue

        # Byte / C / raw byte / raw C string literal (must not match inside an identifier)
        prev_is_ident = i > 0 and (src[i - 1].isalnum() or src[i - 1] == "_")
        if not prev_is_ident and ch in ("b", "c") and i + 1 < n:
            if src[i + 1] == '"':
                out[i] = ch
                i = _scan_escaped_string(src, out, i + 1)
                continue
            if ch == "b" and src[i + 1] == "'":
                out[i] = "b"
                j = _skip_char_literal(src, i + 1)
                if j is not None:
                    out[i + 1] = "'"
                    out[j - 1] = "'"
                    i = j
                    continue
            hashes = _raw_string_hashes(src, i + 1)
            if hashes is not None:
                out[i] = ch
                i = _scan_raw_string(src, out, i + 1, hashes)
                continue

        # Raw string literal r"..." / r#"..."#
        if not prev_is_ident and ch == "r":
            hashes = _raw_string_hashes(src, i)
            if hashes is not None:
                i = _scan_raw_string(src, out, i, hashes)
                continue

        # Normal string literal "..."
        if ch == '"':
            i = _scan_escaped_string(src, out, i)
            continue

        # Char literal vs lifetime
        if ch == "'":
            j = _skip_char_literal(src, i)
            if j is not None:
                out[i] = "'"
                out[j - 1] = "'"
                i = j
                continue

        out[i] = ch
        i += 1

    return "".join(out), comments


def _skip_char_literal(src: str, idx: int) -> int | None:
    """Return index past closing quote if src[idx:] is a char literal, else None (lifetime)."""
    n = len(src)
    if idx + 2 >= n or src[idx] != "'":
        return None
    nxt = src[idx + 1]
    if nxt == "\\":
        i = idx + 2
        if i >= n:
            return None
        if src[i] == "x":
            i += 3
        elif src[i] == "u" and i + 1 < n and src[i + 1] == "{":
            close = src.find("}", i + 2)
            if close == -1:
                return None
            i = close + 1
        else:
            i += 1
        if i < n and src[i] == "'":
            return i + 1
        return None
    if nxt != "'" and nxt != "\n" and src[idx + 2] == "'":
        return idx + 3
    return None


_IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")


def _is_rust_ident_start(ch: str) -> bool:
    if ch.isascii():
        return ch.isalpha() or ch == "_"
    return ch.isidentifier()


def _is_rust_ident_continue(ch: str) -> bool:
    if ch.isascii():
        return ch.isalnum() or ch == "_"
    return ("a" + ch).isidentifier()


def _match_rust_ident(text: str, idx: int) -> int | None:
    """Return end offset of a Rust identifier (with optional `r#` prefix) at `idx`, or None."""
    n = len(text)
    i = idx
    if text[i : i + 2] == "r#":
        i += 2
    if i >= n or not _is_rust_ident_start(text[i]):
        return None
    i += 1
    while i < n and _is_rust_ident_continue(text[i]):
        i += 1
    return i


def _scan_rust_ident_backward(text: str, end: int) -> tuple[int, int, bool] | None:
    """Return `(word_start, full_start, is_raw)` for a Rust identifier ending at `end`, or None."""
    p = end - 1
    while p >= 0 and _is_rust_ident_continue(text[p]):
        p -= 1
    word_start = p + 1
    if word_start >= end or not _is_rust_ident_start(text[word_start]):
        return None
    if (
        word_start >= 2
        and text[word_start - 2 : word_start] == "r#"
        and (word_start == 2 or not _is_rust_ident_continue(text[word_start - 3]))
    ):
        return word_start, word_start - 2, True
    return word_start, word_start, False


def _ends_with_rust_keyword(text: str, end: int, kw: str) -> bool:
    """Return True if `text[:end]` ends with unescaped Rust keyword `kw`."""
    ident = _scan_rust_ident_backward(text, end)
    return ident is not None and not ident[2] and text[ident[0] : end] == kw


def _skip_rust_label_prefix(masked: str, idx: int) -> int:
    """Skip an optional Rust loop label `'label:` (including Unicode combining marks)."""
    n = len(masked)
    if idx >= n or masked[idx] != "'":
        return idx
    i = _match_rust_ident(masked, idx + 1)
    if i is None:
        return idx
    while i < n and masked[i].isspace():
        i += 1
    if i < n and masked[i] == ":" and not (i + 1 < n and masked[i + 1] == ":"):
        i += 1
        while i < n and masked[i].isspace():
            i += 1
        return i
    return idx


def _skip_rust_item_header(masked: str, idx: int) -> tuple[str, int] | None:
    """If `masked[idx:]` starts a Rust item header, return `(keyword, end_offset)`."""
    n = len(masked)
    i = idx
    item_keywords = {"fn", "struct", "enum", "trait", "impl", "union", "mod", "type"}
    while i < n:
        while i < n and masked[i].isspace():
            i += 1
        m = _IDENT_RE.match(masked, i)
        if not m:
            return None
        tok = m.group(0)
        i = m.end()
        if tok == "pub":
            while i < n and masked[i].isspace():
                i += 1
            if i < n and masked[i] == "(":
                i = _find_matching_delim(masked, i, "(", ")") + 1
            continue
        if tok == "extern":
            while i < n and masked[i].isspace():
                i += 1
            if i < n and masked[i] == '"':
                close_q = masked.find('"', i + 1)
                if close_q != -1:
                    i = close_q + 1
            continue
        if tok in ("async", "unsafe", "default", "const"):
            continue
        if tok in item_keywords:
            if tok == "fn":
                p = i
                while p < n and masked[p].isspace():
                    p += 1
                if _match_rust_ident(masked, p) is None:
                    return None
            return tok, i
        return None
    return None


def _skip_rust_item_prefix(masked: str, idx: int) -> str | None:
    header = _skip_rust_item_header(masked, idx)
    return header[0] if header is not None else None


def _is_mod_open_before_brace(prod: str, brace_idx: int) -> bool:
    p = brace_idx - 1
    while p >= 0 and prod[p].isspace():
        p -= 1
    if p < 0:
        return False
    ident = _scan_rust_ident_backward(prod, p + 1)
    if ident is None:
        return False
    _, full_start, _ = ident
    q = full_start - 1
    if q < 0 or not prod[q].isspace():
        return False
    while q >= 0 and prod[q].isspace():
        q -= 1
    return _ends_with_rust_keyword(prod, q + 1, "mod")


def _collect_extern_c_by_module(src: str, prod: str) -> dict[int, list[int]]:
    """Group `unsafe extern "C" {` line numbers by enclosing Rust module ID."""
    matches = [
        (m.start(), _line_of(prod, m.start()))
        for m in _UNSAFE_EXTERN_RE.finditer(prod)
        if '"C"' in src[m.start() : m.end()]
    ]
    if not matches:
        return {}
    by_mod: dict[int, list[int]] = {}
    mod_stack: list[int] = [0]
    brace_is_mod: list[bool] = []
    mi = 0
    num_matches = len(matches)
    for i, ch in enumerate(prod):
        while mi < num_matches and matches[mi][0] == i:
            by_mod.setdefault(mod_stack[-1], []).append(matches[mi][1])
            mi += 1
        if mi >= num_matches:
            break
        if ch == "{":
            if _is_mod_open_before_brace(prod, i):
                mod_stack.append(i)
                brace_is_mod.append(True)
            else:
                brace_is_mod.append(False)
        elif ch == "}":
            if brace_is_mod:
                if brace_is_mod.pop() and len(mod_stack) > 1:
                    mod_stack.pop()
    return by_mod


def _find_matching_delim(masked: str, start: int, open_ch: str, close_ch: str) -> int:
    depth = 0
    n = len(masked)
    i = start
    while i < n:
        c = masked[i]
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return n


def _is_generic_param_open(masked: str, idx: int) -> bool:
    """Return True if `<` at `idx` immediately opens a generic parameter or turbofish list."""
    p = idx - 1
    while p >= 0 and masked[p].isspace():
        p -= 1
    if p >= 1 and masked[p - 1 : p + 1] == "::":
        return True
    if p < 0:
        return False
    ident = _scan_rust_ident_backward(masked, p + 1)
    if ident is None:
        return False
    word_start, full_start, is_raw = ident
    word = masked[word_start : p + 1]
    if not is_raw and word in ("impl", "for"):
        return True
    q = full_start - 1
    while q >= 0 and masked[q].isspace():
        q -= 1
    if q < 0:
        return False
    prev_ident = _scan_rust_ident_backward(masked, q + 1)
    if prev_ident is None:
        return False
    prev_word_start, _, prev_is_raw = prev_ident
    prev_word = masked[prev_word_start : q + 1]
    return (not prev_is_raw) and prev_word in (
        "fn",
        "struct",
        "enum",
        "trait",
        "union",
        "type",
    )


def _is_for_lifetime_binder(masked: str, idx: int) -> bool:
    """Return True if `masked[idx:]` after `for` is a `for<...>` lifetime binder (not a loop)."""
    n = len(masked)
    p = idx
    while p < n and masked[p].isspace():
        p += 1
    if p >= n or masked[p] != "<":
        return False
    depth = 1
    q = p + 1
    while q < n and depth > 0:
        ch = masked[q]
        if ch == "[":
            q = _find_matching_delim(masked, q, "[", "]") + 1
            continue
        if ch == "<":
            depth += 1
        elif ch == ">":
            depth -= 1
        q += 1
    if depth != 0:
        return False
    while q < n and masked[q].isspace():
        q += 1
    return not masked.startswith("::", q)


def _find_annotated_item_end(
    masked: str, start: int, *, in_generic_param: bool = False
) -> int:
    """Return the end offset of the item/field/statement starting at `start`."""
    n = len(masked)
    j = start
    while j < n:
        while j < n and masked[j].isspace():
            j += 1
        if j < n and masked[j] == "#":
            nb = j + 1
            while nb < n and masked[nb].isspace():
                nb += 1
            if nb < n and masked[nb] == "[":
                j = _find_matching_delim(masked, nb, "[", "]") + 1
                continue
        break
    # Items (fn/struct/enum/trait/impl/union/mod/type) never end at `,`.
    # Track `<...>` depth for both items (to skip braced const-generic
    # defaults) and fields/variants/arms (for `,` and braced const generics);
    # control-flow statements (`if`/`while`/`match`/`for`) still end at `{`.
    is_item = _skip_rust_item_prefix(masked, j) is not None
    head_start = _skip_rust_label_prefix(masked, j)
    m_head = _IDENT_RE.match(masked, head_start)
    head_kw = m_head.group(0) if (not is_item and m_head is not None) else None
    is_control_flow = head_kw in {"if", "while", "match", "for"}
    if head_kw == "for" and m_head is not None and _is_for_lifetime_binder(masked, m_head.end()):
        is_control_flow = False
    in_pattern = is_control_flow and head_kw == "for"
    prev_starts_expr = is_control_flow and head_kw in {"if", "while", "match"}
    prev_was_colon2 = False
    paren = 0
    brack = 0
    angle = 0
    item_end = n
    k = m_head.end() if is_control_flow and m_head is not None else j
    while k < n:
        c = masked[k]
        nxt = masked[k + 1] if k + 1 < n else ""
        if c == "(":
            paren += 1
        elif c == ")" and paren > 0:
            paren -= 1
            if paren == 0 and brack == 0:
                prev_starts_expr = False
                prev_was_colon2 = False
        elif c == "[":
            brack += 1
        elif c == "]" and brack > 0:
            brack -= 1
            if paren == 0 and brack == 0:
                prev_starts_expr = False
                prev_was_colon2 = False
        elif paren == 0 and brack == 0:
            if c in ")]":
                item_end = k
                break
            if is_control_flow and c.isspace():
                k += 1
                continue
            if c == ":" and nxt == ":":
                if is_control_flow:
                    prev_was_colon2 = True
                    prev_starts_expr = False
                k += 2
                continue
            if c == "-" and nxt == ">":
                prev_was_colon2 = False
                k += 2
                continue
            if c == "=" and nxt == ">":
                angle = 0
                prev_was_colon2 = False
                k += 2
                continue
            if c == "<" and nxt in ("<", "="):
                prev_starts_expr = True
                prev_was_colon2 = False
                k += 2
                continue
            if c == ">" and nxt == "=" and angle == 0 and not in_generic_param:
                prev_starts_expr = True
                prev_was_colon2 = False
                k += 2
                continue
            if c == ">" and nxt == ">" and angle == 0 and not in_generic_param:
                prev_starts_expr = True
                prev_was_colon2 = False
                k += 2
                continue
            if c == "<":
                if is_control_flow:
                    if prev_was_colon2 or angle > 0 or prev_starts_expr:
                        angle += 1
                    prev_starts_expr = True
                    prev_was_colon2 = False
                    k += 1
                    continue
                angle += 1
            elif c == ">" and angle > 0:
                angle -= 1
                if is_control_flow:
                    prev_starts_expr = False
                    prev_was_colon2 = False
                k += 1
                continue
            elif c == ">" and in_generic_param:
                item_end = k
                break
            if is_control_flow:
                if (c, nxt) in {("=", "="), ("!", "="), ("&", "&"), ("|", "|")}:
                    prev_starts_expr = True
                    prev_was_colon2 = False
                    k += 2
                    continue
                if c == "=":
                    in_pattern = False
                    prev_starts_expr = True
                    prev_was_colon2 = False
                    k += 1
                    continue
                if c == "." and nxt == ".":
                    prev_starts_expr = False
                    prev_was_colon2 = False
                    k += 2
                    continue
                ident_end = _match_rust_ident(masked, k)
                if ident_end is not None:
                    tok = masked[k:ident_end]
                    if tok == "let" and head_kw in {"if", "while"}:
                        in_pattern = True
                        prev_starts_expr = False
                    elif tok == "in" and head_kw == "for":
                        in_pattern = False
                        prev_starts_expr = True
                    elif tok in {"unsafe", "async", "const", "move"}:
                        prev_starts_expr = True
                    else:
                        prev_starts_expr = False
                    prev_was_colon2 = False
                    k = ident_end
                    continue
        if paren == 0 and brack == 0:
            if c == ";":
                item_end = k + 1
                break
            if c == "," and not is_item and not is_control_flow and angle == 0:
                item_end = k + 1
                break
            if c == "}":
                # Tail expression or last field/arm before enclosing block closes.
                item_end = k
                break
            if c == "{":
                brace_end = _find_matching_delim(masked, k, "{", "}")
                if is_control_flow and (in_pattern or prev_starts_expr or angle > 0):
                    prev_starts_expr = False
                    prev_was_colon2 = False
                    k = brace_end + 1 if brace_end < n else n
                    continue
                if (angle > 0 or in_generic_param) and not is_control_flow:
                    k = brace_end + 1 if brace_end < n else n
                    continue
                item_end = brace_end + 1 if brace_end < n else n
                break
            if is_control_flow:
                if c in "+-*/%!&|^,:" or c == ">":
                    prev_starts_expr = True
                else:
                    prev_starts_expr = False
                prev_was_colon2 = False
        k += 1
    if not is_item and m_head is not None and m_head.group(0) == "if":
        p = item_end
        while p < n and masked[p].isspace():
            p += 1
        m_else = _IDENT_RE.match(masked, p)
        if m_else is not None and m_else.group(0) == "else":
            q = m_else.end()
            while q < n and masked[q].isspace():
                q += 1
            if q < n and masked[q] == "{":
                eb = _find_matching_delim(masked, q, "{", "}")
                item_end = eb + 1 if eb < n else n
            else:
                m_if = _IDENT_RE.match(masked, q)
                if m_if is not None and m_if.group(0) == "if":
                    item_end = _find_annotated_item_end(masked, q)
    return item_end


def _unwrap_cfg_call(expr: str, name: str) -> str | None:
    """If `expr` is `name(...)` with balanced outer parentheses, return the inner argument text."""
    expr = expr.strip()
    if not expr.startswith(name) or not expr.endswith(")"):
        return None
    open_paren = len(name)
    while open_paren < len(expr) and expr[open_paren].isspace():
        open_paren += 1
    if open_paren >= len(expr) or expr[open_paren] != "(":
        return None
    depth = 0
    for idx in range(open_paren, len(expr)):
        ch = expr[idx]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return expr[open_paren + 1 : -1] if idx == len(expr) - 1 else None
            if depth < 0:
                return None
    return None


def _split_cfg_args(inner: str) -> list[str] | None:
    """Split top-level comma-separated cfg predicate arguments; allow one trailing comma."""
    inner = inner.strip()
    if not inner:
        return []
    args: list[str] = []
    depth = 0
    start = 0
    for idx, ch in enumerate(inner):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth < 0:
                return None
        elif ch == "," and depth == 0:
            args.append(inner[start:idx].strip())
            start = idx + 1
    if depth != 0:
        return None
    tail = inner[start:].strip()
    if tail:
        args.append(tail)
    if any(not arg for arg in args):
        return None
    return args


_MAX_CFG_DEPTH = 64
_CFG_STR_VALUE_RE = re.compile(r'"\s*"|r(#*)"\s*"\1')


def _is_valid_cfg_leaf(expr: str) -> bool:
    """Return True iff masked `expr` is a valid Rust cfg leaf without collapsing token boundaries."""
    expr = expr.strip()
    end = _match_rust_ident(expr, 0)
    if end is None or expr[:end] in ("_", "r#_"):
        return False
    rest = expr[end:].strip()
    if not rest:
        return True
    if not rest.startswith("="):
        return False
    return _CFG_STR_VALUE_RE.fullmatch(rest[1:].strip()) is not None


def _cfg_predicate_implies_test(expr: str, depth: int = 0) -> bool | None:
    """Return True if `expr` implies `#[cfg(test)]`, False if valid non-test, or None if malformed/too deep."""
    expr = expr.strip()
    if depth > _MAX_CFG_DEPTH or not expr:
        return None
    if expr == "test":
        return True
    for comb_name, is_all in (("all", True), ("any", False)):
        inner = _unwrap_cfg_call(expr, comb_name)
        if inner is not None:
            args = _split_cfg_args(inner)
            if args is None:
                return None
            results = [_cfg_predicate_implies_test(arg, depth + 1) for arg in args]
            if any(r is None for r in results):
                return None
            return any(results) if is_all else (bool(results) and all(results))
    not_inner = _unwrap_cfg_call(expr, "not")
    if not_inner is not None:
        args = _split_cfg_args(not_inner)
        if args is None or len(args) != 1:
            return None
        if _cfg_predicate_implies_test(args[0], depth + 1) is None:
            return None
        return False
    if not _is_valid_cfg_leaf(expr):
        return None
    return False


def _cfg_attr_implies_test(attr_body: str) -> bool:
    """Return True iff masked `attr_body` is a valid test-only `cfg(...)` attribute."""
    inner = _unwrap_cfg_call(attr_body, "cfg")
    if inner is None:
        return False
    args = _split_cfg_args(inner)
    if args is None or len(args) != 1:
        return False
    return _cfg_predicate_implies_test(args[0]) is True


def mask_cfg_test_items(masked: str) -> str:
    """Blank out test-only `#[cfg(...)]` items and `#![cfg(...)]` remainders while preserving newlines."""
    n = len(masked)
    chars = list(masked)
    i = 0

    def blank(lo: int, hi: int) -> None:
        for k in range(lo, min(hi, n)):
            if chars[k] != "\n":
                chars[k] = " "

    brace_stack: list[int] = []
    delim_stack: list[tuple[str, int]] = []
    while i < n:
        c = chars[i]
        nxt = chars[i + 1] if i + 1 < n else ""
        if c == "{":
            brace_stack.append(i)
            delim_stack.append(("{", i))
            i += 1
            continue
        if c == "}":
            while delim_stack and delim_stack[-1][0] == "<":
                delim_stack.pop()
            if delim_stack and delim_stack[-1][0] == "{":
                delim_stack.pop()
            if brace_stack:
                brace_stack.pop()
            i += 1
            continue
        if c == "(":
            delim_stack.append(("(", i))
            i += 1
            continue
        if c == ")":
            while delim_stack and delim_stack[-1][0] == "<":
                delim_stack.pop()
            if delim_stack and delim_stack[-1][0] == "(":
                delim_stack.pop()
            i += 1
            continue
        if c == "[":
            delim_stack.append(("[", i))
            i += 1
            continue
        if c == "]":
            while delim_stack and delim_stack[-1][0] == "<":
                delim_stack.pop()
            if delim_stack and delim_stack[-1][0] == "[":
                delim_stack.pop()
            i += 1
            continue
        if c == ";":
            while delim_stack and delim_stack[-1][0] == "<":
                delim_stack.pop()
            i += 1
            continue
        if c in ("-", "=") and nxt == ">":
            i += 2
            continue
        if c == "<":
            if nxt in ("<", "=") and not (delim_stack and delim_stack[-1][0] == "<"):
                i += 2
                continue
            if (delim_stack and delim_stack[-1][0] == "<") or _is_generic_param_open(masked, i):
                delim_stack.append(("<", i))
            i += 1
            continue
        if c == ">":
            if delim_stack and delim_stack[-1][0] == "<":
                delim_stack.pop()
            i += 1
            continue
        if c == "#" and i + 1 < n:
            inner = False
            bracket = i + 1
            while bracket < n and chars[bracket].isspace():
                bracket += 1
            if bracket < n and chars[bracket] == "!":
                inner = True
                bracket += 1
                while bracket < n and chars[bracket].isspace():
                    bracket += 1
            if bracket < n and chars[bracket] == "[":
                end_attr = _find_matching_delim(masked, bracket, "[", "]")
                attr_body = masked[bracket + 1 : end_attr]
                if _cfg_attr_implies_test(attr_body):
                    if inner:
                        if brace_stack:
                            scope_end = _find_matching_delim(masked, brace_stack[-1], "{", "}")
                            blank(i, scope_end)
                            i = scope_end
                            continue
                        blank(i, n)
                        break
                    in_generic_param = bool(delim_stack) and delim_stack[-1][0] == "<"
                    item_end = _find_annotated_item_end(
                        masked, end_attr + 1, in_generic_param=in_generic_param
                    )
                    blank(i, item_end)
                    i = item_end
                    continue
                i = end_attr + 1
                continue
        i += 1
    return "".join(chars)


def _line_of(src: str, offset: int) -> int:
    return src.count("\n", 0, offset) + 1


def _index_comments(
    src: str, comments: list[tuple[int, int, str]]
) -> tuple[dict[int, list[tuple[int, int, str]]], set[int]]:
    by_end: dict[int, list[tuple[int, int, str]]] = {}
    lines: set[int] = set()
    for s, e, kind in comments:
        start_ln = _line_of(src, s)
        end_ln = _line_of(src, e)
        by_end.setdefault(end_ln, []).append((s, e, kind))
        for ln in range(start_ln, end_ln + 1):
            lines.add(ln)
    return by_end, lines


def _comment_has_allow(body: str, kind: str) -> bool:
    if _DIVERGENCE_RE.search(body):
        return True
    if kind == "line":
        return bool(_ALLOW_LINE_RE.search(body))
    for match in _ALLOW_BLOCK_RE.finditer(body):
        if match.group(1).strip():
            return True
    return False


def _comment_has_safety(body: str, kind: str) -> bool:
    if kind == "line":
        return bool(_SAFETY_LINE_RE.search(body))
    for match in _SAFETY_BLOCK_RE.finditer(body):
        content = re.sub(r"^\s*\*\s*", "", match.group(1), flags=re.MULTILINE).strip()
        if content:
            return True
    return False


def _is_comment_only_span(
    src: str, masked_lines: list[str], start_offset: int, end_ln: int
) -> bool:
    """Return True if every line covered by `[start_offset, end_ln]` has no code."""
    start_ln = _line_of(src, start_offset)
    return all(not masked_lines[cln - 1].strip() for cln in range(start_ln, end_ln + 1))


def _has_allow_comment(
    src: str,
    masked_lines: list[str],
    comments_by_end: dict[int, list[tuple[int, int, str]]],
    lineno: int,
) -> bool:
    for s, e, kind in comments_by_end.get(lineno, ()):
        if _comment_has_allow(src[s:e], kind):
            return True
    prev_ln = lineno - 1
    if prev_ln >= 1 and not masked_lines[prev_ln - 1].strip():
        for s, e, kind in comments_by_end.get(prev_ln, ()):
            if _is_comment_only_span(src, masked_lines, s, prev_ln) and _comment_has_allow(
                src[s:e], kind
            ):
                return True
    return False


_PAREN_EQ_KEYWORDS = frozenset({"if", "while", "match", "return", "break", "else", "let", "in", "for"})
_STR_LITERAL_ONLY_RE = re.compile(r'^(?:[bc]?r#*"[ \n]*"#*|[bc]?"[ \n]*")$')
_PAREN_CLOSE_EQ_RE = re.compile(r"\)\s*(?:==|!=)")
_RHS_STR_EQ_START_RE = re.compile(
    r'(?:==|!=)\s*(?:\(\s*)*(?:(?P<raw>[bc]?r(?P<hashes>#*)")|(?P<plain>[bc]?"))'
)
_UNSAFE_KW_RE = re.compile(r"(?<!r#)\bunsafe\b")


_TYPE_MODIFIER_KEYWORDS = frozenset(
    {"const", "mut", "dyn", "impl", "unsafe", "extern", "fn", "for"}
)


def _scan_as_cast_chain(prod: str, idx: int) -> tuple[int, bool | None]:
    """Scan contiguous `as <Type>` casts from `idx`, returning `(end, last_is_ref_or_none)`."""
    n = len(prod)
    p = idx
    last_type = ""
    last_end = idx
    while True:
        while p < n and prod[p].isspace():
            p += 1
        end_as = _match_rust_ident(prod, p)
        if end_as is None or prod[p:end_as] != "as":
            break
        p = end_as
        while p < n and prod[p].isspace():
            p += 1
        type_start = p
        seen_atom = False
        while p < n:
            ch = prod[p]
            nxt = prod[p + 1] if p + 1 < n else ""
            if ch.isspace():
                p += 1
                continue
            if ch in "([<":
                close_ch = ")" if ch == "(" else ("]" if ch == "[" else ">")
                end_idx = _find_matching_delim(prod, p, ch, close_ch)
                if end_idx >= n:
                    p = n
                    break
                p = end_idx + 1
                seen_atom = True
                continue
            if ch == "-" and nxt == ">":
                p += 2
                seen_atom = False
                continue
            if ch in ";,)]}>{=!|^+-%?.":
                break
            if ch == "/" and nxt != "*":
                break
            if ch == "&" and (nxt == "&" or seen_atom):
                break
            if ch == "*" and seen_atom:
                break
            end_tok = _match_rust_ident(prod, p)
            if end_tok is not None:
                tok = prod[p:end_tok]
                if tok == "as" and seen_atom:
                    break
                if tok not in _TYPE_MODIFIER_KEYWORDS:
                    seen_atom = True
                p = end_tok
                continue
            p += 1
        rstripped = prod[type_start:p].rstrip()
        type_text = rstripped.lstrip()
        if not type_text:
            break
        last_type = type_text
        last_end = type_start + len(rstripped)
    if not last_type:
        return idx, None
    while last_type.startswith("(") and last_type.endswith(")"):
        if _find_matching_delim(last_type, 0, "(", ")") != len(last_type) - 1:
            break
        last_type = last_type[1:-1].strip()
    return last_end, last_type.startswith("&")


def _iter_rhs_str_eq_spans(prod: str) -> list[tuple[int, int]]:
    """Return `(start, end)` spans for right-hand string literal equality comparisons."""
    spans: list[tuple[int, int]] = []
    n = len(prod)
    for m in _RHS_STR_EQ_START_RE.finditer(prod):
        open_parens = prod[m.start() : m.end()].count("(")
        hashes = m.group("hashes")
        closing = '"' + ("#" * len(hashes)) if hashes is not None else '"'
        pos = m.end()
        while pos < n and prod[pos] in (" ", "\n"):
            pos += 1
        if not prod.startswith(closing, pos):
            continue
        pos += len(closing)
        rem_parens = open_parens
        is_str_ref = True
        rejected = False
        while True:
            p = pos
            while p < n and prod[p].isspace():
                p += 1
            is_member_access = p < n and prod[p] == "." and not prod.startswith("..", p)
            if p < n and (is_member_access or prod[p] in ("[", "(") or prod.startswith("::", p)):
                rejected = True
                break
            cast_end, cast_is_ref = _scan_as_cast_chain(prod, p)
            if cast_is_ref is not None:
                pos = cast_end
                is_str_ref = cast_is_ref
                continue
            if rem_parens == 0:
                break
            if p >= n or prod[p] != ")":
                rejected = True
                break
            pos = p + 1
            rem_parens -= 1
        if rejected or not is_str_ref:
            continue
        spans.append((m.start(), pos))
    return spans


def _iter_guarded_str_match_spans(prod: str) -> list[tuple[int, int]]:
    """Return `(start, end)` spans for guarded string-literal match arms (including braced guards)."""
    spans: list[tuple[int, int]] = []
    n = len(prod)
    for m in _GUARDED_STR_MATCH_START_RE.finditer(prod):
        p = m.end()
        while p < n:
            ch = prod[p]
            if ch in "([{":
                close_ch = ")" if ch == "(" else ("]" if ch == "[" else "}")
                end_idx = _find_matching_delim(prod, p, ch, close_ch)
                if end_idx >= n:
                    break
                p = end_idx + 1
                continue
            if ch in ";)]}":
                break
            if ch == "=" and p + 1 < n and prod[p + 1] == ">":
                spans.append((m.start(), p + 2))
                break
            p += 1
    return spans


def _is_break_label_prefix(prod: str, label_end: int) -> bool:
    """Return True if `prod[:label_end]` ends with `break` followed by optional whitespace and `'`."""
    p = label_end - 1
    if p < 0 or prod[p] != "'":
        return False
    p -= 1
    while p >= 0 and prod[p].isspace():
        p -= 1
    return _ends_with_rust_keyword(prod, p + 1, "break")


def _iter_paren_str_eq_spans(prod: str) -> list[tuple[int, int]]:
    """Return `(start, end)` spans for left-hand parenthesized string literals before `==`/`!=`."""
    spans: list[tuple[int, int]] = []
    for m in _PAREN_CLOSE_EQ_RE.finditer(prod):
        close_idx = m.start()
        depth = 1
        j = close_idx - 1
        while j >= 0 and depth > 0:
            if prod[j] == ")":
                depth += 1
            elif prod[j] == "(":
                depth -= 1
            j -= 1
        if depth != 0:
            continue
        open_idx = j + 1
        inner = prod[open_idx + 1 : close_idx].strip()
        # Unwrap nested balanced parens around the literal.
        while inner.startswith("(") and inner.endswith(")"):
            if _find_matching_delim(inner, 0, "(", ")") != len(inner) - 1:
                break
            inner = inner[1:-1].strip()
        if not _STR_LITERAL_ONLY_RE.match(inner):
            continue
        # Reject function/method calls like `foo ("bar") == 1`, generic calls
        # like `size::<&str>("foo") == 3`, parenthesized callees like
        # `(get_fn())("foo") == 1`, indexed callees like `arr[0]("foo") == 1`,
        # and raw-identifier calls like `r#break("foo") == 3`, while allowing
        # keywords (`if ("foo") == s`), labeled `break 'out ("foo") == s`,
        # inner/outer attributes (`#![allow(...)]\n("foo") == s`), and match arms.
        attr_start = _strip_leading_attrs_backward(
            prod, open_idx, skip_newlines=True, allow_inner=True
        )
        k = (attr_start if attr_start is not None else open_idx) - 1
        while k >= 0 and prod[k].isspace():
            k -= 1
        if k >= 0 and (
            prod[k] in ")]"
            or (prod[k] == ">" and not (k > 0 and prod[k - 1] in "=-"))
        ):
            continue
        if k >= 0 and prod[k] == ":":
            continue
        if k >= 0 and _is_rust_ident_continue(prod[k]):
            ident = _scan_rust_ident_backward(prod, k + 1)
            if ident is None:
                continue
            word_start, label_end, is_raw_ident = ident
            word = prod[word_start : k + 1]
            is_break_label = _is_break_label_prefix(prod, label_end)
            if not is_break_label and (is_raw_ident or word not in _PAREN_EQ_KEYWORDS):
                continue
        spans.append((open_idx, m.end()))
    return spans


def _strip_leading_attrs_backward(
    masked: str,
    end_offset: int,
    *,
    skip_newlines: bool = False,
    allow_inner: bool = False,
) -> int | None:
    """Walk backward from `end_offset` over whitespace and `#[...]` (or `#![...]`) attributes."""
    pos = end_offset
    while pos > 0:
        while pos > 0 and masked[pos - 1].isspace() and (skip_newlines or masked[pos - 1] != "\n"):
            pos -= 1
        if pos > 0 and masked[pos - 1] == "]":
            depth = 1
            j = pos - 2
            while j >= 0 and depth > 0:
                if masked[j] == "]":
                    depth += 1
                elif masked[j] == "[":
                    depth -= 1
                j -= 1
            if depth != 0:
                return None
            k = j
            while k >= 0 and masked[k].isspace():
                k -= 1
            if allow_inner and k >= 0 and masked[k] == "!":
                k -= 1
                while k >= 0 and masked[k].isspace():
                    k -= 1
            if k >= 0 and masked[k] == "#":
                pos = k
                continue
            return pos
        break
    return pos


def _has_item_header_before_brace(bracket_free: str) -> bool:
    return any(_skip_rust_item_header(seg, 0) is not None for seg in bracket_free.split("{")[:-1])


def _inspect_safety_comment(
    src: str,
    masked: str,
    raw_lines: list[str],
    masked_lines: list[str],
    comments_by_end: dict[int, list[tuple[int, int, str]]],
    comment_lines: set[int],
    unsafe_offset: int,
    unsafe_line: int,
) -> tuple[bool, int]:
    """Return `(has_safety_comment, header_start_line)` for an `unsafe {` block."""
    prefix_end = _strip_leading_attrs_backward(masked, unsafe_offset)
    if prefix_end is None:
        return False, unsafe_line

    header_start_line = _line_of(masked, prefix_end)

    # Check real block comment spans immediately before `unsafe` or before a
    # multiline attribute's opening line (allowing only whitespace/comments and
    # balanced `#[...]` attributes between them).
    check_lines = (unsafe_line,) if header_start_line == unsafe_line else (unsafe_line, header_start_line)
    for target_ln in check_lines:
        for s, e, kind in comments_by_end.get(target_ln, ()):
            if (
                kind == "block"
                and e <= unsafe_offset
                and prefix_end <= e
                and _comment_has_safety(src[s:e], kind)
            ):
                return True, header_start_line

    # Consult preceding lines for single-statement initializers such as
    # `let scratch = unsafe { ... };` or `let buf: [u8; 4] = unsafe { ... };`,
    # rejecting earlier statements, item headers (`fn f() { unsafe { ... } }`),
    # or prior `unsafe` blocks on the same line (comments are already masked out).
    prefix_line_start = masked.rfind("\n", 0, prefix_end) + 1
    line_prefix = masked[prefix_line_start:prefix_end]
    bracket_free = line_prefix
    while True:
        stripped = re.sub(r"\[[^\[\]]*\]", "", bracket_free)
        if stripped == bracket_free:
            break
        bracket_free = stripped
    has_item_header = "{" in bracket_free and _has_item_header_before_brace(bracket_free)
    if (
        ";" in bracket_free
        or "}" in bracket_free
        or has_item_header
        or _UNSAFE_KW_RE.search(line_prefix)
    ):
        return False, header_start_line

    # Walk contiguous comment-only / attribute lines immediately above `prefix_end`.
    attr_depth = 0
    ln = header_start_line - 1
    while ln >= 1:
        raw_text = raw_lines[ln - 1].strip()
        code_text = masked_lines[ln - 1].strip()
        if not raw_text:
            break
        if ln in comments_by_end or ln in comment_lines:
            # Never skip past or trust a comment on a line that also contains code.
            if code_text:
                break
            header_start_line = ln
            has_mixed_code_span = False
            for s, e, kind in comments_by_end.get(ln, ()):
                if not _is_comment_only_span(src, masked_lines, s, ln):
                    has_mixed_code_span = True
                    continue
                if _comment_has_safety(src[s:e], kind):
                    return True, header_start_line
            if has_mixed_code_span:
                break
            ln -= 1
            continue
        if raw_text.startswith("#[") and raw_text.endswith("]") and attr_depth == 0:
            header_start_line = ln
            ln -= 1
            continue
        # Handle multi-line attributes ending on this line.
        if raw_text.endswith("]") or attr_depth > 0:
            attr_depth += raw_text.count("]") - raw_text.count("[")
            if attr_depth >= 0 and (raw_text.startswith("#[") or attr_depth > 0):
                if raw_text.startswith("#["):
                    attr_depth = 0
                header_start_line = ln
                ln -= 1
                continue
        break
    return False, header_start_line


@dataclass
class DiffFileChange:
    old_path: str | None = None
    added_lines: set[int] = field(default_factory=set)
    deletion_anchors: set[int] = field(default_factory=set)
    hunks: list[tuple[int, int, int, int]] = field(default_factory=list)


def _map_new_to_old_line(
    new_ln: int, hunks: list[tuple[int, int, int, int]]
) -> int | None:
    """Map a 1-indexed line in the new file back to its old line, or None if added/modified."""
    delta = 0
    for _old_start, old_count, new_start, new_count in hunks:
        if new_count > 0:
            if new_start <= new_ln < new_start + new_count:
                return None
            if new_start + new_count <= new_ln:
                delta += old_count - new_count
            else:
                break
        else:
            if new_start < new_ln:
                delta += old_count
            else:
                break
    return new_ln + delta


def _scan_source_spans(
    path: str,
    src: str,
    *,
    rule: str = "all",
    only_lines: set[int] | None = None,
    dedup_banned: bool = True,
    include_first_extern: bool = False,
) -> list[tuple[Finding, int, int, bool]]:
    """Scan a Rust file and return `(finding, span_start_ln, span_end_ln, require_touched)`."""
    if rule not in ("all", "banned", "safety"):
        raise ValueError(f"unknown rule: {rule}")

    raw_lines = src.split("\n")
    masked, comments = mask_comments_and_strings(src)
    masked_lines = masked.split("\n")
    comments_by_end, comment_lines = _index_comments(src, comments)
    prod = mask_cfg_test_items(masked)
    items: list[tuple[Finding, int, int, bool]] = []

    if rule in ("all", "banned"):
        seen_banned: set[tuple[int, str]] = set()
        for check_name, pattern, advice in BANNED_PATTERNS:
            spans = [(m.start(), m.end()) for m in pattern.finditer(prod)]
            if check_name == "str_eq":
                spans.extend(_iter_paren_str_eq_spans(prod))
                spans.extend(_iter_rhs_str_eq_spans(prod))
            elif check_name == "str_match":
                spans.extend(_iter_guarded_str_match_spans(prod))
            for span_start, span_end in spans:
                start_ln = _line_of(prod, span_start)
                end_ln = _line_of(prod, max(span_start, span_end - 1))
                if dedup_banned and (start_ln, check_name) in seen_banned:
                    continue
                if only_lines is not None and only_lines.isdisjoint(
                    range(start_ln, end_ln + 1)
                ):
                    continue
                if _has_allow_comment(src, masked_lines, comments_by_end, start_ln) or (
                    end_ln != start_ln
                    and _has_allow_comment(src, masked_lines, comments_by_end, end_ln)
                ):
                    continue
                if dedup_banned:
                    seen_banned.add((start_ln, check_name))
                items.append(
                    (
                        Finding(
                            path=path,
                            line=start_ln,
                            rule="banned",
                            check=check_name,
                            message=f"disallowed kernel-Rust pattern `{check_name}` ({advice})",
                        ),
                        start_ln,
                        end_ln,
                        False,
                    )
                )

        extern_by_mod = _collect_extern_c_by_module(src, prod)
        for extern_c_lines in extern_by_mod.values():
            if len(extern_c_lines) <= 1:
                continue
            if only_lines is None:
                flagged = extern_c_lines if include_first_extern else extern_c_lines[1:]
            else:
                flagged = [ln for ln in extern_c_lines if ln in only_lines]
            for idx, lineno in enumerate(flagged):
                if not _has_allow_comment(src, masked_lines, comments_by_end, lineno):
                    is_first_only = (
                        include_first_extern and only_lines is None and idx == 0
                    )
                    items.append(
                        (
                            Finding(
                                path=path,
                                line=lineno,
                                rule="banned",
                                check="repeated_extern_c",
                                message=(
                                    "multiple `unsafe extern \"C\"` blocks in one module "
                                    "(consolidate declarations into a single block)"
                                ),
                            ),
                            lineno,
                            lineno,
                            is_first_only,
                        )
                    )

    if rule in ("all", "safety"):
        for match in _UNSAFE_BLOCK_RE.finditer(prod):
            lineno = _line_of(prod, match.start())
            open_brace = match.end() - 1
            close_brace = _find_matching_delim(prod, open_brace, "{", "}")
            end_ln = _line_of(
                prod,
                close_brace if close_brace < len(prod) else max(open_brace, len(prod) - 1),
            )
            has_safety, header_start_line = _inspect_safety_comment(
                src,
                masked,
                raw_lines,
                masked_lines,
                comments_by_end,
                comment_lines,
                match.start(),
                lineno,
            )
            if has_safety:
                continue
            if only_lines is not None and only_lines.isdisjoint(
                range(header_start_line, end_ln + 1)
            ):
                continue
            items.append(
                (
                    Finding(
                        path=path,
                        line=lineno,
                        rule="safety",
                        check="missing_safety_comment",
                        message="`unsafe {` block is missing a non-empty `// SAFETY:` comment above it",
                    ),
                    lineno,
                    end_ln,
                    False,
                )
            )

    items.sort(key=lambda item: (item[0].path, item[0].line, item[0].rule, item[0].check))
    return items


def scan_source(
    path: str,
    src: str,
    *,
    rule: str = "all",
    only_lines: set[int] | None = None,
) -> list[Finding]:
    """Scan a single Rust production source file and return hygiene findings."""
    return [f for f, _, _, _ in _scan_source_spans(path, src, rule=rule, only_lines=only_lines)]


def _scan_diff_entry(
    path: str,
    new_src: str,
    old_src: str | None,
    change: DiffFileChange,
    rule: str,
) -> list[Finding]:
    """Compare new findings against the base revision so only new or touched findings fail."""
    if old_src is None:
        return scan_source(path, new_src, rule=rule)
    old_counts = Counter(
        (f.line, f.rule, f.check)
        for f, _, _, _ in _scan_source_spans(path, old_src, rule=rule, dedup_banned=False)
    )
    findings: list[Finding] = []
    seen_banned: set[tuple[str, int, str]] = set()
    for finding, span_start, span_end, require_touched in _scan_source_spans(
        path,
        new_src,
        rule=rule,
        dedup_banned=False,
        include_first_extern=True,
    ):
        old_ln = _map_new_to_old_line(finding.line, change.hunks)
        touched = not change.added_lines.isdisjoint(range(span_start, span_end + 1)) or (
            finding.rule == "safety"
            and any(span_start < d <= span_end for d in change.deletion_anchors)
        )
        if require_touched:
            if not (old_ln is None or touched):
                continue
        elif not (old_ln is None or touched):
            key = (old_ln, finding.rule, finding.check)
            if old_counts[key] > 0:
                old_counts[key] -= 1
                continue
        if finding.rule == "banned":
            bkey = (finding.path, finding.line, finding.check)
            if bkey in seen_banned:
                continue
            seen_banned.add(bkey)
        findings.append(finding)
    return findings


_C_ESCAPES = {
    "a": 0x07,
    "b": 0x08,
    "f": 0x0C,
    "n": 0x0A,
    "r": 0x0D,
    "t": 0x09,
    "v": 0x0B,
    "\\": ord("\\"),
    '"': ord('"'),
}


def _unquote_git_path(raw: str, *, strip_prefix: str = "b/") -> str:
    """Decode a Git unified-diff path (without stripping filename spaces)."""
    target = raw.split("\t", 1)[0]
    if target == "/dev/null":
        return ""
    if len(target) >= 2 and target[0] == '"' and target[-1] == '"':
        inner = target[1:-1]
        buf = bytearray()
        i = 0
        n = len(inner)
        while i < n:
            ch = inner[i]
            if ch == "\\" and i + 1 < n:
                nxt = inner[i + 1]
                if nxt in "01234567" and i + 3 < n and all(
                    c in "01234567" for c in inner[i + 1 : i + 4]
                ):
                    buf.append(int(inner[i + 1 : i + 4], 8))
                    i += 4
                    continue
                if nxt in _C_ESCAPES:
                    buf.append(_C_ESCAPES[nxt])
                    i += 2
                    continue
            buf.extend(ch.encode("utf-8", errors="surrogateescape"))
            i += 1
        target = buf.decode("utf-8", errors="surrogateescape")
    if strip_prefix and target.startswith(strip_prefix):
        target = target[len(strip_prefix) :]
    return target


def parse_git_diff_changes(diff_text: str) -> dict[str, DiffFileChange]:
    """Parse old paths, hunk mappings, added lines, and deletion anchors from unified diff."""
    changes: dict[str, DiffFileChange] = {}
    current_path: str | None = None
    pending_old_path: str | None = None
    in_copy = False
    skip_entry = False
    old_rem = 0
    new_rem = 0

    for raw_line in diff_text.split("\n"):
        line = raw_line[:-1] if raw_line.endswith("\r") else raw_line
        if old_rem > 0 or new_rem > 0:
            if line.startswith("\\"):
                continue
            if line.startswith("-") and old_rem > 0:
                old_rem -= 1
                continue
            if line.startswith("+") and new_rem > 0:
                new_rem -= 1
                continue
            if line.startswith(" ") and old_rem > 0 and new_rem > 0:
                old_rem -= 1
                new_rem -= 1
                continue
            old_rem = 0
            new_rem = 0
        if line.startswith("diff --git "):
            current_path = None
            pending_old_path = None
            in_copy = False
            skip_entry = False
            continue
        if (
            line == "new file mode 120000"
            or line == "new mode 120000"
            or (line.startswith("index ") and line.endswith(" 120000"))
        ):
            if current_path is not None:
                changes.pop(current_path, None)
                current_path = None
            pending_old_path = None
            skip_entry = True
            continue
        if skip_entry:
            hunk = _HUNK_RE.match(line)
            if hunk:
                old_rem = int(hunk.group(2)) if hunk.group(2) is not None else 1
                new_rem = int(hunk.group(4)) if hunk.group(4) is not None else 1
            continue
        if line.startswith("copy from "):
            pending_old_path = None
            in_copy = True
            continue
        if line.startswith("copy to "):
            dest = _unquote_git_path(line[8:], strip_prefix="")
            if dest:
                change = changes.setdefault(dest, DiffFileChange())
                change.old_path = None
                current_path = dest
            pending_old_path = None
            continue
        if line.startswith("rename from "):
            pending_old_path = _unquote_git_path(line[12:], strip_prefix="") or None
            in_copy = False
            continue
        if line.startswith("rename to "):
            dest = _unquote_git_path(line[10:], strip_prefix="")
            if dest:
                change = changes.setdefault(dest, DiffFileChange())
                change.old_path = pending_old_path
                current_path = dest
            pending_old_path = None
            continue
        if line.startswith("--- "):
            pending_old_path = (
                None if in_copy else (_unquote_git_path(line[4:], strip_prefix="a/") or None)
            )
            continue
        if line.startswith("+++ "):
            decoded = _unquote_git_path(line[4:], strip_prefix="b/")
            current_path = decoded if decoded else None
            if current_path is not None:
                change = changes.setdefault(current_path, DiffFileChange())
                if not in_copy and change.old_path is None:
                    change.old_path = pending_old_path
            continue
        hunk = _HUNK_RE.match(line)
        if hunk and current_path is not None:
            old_start = int(hunk.group(1))
            old_count = int(hunk.group(2)) if hunk.group(2) is not None else 1
            new_start = int(hunk.group(3))
            new_count = int(hunk.group(4)) if hunk.group(4) is not None else 1
            change = changes.setdefault(current_path, DiffFileChange())
            change.hunks.append((old_start, old_count, new_start, new_count))
            if new_count > 0:
                change.added_lines.update(range(new_start, new_start + new_count))
            if old_count > 0:
                change.deletion_anchors.add(
                    new_start + new_count if new_count > 0 else new_start + 1
                )
            old_rem = old_count
            new_rem = new_count
    return changes


def parse_git_diff_added_lines(diff_text: str) -> dict[str, set[int]]:
    """Map each modified/added file path to its 1-indexed added line numbers."""
    return {
        path: set(change.added_lines)
        for path, change in parse_git_diff_changes(diff_text).items()
        if change.added_lines
    }


_GIT_REPO_LOC_VARS = frozenset({
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_SUPER_PREFIX",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
})


def _git_rev_parse_path(cwd: Path, flag: str, env: dict[str, str]) -> Path:
    proc = subprocess.run(
        ["git", "rev-parse", flag],
        cwd=cwd,
        env=env,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git rev-parse {flag} failed (rc={proc.returncode}): {err}")
    raw = proc.stdout.decode("utf-8", errors="surrogateescape")
    if raw.endswith("\n"):
        raw = raw[:-1]
    if not raw:
        raise RuntimeError(f"git rev-parse {flag} returned empty path")
    return (cwd / raw).resolve()


def _git_repo_env(repo_root: Path) -> dict[str, str]:
    """Return an env that pins git commands to `repo_root` without dropping same-repo index overrides."""
    env = {k: v for k, v in os.environ.items() if k not in _GIT_REPO_LOC_VARS}
    raw_index = env.get("GIT_INDEX_FILE")
    if raw_index is None:
        return env
    if raw_index == "":
        env.pop("GIT_INDEX_FILE", None)
        return env

    probe_env = {k: v for k, v in env.items() if k != "GIT_INDEX_FILE"}
    target_git_dir = _git_rev_parse_path(repo_root, "--git-dir", probe_env)
    target_toplevel = _git_rev_parse_path(repo_root, "--show-toplevel", probe_env)
    target_common_dir = _git_rev_parse_path(repo_root, "--git-common-dir", probe_env)

    raw_git_dir = os.environ.get("GIT_DIR", "")
    raw_work_tree = os.environ.get("GIT_WORK_TREE", "")
    raw_common_dir = os.environ.get("GIT_COMMON_DIR", "")
    has_repo_var = bool(raw_git_dir or raw_work_tree or raw_common_dir)
    if (
        (raw_git_dir and Path(raw_git_dir).resolve() != target_git_dir)
        or (raw_work_tree and Path(raw_work_tree).resolve() != target_toplevel)
        or (raw_common_dir and Path(raw_common_dir).resolve() != target_common_dir)
    ):
        env.pop("GIT_INDEX_FILE", None)
        return env

    abs_index = Path(os.path.abspath(raw_index))
    resolved_index = abs_index.resolve()
    worktrees_dir = target_common_dir / "worktrees"
    is_linked_worktree = target_git_dir != target_common_dir
    in_own_git_dir = target_git_dir in resolved_index.parents and not (
        not is_linked_worktree and worktrees_dir in resolved_index.parents
    )
    is_foreign_worktree_index = (
        worktrees_dir in resolved_index.parents and not in_own_git_dir
    )
    is_main_default_index = (
        is_linked_worktree
        and resolved_index == (target_common_dir / "index").resolve()
    )
    if is_foreign_worktree_index or is_main_default_index:
        env.pop("GIT_INDEX_FILE", None)
        return env

    keep_index = in_own_git_dir or has_repo_var
    if not keep_index:
        # Without explicit repo-location vars, only keep an external index when
        # the caller's cwd itself belongs to the exact same repository (not
        # another repo or a nested repo under `repo_root`).
        caller_cwd = Path.cwd()
        cwd_git_dir = _git_rev_parse_path(caller_cwd, "--git-dir", probe_env)
        cwd_common_dir = _git_rev_parse_path(caller_cwd, "--git-common-dir", probe_env)
        keep_index = (
            cwd_git_dir == target_git_dir and cwd_common_dir == target_common_dir
        )

    if keep_index:
        env["GIT_INDEX_FILE"] = str(abs_index)
    else:
        env.pop("GIT_INDEX_FILE", None)
    return env


def _run_git(repo_root: Path, args: list[str], *, context: str) -> bytes:
    proc = subprocess.run(
        ["git", *args],
        cwd=repo_root,
        env=_git_repo_env(repo_root),
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"{context} failed (rc={proc.returncode}): {err}")
    return proc.stdout


def _git_diff_changes(
    repo_root: Path, staged: bool, diff_base: str | None
) -> dict[str, DiffFileChange]:
    args = [
        "-c",
        "core.quotePath=false",
        "-c",
        "diff.interHunkContext=0",
        "diff",
        "-M",
        "--no-ext-diff",
        "--no-textconv",
        "--text",
        "--unified=0",
        "--diff-filter=AMCRT",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]
    if staged:
        args.append("--cached")
    elif diff_base is not None:
        if diff_base.startswith("-"):
            raise ValueError(f"invalid --diff-base ref: {diff_base!r}")
        args.extend(["--end-of-options", diff_base])
    args.extend(["--", *DEFAULT_ROOTS])
    stdout = _run_git(repo_root, args, context="git diff")
    return parse_git_diff_changes(
        stdout.decode("utf-8", errors="surrogateescape")
    )


def _git_read_revision(repo_root: Path, rev: str, rel: str) -> str:
    spec = f":{rel}" if rev == "" else f"{rev}:{rel}"
    stdout = _run_git(
        repo_root,
        ["show", "--end-of-options", spec],
        context=f"git show {spec}",
    )
    try:
        return stdout.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise RuntimeError(f"git show {spec} is not valid UTF-8: {exc}") from exc


def _git_staged_paths(repo_root: Path) -> set[str]:
    stdout = _run_git(
        repo_root,
        ["ls-files", "-z", "--cached", "--", *DEFAULT_ROOTS],
        context="git ls-files",
    )
    return {
        entry.decode("utf-8", errors="surrogateescape")
        for entry in stdout.split(b"\x00")
        if entry
    }


def _git_tree_modes(repo_root: Path, rev: str) -> dict[str, str]:
    stdout = _run_git(
        repo_root,
        ["ls-tree", "-r", "-z", "--end-of-options", rev, "--", *DEFAULT_ROOTS],
        context=f"git ls-tree {rev}",
    )
    modes: dict[str, str] = {}
    for entry in stdout.split(b"\x00"):
        if not entry:
            continue
        meta, sep, raw_path = entry.partition(b"\t")
        if not sep:
            continue
        mode = meta.split(b" ", 1)[0].decode("ascii", errors="replace")
        rel = raw_path.decode("utf-8", errors="surrogateescape")
        modes[rel] = mode
    return modes


def _diff_change_from_sources(old_path: str, old_src: str, new_src: str) -> DiffFileChange:
    """Build a DiffFileChange via `git diff --no-index` for linear-time untracked replacements."""
    with tempfile.TemporaryDirectory() as td:
        td_path = Path(td)
        (td_path / "old").write_bytes(old_src.encode("utf-8"))
        (td_path / "new").write_bytes(new_src.encode("utf-8"))
        diff_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        diff_env.update({"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"})
        proc = subprocess.run(
            [
                "git",
                "-c",
                "core.quotePath=false",
                "-c",
                "diff.interHunkContext=0",
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--text",
                "--unified=0",
                "--no-color",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--",
                "old",
                "new",
            ],
            cwd=td_path,
            env=diff_env,
            capture_output=True,
            check=False,
        )
    if proc.returncode not in (0, 1):
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git diff --no-index failed (rc={proc.returncode}): {err}")
    parsed = parse_git_diff_changes(proc.stdout.decode("utf-8", errors="surrogateescape"))
    change = parsed.get("new")
    if change is None:
        return DiffFileChange(old_path=old_path)
    change.old_path = old_path
    return change


def _write_line(stream: TextIO, text: str) -> None:
    try:
        print(text, file=stream)
    except UnicodeEncodeError:
        encoding = getattr(stream, "encoding", None) or "ascii"
        safe = text.encode(encoding, errors="backslashreplace").decode(encoding)
        print(safe, file=stream)


def _normalize_anchor(anchor: str) -> Path:
    if os.name == "posix" and anchor.startswith("/"):
        return Path("/")
    return Path(anchor)


def _resolve_staged_candidate(
    resolved_root: Path,
    raw: str,
    index_paths: set[str],
    indexed_dirs: set[str],
    has_trailing_sep: bool,
) -> Path:
    """Resolve symlinks only for components not protected by git index identity."""
    p = Path(raw)
    if p.is_absolute():
        cur = _normalize_anchor(p.anchor)
        queue = list(p.parts[1:])
    else:
        cur = resolved_root
        queue = list(p.parts)
    hops = 0
    while queue:
        part = queue.pop(0)
        if part in ("", "."):
            continue
        if part == "..":
            # Follow any protected symlink directory before stepping to `..`
            # so `A/../a.rs` resolves relative to A's physical target directory,
            # while still failing on symlink cycles, dangling symlinks, or files.
            tail_parts: list[str] = []
            ancestor = cur
            while not os.path.lexists(ancestor) and ancestor != ancestor.parent:
                tail_parts.append(ancestor.name)
                ancestor = ancestor.parent
            resolved_anc = ancestor.resolve(strict=True)
            if not resolved_anc.is_dir():
                raise NotADirectoryError(f"not a directory: {raw}")
            for tail_part in reversed(tail_parts):
                resolved_anc = resolved_anc / tail_part
            cur = resolved_anc.parent
            continue
        nxt = cur / part
        try:
            nxt_rel: str | None = nxt.relative_to(resolved_root).as_posix().rstrip("/")
        except ValueError:
            nxt_rel = None
        is_last = not queue
        protected = (nxt_rel in indexed_dirs) or (
            nxt_rel in index_paths and is_last and not has_trailing_sep
        )
        if not protected and nxt.is_symlink():
            hops += 1
            if hops > 40:
                raise OSError(f"too many levels of symbolic links: {raw}")
            target = Path(os.readlink(nxt))
            if target.is_absolute():
                cur = _normalize_anchor(target.anchor)
                queue = list(target.parts[1:]) + queue
            else:
                # Resolve protected symlink ancestors so relative targets expand
                # relative to the directory that actually contains the symlink.
                cur = cur.resolve(strict=False)
                queue = list(target.parts) + queue
        else:
            cur = nxt
    return cur


def _match_staged_explicit_paths(
    repo_root: Path, explicit: list[str], index_paths: set[str]
) -> set[str]:
    resolved_root = repo_root.resolve()
    indexed_dirs: set[str] = set()
    for path in index_paths:
        parts = path.split("/")
        for idx in range(1, len(parts)):
            indexed_dirs.add("/".join(parts[:idx]))
    separators = tuple(sep for sep in (os.sep, os.altsep) if sep)
    matched: set[str] = set()
    for raw in explicit:
        has_trailing_sep = raw.endswith(separators)
        candidate = _resolve_staged_candidate(
            resolved_root, raw, index_paths, indexed_dirs, has_trailing_sep
        )
        rel = candidate.relative_to(resolved_root).as_posix().rstrip("/")
        if rel in ("", "."):
            hits = set(index_paths)
        elif has_trailing_sep:
            prefix = f"{rel}/"
            hits = {path for path in index_paths if path.startswith(prefix)}
        else:
            prefix = f"{rel}/"
            hits = {
                path for path in index_paths if path == rel or path.startswith(prefix)
            }
        if not hits and (
            not os.path.lexists(candidate) or (has_trailing_sep and not candidate.is_dir())
        ):
            raise FileNotFoundError(f"explicit path not found: {raw}")
        matched.update(path for path in hits if is_production_rust_path(path))
    return matched


def _collect_paths(repo_root: Path, explicit: list[str]) -> list[str]:
    resolved_root = repo_root.resolve()
    if explicit:
        paths: list[str] = []
        for raw in explicit:
            p = Path(raw)
            if not p.is_absolute():
                p = repo_root / p
            if not p.exists():
                raise FileNotFoundError(f"explicit path not found: {raw}")
            if p.is_dir():
                for child in sorted(p.rglob("*.rs")):
                    rel = child.resolve().relative_to(resolved_root).as_posix()
                    if is_production_rust_path(rel):
                        paths.append(rel)
            else:
                rel = p.resolve().relative_to(resolved_root).as_posix()
                paths.append(rel)
        return sorted(set(paths))
    result: list[str] = []
    for root in DEFAULT_ROOTS:
        root_dir = repo_root / root
        if not root_dir.is_dir():
            continue
        for child in sorted(root_dir.rglob("*.rs")):
            rel = child.relative_to(repo_root).as_posix()
            if is_production_rust_path(rel):
                result.append(rel)
    return result


def _scan_diff_files(
    diff_map: dict[str, DiffFileChange],
    explicit_set: set[str] | None,
    rule: str,
    read_new: Callable[[str], str | None],
    read_old: Callable[[str], str | None],
) -> list[Finding]:
    findings: list[Finding] = []
    for rel, change in sorted(diff_map.items()):
        if not is_production_rust_path(rel):
            continue
        if explicit_set is not None and rel not in explicit_set:
            continue
        new_src = read_new(rel)
        if new_src is None:
            continue
        old_src = (
            read_old(change.old_path)
            if change.old_path and is_production_rust_path(change.old_path)
            else None
        )
        findings.extend(_scan_diff_entry(rel, new_src, old_src, change, rule))
    return findings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--staged", action="store_true", help="Check only staged added/modified lines")
    mode.add_argument("--diff-base", help="Check only lines added/modified since git ref <ref>")
    parser.add_argument(
        "--rule",
        choices=("all", "banned", "safety"),
        default="all",
        help="Rule set to check (default: all)",
    )
    parser.add_argument("--json", action="store_true", help="Emit findings as JSON")
    parser.add_argument("--repo-root", default=None, help="Repository root override")
    parser.add_argument("paths", nargs="*", help="Optional Rust files or directories to scan")
    args = parser.parse_args(argv)

    repo_root = (
        Path(args.repo_root).resolve()
        if args.repo_root
        else Path(__file__).resolve().parents[1]
    )

    try:
        def _read_worktree(rel: str) -> str | None:
            file_path = repo_root / rel
            if file_path.is_symlink() or not file_path.is_file():
                return None
            return file_path.read_text(encoding="utf-8")

        all_findings: list[Finding] = []
        if args.staged:
            diff_map = _git_diff_changes(repo_root, True, None)
            explicit_set = (
                _match_staged_explicit_paths(repo_root, args.paths, _git_staged_paths(repo_root))
                if args.paths
                else None
            )
            all_findings = _scan_diff_files(
                diff_map,
                explicit_set,
                args.rule,
                lambda rel: _git_read_revision(repo_root, "", rel),
                lambda old_rel: _git_read_revision(repo_root, "HEAD", old_rel),
            )
        elif args.diff_base is not None:
            diff_map = _git_diff_changes(repo_root, False, args.diff_base)
            explicit_set = set(_collect_paths(repo_root, args.paths)) if args.paths else None
            all_findings = _scan_diff_files(
                diff_map,
                explicit_set,
                args.rule,
                _read_worktree,
                lambda old_rel: _git_read_revision(repo_root, args.diff_base, old_rel),
            )
            if explicit_set:
                staged_paths = _git_staged_paths(repo_root)
                base_modes = _git_tree_modes(repo_root, args.diff_base)
                for rel in sorted(explicit_set):
                    if rel in diff_map or rel in staged_paths or not is_production_rust_path(rel):
                        continue
                    src = _read_worktree(rel)
                    if src is None:
                        continue
                    base_mode = base_modes.get(rel)
                    if base_mode is None or base_mode == "120000":
                        all_findings.extend(scan_source(rel, src, rule=args.rule))
                    else:
                        old_src = _git_read_revision(repo_root, args.diff_base, rel)
                        if src != old_src:
                            change = _diff_change_from_sources(rel, old_src, src)
                            all_findings.extend(
                                _scan_diff_entry(rel, src, old_src, change, args.rule)
                            )
                all_findings.sort(key=lambda f: (f.path, f.line))
        else:
            for rel in _collect_paths(repo_root, args.paths):
                if not is_production_rust_path(rel):
                    continue
                src = _read_worktree(rel)
                if src is None:
                    continue
                all_findings.extend(scan_source(rel, src, rule=args.rule))
    except (OSError, UnicodeError, RuntimeError, ValueError) as exc:
        _write_line(sys.stderr, f"check_rust_hygiene: {exc}")
        return 2

    if args.json:
        print(json.dumps([asdict(f) for f in all_findings], indent=2))
    else:
        for f in all_findings:
            _write_line(sys.stdout, f"{f.path}:{f.line}: [{f.rule}:{f.check}] {f.message}")
    return 1 if all_findings else 0


if __name__ == "__main__":
    raise SystemExit(main())
