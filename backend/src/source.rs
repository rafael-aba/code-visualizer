//! Understands GitHub links and fetches the code they point at.

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Default,
    /// Everything after `/tree/`: a branch or tag, maybe followed by a path.
    Ref(String),
    Commit(String),
    Pull(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub owner: String,
    pub repo: String,
    pub target: Target,
}

#[derive(Debug, Serialize)]
pub struct Checkout {
    pub owner: String,
    pub repo: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull: Option<Pull>,
}

#[derive(Debug, Serialize)]
pub struct Pull {
    pub number: u64,
    pub title: String,
    /// The commit the pull request started from.
    pub base: String,
}

pub struct Fetched {
    pub checkout: Checkout,
    /// The code to chart.
    pub dir: PathBuf,
    /// For a pull request: the code before it.
    pub before: Option<Before>,
}

pub struct Before {
    pub dir: PathBuf,
    /// Files the pull request moved: old path to new.
    pub renames: HashMap<String, String>,
}

pub fn parse(input: &str) -> Result<Link> {
    let s = input.trim();
    let s = s.split(['?', '#']).next().unwrap_or("");
    let rest = s
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.");
    let Some(path) = rest.strip_prefix("github.com/") else {
        bail!("That is not a GitHub link. It should look like https://github.com/owner/repo");
    };
    let mut it = path.trim_matches('/').splitn(4, '/');
    let (owner, repo) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let ok = Regex::new(r"^[A-Za-z0-9_.][A-Za-z0-9_.-]*$").unwrap();
    if !ok.is_match(owner) || !ok.is_match(repo) || repo.starts_with("..") {
        bail!("That link is missing the repository. It should look like https://github.com/owner/repo");
    }
    let tail = it.next();
    let arg = it.next().unwrap_or("").to_string();
    let target = match (tail, arg.as_str()) {
        (None, _) => Target::Default,
        (Some("tree"), a) if !a.is_empty() => Target::Ref(check_ref(a)?),
        (Some("releases"), a) if a.starts_with("tag/") => Target::Ref(check_ref(&a[4..])?),
        (Some("commit"), a) if !a.is_empty() => {
            let sha = a.split('/').next().unwrap_or("");
            if sha.len() < 7 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("\"{sha}\" is not a commit.");
            }
            Target::Commit(sha.to_string())
        }
        (Some("pull"), a) => {
            let n = a.split('/').next().unwrap_or("");
            Target::Pull(n.parse().map_err(|_| anyhow!("That pull request link has no number."))?)
        }
        _ => bail!("Use a link to a repository, branch, tag, commit or pull request."),
    };
    Ok(Link { owner: owner.into(), repo: repo.into(), target })
}

fn check_ref(r: &str) -> Result<String> {
    let bad = r.starts_with('-')
        || r.contains("..")
        || r.chars().any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c));
    if bad {
        bail!("\"{r}\" is not a valid branch or tag.");
    }
    Ok(r.to_string())
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(dir)
        // The repo is untrusted: no hooks, no local-file transport, no prompts,
        // none of the host's own git configuration.
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.symlinks=false"])
        .args(["-c", "protocol.allow=never", "-c", "protocol.https.allow=always"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("git is not installed")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub async fn fetch(link: &Link, tmp: &Path) -> Result<Fetched> {
    let url = format!("https://github.com/{}/{}.git", link.owner, link.repo);
    let dir = tmp.join("after");
    tokio::fs::create_dir(&dir).await?;
    let (spec, shown) = match &link.target {
        Target::Default => ("HEAD".to_string(), String::new()),
        Target::Commit(c) => (c.clone(), c.chars().take(7).collect()),
        Target::Ref(r) => {
            let refs = git(&dir, &["ls-remote", "--heads", "--tags", &url])
                .await
                .map_err(|e| explain(e, link))?;
            let found = longest_ref(&refs, r)
                .ok_or_else(|| anyhow!("There is no branch or tag called \"{r}\" in this repository."))?;
            let short = found
                .trim_start_matches("refs/heads/")
                .trim_start_matches("refs/tags/")
                .to_string();
            (found, short)
        }
        Target::Pull(n) => return fetch_pull(link, *n, &url, tmp, dir).await,
    };
    git(&dir, &["init", "-q"]).await?;
    git(&dir, &["fetch", "-q", "--depth", "1", "--no-tags", &url, &spec])
        .await
        .map_err(|e| explain(e, link))?;
    git(&dir, &["checkout", "-q", "FETCH_HEAD"]).await?;
    let commit = git(&dir, &["rev-parse", "HEAD"]).await?.trim().to_string();
    let checkout = Checkout {
        owner: link.owner.clone(),
        repo: link.repo.clone(),
        reference: shown,
        commit,
        pull: None,
    };
    Ok(Fetched { checkout, dir, before: None })
}

async fn fetch_pull(
    link: &Link,
    number: u64,
    url: &str,
    tmp: &Path,
    dir: PathBuf,
) -> Result<Fetched> {
    #[derive(Deserialize)]
    struct Side {
        sha: String,
    }
    #[derive(Deserialize)]
    struct Info {
        title: String,
        base: Side,
        head: Side,
    }
    #[derive(Deserialize)]
    struct Compare {
        merge_base_commit: Side,
    }
    let api = format!("https://api.github.com/repos/{}/{}", link.owner, link.repo);
    let info: Info = github(&format!("{api}/pulls/{number}"))
        .await?
        .ok_or_else(|| anyhow!("There is no public pull request #{number} in {}/{}.", link.owner, link.repo))?;
    // Where the pull request branched off, as GitHub's own diff does it. Without
    // this, work that landed on the base branch since would look undone. The
    // second page leaves out the file list, which can be enormous.
    let (base, head) = (&info.base.sha, &info.head.sha);
    let compare = format!("{api}/compare/{base}...{head}?per_page=1&page=2");
    let base = match github::<Compare>(&compare).await? {
        Some(c) => c.merge_base_commit.sha,
        None => base.clone(),
    };
    for sha in [&base, head] {
        if sha.len() < 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("GitHub sent an unexpected answer for this pull request.");
        }
    }

    git(&dir, &["init", "-q"]).await?;
    git(&dir, &["fetch", "-q", "--depth", "1", "--no-tags", url, &base, head])
        .await
        .map_err(|e| explain(e, link))?;
    git(&dir, &["checkout", "-q", head]).await?;
    let old = tmp.join("before");
    let old_arg = old.to_string_lossy().into_owned();
    git(&dir, &["worktree", "add", "-q", "--detach", &old_arg, &base]).await?;
    let status = git(
        &dir,
        &["diff", "--no-ext-diff", "--name-status", "-z", "-M", "--diff-filter=R", &base, head],
    )
    .await?;
    Ok(Fetched {
        checkout: Checkout {
            owner: link.owner.clone(),
            repo: link.repo.clone(),
            reference: String::new(),
            commit: head.clone(),
            pull: Some(Pull { number, title: info.title, base }),
        },
        dir,
        before: Some(Before { dir: old, renames: renames(&status) }),
    })
}

/// `R100\0old\0new\0...` from `git diff --name-status -z`.
fn renames(status: &str) -> HashMap<String, String> {
    let mut it = status.split('\0');
    let mut out = HashMap::new();
    while let (Some(kind), Some(old), Some(new)) = (it.next(), it.next(), it.next()) {
        if kind.starts_with('R') {
            out.insert(old.to_string(), new.to_string());
        }
    }
    out
}

/// Asks GitHub's API. `None` when it says there is no such thing.
async fn github<T: serde::de::DeserializeOwned>(url: &str) -> Result<Option<T>> {
    let r = reqwest::Client::new()
        .get(url)
        // GitHub turns away requests without one.
        .header("User-Agent", "rust-http-client")
        .header("Accept", "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|_| anyhow!("Could not reach GitHub. Check the server's internet connection."))?;
    let header = |k: &str| r.headers().get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
    match r.status().as_u16() {
        200 => Ok(Some(r.json().await.context("GitHub sent an unexpected answer.")?)),
        404 => Ok(None),
        403 | 429 if header("x-ratelimit-remaining").as_deref() == Some("0") => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let reset: u64 = header("x-ratelimit-reset").and_then(|v| v.parse().ok()).unwrap_or(now);
            let minutes = reset.saturating_sub(now).div_ceil(60).max(1);
            bail!(
                "GitHub's hourly limit for pull request lookups is used up. Try again in {minutes} {}.",
                if minutes == 1 { "minute" } else { "minutes" }
            )
        }
        s => bail!("GitHub refused the request (error {s}). Try again later."),
    }
}

/// Branch names may contain slashes, so `/tree/a/b/c` is ambiguous: take the
/// longest prefix that is a real ref.
fn longest_ref(ls_remote: &str, wanted: &str) -> Option<String> {
    ls_remote
        .lines()
        .filter_map(|l| l.split_once('\t').map(|x| x.1.trim()))
        .filter(|r| !r.ends_with("^{}"))
        .filter(|r| {
            let short = r.trim_start_matches("refs/heads/").trim_start_matches("refs/tags/");
            wanted == short || wanted.starts_with(&format!("{short}/"))
        })
        .max_by_key(|r| r.trim_start_matches("refs/heads/").trim_start_matches("refs/tags/").len())
        .map(str::to_string)
}

fn explain(e: anyhow::Error, link: &Link) -> anyhow::Error {
    let m = e.to_string();
    let name = format!("{}/{}", link.owner, link.repo);
    if m.contains("could not read Username") || m.contains("not found") || m.contains("Authentication") {
        anyhow!("{name} does not exist, or is private. Only public repositories can be charted.")
    } else if m.contains("not our ref") || m.contains("couldn't find remote ref") {
        anyhow!("{name} has no such commit, or is empty.")
    } else if m.contains("Could not resolve host") || m.contains("unable to access") {
        anyhow!("Could not reach GitHub. Check the server's internet connection.")
    } else {
        anyhow!("Could not download {name}: {m}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Target {
        parse(s).unwrap().target
    }

    #[test]
    fn links() {
        let l = parse(" https://github.com/a/b.git ").unwrap();
        assert_eq!((l.owner.as_str(), l.repo.as_str(), l.target), ("a", "b", Target::Default));
        assert_eq!(t("github.com/a/b/"), Target::Default);
        assert_eq!(t("https://github.com/a/b/tree/feat/x"), Target::Ref("feat/x".into()));
        assert_eq!(t("https://github.com/a/b/commit/abcdef1234"), Target::Commit("abcdef1234".into()));
        assert_eq!(t("https://github.com/a/b/pull/12/files?x=1#y"), Target::Pull(12));
        assert_eq!(t("https://github.com/a/b/releases/tag/v1"), Target::Ref("v1".into()));
    }

    #[test]
    fn rejects() {
        for s in [
            "", "hello", "https://gitlab.com/a/b", "https://github.com/a",
            "https://github.com/-a/b", "https://github.com/a/..",
            "https://github.com/a/b/tree/--upload-pack=x", "https://github.com/a/b/commit/zzz",
            "https://github.com/a/b/issues/1", "https://github.com.evil.com/a/b",
        ] {
            assert!(parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn moved_files() {
        let r = renames("R100\0a/x.py\0b/x.py\0R087\0old name.py\0new.py\0");
        assert_eq!(r.len(), 2);
        assert_eq!(r["a/x.py"], "b/x.py");
        assert_eq!(r["old name.py"], "new.py");
        assert!(renames("").is_empty());
    }

    #[test]
    fn refs() {
        let ls = "1\trefs/heads/feat\n2\trefs/heads/feat/x\n3\trefs/tags/v1\n4\trefs/tags/v1^{}\n";
        assert_eq!(longest_ref(ls, "feat/x/src").as_deref(), Some("refs/heads/feat/x"));
        assert_eq!(longest_ref(ls, "v1").as_deref(), Some("refs/tags/v1"));
        assert_eq!(longest_ref(ls, "nope"), None);
    }
}
