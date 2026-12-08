#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""A similarity scan of nucleus's code against other projects
(PROVENANCE.md; the report: docs/similarity.md).

    scripts/similarity.py fetch      clone the corpus (scripts/similarity-corpus.tsv,
                                     one shallow clone each) into target/similarity/
    scripts/similarity.py selftest   how much copied code the scan finds: pieces of
                                     the corpus's Rust, renamed and reformatted
    scripts/similarity.py scan       nucleus against the corpus: the matches, longest
                                     first (markdown)

Fingerprints by winnowing (Schleimer, Wilkerson and Aiken, "Winnowing:
local algorithms for document fingerprinting", SIGMOD 2003 — MOSS's
method): hashes of every k tokens in a row, and of each window of w
hashes the smallest, so that any match of k + w - 1 tokens or more is
found whatever surrounds it.  Two passes:

- code, Rust against Rust: tokens with identifiers, numbers and strings
  made one token each (a renamed copy matches), comments dropped;
- comments, against every language: words of the comments, lowercase
  (a translation from C or C++ keeps its comments more often than its
  code's shape — the code itself cannot be compared across languages).

A match is reported when it spans at least MIN_CODE tokens (about ten
lines of code) or MIN_WORDS words of comments.  Hashes found in many of
the corpus's files (boilerplate every project has) are not counted.
"""

import array
import collections
import hashlib
import json
import os
import random
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORK = os.path.join(ROOT, "target", "similarity")
CORPUS = os.path.join(ROOT, "scripts", "similarity-corpus.tsv")

K_CODE, W_CODE, MIN_CODE = 25, 20, 80
K_WORDS, W_WORDS, MIN_WORDS = 8, 6, 16
COMMON = 8  # a hash in more of the corpus's files than this is boilerplate

RUST_KEYWORDS = set(
    "as async await break const continue crate dyn else enum extern false fn for if impl in let "
    "loop match mod move mut pub ref return self Self static struct super trait true type unsafe "
    "use where while".split()
)
C_EXT = (".c", ".h", ".cc", ".cpp", ".hpp", ".cxx", ".hh", ".y", ".l", ".java", ".go")

TOKEN = re.compile(
    r"""(?P<lc>//[^\n]*)
      | (?P<bc>/\*.*?\*/)
      | (?P<hc>\#[^\n]*)
      | (?P<raw>br?\#*"|r\#+"|r")
      | (?P<str>b?"(?:[^"\\]|\\.)*")
      | (?P<chr>b?'(?:[^'\\\n]|\\[^\n]{1,10})')
      | (?P<life>'[A-Za-z_]\w*)
      | (?P<id>[A-Za-z_]\w*)
      | (?P<num>\d[\w.]*)
      | (?P<ws>\s+)
      | (?P<op>::|->|=>|==|!=|<=|>=|&&|\|\||<<|>>|\+=|-=|\*=|/=|\.\.=?|.)""",
    re.S | re.X,
)


def lex(text, hash_comments):
    """(kind, value, line) of `text`'s tokens; comments as ("comment", text)."""
    out, at, line = [], 0, 1
    n = len(text)
    while at < n:
        m = TOKEN.match(text, at)
        kind = m.lastgroup
        value = m.group()
        if kind == "hc" and not hash_comments:
            kind, value = "op", "#"
            m_end = at + 1
        else:
            m_end = m.end()
        if kind == "raw":  # r#"…"# — to its own closing quote and hashes
            hashes = value.count("#")
            close = '"' + "#" * hashes
            end = text.find(close, m_end)
            m_end = n if end < 0 else end + len(close)
            value = text[at:m_end]
            kind = "str"
        if kind in ("lc", "bc", "hc"):
            out.append(("comment", value, line))
        elif kind != "ws":
            out.append((kind, value, line))
        line += text.count("\n", at, m_end)
        at = m_end
    return out


def code_tokens(toks):
    seq = []
    for kind, value, line in toks:
        if kind == "comment":
            continue
        if kind == "id":
            v = value if value in RUST_KEYWORDS else "V"
        elif kind in ("num",):
            v = "N"
        elif kind in ("str", "chr"):
            v = "S"
        elif kind == "life":
            v = "L"
        else:
            v = value
        seq.append((v, line))
    return seq


SKIP_COMMENT = re.compile(r"SPDX-|copyright|licen[cs]e", re.I)


def comment_words(toks):
    seq = []
    for kind, value, line in toks:
        if kind != "comment" or SKIP_COMMENT.search(value):
            continue
        for i, part in enumerate(value.split("\n")):
            for w in re.findall(r"[a-z0-9]+", part.lower()):
                seq.append((w, line + i))
    return seq


def h(items):
    return int.from_bytes(hashlib.blake2b("\x1f".join(items).encode(), digest_size=8).digest(), "big")


def winnow(seq, k, w):
    """(hash, index of the k-gram's first item) chosen by winnowing."""
    if len(seq) < k:
        return []
    vals = [v for v, _ in seq]
    grams = [h(vals[i:i + k]) for i in range(len(vals) - k + 1)]
    # Each window's smallest hash (the rightmost of equals), by a deque of
    # candidates in increasing order: linear time.
    out, last, dq = [], -1, collections.deque()
    for i, g in enumerate(grams):
        while dq and grams[dq[-1]] >= g:
            dq.pop()
        dq.append(i)
        if dq[0] <= i - w:
            dq.popleft()
        if i >= min(w, len(grams)) - 1 and dq[0] != last:
            last = dq[0]
            out.append((grams[last], last))
    return out


def files_of(top, exts):
    for d, dirs, names in os.walk(top):
        dirs[:] = [x for x in dirs if x not in (".git", "target", "node_modules", "vendor")]
        for name in names:
            if name.endswith(exts):
                yield os.path.join(d, name)


def read(path):
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError:
        return ""


def corpus():
    rows = []
    for line in open(CORPUS, encoding="utf-8"):
        line = line.strip()
        if line and not line.startswith("#"):
            name, url, lang, *paths = line.split("\t")
            rows.append((name, url, lang, paths))
    return rows


def fetch():
    os.makedirs(WORK, exist_ok=True)
    lock = {}
    for name, url, lang, paths in corpus():
        dest = os.path.join(WORK, "src", name)
        if not os.path.isdir(dest):
            subprocess.run(["git", "clone", "-q", "--depth", "1", "--filter=blob:none", "--no-checkout", url, dest], check=True)
            if paths:
                subprocess.run(["git", "-C", dest, "sparse-checkout", "set", *paths], check=True)
            subprocess.run(["git", "-C", dest, "checkout", "-q"], check=True)
        sha = subprocess.run(["git", "-C", dest, "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        lock[name] = {"url": url, "commit": sha, "lang": lang, "paths": paths}
        print(f"{name} {sha[:12]}", flush=True)
    json.dump(lock, open(os.path.join(WORK, "corpus.lock.json"), "w"), indent=1)


class Index:
    """The corpus's fingerprints: hash -> [(file id, item index)]."""

    def __init__(self):
        self.files = []  # (project, path, lines of items)
        self.code = collections.defaultdict(list)
        self.words = collections.defaultdict(list)

    def add(self, project, path):
        text = read(path)
        is_rust = path.endswith(".rs")
        toks = lex(text, hash_comments=False)
        fid = len(self.files)
        cs = code_tokens(toks) if is_rust else []
        ws = comment_words(toks)
        self.files.append((project, path, array.array("i", (l for _, l in cs)), array.array("i", (l for _, l in ws))))
        for hv, i in winnow(cs, K_CODE, W_CODE):
            self.code[hv].append((fid, i))
        for hv, i in winnow(ws, K_WORDS, W_WORDS):
            self.words[hv].append((fid, i))

    def prune(self):
        for table in (self.code, self.words):
            for hv in [hv for hv, hits in table.items() if len({f for f, _ in hits}) > COMMON]:
                del table[hv]


def load_index(only_rust=False):
    lock = json.load(open(os.path.join(WORK, "corpus.lock.json")))
    idx = Index()
    for name, meta in lock.items():
        top = os.path.join(WORK, "src", name)
        exts = (".rs",) if meta["lang"] == "rust" else C_EXT
        if only_rust and meta["lang"] != "rust":
            continue
        n = 0
        for path in files_of(top, exts):
            idx.add(name, path)
            n += 1
        print(f"  indexed {name}: {n} files", file=sys.stderr, flush=True)
    idx.prune()
    return idx, lock


def regions(seq, hits_for, k, min_len):
    """Runs of matches between `seq` and one corpus file: (our first item,
    our last item, corpus file, its first item, its last item, matched
    items).  A hash met at several places of a file (code that repeats
    itself) gives several candidates: each run is a chain along a
    diagonal (both sides advancing alike, within a gap), several kept at
    once; of the runs overlapping on our side, the longest is reported."""
    pairs = collections.defaultdict(list)
    for hv, i in hits_for:
        for fid, j in hv:
            pairs[fid].append((i, j))
    found = []
    for fid, ps in pairs.items():
        ps.sort()
        runs = []  # [first i, first j, last i, last j, count]
        for i, j in ps:
            best = None
            for r in runs:
                di, dj = i - r[2], j - r[3]
                if 0 < di <= 2 * k and 0 < dj <= 2 * k and abs(dj - di) <= k:
                    if best is None or abs(dj - di) < best[0]:
                        best = (abs(dj - di), r)
            if best:
                r = best[1]
                r[2], r[3], r[4] = i, j, r[4] + 1
            else:
                runs.append([i, j, i, j, 1])
        runs.sort(key=lambda r: r[2] - r[0], reverse=True)
        taken = []
        for a, ca, b, cb, n in runs:
            b, cb = b + k - 1, cb + k - 1
            if b - a + 1 < min_len or any(a <= tb and ta <= b for ta, tb in taken):
                continue
            taken.append((a, b))
            found.append((a, b, fid, ca, cb, n))
    return found


def ours():
    files = subprocess.run(["git", "ls-files"], cwd=ROOT, check=True, capture_output=True, text=True).stdout.split()
    tp = re.compile(r"^(crates/sql/src/text/snowball/|crates/sql/src/text/(stop_words|word_breaks|sentence_breaks)\.rs|modules/local-models/src/tokenizer/(grapheme_breaks|bert_tables)\.rs|scripts/similarity\.py)")
    for f in files:
        if f.endswith((".rs",) + C_EXT + (".py", ".ts", ".js", ".swift", ".kt")) and not tp.match(f) and "/tests/data/" not in f:
            if not os.path.islink(os.path.join(ROOT, f)):
                yield f


def scan_text(idx, text, is_rust, hash_comments=False):
    toks = lex(text, hash_comments)
    cs = code_tokens(toks) if is_rust else []
    ws = comment_words(toks)
    res = []
    for kind, seq, table, k, w, mn in (
        ("code", cs, idx.code, K_CODE, W_CODE, MIN_CODE),
        ("comments", ws, idx.words, K_WORDS, W_WORDS, MIN_WORDS),
    ):
        hits = [(table[hv], i) for hv, i in winnow(seq, k, w) if hv in table]
        for a, b, fid, ca, cb, n in regions(seq, hits, k, mn):
            project, path, clines, wlines = idx.files[fid]
            lines = clines if kind == "code" else wlines
            res.append({
                "kind": kind, "items": b - a + 1,
                "ours": (seq[a][1], seq[min(b, len(seq) - 1)][1]),
                "project": project,
                "theirs": os.path.relpath(path, os.path.join(WORK, "src", project)),
                "their_lines": (lines[ca], lines[min(cb, len(lines) - 1)]),
            })
    return res


def scan():
    idx, lock = load_index()
    found = []
    for f in ours():
        for r in scan_text(idx, read(os.path.join(ROOT, f)), f.endswith(".rs"), f.endswith((".py", ".sh"))):
            r["file"] = f
            found.append(r)
    for r in found:
        r["verbatim"] = verbatim(r)
    found.sort(key=lambda r: (r["kind"], -r["verbatim"], -r["items"]))
    json.dump({"corpus": lock, "found": found}, open(os.path.join(WORK, "found.json"), "w"), indent=1)
    print("| kind | nucleus | lines | project | file | lines | matched | verbatim |")
    print("|---|---|---|---|---|---|---:|---:|")
    for r in found:
        unit = "tokens" if r["kind"] == "code" else "words"
        print(f"| {r['kind']} | `{r['file']}` | {r['ours'][0]}–{r['ours'][1]} | {r['project']} | `{r['theirs']}` | {r['their_lines'][0]}–{r['their_lines'][1]} | {r['items']} {unit} | {r['verbatim']} |")


def verbatim(r):
    """The longest run of identical items — tokens as written (names,
    numbers and strings kept), or words — in the two sides of a match:
    a copy keeps much of it; code merely shaped alike, little."""
    import difflib

    def side(path, lines, is_ours):
        toks = lex(read(path), path.endswith((".py", ".sh")))
        lo, hi = lines
        if r["kind"] == "code":
            return [v for k, v, l in toks if k != "comment" and lo <= l <= hi]
        return [w for w, l in comment_words(toks) if lo <= l <= hi]

    a = side(os.path.join(ROOT, r["file"]), r["ours"], True)
    b = side(os.path.join(WORK, "src", r["project"], r["theirs"]), r["their_lines"], False)
    m = difflib.SequenceMatcher(None, a, b, autojunk=False).find_longest_match(0, len(a), 0, len(b))
    return m.size
    print(f"\n{len(found)} match(es)", file=sys.stderr)


def disguise(text, rng):
    """`text` renamed and reformatted as one hiding a copy would: every
    identifier but the keywords renamed consistently, comments dropped,
    the layout changed."""
    names = {}

    def rename(w):
        if w in RUST_KEYWORDS:
            return w
        if w not in names:
            names[w] = f"x{len(names)}_{rng.randrange(1000)}"
        return names[w]

    toks = lex(text, hash_comments=False)
    out = []
    for kind, value, _ in toks:
        if kind == "comment":
            continue
        out.append(rename(value) if kind == "id" else value)
    return " \n".join(" ".join(out[i:i + 7]) for i in range(0, len(out), 7))


def selftest():
    idx, _ = load_index(only_rust=True)
    rng = random.Random(1)
    rust = [i for i, f in enumerate(idx.files) if f[1].endswith(".rs")]
    tried = found = 0
    for _ in range(400):
        fid = rng.choice(rust)
        project, path, _, _ = idx.files[fid]
        lines = read(path).split("\n")
        if len(lines) < 80:
            continue
        a = rng.randrange(0, len(lines) - 40)
        piece = "\n".join(lines[a:a + 30])
        seq = code_tokens(lex(piece, False))
        if len(seq) < 2 * MIN_CODE:
            continue
        tried += 1
        hits = scan_text(idx, disguise(piece, rng), True)
        if any(r["kind"] == "code" and r["project"] == project for r in hits):
            found += 1
        if tried == 100:
            break
    print(f"selftest: {found} of {tried} renamed, reformatted 30-line pieces found")


if __name__ == "__main__":
    cmds = {"fetch": fetch, "scan": scan, "selftest": selftest}
    if len(sys.argv) != 2 or sys.argv[1] not in cmds:
        sys.exit(__doc__)
    cmds[sys.argv[1]]()
