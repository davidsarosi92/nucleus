// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `hf://`: files of the Hugging Face Hub (PLAN.md §M24.5 Y2), by the
//! paths its own libraries name them by — `hf://datasets/owner/name/…`,
//! `hf://datasets/owner/name@revision/…` (a branch, a tag, a commit;
//! `refs%2Fconvert%2Fparquet` for the Hub's own Parquet copies),
//! `hf://spaces/…`, and a model's `hf://owner/name/…`.  A file is read
//! over HTTPS from the Hub's `resolve` address (as any URL: ranges, its
//! ETag held); a pattern lists the repository's tree through the Hub's
//! API.  The `endpoint` option, else `HF_ENDPOINT` (as the Hub's own
//! libraries take it), names another Hub (a mirror).  A user mapping's secret is sent as the token.

use nucleus_sql::ext::{Error, Result};

use super::{Access, Json, glob_path, http, io};

/// A location's parts.
#[derive(Debug, PartialEq)]
pub(crate) struct Hf {
    /// `datasets`, `spaces` or `models`.
    kind: &'static str,
    /// `owner/name`.
    repo: String,
    /// The revision as written (`main` when none).
    revision: String,
    /// The path in the repository.
    pub(crate) path: String,
}

/// The Hub's address.
fn endpoint(access: &Access) -> String {
    access
        .option("endpoint")
        .map(str::to_string)
        .or_else(|| std::env::var("HF_ENDPOINT").ok())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "https://huggingface.co".into())
        .trim_end_matches('/')
        .to_string()
}

impl Hf {
    /// `location` read, if it is an `hf://` one.
    pub(crate) fn parse(location: &str) -> Option<Result<Hf>> {
        let rest = location.strip_prefix("hf://")?;
        let (kind, rest) = if let Some(r) = rest.strip_prefix("datasets/") {
            ("datasets", r)
        } else if let Some(r) = rest.strip_prefix("spaces/") {
            ("spaces", r)
        } else {
            ("models", rest)
        };
        let mut parts = rest.splitn(3, '/');
        let (Some(owner), Some(name)) = (parts.next(), parts.next()) else {
            return Some(Err(Error::invalid_parameter(format!(
                "{location}: an hf:// location names a repository, owner/name"
            ))));
        };
        let path = parts.next().unwrap_or("").to_string();
        let (name, revision) = match name.split_once('@') {
            Some((n, r)) if !r.is_empty() => (n, r.to_string()),
            _ => (name, "main".to_string()),
        };
        if owner.is_empty() || name.is_empty() || path.is_empty() {
            return Some(Err(Error::invalid_parameter(format!(
                "{location}: an hf:// location names a file of a repository, \
                 hf://datasets/owner/name/path"
            ))));
        }
        Some(Ok(Hf {
            kind,
            repo: format!("{owner}/{name}"),
            revision,
            path,
        }))
    }

    /// The revision as a part of a URL path (a `/` in it escaped).
    fn rev(&self) -> String {
        self.revision.replace('/', "%2F")
    }

    /// Where a file's bytes are: the Hub's `resolve` address.
    pub(crate) fn url(&self, access: &Access, path: &str) -> String {
        let kind = match self.kind {
            "models" => String::new(),
            k => format!("{k}/"),
        };
        format!(
            "{}/{kind}{}/resolve/{}/{path}",
            endpoint(access),
            self.repo,
            self.rev()
        )
    }

    /// The files below `dir` (a path in the repository, `""` its top),
    /// their paths below it: the Hub's tree, every page of it.
    fn tree(&self, access: &Access, dir: &str, location: &str) -> Result<Vec<String>> {
        let mut next = Some(format!(
            "{}/api/{}/{}/tree/{}{}{dir}?recursive=true",
            endpoint(access),
            self.kind,
            self.repo,
            self.rev(),
            if dir.is_empty() { "" } else { "/" },
        ));
        let mut out = Vec::new();
        let mut pages = 0;
        while let Some(url) = next.take() {
            pages += 1;
            if pages > 10_000 {
                return Err(Error::program_limit(format!(
                    "{location}: the Hub's tree has more than 10000 pages"
                )));
            }
            let got = http(access, &url, nucleus_http::send_with)?;
            if got.status == 404 {
                return Err(Error::undefined_object(format!(
                    "{location}: no such repository, revision or directory on the Hub"
                )));
            }
            if !(200..300).contains(&got.status) {
                return Err(Error::io(format!(
                    "{location}: the Hub's tree: HTTP {} {}",
                    got.status,
                    got.body_text(200)
                )));
            }
            let text = String::from_utf8_lossy(&got.body);
            let Json::Array(items) =
                Json::parse(&text).map_err(|e| io(location, format!("the Hub's tree: {e}")))?
            else {
                return Err(io(location, "the Hub's tree is not a list"));
            };
            for item in items {
                let file = matches!(item.get("type"), Some(Json::Str(t)) if t == "file");
                if let (true, Some(Json::Str(p))) = (file, item.get("path")) {
                    let below = if dir.is_empty() {
                        Some(p.as_str())
                    } else {
                        p.strip_prefix(dir).and_then(|r| r.strip_prefix('/'))
                    };
                    if let Some(b) = below {
                        out.push(b.to_string());
                    }
                }
            }
            next = got.header("link").and_then(next_link).map(|l| {
                if l.starts_with('/') {
                    format!("{}{l}", endpoint(access))
                } else {
                    l
                }
            });
        }
        Ok(out)
    }
}

/// A `Link` header's `rel="next"` target.
fn next_link(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let (target, params) = part.split_once(';')?;
        params
            .split(';')
            .any(|p| {
                let p = p.trim().replace(' ', "");
                p == "rel=\"next\"" || p == "rel=next"
            })
            .then(|| {
                target
                    .trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
    })
}

/// The files of the `hf://` location `location` whose path matches its
/// pattern, as `hf://` locations, in name order.
pub(crate) fn expand(access: &Access, location: &str, hf: &Hf) -> Result<Vec<String>> {
    let parts: Vec<&str> = hf.path.split('/').collect();
    let Some(first) = parts.iter().position(|p| p.contains(['*', '?'])) else {
        return Ok(vec![location.to_string()]);
    };
    let dir = parts[..first].join("/");
    let pattern = &parts[first..];
    // The location up to its path, then the directory listed.
    let prefix = &location[..location.len() - hf.path.len()];
    let mut names: Vec<String> = hf
        .tree(access, &dir, location)?
        .into_iter()
        .filter(|rel| {
            let p: Vec<&str> = rel.split('/').collect();
            glob_path(pattern, &p)
        })
        .map(|rel| {
            if dir.is_empty() {
                format!("{prefix}{rel}")
            } else {
                format!("{prefix}{dir}/{rel}")
            }
        })
        .collect();
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_read() {
        let h = Hf::parse("hf://datasets/o/n@refs%2Fconvert%2Fparquet/default/train/*.parquet")
            .unwrap()
            .unwrap();
        assert_eq!(h.kind, "datasets");
        assert_eq!(h.repo, "o/n");
        assert_eq!(h.revision, "refs%2Fconvert%2Fparquet");
        assert_eq!(h.path, "default/train/*.parquet");
        let m = Hf::parse("hf://o/model/config.json").unwrap().unwrap();
        assert_eq!(m.kind, "models");
        assert_eq!(m.revision, "main");
        let d = Hf::parse("hf://datasets/o/n@v1.0/a.csv").unwrap().unwrap();
        assert_eq!((d.revision.as_str(), d.path.as_str()), ("v1.0", "a.csv"));
        let b = Hf::parse("hf://datasets/o/n@refs/pr/1/x").unwrap().unwrap();
        assert_eq!(b.rev(), "refs");
        assert!(Hf::parse("hf://datasets/o").unwrap().is_err());
        assert!(Hf::parse("s3://b/k").is_none());
        assert_eq!(
            next_link("<https://h/api?cursor=x>; rel=\"next\""),
            Some("https://h/api?cursor=x".into())
        );
        assert_eq!(next_link("<https://h/a>; rel=\"prev\""), None);
    }
}
