#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""The contributor licence agreement's check on pull requests (CLA.md).

    scripts/cla.py event      what a GitHub event asks (the cla workflow)
    scripts/cla.py selftest   its rules, checked without GitHub

A pull request's people — the authors of its commits, their
`Co-authored-by:` co-authors, and whoever opened it — each sign once, by
commenting the sentence below on a pull request.  A signature is kept in
`signatures/cla.json` on the `cla-signatures` branch, by GitHub account
number (a name can change).  The check sets the head commit's `cla`
status, and keeps one comment on the pull request saying who is still to
sign — this version: each new one (CLA.md §9) is asked for again.  The
repository's owner and bots sign nothing; nor does an AI
assistant named as a co-author (its user is the author, PROVENANCE.md).

Run by `.github/workflows/cla.yml` on `workflow_run` (once `CLA
trigger`, which a pull request runs with no rights, has run) and on
`issue_comment`: on the default branch's code, never the pull request's —
it reads the pull request through GitHub's API only, so a pull request
cannot set its own `cla` status.  (Not `pull_request_target`: GitHub
blocks it by default in public repositories since 2026-12-02.)  Standard
library only.
"""

import base64
import datetime
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

VERSION = "1.0"
SENTENCE = f"I sign the nucleus CLA, version {VERSION}"
BRANCH = "cla-signatures"
FILE = "signatures/cla.json"
CONTEXT = "cla"
MARK = "<!-- nucleus-cla -->"
# Co-authors that are tools, not people: they hold no copyright.
TOOL_EMAILS = {"noreply@anthropic.com"}
API = "https://api.github.com"


def normal(text):
    """A comment's words, for comparing with the sentence: whitespace
    made one, case and a final full stop ignored."""
    return " ".join(text.split()).rstrip(".").casefold()


def signs(body):
    return normal(body) == normal(SENTENCE)


def noreply(email):
    """A GitHub account from its no-reply address (`ID+name@users.
    noreply.github.com`, or the older `name@…`): (id or None, name)."""
    m = re.fullmatch(r"(?:(\d+)\+)?([A-Za-z0-9-]+)@users\.noreply\.github\.com", email.strip())
    if not m:
        return None
    return (int(m.group(1)) if m.group(1) else None, m.group(2))


def co_authors(message):
    """A commit message's `Co-authored-by: Name <email>` lines."""
    out = []
    for line in message.splitlines():
        m = re.match(r"\s*co-authored-by:\s*(.*?)\s*<([^>]+)>\s*$", line, re.I)
        if m:
            out.append((m.group(1), m.group(2)))
    return out


def is_bot(login):
    return login.endswith("[bot]")


def people(pr_user, commits):
    """Who must sign: GitHub accounts {id: login}, and authors no account
    could be found for [(name, where)].  `commits` as the API lists
    them."""
    accounts, unknown = {}, []

    def account(uid, login):
        if not is_bot(login):
            accounts[uid] = login

    if pr_user:
        account(pr_user["id"], pr_user["login"])
    for c in commits:
        sha = c["sha"][:10]
        if c.get("author"):
            account(c["author"]["id"], c["author"]["login"])
        else:
            a = c["commit"]["author"]
            unknown.append((a.get("name") or a.get("email") or "?", sha))
        for name, email in co_authors(c["commit"]["message"]):
            if email.strip().casefold() in TOOL_EMAILS:
                continue
            gh = noreply(email)
            if gh and gh[0] is not None:
                account(gh[0], gh[1])
            elif gh:
                unknown.append((f"{name} (@{gh[1]})", sha))
            else:
                unknown.append((name, sha))
    return accounts, unknown


def unsigned(accounts, signatures, owner):
    """Those of `accounts` who have not signed this version (the holder
    may ask for each new one, CLA.md §9): [(id, login)]."""
    signed = {s["id"] for s in signatures if s.get("version") == VERSION}
    return sorted(
        (uid, login)
        for uid, login in accounts.items()
        if uid not in signed and login.casefold() != owner.casefold()
    )


def message(missing, unknown):
    """The pull request's comment."""
    doc = f"https://github.com/{os.environ.get('GITHUB_REPOSITORY', 'davidsarosi92/nucleus')}/blob/main/CLA.md"
    if not missing and not unknown:
        return f"{MARK}\nEveryone in this pull request has signed the [CLA]({doc}). Thank you."
    lines = [
        MARK,
        "Thank you for this pull request.  Before it can be merged, each of its "
        f"authors signs the [nucleus Contributor Licence Agreement]({doc}) — once, "
        "for all their contributions.  It grants a licence (you keep your "
        "copyright); why it is asked: the CLA's first paragraphs.",
        "",
        "To sign, comment on this pull request, exactly:",
        "",
        f"    {SENTENCE}",
    ]
    if missing:
        lines += ["", "Still to sign: " + ", ".join(f"@{login}" for _, login in missing)]
    if unknown:
        lines += [
            "",
            "Authors not linked to a GitHub account (commit them with an "
            "address of your account, or add it there; then comment `recheck`):",
        ]
        lines += [f"- {name} (commit {sha})" for name, sha in unknown]
    return "\n".join(lines)


# GitHub's API.


def call(method, path, body=None, ok404=False):
    req = urllib.request.Request(
        API + path,
        method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={
            "Authorization": f"Bearer {os.environ['GITHUB_TOKEN']}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "nucleus-cla",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            text = r.read()
            return json.loads(text) if text else None
    except urllib.error.HTTPError as e:
        if ok404 and e.code == 404:
            return None
        raise SystemExit(f"cla: {method} {path}: {e.code} {e.read()[:300]!r}")


def repo():
    return os.environ["GITHUB_REPOSITORY"]


def read_signatures():
    """The signatures, and the file's blob (None: not there yet)."""
    got = call("GET", f"/repos/{repo()}/contents/{FILE}?ref={BRANCH}", ok404=True)
    if not got:
        return [], None
    return json.loads(base64.b64decode(got["content"])), got["sha"]


def ensure_branch():
    """The signatures' branch, made (with no history of its own) if it
    is not there."""
    if call("GET", f"/repos/{repo()}/git/ref/heads/{BRANCH}", ok404=True):
        return
    readme = (
        "The signatures of nucleus's contributor licence agreement (CLA.md "
        "on the main branch), kept by scripts/cla.py.\n"
    )
    blob = call("POST", f"/repos/{repo()}/git/blobs", {"content": readme, "encoding": "utf-8"})
    tree = call(
        "POST",
        f"/repos/{repo()}/git/trees",
        {"tree": [{"path": "README", "mode": "100644", "type": "blob", "sha": blob["sha"]}]},
    )
    commit = call(
        "POST",
        f"/repos/{repo()}/git/commits",
        {"message": "The CLA's signatures", "tree": tree["sha"], "parents": []},
    )
    call("POST", f"/repos/{repo()}/git/refs", {"ref": f"refs/heads/{BRANCH}", "sha": commit["sha"]})


def record(user, pr, comment_url):
    """Adds `user`'s signature, unless there: whether it was added."""
    ensure_branch()
    for attempt in range(5):
        signatures, blob = read_signatures()
        if any(s["id"] == user["id"] and s.get("version") == VERSION for s in signatures):
            return False
        signatures.append(
            {
                "id": user["id"],
                "login": user["login"],
                "version": VERSION,
                "signed_at": datetime.datetime.now(datetime.timezone.utc).strftime(
                    "%Y-%m-%dT%H:%M:%SZ"
                ),
                "pull_request": pr,
                "comment": comment_url,
            }
        )
        body = {
            "message": f"{user['login']} signs the CLA, version {VERSION} (#{pr})",
            "content": base64.b64encode(
                (json.dumps(signatures, indent=2, ensure_ascii=False) + "\n").encode()
            ).decode(),
            "branch": BRANCH,
        }
        if blob:
            body["sha"] = blob
        try:
            call("PUT", f"/repos/{repo()}/contents/{FILE}", body)
            return True
        except SystemExit as e:
            # Another signature written meanwhile: read again.
            if " 409 " not in str(e) and " 422 " not in str(e) or attempt == 4:
                raise
            time.sleep(1 + attempt)
    return False


def check(number):
    pr = call("GET", f"/repos/{repo()}/pulls/{number}")
    commits, page = [], 1
    while True:
        got = call("GET", f"/repos/{repo()}/pulls/{number}/commits?per_page=100&page={page}")
        commits += got
        if len(got) < 100:
            break
        page += 1
    signatures, _ = read_signatures()
    owner = repo().split("/")[0]
    accounts, unknown = people(pr["user"], commits)
    missing = unsigned(accounts, signatures, owner)
    done = not missing and not unknown
    call(
        "POST",
        f"/repos/{repo()}/statuses/{pr['head']['sha']}",
        {
            "state": "success" if done else "failure",
            "context": CONTEXT,
            "description": "the CLA is signed"
            if done
            else f"{len(missing) + len(unknown)} still to sign the CLA",
            "target_url": f"https://github.com/{repo()}/blob/main/CLA.md",
        },
    )
    # One comment, kept current; none at all for a pull request that
    # never needed one.
    comments = call("GET", f"/repos/{repo()}/issues/{number}/comments?per_page=100")
    ours = next((c for c in comments if c["body"].startswith(MARK)), None)
    text = message(missing, unknown)
    if ours and ours["body"] != text:
        call("PATCH", f"/repos/{repo()}/issues/comments/{ours['id']}", {"body": text})
    elif not ours and not done:
        call("POST", f"/repos/{repo()}/issues/{number}/comments", {"body": text})
    print(f"cla: #{number}: {'signed' if done else f'missing {missing}, unknown {unknown}'}")


def pull_requests(run):
    """The open pull requests a `CLA trigger` run was for: the event
    names them for a branch of this repository; for a fork's, they are
    found by its owner and branch, then its head commit."""
    named = [p["number"] for p in run.get("pull_requests") or []]
    if named:
        return named
    head = run.get("head_repository") or {}
    owner = (head.get("owner") or {}).get("login")
    if not owner or not run.get("head_branch"):
        return []
    q = urllib.parse.quote(f"{owner}:{run['head_branch']}", safe=":")
    got = call("GET", f"/repos/{repo()}/pulls?state=open&head={q}")
    return [p["number"] for p in got if p["head"]["sha"] == run["head_sha"]]


def event():
    name = os.environ["GITHUB_EVENT_NAME"]
    with open(os.environ["GITHUB_EVENT_PATH"], encoding="utf-8") as f:
        e = json.load(f)
    if name == "workflow_run":
        run = e["workflow_run"]
        for number in pull_requests(run):
            check(number)
        return
    if name == "issue_comment":
        if "pull_request" not in e["issue"] or e["action"] != "created":
            return
        body, user = e["comment"]["body"], e["comment"]["user"]
        number = e["issue"]["number"]
        if signs(body) and not is_bot(user["login"]):
            added = record(user, number, e["comment"]["html_url"])
            print(f"cla: {user['login']} {'signed' if added else 'had signed'}")
            check(number)
        elif normal(body) == "recheck":
            check(number)


def selftest():
    assert signs("I sign the nucleus CLA, version 1.0")
    assert signs("  i sign the  nucleus cla, version 1.0.\n")
    assert not signs("I sign the nucleus CLA, version 1.0, but")
    assert not signs("I sign the nucleus CLA")
    assert noreply("123+octo-cat@users.noreply.github.com") == (123, "octo-cat")
    assert noreply("octocat@users.noreply.github.com") == (None, "octocat")
    assert noreply("a@example.com") is None
    msg = "fix\n\nCo-authored-by: Ann <1+ann@users.noreply.github.com>\nco-authored-by: Bob <bob@x.org>\nCo-Authored-By: Claude <noreply@anthropic.com>"
    assert co_authors(msg) == [
        ("Ann", "1+ann@users.noreply.github.com"),
        ("Bob", "bob@x.org"),
        ("Claude", "noreply@anthropic.com"),
    ]
    commits = [
        {"sha": "a" * 40, "author": {"id": 7, "login": "eve"}, "commit": {"author": {}, "message": msg}},
        {"sha": "b" * 40, "author": None, "commit": {"author": {"name": "Ghost"}, "message": "x"}},
        {"sha": "c" * 40, "author": {"id": 9, "login": "dependabot[bot]"}, "commit": {"author": {}, "message": "y"}},
    ]
    accounts, unknown = people({"id": 2, "login": "owner"}, commits)
    assert accounts == {2: "owner", 7: "eve", 1: "ann"}, accounts
    assert unknown == [("Bob", "a" * 10), ("Ghost", "b" * 10)], unknown
    assert unsigned(accounts, [{"id": 7, "version": VERSION}], "Owner") == [(1, "ann")]
    assert unsigned({7: "eve"}, [{"id": 7, "version": VERSION}], "owner") == []
    # An older version's signature does not count for this one.
    assert unsigned({7: "eve"}, [{"id": 7, "version": "0.9"}], "owner") == [(7, "eve")]
    text = message([(1, "ann")], [("Bob", "aaaa")])
    assert text.startswith(MARK) and SENTENCE in text and "@ann" in text and "Bob" in text
    assert "signed" in message([], [])
    print("cla selftest: ok")


if __name__ == "__main__":
    what = sys.argv[1] if len(sys.argv) > 1 else ""
    if what == "event":
        event()
    elif what == "selftest":
        selftest()
    else:
        raise SystemExit(__doc__)
