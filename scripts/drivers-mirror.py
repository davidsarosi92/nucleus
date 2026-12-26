#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""The drivers' own repositories (PLAN.md §M28 D2), made from this one.

Each driver is developed and tested here, beside the server it speaks
to; its own repository (nucleus-java, nucleus-python, …) mirrors it,
read-only.  There is one commit there for each commit here that changed
what the driver's repository holds, with the author, dates and message
kept and a `nucleus-commit:` line naming the commit here.  Its tree is
the driver's folder at the root, plus what the driver uses from beside
it (the encrypted columns' test vectors; for C++ the C driver; for
Android the Java driver).  A symbolic link is replaced by what it points
to, a Markdown link out of the folder points at this repository, and
the README says it is a mirror (CONTRIBUTING.md too).

The same commits here make the same commits there, on any machine (each
keeps its author, committer and dates), so a mirror is continued from
its last `nucleus-commit:` and pushed fast-forward, never forced.  The
idea is Copybara's (Google), the Kubernetes publishing-bot's and
splitsh-lite's (Symfony), from their documentation.

    scripts/drivers-mirror.py export <driver|all> <repository> [--upto REV]
        continues each repository's main (made if missing); with `all`,
        <repository> is a folder holding nucleus-<driver> for each
    scripts/drivers-mirror.py snapshot <driver|all> <folder> [--upto REV]
        the tree at REV alone, checked out in <folder>/nucleus-<driver>:
        what CI tests standing alone
    scripts/drivers-mirror.py list
"""

import argparse
import os
import posixpath
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HOME = "https://github.com/davidsarosi92/nucleus"
VECTORS = "drivers/encrypted-columns.txt"
EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
TRAILER = "nucleus-commit:"


class Driver:
    def __init__(self, folder, extra=None, watch=(), embedded=False):
        # The folder (the mirror's root); what is added from beside it,
        # here → there; paths beside it its symbolic links point at.
        self.folder = folder
        self.extra = extra or {}
        self.watch = list(watch)
        self.embedded = embedded

    def inputs(self):
        return [self.folder, *self.extra, *self.watch]


DRIVERS = {
    "android": Driver("drivers/android", {"drivers/java/src": "java/src"}, embedded=True),
    "c": Driver("drivers/c", {VECTORS: "encrypted-columns.txt"}),
    "dart": Driver("drivers/dart", {VECTORS: "encrypted-columns.txt"}, embedded=True),
    "django": Driver("drivers/django"),
    "cpp": Driver("drivers/cpp", {"drivers/c/nucleus.c": "c/nucleus.c", "drivers/c/nucleus.h": "c/nucleus.h"}),
    "dotnet": Driver("drivers/dotnet", {VECTORS: "encrypted-columns.txt"}),
    "go": Driver("drivers/go", {VECTORS: "encrypted-columns.txt"}),
    "java": Driver("drivers/java", {VECTORS: "encrypted-columns.txt"}),
    "hibernate": Driver("drivers/hibernate"),
    "js": Driver("drivers/js", {VECTORS: "encrypted-columns.txt"}, embedded=True),
    "python": Driver("drivers/python", {VECTORS: "encrypted-columns.txt"}, embedded=True),
    "swift": Driver("drivers/swift", watch=("drivers/c/nucleus.c", "drivers/c/nucleus.h"), embedded=True),
}


def git(*args, cwd=ROOT, data=None, env=None, text=True):
    r = subprocess.run(["git", "-c", "commit.gpgsign=false", *args], cwd=cwd, input=data,
                       capture_output=True, text=text, env=env, timeout=600)
    if r.returncode != 0:
        err = r.stderr if text else r.stderr.decode(errors="replace")
        raise SystemExit(f"git {' '.join(args[:3])} … in {cwd}: {err.strip()}")
    return r.stdout


def blob(sha):
    return git("cat-file", "blob", sha, text=False)


def note(name, d):
    """The README's note: where the driver lives."""
    text = (f"**This repository mirrors [`{d.folder}`]({HOME}/tree/main/{d.folder}) of "
            f"[nucleus]({HOME})**, where the driver is developed and tested beside the "
            f"server: issues and pull requests go there.  Each commit here is one of "
            f"nucleus's, named by its `{TRAILER}` line.")
    if d.embedded:
        text += ("  The engine of the embedded edition is built there too; its releases "
                 "carry it.")
    return "\n".join(_wrap(text, "> ")) + "\n"


def _wrap(text, prefix, width=76):
    lines, line = [], ""
    for word in text.split(" "):
        if line and len(prefix + line + " " + word) > width:
            lines.append(prefix + line)
            line = word
        else:
            line = f"{line} {word}" if line else word
    lines.append(prefix + line)
    return lines


def contributing(name, d):
    return (f"# Contributing\n\n"
            f"This repository is a read-only mirror of [`{d.folder}`]({HOME}/tree/main/{d.folder}) "
            f"in [nucleus]({HOME}), made from it on every change (PLAN.md §M28 D2 there).  "
            f"Issues and pull requests go to nucleus: the driver is changed and tested there, "
            f"beside the server — see its [CONTRIBUTING.md]({HOME}/blob/main/CONTRIBUTING.md).\n")


LINK = re.compile(r"(\]\()([^)\s]+)(\)|\s)")
REFERENCE = re.compile(r"^(\s*\[[^\]]+\]:\s*)(\S+)", re.M)


def relink(text, source, d, commit):
    """Links out of the driver's folder, pointed at nucleus at `commit`."""
    def target(t):
        if re.match(r"^[a-zA-Z][a-zA-Z0-9+.-]*:", t) or t.startswith(("#", "/")):
            return t
        path, hash_, anchor = t.partition("#")
        resolved = posixpath.normpath(posixpath.join(posixpath.dirname(source), path))
        if resolved == d.folder or resolved.startswith(d.folder + "/"):
            return t
        return f"{HOME}/blob/{commit}/{resolved}{hash_}{anchor}"

    text = LINK.sub(lambda m: m.group(1) + target(m.group(2)) + m.group(3), text)
    return REFERENCE.sub(lambda m: m.group(1) + target(m.group(2)), text)


def files(commit, d):
    """The mirror's files at `commit`: path → (mode, sha, source), or None
    while the driver's folder does not exist yet."""
    listed = {}
    for entry in git("ls-tree", "-r", "-z", commit, "--", *d.inputs()).split("\0"):
        if entry:
            meta, path = entry.split("\t", 1)
            mode, _, sha = meta.split(" ")
            listed[path] = (mode, sha)
    if not any(p.startswith(d.folder + "/") for p in listed):
        return None
    out = {}

    def place(path, there):
        mode, sha = listed[path]
        if mode == "120000":
            # A symbolic link: what it points to (within the inputs).
            pointed = posixpath.normpath(posixpath.join(posixpath.dirname(path), blob(sha).decode()))
            if pointed not in listed:
                raise SystemExit(f"{path} points at {pointed}: add it to the driver's watch list")
            mode, sha = listed[pointed]
        out[there] = (mode, sha, path)

    for path in listed:
        if path.startswith(d.folder + "/"):
            place(path, path[len(d.folder) + 1:])
    for here, there in d.extra.items():
        for path in listed:
            if path == here:
                place(path, there)
            elif path.startswith(here + "/"):
                place(path, there + path[len(here):])
    return out


class Mirror:
    """A mirror repository being written."""

    def __init__(self, path):
        self.path = path
        self.known = set()

    def has(self, shas):
        missing = [s for s in shas if s not in self.known]
        if not missing:
            return set()
        out = git("cat-file", "--batch-check", cwd=self.path, data="\n".join(missing) + "\n")
        absent = {line.split()[0] for line in out.splitlines() if line.endswith(" missing")}
        self.known.update(set(missing) - absent)
        return absent

    def copy(self, shas):
        """Blobs from here, written there (one pack)."""
        absent = self.has(shas)
        if absent:
            pack = git("pack-objects", "--stdout", "-q", data=("\n".join(absent) + "\n").encode(), text=False)
            git("unpack-objects", "-q", cwd=self.path, data=pack, text=False)
            self.known.update(absent)

    def write(self, data):
        sha = git("hash-object", "-w", "--stdin", cwd=self.path, data=data, text=False).decode().strip()
        self.known.add(sha)
        return sha

    def tree(self, entries):
        """`entries`: path → (mode, sha); the tree's sha."""
        here, below = [], {}
        for path, (mode, sha) in entries.items():
            first, sep, rest = path.partition("/")
            if sep:
                below.setdefault(first, {})[rest] = (mode, sha)
            else:
                here.append(f"{mode} blob {sha}\t{first}")
        for name, sub in below.items():
            here.append(f"040000 tree {self.tree(sub)}\t{name}")
        return git("mktree", "-z", cwd=self.path, data="\0".join(here) + "\0" if here else "").strip()


def tree_at(m, name, d, commit, listed):
    entries = {}
    plain = [sha for (_, sha, _) in listed.values()]
    m.copy(plain)
    for there, (mode, sha, source) in listed.items():
        if there.endswith(".md") and source.startswith(d.folder + "/"):
            text = blob(sha).decode()
            changed = relink(text, source, d, commit)
            if there == "README.md":
                first, nl, rest = changed.partition("\n")
                changed = (first + "\n\n" + note(name, d) + rest) if first.startswith("# ") \
                    else note(name, d) + "\n" + changed
            if changed != text:
                sha = m.write(changed.encode())
        entries[there] = (mode, sha)
    entries["CONTRIBUTING.md"] = ("100644", m.write(contributing(name, d).encode()))
    return m.tree(entries)


def fingerprints(commits, d):
    """Per commit, the object ids of the driver's inputs (unchanged ids:
    nothing for the mirror)."""
    paths = d.inputs()
    query = "".join(f"{c}:{p}\n" for c in commits for p in paths)
    out = ["-" if line.endswith(" missing") else line
           for line in git("cat-file", "--batch-check=%(objectname)", data=query).splitlines()]
    return {c: tuple(out[i * len(paths):(i + 1) * len(paths)]) for i, c in enumerate(commits)}


def commit_as(m, commit, tree, parent, extra=""):
    raw = git("log", "-1", "--date=raw", "--format=%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%B", commit)
    an, ae, ad, cn, ce, cd, body = raw.split("\0", 6)
    env = dict(os.environ, GIT_AUTHOR_NAME=an, GIT_AUTHOR_EMAIL=ae, GIT_AUTHOR_DATE=ad,
               GIT_COMMITTER_NAME=cn, GIT_COMMITTER_EMAIL=ce, GIT_COMMITTER_DATE=cd)
    message = body.rstrip() + "\n\n" + extra + f"{TRAILER} {commit}\n"
    args = ["commit-tree", "--no-gpg-sign", tree, "-F", "-"] + (["-p", parent] if parent else [])
    return git(*args, cwd=m.path, data=message, env=env).strip()


def prepare(path):
    bare = all(os.path.exists(os.path.join(path, f)) for f in ("HEAD", "objects", "refs"))
    if not bare and not os.path.isdir(os.path.join(path, ".git")):
        if os.path.isdir(path) and os.listdir(path):
            raise SystemExit(f"{path}: not empty and not a git repository")
        os.makedirs(path, exist_ok=True)
        git("init", "-q", "-b", "main", path, cwd=ROOT)
    return Mirror(path)


def settle(m, old, new):
    """main moved to `new`; the working tree too, when main is checked out
    (failing, and main left, rather than losing a change made there)."""
    head = subprocess.run(["git", "symbolic-ref", "-q", "HEAD"], cwd=m.path,
                          capture_output=True, text=True).stdout.strip()
    if head == "refs/heads/main" and not git("rev-parse", "--is-bare-repository", cwd=m.path).strip() == "true":
        git("read-tree", "-m", "-u", old or EMPTY_TREE, new, cwd=m.path)
    git("update-ref", "refs/heads/main", new, *([old] if old else []), cwd=m.path)


def export(name, path, upto):
    d = DRIVERS[name]
    m = prepare(path)
    upto = git("rev-parse", "--verify", upto + "^{commit}").strip()
    tip = git("rev-parse", "-q", "--verify", "refs/heads/main", cwd=path).strip() if \
        subprocess.run(["git", "rev-parse", "-q", "--verify", "refs/heads/main"], cwd=path,
                       capture_output=True).returncode == 0 else ""
    last = ""
    if tip:
        found = re.findall(rf"^{TRAILER} ([0-9a-f]{{40}})$", git("log", "-1", "--format=%B", tip, cwd=path), re.M)
        if not found:
            raise SystemExit(f"{path}: main's last commit names no {TRAILER}")
        last = found[-1]
        if subprocess.run(["git", "merge-base", "--is-ancestor", last, upto], cwd=ROOT).returncode != 0:
            raise SystemExit(f"{path}: its last commit, nucleus {last[:12]}, is not before {upto[:12]}")
    commits = git("rev-list", "--first-parent", "--reverse", f"{last}..{upto}" if last else upto).split()
    prints = fingerprints(([last] if last else []) + commits, d)
    before = prints[last] if last else None
    parent, made = tip or None, 0
    for c in commits:
        if prints[c] == before:
            continue
        before = prints[c]
        listed = files(c, d)
        if listed is None:
            continue
        tree = tree_at(m, name, d, c, listed)
        if parent and git("rev-parse", parent + "^{tree}", cwd=path).strip() == tree:
            continue
        parent = commit_as(m, c, tree, parent)
        made += 1
    if parent and parent != tip:
        settle(m, tip, parent)
    print(f"nucleus-{name}: {made} commit(s) mirrored; main at {(parent or '-')[:12]} "
          f"(nucleus {upto[:12]})")


def snapshot(name, folder, upto):
    d = DRIVERS[name]
    path = os.path.join(folder, f"nucleus-{name}")
    if os.path.exists(path):
        raise SystemExit(f"{path} exists")
    m = prepare(path)
    upto = git("rev-parse", "--verify", upto + "^{commit}").strip()
    listed = files(upto, d)
    if listed is None:
        raise SystemExit(f"{d.folder} is not in {upto[:12]}")
    new = commit_as(m, upto, tree_at(m, name, d, upto, listed), None, "(A snapshot: the tree alone.)\n\n")
    settle(m, None, new)
    print(f"nucleus-{name}: {path}")


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    for cmd in ("export", "snapshot"):
        s = sub.add_parser(cmd)
        s.add_argument("driver", choices=[*DRIVERS, "all"])
        s.add_argument("path")
        s.add_argument("--upto", default="HEAD")
    sub.add_parser("list")
    a = p.parse_args()
    if a.cmd == "list":
        for name, d in DRIVERS.items():
            print(f"nucleus-{name}\t{d.folder}\t{' '.join(d.extra) or '-'}")
        return
    names = list(DRIVERS) if a.driver == "all" else [a.driver]
    for name in names:
        if a.cmd == "export":
            export(name, os.path.join(a.path, f"nucleus-{name}") if a.driver == "all" else a.path, a.upto)
        else:
            snapshot(name, a.path, a.upto)


if __name__ == "__main__":
    sys.exit(main())
