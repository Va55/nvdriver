#!/usr/bin/env python3
"""Find error paths in the C shims that complete without being reported.

Heuristic, C-aware enough: comments, strings and preprocessor lines are blanked,
brace blocks are tracked.  Rules:
  R1  a statement returning or assigning -ETIMEDOUT, or a branch that tests a
      wait_event*_timeout / wait_for_completion*_timeout / dma_fence_wait_timeout /
      schedule_timeout* / read(x)_poll_timeout* result for expiry, has no reporting
      call in its block (nested child blocks, braced or braceless, excluded; a
      braceless if/while body is its own block), unless the wait is wrapped by
      NV_RS_WAIT_TIMEOUT.  A tracked result is dropped at its variable's first
      unconditional reassignment; a member write, a shadowing declaration or a
      conditional write only hides it inside that block or body.  A wait that
      initializes a local is tracked only to the end of that local's block.
      An expiry test whose condition can be bypassed (`if (!ret && debug)`), or that
      sits in a conditional body the wait is not in, does not stop the scan.  A
      disjunction that is true whenever expiry holds (`if (!ret || debug)`) is not
      bypassable.  Every #if/#elif/#else branch is scanned, and complementary
      `#ifdef A` / `#ifndef A` guards are not both kept in one scan.
      Limits: a one-arm group without such a counterpart is always scanned with its body, so
      a report in it hides the silent path of a build without it.  Of a file whose #if/#else
      groups have more than FULL_PRODUCT combinations, only every pair of arms is met, not every
      triple.  Conditions are matched as text.  A `!(...)` group is ignored, so an expiry test written as one is missed;
      an outer condition is never evaluated, so a report under `else if (!ret)` does not
      cover a later silent `!ret`.
  R2  (void) cast of an RM status helper (`*_status`, `kms_rm_*`, `nv_rs_rmapi_*`,
      `*_rm_control`, `*_rm_free*`), including a grouped operand `(void)(call())`.
  R3  a function whose whole body is `(void)x(...);` (a status-discarding wrapper).
A comment (not a string) `silent-ok: <reason>` on the finding's line or the line
before suppresses one finding; the preceding-line marker is consumed first.
Exits 1 on a finding; with --warn-only it exits 0 whatever it finds or cannot parse, which is how
tools/validate_all.sh runs it: the rules are heuristics, so they point at code and do not block it.
Usage: check_silent_errors.py [--warn-only] [--baseline F] [--write-baseline F] [paths...]
"""
import argparse
import bisect
import collections
import glob
import itertools
import json
import math
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
C_GLOBS = ("kernel-open/nvidia/*.c", "kernel-open/nvidia-modeset/*.c", "kernel-open/nvidia-drm/*.c")
EXCLUDE = {"kernel-open/nvidia/nv_rs_trace.c"}  # the reporting implementation itself

REPORT_RE = re.compile(
    r"\b(?:NV_RS_FAIL|NV_RS_CHECK|NV_RS_WAIT_TIMEOUT|kms_fail|nv_rs_trace_fail|"
    r"pr_(?:warn|err|info)\w*|dev_(?:warn|err)\w*|drm_(?:warn|err|WARN)\w*|WARN\w*)\s*\(")
WAIT_RE = re.compile(
    r"\b(?:wait_event\w*_timeout|wait_for_completion\w*_timeout|dma_fence_wait_timeout|"
    r"schedule_timeout\w*|readx?_poll_timeout\w*)\s*\(")
VOID_CALL_RE = re.compile(r"\(\s*void\s*\)\s*\(*\s*([A-Za-z_]\w*)\s*\(")
GUARD_RE = re.compile(
    r"#\s*(ifdef|ifndef)\s+([A-Za-z_]\w*)"
    r"|#\s*if\s+(!\s*)?defined\s*\(?\s*([A-Za-z_]\w*)\s*\)?\s*$")
STATUS_NAME_RE = re.compile(r"(?:\w*_status|kms_rm_\w*|nv_rs_rmapi_\w*|\w*_rm_control|\w*_rm_free\w*)")
MAX_NESTED = 256  # refuse a file whose #if nesting needs more variants than this (the tree's largest needs 16)
FULL_PRODUCT = 64  # scan every combination of #if arms of a file that has at most this many
SILENT_OK_RE = re.compile(r"silent-ok:(.*?)(?:\*/|$)", re.M)


class ParseError(Exception):
    pass


def blank(text, start, end):
    return text[:start] + "".join(c if c == "\n" else " " for c in text[start:end]) + text[end:]


def _directives(lines):
    """Yield (first line index, last line index, directive word) for each preprocessor line."""
    k = 0
    while k < len(lines):
        d = re.match(r"\s*#\s*(\w*)", lines[k])
        if d:
            first = k
            while lines[k].endswith("\\") and k + 1 < len(lines):
                k += 1
            yield first, k, d.group(1)
        k += 1


def _directive_text(lines, first, last):
    return " ".join(lines[i].rstrip("\\").strip() for i in range(first, last + 1))


def _simple_guard(text):
    """(macro, polarity) for `#ifdef M` / `#ifndef M` / `#if defined(M)` / `#if !defined(M)`."""
    m = GUARD_RE.match(text)
    if not m:
        return None
    if m.group(1) == "ifdef":
        return m.group(2), True
    if m.group(1) == "ifndef":
        return m.group(2), False
    return m.group(4), m.group(3) is None


def _groups(lines):
    """Each #if group: start line, the text of its #if and #elif lines, explicit branch count, nesting depth, whether
    it has #else/#elif, guard."""
    groups, stack = {}, []
    directives = list(_directives(lines))
    by_first = {first: (last, word) for first, last, word in directives}
    for first, last, word in directives:
        if word.startswith("if"):
            stack.append(first)
            groups[first] = {
                "arms": [_directive_text(lines, first, last)],
                "branches": 1,
                "depth": len(stack) - 1,
                "else": False,
                "guard": _simple_guard(_directive_text(lines, first, last)),
            }
        elif word in ("elif", "else") and stack:
            groups[stack[-1]]["branches"] += 1
            groups[stack[-1]]["else"] = True
            if word == "elif":
                groups[stack[-1]]["arms"].append(_directive_text(lines, first, last))
        elif word == "endif" and stack:
            stack.pop()
    return groups, by_first


def _complementary_macros(groups):
    """Macros that appear as both polarities of a one-arm `#if` group."""
    seen = collections.defaultdict(set)
    for g in groups.values():
        if g["guard"] and not g["else"]:
            seen[g["guard"][0]].add(g["guard"][1])
    return sorted(m for m, poles in seen.items() if poles == {False, True})


def scan_configs(src):
    """(pick, polarity) pairs; `pick` has a branch index for each #if group with an #else or #elif, by its line.

    The first set gives all groups of one nesting depth the same index, so every arm is met inside every outer
    arm. The second gives every guard its own index: all combinations when there are at most FULL_PRODUCT, else every
    pair of arms of two unrelated guards at least once (each guard gets a number, and for every two branch indices one
    variant per bit of that number, and its inverse, chooses between them). A guard that repeats, also negated, takes
    the same side everywhere in the second set; groups with #elif are the same guard only if all their lines match."""
    lines = _strip_c_lexical(src).split("\n")
    groups, directives = _groups(lines)
    macros = _complementary_macros(groups)
    branched = {k: g for k, g in groups.items() if g["else"]}
    widest = collections.defaultdict(lambda: 1)
    for g in branched.values():
        widest[g["depth"]] = max(widest[g["depth"]], g["branches"])
    nested = math.prod(widest.values()) << len(macros)
    if nested > MAX_NESTED:
        raise ParseError(f"#if nesting needs {nested} variants, more than {MAX_NESTED}")
    configs = []

    def add(pick, pol):
        config = ({k: min(i, groups[k]["branches"] - 1) for k, i in pick.items()}, pol)
        if config not in configs:
            configs.append(config)

    polarities = [dict(zip(macros, bits, strict=True)) for bits in itertools.product((False, True), repeat=len(macros))]
    for by_depth in itertools.product(*(range(widest[d]) for d in range(max(widest, default=-1) + 1))):
        for pol in polarities:
            add({k: by_depth[g["depth"]] for k, g in branched.items()}, pol)

    def name(k):
        g = groups[k]
        if len(g["arms"]) > 1:
            return tuple(g["arms"])
        return g["guard"][0] if g["guard"] else g["arms"][0]

    def negated(g):
        return bool(len(g["arms"]) == 1 and g["guard"] and not g["guard"][1])

    arms = {m: 2 for m in macros}
    for k, g in branched.items():
        arms[name(k)] = max(arms.get(name(k), 2), g["branches"])
    if math.prod(arms.values()) <= FULL_PRODUCT:
        for picks in itertools.product(*(range(n) for n in arms.values())):
            side = dict(zip(arms, picks, strict=True))
            add({k: side[name(k)] ^ negated(g) for k, g in branched.items()}, {m: not side[m] for m in macros})
        return configs
    number = {n: i for i, n in enumerate(arms)}
    for low, high in itertools.combinations(range(max(widest.values(), default=1)), 2):
        for bit in range(len(number).bit_length()):
            for inverse in (0, 1):
                side = {n: (i >> bit & 1) ^ inverse for n, i in number.items()}
                add({k: high if side[name(k)] ^ negated(g) else low
                     for k, g in branched.items()}, {m: not side[m] for m in macros})
    return configs


def strip_c(src, pick, polarity=None):
    """Blank comments, string/char literals and preprocessor directives, keeping offsets.

    Of each #if/#elif/#else group only branch `pick[line of its #if]` is kept as code.  A one-arm group keeps its body unless `polarity` selects
    the complementary guard, in which case the implicit empty arm is kept.  Scanning
    every `scan_configs` entry covers every branch while a function header split across
    branches stays balanced.
    """
    polarity = polarity or {}
    lines = _strip_c_lexical(src).split("\n")
    groups, directives = _groups(lines)
    keep = [True] * len(lines)
    stack = []  # [branch index, wanted branch] per open group
    k = 0
    while k < len(lines):
        if k in directives:
            last, word = directives[k]
            if word.startswith("if"):
                g = groups[k]
                if g["guard"] and not g["else"] and g["guard"][0] in polarity:
                    want = 0 if polarity[g["guard"][0]] == g["guard"][1] else 1
                elif g["else"]:
                    want = pick[k]
                else:
                    want = 0
                stack.append([0, want])
            elif word in ("elif", "else") and stack:
                stack[-1][0] += 1
            elif word == "endif" and stack:
                # Implicit empty arm of a one-arm group: nothing to keep after the body.
                stack.pop()
            for j in range(k, last + 1):
                keep[j] = False
            k = last + 1
            continue
        keep[k] = all(i == want for i, want in stack)
        k += 1
    return "\n".join(line if kept else " " * len(line) for line, kept in zip(lines, keep, strict=True))


def _strip_c_lexical(src, comments=None):
    """Blank comments and literals; append each comment's (start, end) to `comments`."""
    out = list(src)
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            while j > 0 and src[:j].removesuffix("\r").endswith("\\"):  # a spliced line is still the comment
                j = src.find("\n", j + 1)
            a, j = i, (n if j < 0 else j)
        elif src.startswith("/*", i):
            j = src.find("*/", i + 2)
            a, j = i, (n if j < 0 else j + 2)
        elif c in "\"'":
            j = i + 1
            while j < n and src[j] != c and src[j] != "\n":
                j += 2 if src[j] == "\\" else 1
            a, j = i + 1, min(j, n)  # keep the quotes, blank the contents
        else:
            i += 1
            continue
        if comments is not None and c not in "\"'":
            comments.append((a, j))
        for k in range(a, j):
            if out[k] != "\n":
                out[k] = " "
        i = j + 1 if c in "\"'" and a == i + 1 else j
    return "".join(out)


def match_pairs(code, open_ch, close_ch):
    """Return ({open: close}, {close: open}) or raise ParseError when unbalanced."""
    fwd, back, stack = {}, {}, []
    for i, c in enumerate(code):
        if c == open_ch:
            stack.append(i)
        elif c == close_ch:
            if not stack:
                raise ParseError(f"unbalanced '{close_ch}' at offset {i}")
            o = stack.pop()
            fwd[o], back[i] = i, o
    if stack:
        raise ParseError(f"unclosed '{open_ch}' at offset {stack[-1]}")
    return fwd, back


def enclosing_parens(code, paren_back, pos):
    """Unclosed '(' before pos, innermost first, up to the enclosing brace."""
    found, i = [], pos - 1
    while i >= 0:
        c = code[i]
        if c == ")":
            i = paren_back[i]
        elif c == "(":
            found.append(i)
        elif c in "{}":
            break
        i -= 1
    return found


class CFile:
    def __init__(self, src, pick, polarity=None):
        self.src = src
        # `p-> /* x */ ret` as `p      ->ret`: the patterns find a member's selector right before its name
        self.code = re.sub(r"(->|\.)(\s+)(?=[A-Za-z_])", r"\2\1", strip_c(src, pick, polarity))
        self.braces, _ = match_pairs(self.code, "{", "}")
        self.parens, self.paren_back = match_pairs(self.code, "(", ")")
        self.line_starts = [0] + [m.end() for m in re.finditer("\n", src)]
        opens = self.opens = sorted(self.braces)
        self.parent, stack = {}, []
        for o in opens:
            while stack and self.braces[stack[-1]] < o:
                stack.pop()
            self.parent[o] = stack[-1] if stack else None
            stack.append(o)
        self.children = collections.defaultdict(list)
        for o, p in self.parent.items():
            self.children[p].append(o)

    def line(self, pos):
        lo, hi = 0, len(self.line_starts) - 1
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if self.line_starts[mid] <= pos:
                lo = mid
            else:
                hi = mid - 1
        return lo + 1

    def block_of(self, pos):
        k = bisect.bisect_left(self.opens, pos) - 1
        o = self.opens[k] if k >= 0 else None
        while o is not None and self.braces[o] < pos:
            o = self.parent[o]
        return o

    def enclosing_parens(self, pos):
        return enclosing_parens(self.code, self.paren_back, pos)

    def braceless_bodies(self, start, end):
        """(start, end) of each braceless if/while/for/else body that begins in [start, end)."""
        spans = []
        for m in re.compile(r"\b(?:(?:if|while|for)\s*(\()|else\b)").finditer(self.code, start, end):
            after = self.parens[m.start(1)] + 1 if m.group(1) else m.end()
            body = re.compile(r"\s*").match(self.code, after).end()
            if self.code[body:body + 1] == "{" or (not m.group(1) and re.match(r"if\b", self.code[body:body + 2])):
                continue
            spans.append((body, self.stmt_end(body)))
        return spans

    def block_text(self, o):
        """Contents of the block opened at o with its child blocks, braced or braceless, blanked."""
        text = self.code[o + 1:self.braces[o]]
        for ch in self.children[o]:
            text = blank(text, ch - o - 1, self.braces[ch] - o)
        for a, b in self.braceless_bodies(o + 1, self.braces[o]):
            text = blank(text, a - o - 1, b - o - 1)
        return text

    def top_block(self, pos):
        o = self.block_of(pos)
        while o is not None and self.parent[o] is not None:
            o = self.parent[o]
        return o

    def stmt_start(self, pos):
        depth = 0
        i = pos - 1
        while i >= 0:
            c = self.code[i]
            if c == ")":
                depth += 1
            elif c == "(":
                depth -= 1
            elif depth <= 0 and c in ";{}":
                return i + 1
            i -= 1
        return 0

    def stmt_end(self, pos):
        depth = 0
        for i in range(pos, len(self.code)):
            c = self.code[i]
            if c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
            elif depth <= 0 and c in ";}":
                return i + 1
        return len(self.code)

    def braceless_body(self, pos):
        """Whether the statement at pos is the braceless body of an if/while/for/else/do."""
        s = self.stmt_start(pos)
        k = re.match(r"\s*(?:(?:if|while|for)\s*(\()|else\b|do\b)", self.code[s:pos])
        return bool(k) and not (k.group(1) and self.parens[s + k.start(1)] > pos)

    def region(self, pos):
        """Text a report for the statement at pos must appear in."""
        s = self.stmt_start(pos)
        if self.braceless_body(pos):
            return self.code[s:self.stmt_end(pos)]  # its own block
        o = self.block_of(pos)
        return self.block_text(o) if o is not None else self.code[s:self.stmt_end(pos)]

    def branch_end(self, cond_open):
        body = re.compile(r"\s*").match(self.code, self.parens[cond_open] + 1).end()
        return self.braces[body] if self.code[body:body + 1] == "{" else self.stmt_end(body)

    def branch_region(self, cond_open):
        """Condition plus the body controlled by the if/while whose '(' is at cond_open, with
        nested child blocks, braced or braceless, left out."""
        close = self.parens[cond_open]
        m = re.compile(r"\s*").match(self.code, close + 1)
        body = m.end()
        if self.code[body:body + 1] == "{":
            return self.code[cond_open:close + 1] + self.block_text(body)
        end = self.stmt_end(body)
        text = self.code[body:end]
        for a, b in self.braceless_bodies(body, end):
            text = blank(text, a - body, min(b, end) - body)
        return self.code[cond_open:close + 1] + text.partition("{")[0]

    def controlling_paren(self, pos):
        """'(' of the if/while whose condition contains pos, else None."""
        for o in self.enclosing_parens(pos):
            if re.search(r"\b(?:if|while)\s*$", self.code[max(0, o - 16):o]):
                return o
        return None

    def inside_call(self, pos, name):
        return any(re.search(r"\b" + name + r"\s*$", self.code[max(0, o - 64):o])
                   for o in self.enclosing_parens(pos))

    def tracked_until(self, var, home, start, limit):
        """Where `var`, assigned in block `home`, stops holding that value on every path, and the
        (start, end) spans before it where it holds another: after a conditional write (to the end
        of that body) or in the block of a shadowing declaration."""
        other = []
        for r in re.compile(r"\b" + re.escape(var) + r"\s*=(?!=)").finditer(self.code, start, limit):
            if re.search(r"(?:\.|->)\s*$", self.code[max(0, r.start() - 8):r.start()]):
                continue  # a member of the same name
            b = self.block_of(r.start())
            cond = self.controlling_paren(r.start())
            if cond is not None and may_skip(self.code[cond + 1:r.start()]):
                other.append((r.start(), self.branch_end(cond)))  # `if (a && (var = ...))` may skip the write
            elif self.braceless_body(r.start()) or may_skip(self.code[self.stmt_start(r.start()):r.start()]):
                other.append((r.start(), self.stmt_end(r.start())))  # `a && (var = ...);` may skip the write
            elif re.search(r"[\w*]\s*$", self.code[self.stmt_start(r.start()):r.start()]):
                other.append((r.start(), self.braces[b] if b is not None else limit))  # a declaration
            elif not self.encloses(b, home):
                other.append((r.start(), self.braces[b]))
            else:
                return r.start(), other  # unconditional: past it the variable holds something else
        return limit, other

    def encloses(self, o, inner):
        """Whether block o is block `inner` or one of its ancestors."""
        while inner is not None and inner != o:
            inner = self.parent[inner]
        return inner == o


def may_skip(before):
    """Whether a `&&`, `||` or `?` in `before`, the text of an expression up to an operand, can skip that operand. One
    inside closed parentheses, or before a comma of the same level, cannot; but a comma between `?` and its `:` is
    skipped with that whole operand."""
    depth, passed_comma, colons = 0, False, 0
    for i in reversed(range(len(before))):
        c = before[i]
        if c in ")]":
            depth += 1
        elif c in "([":
            if depth:
                depth -= 1
            else:
                passed_comma, colons = False, 0  # out into the enclosing expression
        elif depth:
            continue
        elif passed_comma:
            if c == ":":
                colons += 1
            elif c == "?" and colons:
                colons -= 1  # a complete conditional before the comma
            elif c == "?":
                return True
        elif c == ",":
            passed_comma = True
        elif c == "?" or before[i:i + 2] in ("&&", "||"):
            return True
    return False


# wait_*/schedule_timeout helpers return 0 when the time ran out.
# `{x}` is a local: `state->ret` and `state.ret` are other values.
# `!!x` and `!x == 0` ask for success.
EXPIRY = r"(?:(?<!!)!\s*{x}\b(?!\s*(?:[-.\[(]|[=!]=))|(?<![\w.!])(?<!->){x}\s*(?:==|<=)\s*0\b|\b0\s*(?:==|>=)\s*{x}\b)"
# read(x)_poll_timeout* return 0 on success and -ETIMEDOUT on expiry, nothing else
# (include/linux/iopoll.h), so a nonzero or negative result is the expiry.
POLL_CMP = r"(?<![\w.])(?<!->){x}\s*(?:==\s*-\s*ETIMEDOUT|!=\s*0|<\s*0)\b"


def _split_top(text, seps):
    """Split `text` on `seps` at parenthesis depth 0."""
    parts, depth, start, i = [], 0, 0, 0
    while i < len(text):
        c = text[i]
        if c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
        elif depth == 0:
            hit = next((sep for sep in seps if text.startswith(sep, i)), None)
            if hit:
                parts.append(text[start:i])
                i += len(hit)
                start = i
                continue
        i += 1
    parts.append(text[start:])
    return parts


def _ungroup(text):
    """Drop grouping parentheses that wrap the whole of `text`."""
    text = text.strip()
    while len(text) >= 2 and text[0] == "(" and text[-1] == ")":
        depth, wraps = 0, True
        for i, c in enumerate(text):
            if c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
                if depth == 0 and i != len(text) - 1:
                    wraps = False
                    break
        if not wraps or depth != 0:
            break
        text = text[1:-1].strip()
    return text


def _drop_negated(text):
    """`text` without its `!(...)` groups: a test in one holds when the group is false."""
    while m := re.search(r"!\s*\(", text):
        depth, end = 1, m.end()
        while depth:
            depth += {"(": 1, ")": -1}.get(text[end], 0)
            end += 1
        text = text[:m.start()] + text[end:]
    return text


def expiry_test(wait_name, var, text):
    """Whether condition `text` tests the result `var` of `wait_name` for expiry."""
    x = re.escape(var)
    text = _drop_negated(text)
    if re.match(r"readx?_poll_timeout", wait_name):
        if re.search(POLL_CMP.format(x=x), text):
            return True
        text = _ungroup(text)
        return any(_ungroup(atom) == var for atom in _split_top(text, ("||", "&&")))
    return re.search(EXPIRY.format(x=x), text)


def _bypassable(wait_name, var, text):
    """Whether a condition can be false even when its expiry atom is true."""
    text = _ungroup(text)
    disjuncts = _split_top(text, ("||",))
    if len(disjuncts) > 1:
        # `!ret || debug` is true whenever expiry holds, so it is not bypassable.
        return not any(
            expiry_test(wait_name, var, d) and not _bypassable(wait_name, var, d)
            for d in disjuncts
        )
    return len(_split_top(text, ("&&",))) > 1


def scan_c(src):
    """Findings of every preprocessor branch variant, each once.

    A variant can take one macro both ways at two depths, which no build does, and then not parse.
    That is an error only when it keeps a line that no other variant scanned."""
    found, scanned, failed = [], set(), []
    for pick, polarity in scan_configs(src):
        kept = {n for n, line in enumerate(strip_c(src, pick, polarity).split("\n")) if line.strip()}
        try:
            f = CFile(src, pick, polarity)
        except ParseError as e:
            failed.append((kept, f"#if branches {pick} (0-based line: arm): {e}"))
            continue
        scanned |= kept
        found += [fd for fd in _scan_c(f) if fd not in found]
    for kept, error in failed:
        if not kept <= scanned:
            raise ParseError(error)
    return found


def _scan_c(f):
    code = f.code
    findings = []  # (line, rule, message)

    timeout_sites = []
    for m in re.finditer(r"-\s*ETIMEDOUT\b", code):
        before = code[max(0, m.start() - 64):m.start()].rstrip()
        while before.endswith("("):
            before = before[:-1].rstrip()
        if re.search(r"\breturn$", before):
            what = "returns -ETIMEDOUT"
        elif before.endswith("=") and not re.search(r"[=!<>]=$", before):
            what = "assigns -ETIMEDOUT"
        else:
            continue
        if not REPORT_RE.search(f.region(m.start())):
            timeout_sites.append((m.start(), (f.line(m.start()), "R1", f"{what} without a report in its block")))
    branches = []  # (start, end) of reported expiry branches; a -ETIMEDOUT inside is the same site

    for m in WAIT_RE.finditer(code):
        name_end = code.index("(", m.start())
        call_end = f.parens[name_end] + 1
        if f.inside_call(m.start(), "NV_RS_WAIT_TIMEOUT"):
            continue
        cond = f.controlling_paren(m.start())
        if cond is not None:
            text = blank(code, m.start(), call_end)[cond + 1:f.parens[cond]]
            text = text[:m.start() - cond - 1] + "X" + text[m.start() - cond:]
            text = re.sub(r"\(\s*\w+\s*=\s*X\s*\)", "X", text)  # `(ret = wait()) == 0` tests the wait
            if expiry_test(m.group(0), "X", text):
                if not REPORT_RE.search(f.branch_region(cond)):
                    branches.append((cond, f.branch_end(cond)))
                    findings.append((f.line(cond), "R1",
                                     f"{m.group(0).rstrip('( ')} expiry branch without a report"))
                if not _bypassable(m.group(0), "X", text):
                    continue  # else a later test of the assigned result still sees the expiry
        stmt0 = f.stmt_start(m.start())
        a = re.search(r"\b([A-Za-z_]\w*)\s*=\s*$", code[stmt0:m.start()])
        if not a:
            continue
        var = a.group(1)
        top = f.top_block(m.start())
        limit = f.braces[top] if top is not None else len(code)
        home = f.block_of(m.start())
        if home is not None and re.search(r"[\w*]\s*$", code[stmt0:stmt0 + a.start()]):
            limit = f.braces[home]  # a local binding ends with its block
        limit, other = f.tracked_until(var, home, f.stmt_end(call_end), limit)
        for c in re.compile(r"\b(?:if|while)\s*\(").finditer(code, f.stmt_end(call_end), limit):
            if any(lo <= c.start() < hi for lo, hi in other):
                continue  # tests a value other than the wait result
            o = c.end() - 1
            text = code[o + 1:f.parens[o]]
            if not expiry_test(m.group(0), var, text):
                continue  # not the expiry test (e.g. `ret < 0` first): keep looking
            if not REPORT_RE.search(f.branch_region(o)):
                branches.append((o, f.branch_end(o)))
                findings.append((f.line(c.start()), "R1",
                                 f"'{var}' from {m.group(0).rstrip('( ')} tested for expiry without a report"))
            nested = f.braceless_body(c.start()) or not f.encloses(f.block_of(c.start()), home)
            if not nested and not _bypassable(m.group(0), var, text):
                break

    findings += [fd for pos, fd in timeout_sites if not any(a < pos < b for a, b in branches)]

    wrapper_bodies = []
    for o in sorted(f.braces):
        if f.parent[o] is not None:
            continue
        before = code[:o].rstrip()
        if not before.endswith(")"):
            continue
        po = f.paren_back[len(before) - 1]
        nm = re.search(r"([A-Za-z_]\w*)\s*$", code[max(0, po - 256):po])
        if not nm or nm.group(1) in ("if", "while", "for", "switch"):
            continue
        body = code[o + 1:f.braces[o]]
        w = re.fullmatch(r"\s*\(\s*void\s*\)\s*\(*\s*([A-Za-z_]\w*)\s*\([^;{}]*\)\s*\)*\s*;\s*", body)
        if w:
            wrapper_bodies.append((o, f.braces[o]))
            findings.append((f.line(max(0, po - 256) + nm.start(1)), "R3",
                             f"{nm.group(1)}() only discards the status of {w.group(1)}()"))

    for m in VOID_CALL_RE.finditer(code):
        if not STATUS_NAME_RE.fullmatch(m.group(1)):
            continue
        if any(o < m.start() < c for o, c in wrapper_bodies):
            continue  # reported once, as R3 at the wrapper
        findings.append((f.line(m.start()), "R2", f"status of {m.group(1)}() dropped by (void) cast"))
    return findings


def silent_ok_lines(src):
    """Line -> number of `silent-ok: <reason>` markers in comments on it."""
    comments = []
    _strip_c_lexical(src, comments)
    ok = collections.Counter()
    for a, b in comments:
        for m in SILENT_OK_RE.finditer(src, a, b):
            if m.group(1).strip():
                ok[src.count("\n", 0, m.start()) + 1] += 1
    return ok


def default_paths():
    paths = []
    for g in C_GLOBS:
        for p in sorted(glob.glob(os.path.join(ROOT, g))):
            rel = os.path.relpath(p, ROOT)
            if not rel.endswith(".mod.c") and rel not in EXCLUDE:
                paths.append(p)
    return paths


def display(path):
    rel = os.path.relpath(os.path.abspath(path), ROOT)
    return path if rel.startswith("..") else rel


def normalize(text):
    return " ".join(text.split())


def scan(paths):
    """Return [(file, line, rule, message, text)] after silent-ok suppression."""
    out = []
    for path in paths:
        with open(path, encoding="utf-8", errors="replace") as fh:
            src = fh.read()
        try:
            found = scan_c(src)
        except ParseError as e:
            raise ParseError(f"{display(path)}: cannot parse: {e}") from None
        ok = silent_ok_lines(src)
        lines = src.split("\n")
        for ln, rule, msg in sorted(found):
            hit = next((k for k in (ln - 1, ln) if ok[k] > 0), None)
            if hit is not None:
                ok[hit] -= 1
                continue
            out.append((display(path), ln, rule, msg, normalize(lines[ln - 1])))
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("paths", nargs="*", help="files to scan (default: the C shims)")
    ap.add_argument("--warn-only", action="store_true", help="report findings and parse errors, but exit 0")
    ap.add_argument("--baseline", help="accept findings listed in this JSON file")
    ap.add_argument("--write-baseline", help="write the current findings to this JSON file and exit 0")
    args = ap.parse_args(argv)

    try:
        findings = scan(args.paths or default_paths())
    except ParseError as e:
        print(f"silent errors: not checked: {e}", file=sys.stderr)
        return 0 if args.warn_only else 2

    if args.write_baseline:
        with open(args.write_baseline, "w", encoding="utf-8") as fh:
            json.dump([{"file": f, "rule": r, "text": t} for f, _, r, _, t in findings], fh, indent=1)
            fh.write("\n")
        print(f"wrote {len(findings)} findings to {args.write_baseline}")
        return 0

    accepted = collections.Counter()
    if args.baseline:
        with open(args.baseline, encoding="utf-8") as fh:
            accepted.update((e["file"], e["rule"], e["text"]) for e in json.load(fh))
    counts, baselined = collections.Counter(), 0
    for f, ln, rule, msg, text in findings:
        if accepted[(f, rule, text)] > 0:
            accepted[(f, rule, text)] -= 1
            baselined += 1
            continue
        counts[rule] += 1
        print(f"{f}:{ln}: {rule} {msg}")
    fatal = sum(counts.values())
    summary = ", ".join(f"{r}={counts[r]}" for r in ("R1", "R2", "R3"))
    extra = f", {baselined} baselined, {sum(accepted.values())} stale baseline entries" if args.baseline else ""
    print(f"silent errors: {summary}; {fatal} fatal{extra}")
    return 1 if fatal and not args.warn_only else 0


if __name__ == "__main__":
    sys.exit(main())
