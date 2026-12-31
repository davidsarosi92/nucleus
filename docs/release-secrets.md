<!-- SPDX-FileCopyrightText: 2026 Dávid Sárosi
     SPDX-License-Identifier: AGPL-3.0-only -->

# Release secrets and settings: what is where, and why

What a release (`.github/workflows/release.yml`) and the drivers'
mirror (`mirror.yml`) need from outside the repository: each secret,
variable and account setting, where it is kept, what it is for, and
what happens without it.  **No value is written here** — the values are
the owner's, in GitHub's settings and the registries' own pages; this
is the map to them.  A step's design is in `DOCS.md` (§ releases) and
`PLAN.md` §M28.

Check what is set (names only; GitHub never shows a secret's value):

```
gh secret list --env release
gh secret list --env mirror
gh variable list
gh variable list --env release
```

## GitHub environments

| Environment | Who may use it | Holds |
|---|---|---|
| `release` | the release workflow's jobs (a tag push `v*`, or by hand from `dotnet-v*`), `publish-dart.yml` (from `dart-v*`, `dart-graphql-v*`) | the signing key, the registries' tokens, the mirror's and the website's tokens |
| `mirror` | `mirror.yml` on `main` only | `DRIVERS_MIRROR_TOKEN` |

A registry's job is switched on by a **repository** variable
`PUBLISH_<REGISTRY>` = `true` (a job's `if` is read before its
environment's variables are), its secrets are the `release`
environment's.  Off, the job is skipped and nothing else changes.

## Secrets of the `release` environment

| Secret | What it is | Used by | Why | Without it |
|---|---|---|---|---|
| `GPG_PRIVATE_KEY` | the release key's private half, ASCII-armoured ("nucleus release signing", RSA-4096, sign only; fingerprint `F9F58BF2280ADA0C0BA698AF3969CD9EE51EA81D`) | `release`, `maven` | signs `SHA256SUMS`, the `.rpm` files, the apt and dnf indexes, and the Maven Central bundle | the release job fails |
| `GPG_PASSPHRASE` | the private key's passphrase | `release`, `maven` | unlocks the key in the runner | the release job fails |
| `GPG_KEY_ID` | the key's id (public information) | `release`, `maven` | which key gpg signs with, and which it exports as `nucleus-release-key.asc` | the release job fails |
| `PACKAGES_DEPLOY_KEY` | an SSH deploy key of `davidsarosi92/nucleus-packages`, with write access | `release` | pushes the apt and dnf repositories (that repository's GitHub Pages) | the repositories are not updated |
| `SPACES_KEY`, `SPACES_SECRET` | a DigitalOcean Spaces access key (the bucket below) | `release` | copies the release's files to the download mirror, `download.nucleusdb.org` | the mirror step is skipped |
| `WEB_DISPATCH_TOKEN` | a fine-grained GitHub token of `davidsarosi92/nucleus-web` alone, "Actions: write" | `release` | starts the website's `releases.yml`, so the download page links the new files at once | a warning; the website's daily run finds the release later |
| `DOCKERHUB_USERNAME` | the Docker Hub account that pushes (`nucleusdb`) | `image` | logs in to Docker Hub | the image goes to GHCR only |
| `DOCKERHUB_TOKEN` | a Docker Hub personal access token of that account (read, write) | `image` | pushes `nucleusdb/nucleus` and writes its page from `packaging/DOCKERHUB.md` | as above |
| `MAVEN_CENTRAL_USERNAME`, `MAVEN_CENTRAL_PASSWORD` | a Central Portal user token (its two halves) | `maven` | uploads the signed bundles of `org.nucleusdb:nucleus-client` and `:nucleus-android` | as above |
| `DRIVERS_MIRROR_TOKEN` | the mirror's token (below), set here too | `swift`, `go` | tags `nucleus-swift` for SwiftPM and `nucleus-go` for Go: Contents read and write on both | as above (`PUBLISH_SWIFT` is off until it is set) |

## Secrets of the `mirror` environment

| Secret | What it is | Used by | Why | Without it |
|---|---|---|---|---|
| `DRIVERS_MIRROR_TOKEN` | a fine-grained GitHub token: Contents read and write on every `nucleus-*` driver repository (`scripts/drivers-mirror.py list`); a new driver's repository is added to it by hand | `mirror.yml` | continues each driver's own repository (`nucleus-python`, `nucleus-js`, `nucleus-java`, …) from `main` | the job says so and stops |

## Variables

| Variable | Where | Value (not secret) | Why |
|---|---|---|---|
| `PUBLISH_CRATES`, `PUBLISH_NPM`, `PUBLISH_PYPI`, `PUBLISH_MAVEN`, `PUBLISH_SWIFT`, `PUBLISH_PUB`, `PUBLISH_GO`, `PUBLISH_NUGET` | repository | `true` where on | switches a registry's job on |
| `DOCKERHUB_REPO` | repository | `nucleusdb/nucleus` | the Docker Hub repository; unset, the image goes to GHCR only |
| `SPACES_BUCKET`, `SPACES_REGION` | `release` | `nucleus-storage`, `fra1` | the download mirror's bucket |
| `SPACES_URL` | `release` | `https://download.nucleusdb.org` | the address the run's summary names (the bucket's CDN, its own domain) |

## Settings outside GitHub

| Where | Setting | Why |
|---|---|---|
| PyPI | trusted (pending, until the first upload) publishers of `nucleus-db` (and `django-nucleus-db`): this repository, `release.yml`, environment `release` | PyPI trusts the workflow's OIDC identity: no token |
| npm | each package's trusted publisher (`nucleus-db` and the four `nucleus-db-<platform>-<arch>`): this repository, `release.yml`, environment `release`; publishing access "require two-factor authentication and disallow tokens" | npm trusts the workflow's OIDC identity: no token.  The first versions (0.4.1) went up with a granular token (`NPM_TOKEN`, 2FA bypass), deleted since: a package must exist before it trusts a publisher, and npm validates the trust by a publish within 48 hours (0.4.2) |
| crates.io | each crate's trusted publisher (`nucleus-crypto`, `nucleus-wire`, `nucleus-client`, `nucleus-tls-client`): this repository, `release.yml`, environment `release` | crates.io trusts the workflow's OIDC identity (`crates-io-auth-action`): no token.  The first versions (0.4.0, 0.4.1; `nucleus-tls-client` 0.1.0, 2026-12-22) went up with `CARGO_REGISTRY_TOKEN`; 0.4.2 was the first by trust.  A new crate's first version needs a token (trusted publishing cannot create a crate), then its trusted publisher |
| Maven Central | the namespace `org.nucleusdb`, verified by a DNS TXT record on `nucleusdb.org` (DigitalOcean's DNS) | Central publishes a group only to its verified owner |
| keyserver.ubuntu.com | the release key's public half | Central checks the bundles' signatures against a public keyserver |
| Docker Hub | the organization `nucleusdb`, its repository `nucleus` | the image's public name |
| DigitalOcean | the Space `nucleus-storage` (fra1), its CDN on `download.nucleusdb.org` with a Let's Encrypt certificate | the download mirror |
| pub.dev | the first version of `nucleus_db` and of `nucleus_graphql` published by hand; then, for each, "automated publishing" from this repository (workflow_dispatch enabled, environment `release`), the tag patterns `dart-v{{version}}` and `dart-graphql-v{{version}}` | pub.dev publishes only from the workflow it names |

## Before a release for production

GitHub never shows a secret again, so it is no copy of one.  Before the
first release that is not a preview, and once a year after it:

- [ ] The release key and its passphrase are kept in two places outside
      GitHub, one of them not on the computer in daily use, and the
      owner knows where.
- [ ] That copy was tried: imported into an empty keyring
      (`gpg --homedir "$(mktemp -d)" --import …`) it has the fingerprint
      above, and it signs with the passphrase that was kept.
- [ ] A revocation certificate is kept with it, for the day the key is
      lost or stolen.
- [ ] The key does not expire soon (now: 2029-12-15).  It is extended
      well before, and its public half published again everywhere it is
      (*Renewing and revoking*, below).
- [ ] No secret's value lies in a plain file on a computer: neither the
      key, nor a token, nor the Space's.
- [ ] Every token is still valid, and each can do only what its row above
      says; the Space's key reaches that Space alone.

## Renewing and revoking

- A token that expires (the fine-grained GitHub tokens, Docker Hub's,
  the Central Portal's; npm and crates.io need none) is replaced under the same
  name; nothing in the repository changes.  A run that finds one
  expired fails, or for `WEB_DISPATCH_TOKEN` warns.
- A leaked secret: revoke it where it was made first, then set a new
  one.  A leaked release key: revoked (its revocation published to the
  keyserver), a new key made and its public half published where the
  old one was (`nucleus-release-key.asc` in the next release, the
  keyserver, the apt and dnf repositories' pages).
- Secrets are never printed by the workflows, and are not pasted into
  chats, issues or commits.
