//! GitHub domain API — PRs, files, diffs, viewed-state, reviews, worktrees.
//! Built on [`crate::gh`]; blocking, meant to run on the worker thread.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::diff::parse_diff;
use crate::gh::{gh_graphql, gh_json, sh, sh_cwd, Var};
use crate::models::{
    ArchiveBatch, Category, Commit, CommitKind, FileEntry, LineInfo, PendingComment, Pr,
    ReviewThread, ThreadComment,
};

/// Lines of context around each hunk (git's default is 3).
pub const DIFF_CONTEXT: usize = 8;

type Diff = HashMap<String, Vec<String>>;
type Info = HashMap<String, Vec<LineInfo>>;

// ---- repo / identity ----

pub fn detect_repo() -> Result<(String, String)> {
    let d = gh_json(&["repo", "view", "--json", "owner,name"])?;
    let owner = d["owner"]["login"]
        .as_str()
        .ok_or_else(|| anyhow!("no owner"))?;
    let name = d["name"].as_str().ok_or_else(|| anyhow!("no name"))?;
    Ok((owner.to_string(), name.to_string()))
}

pub fn get_viewer_login() -> String {
    gh_json(&["api", "user"])
        .ok()
        .and_then(|d| d["login"].as_str().map(str::to_string))
        .unwrap_or_default()
}

pub fn get_repo_root() -> String {
    sh(&["git", "rev-parse", "--show-toplevel"])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| {
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        })
}

// ---- PRs / files / diff / commits ----

/// The open PR whose head branch is currently checked out in `repo_root`, if any.
fn detect_checked_out_pr(repo_root: &str) -> Option<Pr> {
    let branch = sh(&["git", "-C", repo_root, "rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    let branch = branch.trim();
    if branch.is_empty() || branch == "HEAD" {
        return None;
    }
    let data = gh_json(&[
        "pr",
        "list",
        "--head",
        branch,
        "--state",
        "open",
        "--limit",
        "1",
        "--json",
        "number,title,headRefName,author,id,createdAt,updatedAt",
    ])
    .ok()?;
    let p = data.as_array()?.first()?;
    Some(Pr {
        number: p["number"].as_i64()?,
        title: p["title"].as_str().unwrap_or("").to_string(),
        head: p["headRefName"].as_str().unwrap_or("").to_string(),
        author: p["author"]["login"].as_str().unwrap_or("?").to_string(),
        node_id: p["id"].as_str().unwrap_or("").to_string(),
        category: Category::CheckedOut,
        created_at: p["createdAt"].as_str().unwrap_or("").to_string(),
        updated_at: p["updatedAt"].as_str().unwrap_or("").to_string(),
    })
}

const PR_FIELDS: &str = "number,title,headRefName,author,id,createdAt,updatedAt";

fn pr_from_json(p: &Value, category: Category) -> Pr {
    Pr {
        number: p["number"].as_i64().unwrap_or(0),
        title: p["title"].as_str().unwrap_or("").to_string(),
        head: p["headRefName"].as_str().unwrap_or("").to_string(),
        author: p["author"]["login"].as_str().unwrap_or("?").to_string(),
        node_id: p["id"].as_str().unwrap_or("").to_string(),
        category,
        created_at: p["createdAt"].as_str().unwrap_or("").to_string(),
        updated_at: p["updatedAt"].as_str().unwrap_or("").to_string(),
    }
}

pub fn load_pr(number: i64) -> Result<Pr> {
    let data = gh_json(&["pr", "view", &number.to_string(), "--json", PR_FIELDS])?;
    Ok(pr_from_json(&data, Category::Other))
}

/// The PR number in `input`: a bare number, `#123`, or a PR URL.
///
/// Outside a URL the whole input must be digits, because a branch such as
/// `123-fix` starts with some.
pub fn parse_pr_number(input: &str) -> Option<i64> {
    let s = input.trim();
    let digits: String = match s.find("/pull/") {
        Some(i) => s[i + "/pull/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect(),
        None => s.trim_start_matches('#').to_string(),
    };
    digits.parse().ok().filter(|n| *n > 0)
}

/// The branch name in `input`: a bare name, or a GitHub `/tree/` URL.
pub fn parse_branch_name(input: &str) -> Option<String> {
    let s = input.trim();
    let s = s.find("/tree/").map_or(s, |i| &s[i + "/tree/".len()..]);
    let s = s
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let valid = !s.is_empty() && !s.starts_with('-') && !s.chars().any(char::is_whitespace);
    valid.then(|| s.to_string())
}

/// Fetch `branch` from the remote of this repository, and describe it as a
/// list entry. Fails when the remote has no such branch.
pub fn load_branch(repo_root: &str, owner: &str, name: &str, branch: &str) -> Result<Pr> {
    let tip = fetch_branch(repo_root, owner, name, branch)?;
    let log = sh(&[
        "git",
        "-C",
        repo_root,
        "log",
        "-1",
        "--format=%an%x00%aI",
        &tip,
    ])?;
    let mut f = log.trim().split('\0');
    let author = f.next().unwrap_or("").to_string();
    let date = f.next().unwrap_or("").to_string();
    Ok(Pr {
        number: Pr::branch_number(branch),
        title: branch.to_string(),
        head: branch.to_string(),
        author,
        node_id: String::new(),
        category: Category::Branch,
        created_at: date.clone(),
        updated_at: date,
    })
}

/// Update the remote-tracking ref of `branch`; returns the ref.
fn fetch_branch(repo_root: &str, owner: &str, name: &str, branch: &str) -> Result<String> {
    let remote = base_remote(repo_root, owner, name);
    let tracking = format!("refs/remotes/{remote}/{branch}");
    sh(&[
        "git",
        "-C",
        repo_root,
        "fetch",
        &remote,
        &format!("+refs/heads/{branch}:{tracking}"),
    ])
    .map_err(|e| anyhow!("no branch {branch} on {remote}: {e}"))?;
    Ok(tracking)
}

pub fn load_prs(repo_root: &str) -> Result<Vec<Pr>> {
    let searches = [
        ("is:open author:@me", Category::Mine),
        ("is:open review-requested:@me", Category::Review),
        ("is:open reviewed-by:@me", Category::Review),
    ];
    let mut seen: HashMap<i64, Pr> = HashMap::new();
    let mut order: Vec<i64> = Vec::new();
    for (search, category) in searches {
        let data = gh_json(&[
            "pr",
            "list",
            "--limit",
            "50",
            "--search",
            search,
            "--json",
            "number,title,headRefName,author,id,createdAt,updatedAt",
        ])
        .unwrap_or(Value::Array(vec![]));
        if let Some(arr) = data.as_array() {
            for p in arr {
                let number = p["number"].as_i64().unwrap_or(0);
                if seen.contains_key(&number) {
                    continue;
                }
                order.push(number);
                seen.insert(
                    number,
                    Pr {
                        number,
                        title: p["title"].as_str().unwrap_or("").to_string(),
                        head: p["headRefName"].as_str().unwrap_or("").to_string(),
                        author: p["author"]["login"].as_str().unwrap_or("?").to_string(),
                        node_id: p["id"].as_str().unwrap_or("").to_string(),
                        category,
                        created_at: p["createdAt"].as_str().unwrap_or("").to_string(),
                        updated_at: p["updatedAt"].as_str().unwrap_or("").to_string(),
                    },
                );
            }
        }
    }
    let mut prs: Vec<Pr> = order.into_iter().filter_map(|n| seen.remove(&n)).collect();
    // The checked-out PR sits in its own top group (deduped from the others).
    if let Some(co) = detect_checked_out_pr(repo_root) {
        prs.retain(|p| p.number != co.number);
        prs.push(co);
    }
    // Groups: checked-out, then "review" (others' PRs), then "mine". Within
    // review: oldest review request first (creation asc). Within mine: most
    // recently updated first (desc).
    let rank = |p: &Pr| match p.category {
        Category::CheckedOut => 0,
        Category::Review => 1,
        Category::Mine => 2,
        Category::Other => 3,
        Category::Branch => 4,
    };
    prs.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then_with(|| match a.category {
            Category::Review => a.created_at.cmp(&b.created_at),
            Category::Mine => b.updated_at.cmp(&a.updated_at),
            Category::CheckedOut | Category::Other | Category::Branch => std::cmp::Ordering::Equal,
        })
    });
    Ok(prs)
}

pub fn load_files(owner: &str, name: &str, number: i64) -> Result<(String, Vec<FileEntry>)> {
    let q = r#"
    query($owner:String!, $name:String!, $number:Int!, $after:String) {
      repository(owner:$owner, name:$name) {
        pullRequest(number:$number) {
          id
          files(first:100, after:$after) {
            nodes { path viewerViewedState }
            pageInfo { hasNextPage endCursor }
          }
        }
      }
    }"#;
    let mut entries = Vec::new();
    let mut pr_id: Option<String> = None;
    let mut after: Option<String> = None;
    loop {
        let mut vars: Vec<(&str, Var)> = vec![
            ("owner", owner.into()),
            ("name", name.into()),
            ("number", number.into()),
        ];
        if let Some(a) = &after {
            vars.push(("after", a.clone().into()));
        }
        let data = gh_graphql(q, &vars)?;
        let pr = &data["data"]["repository"]["pullRequest"];
        if pr_id.is_none() {
            pr_id = Some(pr["id"].as_str().unwrap_or("").to_string());
        }
        let files = &pr["files"];
        if let Some(nodes) = files["nodes"].as_array() {
            for n in nodes {
                entries.push(FileEntry {
                    path: n["path"].as_str().unwrap_or("").to_string(),
                    viewed: n["viewerViewedState"].as_str() == Some("VIEWED"),
                });
            }
        }
        if files["pageInfo"]["hasNextPage"].as_bool() != Some(true) {
            break;
        }
        after = files["pageInfo"]["endCursor"].as_str().map(str::to_string);
    }
    Ok((pr_id.unwrap_or_default(), entries))
}

pub fn load_diff(number: i64) -> Result<(Diff, Info)> {
    let raw = sh(&["gh", "pr", "diff", &number.to_string()])?;
    Ok(parse_diff(&raw))
}

/// A blob bigger than this is left to the hunk-local parse. The parse runs off
/// the drawing thread, so what a huge generated file costs is memory.
const MAX_BLOB: usize = 16 * 1024 * 1024;

/// Read blobs by hash, in one `git cat-file --batch`.
///
/// The map is keyed by the hash as asked for, which is what the diff's `index`
/// line holds: git answers with the full object name, and abbreviated ones
/// would not match it.
pub fn load_blobs(wt: &str, hashes: &[String]) -> Result<crate::syntax::Blobs> {
    if hashes.is_empty() {
        return Ok(crate::syntax::Blobs::new());
    }
    let mut cmd = Command::new("git");
    cmd.args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if !wt.is_empty() {
        cmd.current_dir(wt);
    }
    let mut child = cmd.spawn()?;
    let input = hashes.join("\n") + "\n";
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("git cat-file: no stdin"))?
        .write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    Ok(parse_cat_file_batch(&out.stdout, hashes))
}

/// Pair `git cat-file --batch` output with the hashes it answers, in order.
///
/// One request makes one answer: `<name> missing`, or a header naming the type
/// and the byte count, then that many bytes and a newline.
pub fn parse_cat_file_batch(out: &[u8], asked: &[String]) -> crate::syntax::Blobs {
    let mut found = HashMap::new();
    let mut at = 0usize;
    for hash in asked {
        let Some(end) = out[at..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let header = String::from_utf8_lossy(&out[at..at + end]).to_string();
        at += end + 1;
        let mut parts = header.split_whitespace();
        let (_name, kind, size) = (parts.next(), parts.next(), parts.next());
        // "<name> missing" carries no body, so nothing else to step over.
        let Some(size) = size.and_then(|s| s.parse::<usize>().ok()) else {
            continue;
        };
        if at + size > out.len() {
            break; // a truncated answer places every later one wrong
        }
        let body = &out[at..at + size];
        at += size + 1; // the newline git writes after the object
        if kind != Some("blob") || size > MAX_BLOB {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(body) {
            found.insert(hash.clone(), std::sync::Arc::from(text));
        }
    }
    found
}

/// The change `first_oid^..last_oid` makes, read from the checkout under
/// review.
///
/// `wt` is that checkout, because the oids are the ones [`load_commits`] gave
/// us: a branch rewritten since its last push has commits only its own
/// worktree holds, and the cwd this process was started in is another branch.
///
/// A merge inside the range brings the other side's whole tree along, and a
/// diff from the commit before the range would show everything it merged in.
/// See [`range_bounds`] for how the range keeps to its own change.
///
/// `ignore_ws` hides the changes that only touch whitespace, the way GitHub's
/// "Hide whitespace" does. A file whose whole change is whitespace keeps its
/// header, so the tree still lists it and its viewed mark.
pub fn load_diff_range(
    wt: &str,
    first_oid: &str,
    last_oid: &str,
    ignore_ws: bool,
) -> Result<(Diff, Info)> {
    let Some((from, paths)) = range_bounds(wt, first_oid, last_oid) else {
        return Ok((Diff::new(), Info::new()));
    };
    diff_from(wt, &from, last_oid, paths.as_deref(), ignore_ws)
}

/// The diff of `first_oid..last_oid` on the first-parent history of a branch,
/// such as the default branch. A merge there brings in the work under review,
/// so the diff starts at the commit before the range and keeps all of it.
pub fn load_history_range(
    wt: &str,
    first_oid: &str,
    last_oid: &str,
    ignore_ws: bool,
) -> Result<(Diff, Info)> {
    diff_from(wt, &format!("{first_oid}^"), last_oid, None, ignore_ws)
}

fn diff_from(
    wt: &str,
    from: &str,
    last_oid: &str,
    paths: Option<&[String]>,
    ignore_ws: bool,
) -> Result<(Diff, Info)> {
    let diff = |extra: &[&str]| -> Result<(Diff, Info)> {
        let mut args: Vec<&str> = vec!["git", "diff"];
        let context = format!("-U{DIFF_CONTEXT}");
        args.extend([context.as_str(), "--src-prefix=a/", "--dst-prefix=b/"]);
        args.extend_from_slice(extra);
        args.extend([from, last_oid]);
        if let Some(paths) = paths {
            args.push("--");
            args.extend(paths.iter().map(String::as_str));
        }
        Ok(parse_diff(&sh_cwd(wt, &args)?))
    };
    let (full, full_info) = diff(&[])?;
    if !ignore_ws {
        return Ok((full, full_info));
    }
    let (mut shown, mut shown_info) = diff(&["-w"])?;
    for (path, lines) in full {
        if shown.contains_key(&path) {
            continue;
        }
        let header = lines.iter().take_while(|l| !l.starts_with("@@")).count();
        let info = full_info
            .get(&path)
            .map(|i| i[..header.min(i.len())].to_vec())
            .unwrap_or_default();
        shown_info.insert(path.clone(), info);
        shown.insert(path, lines[..header].to_vec());
    }
    Ok((shown, shown_info))
}

/// What to diff for `first_oid..last_oid`: the commit to start from, and the
/// paths to keep to, when the range needs that.
///
/// Without a merge on the range's own line, the start is the commit before it.
/// When the range holds a merge and starts before the side that merge brought
/// in, the start is that side, the way GitHub diffs a branch from its fork
/// with the base. When the range holds a merge but starts after that side,
/// no single start excludes what was merged in, so the diff keeps to the
/// paths the range's own commits touched. A merge alone touches none, and
/// `None` says there is nothing to show.
fn range_bounds(
    wt: &str,
    first_oid: &str,
    last_oid: &str,
) -> Option<(String, Option<Vec<String>>)> {
    let before = format!("{first_oid}^");
    let span = format!("{before}..{last_oid}");
    let merges = sh_cwd(
        wt,
        &["git", "rev-list", "--first-parent", "--merges", &span],
    )
    .unwrap_or_default();
    let Some(merge) = merges.split_whitespace().next() else {
        return Some((before, None));
    };
    let merged_in = format!("{merge}^2");
    let starts_before = sh_cwd(
        wt,
        &["git", "merge-base", "--is-ancestor", &before, &merged_in],
    )
    .is_ok();
    if starts_before {
        return Some((merged_in, None));
    }
    let touched = sh_cwd(
        wt,
        &[
            "git",
            "log",
            "--first-parent",
            "--no-merges",
            "--name-only",
            "--format=",
            &span,
        ],
    )
    .unwrap_or_default();
    let mut paths: Vec<String> = touched
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return None;
    }
    Some((before, Some(paths)))
}

/// The commits under review, newest first.
///
/// GitHub knows only what has been pushed, so on a branch carrying local
/// commits — or one rewritten since its last push — its list describes a head
/// that is not the one in this checkout. When the PR's head branch is the
/// branch checked out here, `git log` is the honest source, and the same range
/// ddm counts, so the two tools agree on what the branch contains. `gh` stays
/// the answer for a PR we are only looking at.
///
/// `wt` is the checkout under review, which is the worktree the PR was opened
/// in rather than the directory this process was started in.
pub fn load_commits(wt: &str, number: i64) -> Result<Vec<Commit>> {
    let d = gh_json(&[
        "pr",
        "view",
        &number.to_string(),
        "--json",
        "commits,headRefName,baseRefName",
    ])?;
    let head = d["headRefName"].as_str().unwrap_or("");
    let base = d["baseRefName"].as_str().unwrap_or("");
    if !head.is_empty() && !base.is_empty() && current_branch(wt).as_deref() == Some(head) {
        // An empty list is an answer here (a branch with nothing on it yet);
        // only a git that could not tell us falls back to GitHub's view.
        if let Ok(commits) = local_commits(wt, base) {
            return Ok(commits);
        }
    }
    Ok(commits_from_gh(&d["commits"]))
}

/// The files whose change, as the panes show it, is not the change the PR has.
///
/// A viewed mark GitHub gives us stands for the file as the PR has it. When
/// the local change differs, the mark describes something that is not on the
/// screen, and a file already ticked off is one you will not look at again.
///
/// Comparing the diffs rather than the commit list is what a rebase forces:
/// it rewrites every commit, so a file whose content never moved still counts
/// as touched by a commit no remote has. Only the added and removed lines are
/// compared — GitHub serves three lines of context where we ask for eight, and
/// a rebase gives every blob a new `index` sha, and neither is a change.
pub fn diverged_from_pr(local: &Diff, number: i64) -> HashSet<String> {
    // Nothing to compare against: leaving the marks alone beats dropping them
    // over a fetch that failed.
    let Ok((remote, _)) = load_diff(number) else {
        return HashSet::new();
    };
    local
        .keys()
        .chain(remote.keys())
        .filter(|p| changed_lines(local.get(*p)) != changed_lines(remote.get(*p)))
        .cloned()
        .collect()
}

/// The lines a file's diff adds and removes, in order. A file the diff does
/// not mention changes nothing, which is what an empty list says.
fn changed_lines(diff: Option<&Vec<String>>) -> Vec<&str> {
    diff.map(|lines| {
        lines
            .iter()
            .map(String::as_str)
            .filter(|l| crate::diff::is_add(l) || crate::diff::is_del(l))
            .collect()
    })
    .unwrap_or_default()
}

/// The branch checked out in `wt` — none for a detached head.
fn current_branch(wt: &str) -> Option<String> {
    let b = sh_cwd(wt, &["git", "rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    let b = b.trim();
    (!b.is_empty() && b != "HEAD").then(|| b.to_string())
}

/// NUL between fields and RS between commits: a headline can contain anything,
/// and a body brings newlines of its own.
const LOG_FORMAT: &str = "--format=%H%x00%s%x00%b%x00%an%x00%aI%x1e";

/// The branch checked out in `wt`, since it left `base`, newest first.
fn local_commits(wt: &str, base: &str) -> Result<Vec<Commit>> {
    let fork = sh_cwd(
        wt,
        &["git", "merge-base", &format!("origin/{base}"), "HEAD"],
    )?;
    let fork = fork.trim();
    if fork.is_empty() {
        return Err(anyhow!("no merge base with origin/{base}"));
    }
    let raw = sh_cwd(wt, &["git", "log", LOG_FORMAT, &format!("{fork}..HEAD")])?;
    // Which of them nobody else can see yet. Failing to work this out is not
    // worth giving up the list for — it only costs the marker.
    let unpushed: HashSet<String> = sh_cwd(wt, &["git", "rev-list", "HEAD", "--not", "--remotes"])
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    Ok(parse_commit_log(&raw, &unpushed))
}

/// How many commits of history a branch with nothing of its own lists.
const HISTORY_COMMITS: &str = "50";

/// The commits of the branch checked out in `wt`, newest first, and whether
/// they are its recent history rather than its own work.
///
/// A branch that forked from the default branch lists its commits since the
/// fork. The default branch itself, or a branch with nothing on top of it,
/// lists its last commits instead.
pub fn branch_commits(
    wt: &str,
    repo_root: &str,
    owner: &str,
    name: &str,
) -> Result<(Vec<Commit>, bool)> {
    let remote = base_remote(repo_root, owner, name);
    let base = format!("{remote}/{}", default_branch(wt, &remote));
    let head = sh_cwd(wt, &["git", "rev-parse", "HEAD"])?
        .trim()
        .to_string();
    let fork = sh_cwd(wt, &["git", "merge-base", &base, "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let history = fork.is_empty() || fork == head;
    let range = if history {
        "HEAD".to_string()
    } else {
        format!("{fork}..HEAD")
    };
    let mut args = vec!["git", "log", LOG_FORMAT];
    if history {
        // A merge stands for the work it brought in, and the list stays one
        // line, which the contiguous selection of the Commits pane needs.
        args.extend(["--first-parent", "-n", HISTORY_COMMITS]);
    }
    args.push(&range);
    let raw = sh_cwd(wt, &args)?;
    let unpushed: HashSet<String> = sh_cwd(wt, &["git", "rev-list", "HEAD", "--not", "--remotes"])
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    Ok((parse_commit_log(&raw, &unpushed), history))
}

/// The default branch of `remote`, as git knows it, then as GitHub does.
fn default_branch(wt: &str, remote: &str) -> String {
    let prefix = format!("{remote}/");
    sh_cwd(
        wt,
        &[
            "git",
            "rev-parse",
            "--abbrev-ref",
            &format!("{remote}/HEAD"),
        ],
    )
    .ok()
    .and_then(|s| s.trim().strip_prefix(&prefix).map(str::to_string))
    .or_else(|| {
        gh_json(&["repo", "view", "--json", "defaultBranchRef"])
            .ok()
            .and_then(|d| d["defaultBranchRef"]["name"].as_str().map(str::to_string))
    })
    .unwrap_or_else(|| "main".to_string())
}

/// Parse the [`LOG_FORMAT`] stream, marking every commit in `unpushed`.
fn parse_commit_log(raw: &str, unpushed: &HashSet<String>) -> Vec<Commit> {
    raw.split('\x1e')
        // The newline git puts between records; an oid has none of its own.
        .map(str::trim_start)
        .filter(|r| !r.is_empty())
        .map(|record| {
            let mut f = record.split('\0');
            let oid = f.next().unwrap_or("").to_string();
            Commit {
                pushed: !unpushed.contains(&oid),
                oid,
                headline: f.next().unwrap_or("").to_string(),
                body: f.next().unwrap_or("").trim_end().to_string(),
                author: f.next().unwrap_or("").to_string(),
                date: f.next().unwrap_or("").to_string(),
            }
        })
        .collect()
}

/// The `commits` field of `gh pr view`, which is what the PR has on GitHub and
/// therefore pushed by definition.
fn commits_from_gh(commits: &Value) -> Vec<Commit> {
    let mut out = Vec::new();
    if let Some(arr) = commits.as_array() {
        for c in arr {
            let author = c["authors"]
                .as_array()
                .and_then(|a| a.first())
                .map(|a| {
                    a["login"]
                        .as_str()
                        .or_else(|| a["name"].as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .unwrap_or_default();
            out.push(Commit {
                oid: c["oid"].as_str().unwrap_or("").to_string(),
                headline: c["messageHeadline"].as_str().unwrap_or("").to_string(),
                body: c["messageBody"].as_str().unwrap_or("").to_string(),
                author,
                date: c["authoredDate"].as_str().unwrap_or("").to_string(),
                pushed: true,
            });
        }
    }
    out.reverse(); // gh returns oldest first; show newest at the top
    out
}

pub fn load_pr_details(number: i64) -> Result<Value> {
    gh_json(&[
        "pr",
        "view",
        &number.to_string(),
        "--json",
        "title,body,author,state,url,createdAt,reviewDecision,comments,reviews",
    ])
}

// ---- worktrees ----

pub fn base_remote(repo_root: &str, owner: &str, name: &str) -> String {
    if let Ok(out) = sh(&["git", "-C", repo_root, "remote", "-v"]) {
        let needle = format!("{owner}/{name}");
        for line in out.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 && parts[1].contains(&needle) && line.contains("fetch") {
                return parts[0].to_string();
            }
        }
    }
    "origin".to_string()
}

pub fn worktree_path(owner: &str, name: &str, number: i64) -> PathBuf {
    worktrees_dir(owner, name).join(format!("pr-{number}"))
}

fn branch_worktree_path(owner: &str, name: &str, branch: &str) -> PathBuf {
    worktrees_dir(owner, name).join(format!("branch-{}", branch.replace('/', "__")))
}

fn worktrees_dir(owner: &str, name: &str) -> PathBuf {
    let cache = std::env::var("XDG_CACHE_HOME")
        .unwrap_or_else(|_| format!("{}/.cache", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(cache)
        .join("gh-review-ui")
        .join("worktrees")
        .join(format!("{owner}__{name}"))
}

fn is_worktree(path: &str) -> bool {
    std::path::Path::new(path).is_dir()
        && sh(&["git", "-C", path, "rev-parse", "--is-inside-work-tree"]).is_ok()
}

/// A worktree of this repository that already has `branch` checked out.
///
/// Another tool may be holding it — dashdoc-manager checks a card out by its
/// branch, and reviewing the PR of a branch we are already working on should
/// land in that same directory rather than a second copy of it.
pub fn worktree_for_branch(repo_root: &str, branch: &str) -> Option<String> {
    let out = sh(&["git", "-C", repo_root, "worktree", "list", "--porcelain"]).ok()?;
    let mut current: Option<&str> = None;
    for line in out.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(path);
        } else if let Some(b) = line.strip_prefix("branch ") {
            if b.trim_start_matches("refs/heads/") == branch {
                return current.map(str::to_string);
            }
        }
    }
    None
}

/// Fetch the PR head and check it out in a dedicated worktree; returns its path.
///
/// When another tool already has the PR's head branch checked out in a
/// worktree of this repository, that directory is reused as-is: it is the same
/// code, and re-checking it out somewhere else would mean two copies of a
/// branch you are actively working on. Nothing is reset there — it is not ours.
pub fn open_pr_worktree(
    repo_root: &str,
    owner: &str,
    name: &str,
    number: i64,
    head: &str,
) -> Result<String> {
    if !head.is_empty() {
        if let Some(existing) = worktree_for_branch(repo_root, head) {
            return Ok(existing);
        }
    }
    let remote = base_remote(repo_root, owner, name);
    let refspec = format!("+refs/pull/{number}/head:refs/gh-review-ui/pr-{number}");
    let branch = format!("gh-review-ui/pr-{number}");
    sh(&["git", "-C", repo_root, "fetch", &remote, &refspec])?;
    let sha = sh(&[
        "git",
        "-C",
        repo_root,
        "rev-parse",
        &format!("refs/gh-review-ui/pr-{number}"),
    ])?
    .trim()
    .to_string();
    checkout_in_worktree(
        repo_root,
        &worktree_path(owner, name, number),
        &branch,
        &sha,
    )
}

/// Fetch `branch` and check its remote tip out in a dedicated worktree;
/// returns its path.
///
/// A worktree that already has the branch is not reused, unlike for a PR: the
/// main checkout often holds a stale copy of the default branch, and the review
/// is of what the remote has.
pub fn open_branch_worktree(
    repo_root: &str,
    owner: &str,
    name: &str,
    branch: &str,
) -> Result<String> {
    let tip = fetch_branch(repo_root, owner, name, branch)?;
    let sha = sh(&["git", "-C", repo_root, "rev-parse", &tip])?
        .trim()
        .to_string();
    let path = branch_worktree_path(owner, name, branch);
    checkout_in_worktree(
        repo_root,
        &path,
        &format!("gh-review-ui/branch/{branch}"),
        &sha,
    )
}

/// Point the worktree at `path` on `sha`, as local branch `branch`, creating
/// it when needed; returns its path.
fn checkout_in_worktree(
    repo_root: &str,
    path: &std::path::Path,
    branch: &str,
    sha: &str,
) -> Result<String> {
    let path_str = path.display().to_string();
    if is_worktree(&path_str) {
        // Don't reset a worktree that has uncommitted local edits — that would
        // clobber them (and `checkout -B` aborts anyway). Keep it as-is; the user
        // can commit/push or revert from the Pending-edits pane, then refresh.
        let dirty = sh(&["git", "-C", &path_str, "status", "--porcelain"])
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !dirty {
            sh(&["git", "-C", &path_str, "checkout", "-B", branch, sha])?;
        }
    } else {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        sh(&["git", "-C", repo_root, "worktree", "prune"]).ok();
        sh(&[
            "git", "-C", repo_root, "worktree", "add", "--force", "-B", branch, &path_str, sha,
        ])?;
    }
    Ok(path_str)
}

// ---- pending edits (local worktree changes) ----

/// Run `git diff [rev]` with untracked files made visible (as additions), then
/// restore the index: `add -N` exposes them without staging content, `reset -q`
/// drops those intent-to-add marks again.
///
/// Intent-to-add only the *untracked* files so they show in `git diff` as
/// additions. A blanket `add -N .` would also stage tracked deletions, which
/// then vanish from the unstaged diff (so they'd go undetected).
fn diff_with_untracked(wt: &str, extra: &[&str]) -> String {
    let untracked = sh(&[
        "git",
        "-C",
        wt,
        "ls-files",
        "--others",
        "--exclude-standard",
    ])
    .unwrap_or_default();
    let files: Vec<&str> = untracked.lines().filter(|l| !l.is_empty()).collect();
    if !files.is_empty() {
        let mut args: Vec<&str> = vec!["git", "-C", wt, "add", "-N", "--"];
        args.extend_from_slice(&files);
        let _ = sh(&args);
    }
    // Force standard a/ b/ prefixes; a user's diff.mnemonicPrefix / diff.noprefix
    // would otherwise emit i/ w/ (or none), which the parser can't key on.
    let mut args: Vec<&str> = vec![
        "git",
        "-C",
        wt,
        "diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    args.extend_from_slice(extra);
    let raw = sh(&args).unwrap_or_default();
    // Clear only the intent-to-add marks we added (scoped, so a user's own staged
    // changes in the main repo aren't disturbed in local mode).
    if !files.is_empty() {
        let mut args: Vec<&str> = vec!["git", "-C", wt, "reset", "-q", "--"];
        args.extend_from_slice(&files);
        let _ = sh(&args);
    }
    raw
}

/// The three views of the local changes in `wt`, each parsed per file.
#[derive(Default)]
pub struct Edits {
    /// Changed files (sorted, with kinds) — the union of staged and unstaged.
    pub files: Vec<crate::models::EditEntry>,
    /// HEAD → worktree: everything changed locally, whichever side of the index.
    pub combined: (Diff, Info),
    /// Paths with a change on that side of the index.
    pub unstaged: HashSet<String>,
    pub staged: HashSet<String>,
    pub head: String,
}

/// Load the local changes of `wt` split by index side, plus the combined view
/// (used to overlay local edits onto the PR diff and to list the changed files).
pub fn load_edits(wt: &str) -> Edits {
    // `--cached` first: it must not see the intent-to-add marks that the
    // worktree diffs add for untracked files (they'd show up as empty new files).
    let staged_raw = sh(&[
        "git",
        "-C",
        wt,
        "diff",
        "--cached",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ])
    .unwrap_or_default();
    let unstaged_raw = diff_with_untracked(wt, &[]);
    let combined_raw = diff_with_untracked(wt, &["HEAD"]);
    // The combined diff normally lists everything, but a change that is staged
    // *and* reverted in the worktree only shows in the per-side diffs.
    let mut files = crate::diff::classify_edits(&combined_raw);
    let sides = [&staged_raw, &unstaged_raw].map(|raw| crate::diff::classify_edits(raw));
    for side in &sides {
        for e in side {
            if !files.iter().any(|f| f.path == e.path) {
                files.push(e.clone());
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let paths = |side: &[crate::models::EditEntry]| -> HashSet<String> {
        side.iter().map(|e| e.path.clone()).collect()
    };
    Edits {
        files,
        combined: parse_diff(&combined_raw),
        unstaged: paths(&sides[1]),
        staged: paths(&sides[0]),
        head: sh(&["git", "-C", wt, "rev-parse", "HEAD"])
            .map(|h| h.trim().to_string())
            .unwrap_or_default(),
    }
}

/// Stage (`git add`) or unstage (`git reset`) whole paths in `wt`.
pub fn stage_paths(wt: &str, paths: &[String], unstage: bool) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut args: Vec<&str> = if unstage {
        vec!["git", "-C", wt, "reset", "-q", "--"]
    } else {
        vec!["git", "-C", wt, "add", "-A", "--"]
    };
    for p in paths {
        args.push(p.as_str());
    }
    sh(&args).map(|_| ())
}

/// Where a synthesised hunk patch lands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PatchTarget {
    /// Reverting a block of a file with nothing staged: it exists only in the
    /// working tree.
    Worktree,
    /// Reverting a block of a file with something staged: it has to leave both,
    /// or the index would put the change back on the next commit.
    Both,
}

/// Apply `patch` to `target`. `--recount` lets git fix the hunk header counts
/// of the patch we synthesise.
pub fn apply_patch(wt: &str, patch: &str, reverse: bool, target: PatchTarget) -> Result<()> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-C", wt, "apply", "--recount", "--whitespace=nowarn"]);
    match target {
        PatchTarget::Both => cmd.arg("--index"),
        PatchTarget::Worktree => &mut cmd,
    };
    if reverse {
        cmd.arg("--reverse");
    }
    cmd.arg("-")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    {
        use std::io::Write;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("git apply: no stdin"))?;
        stdin.write_all(patch.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!(
            "git apply: {}",
            err.trim()
                .replace('\n', " | ")
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    Ok(())
}

/// Revert a single file's local change: delete a new file, else restore the
/// tracked file (or a deletion) from the checked-out commit.
///
/// Restoring from `HEAD` rather than the index so a partly-staged file is
/// reverted whole — index included.
pub fn discard_edit(wt: &str, path: &str, added: bool) -> Result<()> {
    if added {
        std::fs::remove_file(std::path::Path::new(wt).join(path)).ok();
        sh(&["git", "-C", wt, "reset", "-q", "--", path]).ok();
        Ok(())
    } else {
        sh(&["git", "-C", wt, "checkout", "HEAD", "--", path]).map(|_| ())
    }
}

/// Run a command, handing each output line to `on_line` as it arrives.
///
/// stdout and stderr are interleaved in arrival order rather than concatenated
/// after the fact: hooks write to both, and the line that explains a failure
/// has to appear next to the step it belongs to.
///
/// Nothing here can prompt: a hook that wanted an editor or a password would
/// otherwise block the worker thread with nobody able to answer it.
pub fn sh_stream(args: &[&str], on_line: &mut dyn FnMut(String)) -> Result<bool> {
    use std::io::{BufRead, BufReader};
    let mut child = Command::new(args[0])
        .args(&args[1..])
        .env("GIT_EDITOR", "true")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let mut pumps = Vec::new();
    for pipe in [
        child.stdout.take().map(Readable::Out),
        child.stderr.take().map(Readable::Err),
    ] {
        let Some(pipe) = pipe else { continue };
        let tx = tx.clone();
        pumps.push(std::thread::spawn(move || {
            let reader: Box<dyn std::io::Read + Send> = match pipe {
                Readable::Out(o) => Box::new(o),
                Readable::Err(e) => Box::new(e),
            };
            for line in BufReader::new(reader).split(b'\n').map_while(Result::ok) {
                let text = String::from_utf8_lossy(&line);
                // A progress line rewrites itself with \r; what a terminal
                // would show is whatever came after the last one.
                let shown = text.rsplit('\r').next().unwrap_or("").trim_end();
                if tx.send(shown.to_string()).is_err() {
                    return;
                }
            }
        }));
    }
    drop(tx); // the loop below ends when both pumps have dropped theirs

    for line in rx {
        on_line(line);
    }
    for p in pumps {
        let _ = p.join();
    }
    Ok(child.wait()?.success())
}

enum Readable {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

/// The commit message of `wt`'s HEAD, for pre-filling an amend.
pub fn head_message(wt: &str) -> String {
    sh(&["git", "-C", wt, "log", "-1", "--pretty=%B"])
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

/// What a commit attempt did.
pub struct Committed {
    pub files: usize,
    /// False when the hooks rejected it, in which case nothing was committed.
    pub ok: bool,
}

/// Commit the pending edits (no push), returning how many files went in.
///
/// Anything already staged is taken as the selection (lazygit-style: what you
/// staged is what you commit); with an empty index, `paths` is staged first so
/// the plain "commit all my edits" flow is unchanged.
///
/// The hooks run unless the caller asked for `NoVerify`, and their output is
/// streamed out line by line — a commit that is going to be rejected should say
/// why while it happens, not after.
pub fn commit_edit_files(
    wt: &str,
    message: &str,
    paths: &[String],
    kind: CommitKind,
    on_line: &mut dyn FnMut(String),
) -> Result<Committed> {
    let staged_names =
        || sh(&["git", "-C", wt, "diff", "--cached", "--name-only"]).unwrap_or_default();
    if staged_names().trim().is_empty() {
        // An amend with nothing to stage is a reword, which is worth doing.
        if paths.is_empty() && kind != CommitKind::Amend {
            return Ok(Committed { files: 0, ok: true });
        }
        if !paths.is_empty() {
            let mut add_args: Vec<&str> = vec!["git", "-C", wt, "add", "-A", "--"];
            for p in paths {
                add_args.push(p.as_str());
            }
            sh(&add_args)?;
        }
    }
    let n = staged_names().lines().filter(|l| !l.is_empty()).count();
    // An amend with nothing staged is a reword, which is a thing to allow.
    if n == 0 && kind != CommitKind::Amend {
        return Ok(Committed { files: 0, ok: true });
    }
    let mut args = vec!["git", "-C", wt, "commit", "-m", message];
    if kind == CommitKind::Amend {
        args.push("--amend");
    }
    if !kind.runs_hooks() {
        args.push("--no-verify");
    }
    let ok = sh_stream(&args, on_line)?;
    Ok(Committed { files: n, ok })
}

/// The remote branch's current tip sha (before a push), if it exists.
pub fn remote_branch_sha(wt: &str, remote: &str, branch: &str) -> Option<String> {
    let out = sh(&["git", "-C", wt, "ls-remote", "--heads", remote, branch]).ok()?;
    out.split_whitespace().next().map(str::to_string)
}

/// Files changed between `old_sha` and HEAD (what a push adds to the branch).
pub fn changed_files_since(wt: &str, old_sha: &str) -> Vec<String> {
    sh(&[
        "git",
        "-C",
        wt,
        "diff",
        "--name-only",
        &format!("{old_sha}..HEAD"),
    ])
    .map(|s| {
        s.lines()
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

/// Push (non-force, no hooks) the current branch to the PR head `branch` on
/// `remote`. Refuses if that branch doesn't already exist on the remote, so it
/// never creates a stray branch (e.g. a fork PR whose head lives elsewhere).
///
/// `force` is a lease-force, used after an amend: rewriting HEAD makes an
/// ordinary push a non-fast-forward, and the lease still refuses if the remote
/// moved to something we have not seen.
pub fn push_edits(wt: &str, remote: &str, branch: &str, force: bool) -> Result<String> {
    if branch.is_empty() {
        return Err(anyhow!("unknown PR head branch — cannot push"));
    }
    let remote_ref =
        sh(&["git", "-C", wt, "ls-remote", "--heads", remote, branch]).unwrap_or_default();
    if remote_ref.trim().is_empty() {
        return Err(anyhow!(
            "branch '{branch}' not found on '{remote}' (fork PR?) — not pushed"
        ));
    }
    let refspec = format!("HEAD:refs/heads/{branch}");
    let mut args = vec!["git", "-C", wt, "push", "--no-verify"];
    if force {
        args.push("--force-with-lease");
    }
    args.push(remote);
    args.push(&refspec);
    sh(&args)?;
    Ok(format!(
        "Pushed to {branch}{}",
        if force {
            " (forced after an amend)"
        } else {
            ""
        }
    ))
}

/// Check out PR `number` into the local dev checkout `dir` (e.g. ~/Projects/<repo>),
/// but only if its working tree is clean. Uses `gh pr checkout` so the branch is
/// created/updated to the PR head.
pub fn checkout_pr_local(dir: &str, owner: &str, name: &str, number: i64) -> Result<String> {
    if !std::path::Path::new(dir).is_dir() {
        return Err(anyhow!("{dir} does not exist"));
    }
    sh_cwd(dir, &["git", "rev-parse", "--is-inside-work-tree"])
        .map_err(|_| anyhow!("{dir} is not a git repository"))?;
    let status = sh_cwd(dir, &["git", "status", "--porcelain"])?;
    if !status.trim().is_empty() {
        return Err(anyhow!(
            "{dir}: working tree not clean — commit or stash first"
        ));
    }
    let repo = format!("{owner}/{name}");
    sh_cwd(
        dir,
        &["gh", "-R", &repo, "pr", "checkout", &number.to_string()],
    )?;
    Ok(format!("Checked out #{number} in {dir}"))
}

// ---- viewed state ----

pub fn mark_viewed_api(pr_id: &str, path: &str, viewed: bool) -> Result<()> {
    let m = if viewed {
        "markFileAsViewed"
    } else {
        "unmarkFileAsViewed"
    };
    let q = format!(
        "mutation($pr:ID!, $path:String!) {{ {m}(input:{{pullRequestId:$pr, path:$path}}) \
         {{ pullRequest {{ id }} }} }}"
    );
    gh_graphql(&q, &[("pr", pr_id.into()), ("path", path.into())])?;
    Ok(())
}

/// Mark/unmark many files with one aliased GraphQL request per chunk; a failed
/// batch falls back to per-file. Returns `(done, errors)`.
pub fn mark_viewed_bulk_api(
    pr_id: &str,
    paths: &[String],
    viewed: bool,
) -> (Vec<String>, Vec<String>) {
    let mutation = if viewed {
        "markFileAsViewed"
    } else {
        "unmarkFileAsViewed"
    };
    let mut done = Vec::new();
    let mut errs = Vec::new();
    for batch in paths.chunks(100) {
        let mut decls = vec!["$pr:ID!".to_string()];
        let mut body = String::new();
        let keys: Vec<String> = (0..batch.len()).map(|j| format!("p{j}")).collect();
        for (j, _) in batch.iter().enumerate() {
            decls.push(format!("$p{j}:String!"));
            body.push_str(&format!(
                "  f{j}: {mutation}(input:{{pullRequestId:$pr, path:$p{j}}}) {{ clientMutationId }}\n"
            ));
        }
        let q = format!("mutation({}) {{\n{body}}}", decls.join(", "));
        let mut var_refs: Vec<(&str, Var)> = vec![("pr", pr_id.into())];
        for (j, p) in batch.iter().enumerate() {
            var_refs.push((keys[j].as_str(), p.clone().into()));
        }
        match gh_graphql(&q, &var_refs) {
            Ok(_) => done.extend(batch.iter().cloned()),
            Err(_) => {
                for p in batch {
                    match mark_viewed_api(pr_id, p, viewed) {
                        Ok(()) => done.push(p.clone()),
                        Err(e) => errs.push(format!("{p}: {e}")),
                    }
                }
            }
        }
    }
    (done, errs)
}

// ---- pending review ----

pub fn find_pending_review(
    owner: &str,
    name: &str,
    number: i64,
    login: &str,
) -> Result<(String, Option<String>)> {
    let q = r#"
    query($owner:String!, $name:String!, $number:Int!, $login:String!) {
      repository(owner:$owner, name:$name) {
        pullRequest(number:$number) {
          id
          reviews(first:1, author:$login, states:[PENDING]) { nodes { id } }
        }
      }
    }"#;
    let d = gh_graphql(
        q,
        &[
            ("owner", owner.into()),
            ("name", name.into()),
            ("number", number.into()),
            ("login", login.into()),
        ],
    )?;
    let pr = &d["data"]["repository"]["pullRequest"];
    let pr_id = pr["id"].as_str().unwrap_or("").to_string();
    let rid = pr["reviews"]["nodes"]
        .as_array()
        .and_then(|n| n.first())
        .and_then(|n| n["id"].as_str())
        .map(str::to_string);
    Ok((pr_id, rid))
}

pub fn ensure_pending_review(
    owner: &str,
    name: &str,
    number: i64,
    login: &str,
    pr_id: &str,
) -> Result<String> {
    if let (_, Some(rid)) = find_pending_review(owner, name, number, login)? {
        return Ok(rid);
    }
    let q = "mutation($pr:ID!) { addPullRequestReview(input:{pullRequestId:$pr}) { pullRequestReview { id } } }";
    let d = gh_graphql(q, &[("pr", pr_id.into())])?;
    Ok(d["data"]["addPullRequestReview"]["pullRequestReview"]["id"]
        .as_str()
        .unwrap_or("")
        .to_string())
}

pub fn load_pending_comments(
    owner: &str,
    name: &str,
    number: i64,
    login: &str,
) -> Result<Vec<PendingComment>> {
    let q = r#"
    query($owner:String!, $name:String!, $number:Int!, $login:String!) {
      repository(owner:$owner, name:$name) {
        pullRequest(number:$number) {
          reviews(first:10, author:$login, states:[PENDING]) {
            nodes { comments(first:100) { nodes { id path body line originalLine startLine originalStartLine } } }
          }
        }
      }
    }"#;
    let d = gh_graphql(
        q,
        &[
            ("owner", owner.into()),
            ("name", name.into()),
            ("number", number.into()),
            ("login", login.into()),
        ],
    )?;
    let mut out = Vec::new();
    if let Some(reviews) = d["data"]["repository"]["pullRequest"]["reviews"]["nodes"].as_array() {
        for r in reviews {
            if let Some(comments) = r["comments"]["nodes"].as_array() {
                for c in comments {
                    let line = c["line"]
                        .as_i64()
                        .or_else(|| c["originalLine"].as_i64())
                        .unwrap_or(0);
                    let start_line = c["startLine"]
                        .as_i64()
                        .or_else(|| c["originalStartLine"].as_i64());
                    // Only a real multi-line range (start differs from end).
                    let start_line = start_line.filter(|&s| s != line);
                    out.push(PendingComment {
                        path: c["path"].as_str().unwrap_or("").to_string(),
                        body: c["body"].as_str().unwrap_or("").to_string(),
                        line,
                        side: "RIGHT".to_string(),
                        comment_id: c["id"].as_str().unwrap_or("").to_string(),
                        start_side: if start_line.is_some() {
                            "RIGHT".to_string()
                        } else {
                            String::new()
                        },
                        start_line,
                    });
                }
            }
        }
    }
    Ok(out)
}

// ---- review threads ----

const REVIEW_THREADS_QUERY: &str = r#"
    query($owner:String!, $name:String!, $number:Int!, $after:String) {
      repository(owner:$owner, name:$name) {
        pullRequest(number:$number) {
          reviewThreads(first:100, after:$after) {
            nodes {
              id isResolved isOutdated path line startLine originalLine
              diffSide startDiffSide
              comments(first:50) {
                nodes {
                  id author { login } body createdAt state url
                  pullRequestReview { id state }
                }
              }
            }
            pageInfo { hasNextPage endCursor }
          }
        }
      }
    }"#;

/// Every unresolved review thread of the PR, from any author, paginated.
pub fn load_review_threads(
    owner: &str,
    name: &str,
    number: i64,
    login: &str,
) -> Result<Vec<ReviewThread>> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut vars: Vec<(&str, Var)> = vec![
            ("owner", owner.into()),
            ("name", name.into()),
            ("number", number.into()),
        ];
        if let Some(a) = &after {
            vars.push(("after", a.clone().into()));
        }
        let data = gh_graphql(REVIEW_THREADS_QUERY, &vars)?;
        let page = &data["data"]["repository"]["pullRequest"]["reviewThreads"];
        out.extend(parse_review_threads(page, login));
        if page["pageInfo"]["hasNextPage"].as_bool() != Some(true) {
            break;
        }
        after = page["pageInfo"]["endCursor"].as_str().map(str::to_string);
    }
    Ok(out)
}

/// The threads of one `reviewThreads` page.
///
/// A resolved thread is done with. The viewer's own pending comments are the
/// draft review, which the Pending pane already owns and can edit, so they are
/// dropped here and a thread left empty by that goes with them.
pub fn parse_review_threads(page: &Value, login: &str) -> Vec<ReviewThread> {
    let Some(nodes) = page["nodes"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for n in nodes {
        if n["isResolved"].as_bool() == Some(true) {
            continue;
        }
        let comments: Vec<ThreadComment> = n["comments"]["nodes"]
            .as_array()
            .map(|cs| {
                cs.iter()
                    .filter(|c| !own_draft(c, login))
                    .map(thread_comment)
                    .collect()
            })
            .unwrap_or_default();
        if comments.is_empty() {
            continue;
        }
        let side = n["diffSide"].as_str().unwrap_or("RIGHT").to_string();
        out.push(ReviewThread {
            id: n["id"].as_str().unwrap_or("").to_string(),
            path: n["path"].as_str().unwrap_or("").to_string(),
            line: n["line"].as_i64(),
            start_line: n["startLine"].as_i64(),
            start_side: n["startDiffSide"].as_str().unwrap_or(&side).to_string(),
            side,
            outdated: n["isOutdated"].as_bool() == Some(true),
            original_line: n["originalLine"].as_i64(),
            comments,
        });
    }
    out
}

/// Whether a thread comment belongs to the viewer's own unsubmitted review.
fn own_draft(c: &Value, login: &str) -> bool {
    !login.is_empty()
        && c["pullRequestReview"]["state"].as_str() == Some("PENDING")
        && c["author"]["login"].as_str() == Some(login)
}

fn thread_comment(c: &Value) -> ThreadComment {
    ThreadComment {
        author: c["author"]["login"].as_str().unwrap_or("ghost").to_string(),
        body: c["body"].as_str().unwrap_or("").to_string(),
        created_at: c["createdAt"].as_str().unwrap_or("").to_string(),
        url: c["url"].as_str().unwrap_or("").to_string(),
    }
}

/// Add a pending review comment. Returns `false` when GitHub couldn't place it
/// (the line isn't part of the diff): `addPullRequestReviewThread` then returns
/// `thread: null` with **no** GraphQL error, so success can't be assumed.
pub fn add_pending_comment_api(
    owner: &str,
    name: &str,
    number: i64,
    login: &str,
    pr_id: &str,
    c: &PendingComment,
) -> Result<bool> {
    let review_id = ensure_pending_review(owner, name, number, login, pr_id)?;
    add_review_thread(&review_id, c)
}

/// Hang one comment on an existing pending review. Answers whether the PR took
/// it: it refuses a line that is not part of the diff.
fn add_review_thread(review_id: &str, c: &PendingComment) -> Result<bool> {
    let review_id = review_id.to_string();
    let mut decls = "$r:ID!, $path:String!, $line:Int!, $body:String!, $side:DiffSide!".to_string();
    let mut fields =
        "pullRequestReviewId:$r, path:$path, line:$line, body:$body, side:$side".to_string();
    let mut vars: Vec<(&str, Var)> = vec![
        ("r", review_id.clone().into()),
        ("path", c.path.clone().into()),
        ("line", c.line.into()),
        ("body", c.body.clone().into()),
        ("side", c.side.clone().into()),
    ];
    if let (Some(sl), false) = (c.start_line, c.start_side.is_empty()) {
        decls.push_str(", $startLine:Int!, $startSide:DiffSide!");
        fields.push_str(", startLine:$startLine, startSide:$startSide");
        vars.push(("startLine", sl.into()));
        vars.push(("startSide", c.start_side.clone().into()));
    }
    let q = format!("mutation({decls}) {{ addPullRequestReviewThread(input:{{{fields}}}) {{ thread {{ id }} }} }}");
    let resp = gh_graphql(&q, &vars)?;
    let placed = resp["data"]["addPullRequestReviewThread"]["thread"]["id"]
        .as_str()
        .is_some();
    Ok(placed)
}

pub fn delete_pending_comment_api(comment_id: &str) -> Result<()> {
    let q =
        "mutation($id:ID!) { deletePullRequestReviewComment(input:{id:$id}) { clientMutationId } }";
    gh_graphql(q, &[("id", comment_id.into())])?;
    Ok(())
}

pub fn update_pending_comment_api(comment_id: &str, body: &str) -> Result<()> {
    let q = "mutation($id:ID!, $body:String!) { updatePullRequestReviewComment(input:{pullRequestReviewCommentId:$id, body:$body}) { pullRequestReviewComment { id } } }";
    gh_graphql(q, &[("id", comment_id.into()), ("body", body.into())])?;
    Ok(())
}

pub fn submit_review_api(
    owner: &str,
    name: &str,
    number: i64,
    login: &str,
    pr_id: &str,
    event: &str,
    body: &str,
) -> Result<()> {
    let review_id = ensure_pending_review(owner, name, number, login, pr_id)?;
    submit_review_id(&review_id, event, body)
}

fn submit_review_id(review_id: &str, event: &str, body: &str) -> Result<()> {
    let review_id = review_id.to_string();
    let q = "mutation($r:ID!, $event:PullRequestReviewEvent!, $body:String) { submitPullRequestReview(input:{pullRequestReviewId:$r, event:$event, body:$body}) { pullRequestReview { id } } }";
    let mut vars: Vec<(&str, Var)> = vec![("r", review_id.into()), ("event", event.into())];
    if !body.is_empty() {
        vars.push(("body", body.into()));
    }
    gh_graphql(q, &vars)?;
    Ok(())
}

// ---- local review comments (local PR mode) ----

fn local_comments_path(owner: &str, name: &str, number: i64) -> PathBuf {
    let cache = std::env::var("XDG_CACHE_HOME")
        .unwrap_or_else(|_| format!("{}/.cache", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(cache)
        .join("gh-review-ui")
        .join("comments")
        .join(format!("{owner}__{name}__pr-{number}.json"))
}

/// Serialize a comment to the local-store JSON shape.
pub fn comment_to_json(c: &PendingComment) -> Value {
    json!({
        "id": c.comment_id,
        "path": c.path,
        "line": c.line,
        "side": c.side,
        "start_line": c.start_line,
        "start_side": c.start_side,
        "body": c.body,
    })
}

/// Parse one local-store JSON entry back to a comment (used by tests too).
pub fn comment_from_json(v: &Value) -> Option<PendingComment> {
    Some(PendingComment {
        comment_id: v["id"].as_str().unwrap_or("").to_string(),
        path: v["path"].as_str()?.to_string(),
        line: v["line"].as_i64().unwrap_or(0),
        side: v["side"].as_str().unwrap_or("RIGHT").to_string(),
        start_line: v["start_line"].as_i64(),
        start_side: v["start_side"].as_str().unwrap_or("").to_string(),
        body: v["body"].as_str().unwrap_or("").to_string(),
    })
}

pub fn load_local_comments(owner: &str, name: &str, number: i64) -> Vec<PendingComment> {
    let path = local_comments_path(owner, name, number);
    let Ok(s) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&s) else {
        return Vec::new();
    };
    v.as_array()
        .map(|arr| arr.iter().filter_map(comment_from_json).collect())
        .unwrap_or_default()
}

/// A pause between two mutations. GitHub's secondary rate limit refuses a
/// burst of writes, and asks for a second between them.
const PACE: std::time::Duration = std::time::Duration::from_millis(1_000);

/// Post `comments` to the pending review `review_id`, one at a time. Returns
/// the ones the PR took, and the ones it refused with the reason.
///
/// The PR refuses a thread whose line left the diff, and one call per comment
/// keeps that refusal to the one comment.
pub fn post_review_comments(
    review_id: &str,
    comments: &[PendingComment],
) -> (Vec<PendingComment>, Vec<(PendingComment, String)>) {
    let mut posted = Vec::new();
    let mut refused = Vec::new();
    for (i, c) in comments.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(PACE);
        }
        match place_comment(review_id, c) {
            Ok(()) => posted.push(c.clone()),
            Err(why) => refused.push((c.clone(), why)),
        }
    }
    (posted, refused)
}

/// Place one comment, and try again when the call fails. A call the network or
/// a rate limit drops takes a comment the reviewer wrote with it, and GitHub
/// keeps no trace of it.
fn place_comment(review_id: &str, c: &PendingComment) -> Result<(), String> {
    let mut why = String::new();
    let mut wait = std::time::Duration::from_secs(2);
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(wait);
            wait *= 2;
        }
        match add_review_thread(review_id, c) {
            Ok(true) => return Ok(()),
            Ok(false) => return Err("that line is not part of the diff".into()),
            Err(e) => why = e.to_string(),
        }
    }
    Err(why)
}

/// Submit the review `review_id`, and try again when the call fails: the
/// comments are already on it, so a lost call would leave them unsent.
pub fn submit_review_retry(review_id: &str, event: &str, body: &str) -> Result<()> {
    let mut last = None;
    let mut wait = std::time::Duration::from_secs(2);
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(wait);
            wait *= 2;
        }
        match submit_review_id(review_id, event, body) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("three tries leave an error"))
}

/// The `(path, line)` of every comment the review holds.
fn review_anchors(review_id: &str) -> Result<std::collections::HashSet<(String, i64)>> {
    let q = "query($r:ID!) { node(id:$r) { ... on PullRequestReview { comments(first:100) { nodes { path line originalLine } } } } }";
    let d = gh_graphql(q, &[("r", review_id.into())])?;
    let mut out = std::collections::HashSet::new();
    if let Some(nodes) = d["data"]["node"]["comments"]["nodes"].as_array() {
        for c in nodes {
            let line = c["line"]
                .as_i64()
                .or_else(|| c["originalLine"].as_i64())
                .unwrap_or(0);
            if let Some(path) = c["path"].as_str() {
                out.insert((path.to_string(), line));
            }
        }
    }
    Ok(out)
}

/// The comments the review does not hold any more.
///
/// GitHub takes a thread whose line is outside the PR diff, keeps it while the
/// review is pending, then drops it when the review goes out. Only a read-back
/// tells the reviewer which of their comments nobody will ever see.
pub fn comments_dropped(review_id: &str, posted: &[PendingComment]) -> Vec<PendingComment> {
    match review_anchors(review_id) {
        Ok(anchors) => dropped_from(posted, &anchors),
        Err(_) => Vec::new(), // a read we cannot make says nothing about the review
    }
}

fn dropped_from(
    posted: &[PendingComment],
    anchors: &std::collections::HashSet<(String, i64)>,
) -> Vec<PendingComment> {
    posted
        .iter()
        .filter(|c| !anchors.contains(&(c.path.clone(), c.line)))
        .cloned()
        .collect()
}

fn archive_path(owner: &str, name: &str, number: i64) -> PathBuf {
    local_comments_path(owner, name, number).with_extension("archive.jsonl")
}

/// Append `comments` to the PR's archive and return the file.
///
/// The archive is the copy nobody deletes. A submit GitHub refuses, or a
/// hand-off to Claude that goes astray, still leaves the words on disk.
pub fn archive_comments(
    owner: &str,
    name: &str,
    number: i64,
    kind: &str,
    comments: &[PendingComment],
) -> PathBuf {
    let path = archive_path(owner, name, number);
    if comments.is_empty() {
        return path;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut out = String::new();
    for c in comments {
        out.push_str(&json!({ "at": at, "kind": kind, "comment": comment_to_json(c) }).to_string());
        out.push('\n');
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(out.as_bytes());
    }
    path
}

/// The PR's archive, one batch per archive call, newest first.
pub fn load_archive(owner: &str, name: &str, number: i64) -> Vec<ArchiveBatch> {
    let Ok(text) = std::fs::read_to_string(archive_path(owner, name, number)) else {
        return Vec::new();
    };
    batches_from_jsonl(&text)
}

/// Group archive lines into batches. One archive call stamps all its lines
/// with the same second and kind, so consecutive lines that share both belong
/// together.
fn batches_from_jsonl(text: &str) -> Vec<ArchiveBatch> {
    let mut out: Vec<ArchiveBatch> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(comment) = comment_from_json(&v["comment"]) else {
            continue;
        };
        let at = v["at"].as_i64().unwrap_or(0);
        let kind = v["kind"].as_str().unwrap_or("").to_string();
        match out.last_mut() {
            Some(b) if b.at == at && b.kind == kind => b.comments.push(comment),
            _ => out.push(ArchiveBatch {
                at,
                kind,
                comments: vec![comment],
            }),
        }
    }
    out.reverse();
    out
}

pub fn save_local_comments(owner: &str, name: &str, number: i64, comments: &[PendingComment]) {
    let path = local_comments_path(owner, name, number);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let arr: Vec<Value> = comments.iter().map(comment_to_json).collect();
    std::fs::write(&path, Value::Array(arr).to_string()).ok();
}

// ---- seen lines ----

fn seen_path(owner: &str, name: &str, number: i64) -> PathBuf {
    let cache = std::env::var("XDG_CACHE_HOME")
        .unwrap_or_else(|_| format!("{}/.cache", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(cache)
        .join("gh-review-ui")
        .join("seen")
        .join(format!("{owner}__{name}__pr-{number}.json"))
}

pub fn load_seen(owner: &str, name: &str, number: i64) -> HashMap<String, HashSet<u64>> {
    std::fs::read_to_string(seen_path(owner, name, number))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_seen(owner: &str, name: &str, number: i64, seen: &HashMap<String, HashSet<u64>>) {
    let path = seen_path(owner, name, number);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Ok(s) = serde_json::to_string(seen) {
        std::fs::write(&path, s).ok();
    }
}

// ---- session persistence ----

fn session_file() -> PathBuf {
    let cache = std::env::var("XDG_CACHE_HOME")
        .unwrap_or_else(|_| format!("{}/.cache", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(cache)
        .join("gh-review-ui")
        .join("last-pr.json")
}

pub fn save_last_pr(owner: &str, name: &str, number: i64) {
    let path = session_file();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let mut data: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(map) = data.as_object_mut() {
        map.insert(format!("{owner}/{name}"), json!(number));
    }
    std::fs::write(&path, data.to_string()).ok();
}

pub fn load_last_pr(owner: &str, name: &str) -> Option<i64> {
    let data: Value = serde_json::from_str(&std::fs::read_to_string(session_file()).ok()?).ok()?;
    data.get(format!("{owner}/{name}")).and_then(|v| v.as_i64())
}

fn view_file() -> PathBuf {
    session_file().with_file_name("view.json")
}

/// The diff modes the last session left on: side by side, and whitespace hidden.
pub fn load_view_modes() -> (bool, bool) {
    let data: Option<Value> = std::fs::read_to_string(view_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let flag = |key: &str| {
        data.as_ref()
            .and_then(|d| d[key].as_bool())
            .unwrap_or(false)
    };
    (flag("side_by_side"), flag("ignore_whitespace"))
}

pub fn save_view_modes((side_by_side, ignore_whitespace): (bool, bool)) {
    let path = view_file();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let data = json!({ "side_by_side": side_by_side, "ignore_whitespace": ignore_whitespace });
    std::fs::write(&path, data.to_string()).ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PendingComment;

    #[test]
    fn parse_pr_number_reads_numbers_and_urls() {
        assert_eq!(parse_pr_number(" 123 "), Some(123));
        assert_eq!(parse_pr_number("#123"), Some(123));
        assert_eq!(
            parse_pr_number("https://github.com/o/r/pull/123"),
            Some(123)
        );
        assert_eq!(
            parse_pr_number("https://github.com/o/r/pull/123/files?w=1"),
            Some(123)
        );
        assert_eq!(
            parse_pr_number("https://github.com/o/r/pull/123#issuecomment-9"),
            Some(123)
        );
        assert_eq!(parse_pr_number("abc"), None);
        assert_eq!(parse_pr_number("0"), None);
        assert_eq!(parse_pr_number("123-fix"), None);
    }

    #[test]
    fn parse_branch_name_reads_names_and_tree_urls() {
        assert_eq!(parse_branch_name(" main "), Some("main".into()));
        assert_eq!(parse_branch_name("gvdn/fix-x"), Some("gvdn/fix-x".into()));
        assert_eq!(
            parse_branch_name("https://github.com/o/r/tree/gvdn/fix-x"),
            Some("gvdn/fix-x".into())
        );
        assert_eq!(
            parse_branch_name("https://github.com/o/r/tree/main/?x=1"),
            Some("main".into())
        );
        assert_eq!(parse_branch_name("two words"), None);
        assert_eq!(parse_branch_name("--force"), None);
        assert_eq!(parse_branch_name(""), None);
    }

    fn diff_of(entries: &[(&str, &str)]) -> Diff {
        entries
            .iter()
            .map(|(p, d)| (p.to_string(), d.lines().map(String::from).collect()))
            .collect()
    }

    #[test]
    fn the_archive_keeps_every_comment_it_is_given() {
        let dir = std::env::temp_dir().join(format!("ghreview-archive-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::env::set_var("XDG_CACHE_HOME", &dir);

        let c = |path: &str, line: i64| PendingComment {
            path: path.into(),
            body: "b".into(),
            line,
            side: "RIGHT".into(),
            comment_id: String::new(),
            start_line: None,
            start_side: String::new(),
        };
        let path = archive_comments("o", "n", 7, "refused", &[c("a", 1), c("b", 2)]);
        archive_comments("o", "n", 7, "claude", &[c("c", 3)]);

        let text = std::fs::read_to_string(&path).expect("the archive is a file");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "a later write appends: {text}");
        assert!(lines[0].contains("\"kind\":\"refused\""), "{}", lines[0]);
        assert!(lines[2].contains("\"kind\":\"claude\""), "{}", lines[2]);
        assert!(lines[2].contains("\"path\":\"c\""), "{}", lines[2]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_archive_reads_back_as_batches_newest_first() {
        let text = concat!(
            "{\"at\":10,\"kind\":\"posted\",\"comment\":{\"path\":\"a\",\"line\":1,\"body\":\"x\"}}\n",
            "{\"at\":10,\"kind\":\"posted\",\"comment\":{\"path\":\"b\",\"line\":2,\"body\":\"y\"}}\n",
            "{\"at\":10,\"kind\":\"refused\",\"comment\":{\"path\":\"c\",\"line\":3,\"body\":\"z\"}}\n",
            "not json\n",
            "{\"at\":20,\"kind\":\"claude\",\"comment\":{\"path\":\"d\",\"line\":4,\"body\":\"w\"}}\n",
        );
        let batches = batches_from_jsonl(text);
        let shape: Vec<(i64, &str, usize)> = batches
            .iter()
            .map(|b| (b.at, b.kind.as_str(), b.comments.len()))
            .collect();
        assert_eq!(
            shape,
            vec![(20, "claude", 1), (10, "refused", 1), (10, "posted", 2)]
        );
        assert_eq!(batches[2].comments[1].path, "b");
        assert_eq!(batches[2].comments[1].body, "y");
    }

    #[test]
    fn a_comment_the_review_does_not_hold_counts_as_dropped() {
        let c = |path: &str, line: i64| PendingComment {
            path: path.into(),
            body: "b".into(),
            line,
            side: "RIGHT".into(),
            comment_id: String::new(),
            start_line: None,
            start_side: String::new(),
        };
        let posted = vec![c("a.py", 10), c("b.py", 89)];
        let anchors = [("a.py".to_string(), 10)].into_iter().collect();
        let lost = dropped_from(&posted, &anchors);
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].path, "b.py");
    }

    /// One `reviewThreads` page, in the shape the query asks GitHub for.
    fn threads_page(nodes: Value, next: Option<&str>) -> Value {
        json!({
            "nodes": nodes,
            "pageInfo": { "hasNextPage": next.is_some(), "endCursor": next },
        })
    }

    fn comment_node(author: &str, body: &str, review_state: &str) -> Value {
        json!({
            "id": "c1",
            "author": { "login": author },
            "body": body,
            "createdAt": "2024-05-01T12:00:00Z",
            "state": "SUBMITTED",
            "url": "https://github.com/o/r/pull/1#discussion_r1",
            "pullRequestReview": { "id": "r1", "state": review_state },
        })
    }

    fn thread_node(
        id: &str,
        resolved: bool,
        outdated: bool,
        line: Value,
        comments: Value,
    ) -> Value {
        json!({
            "id": id,
            "isResolved": resolved,
            "isOutdated": outdated,
            "path": "a.rs",
            "line": line,
            "startLine": null,
            "originalLine": 42,
            "diffSide": "RIGHT",
            "startDiffSide": "RIGHT",
            "comments": { "nodes": comments },
        })
    }

    /// A resolved thread is done with, and our own draft is the Pending pane's.
    #[test]
    fn the_parser_keeps_only_what_is_still_open_and_not_ours() {
        let page = threads_page(
            json!([
                thread_node(
                    "open",
                    false,
                    false,
                    json!(7),
                    json!([comment_node("bob", "why?", "APPROVED")])
                ),
                thread_node(
                    "done",
                    true,
                    false,
                    json!(7),
                    json!([comment_node("bob", "ok", "APPROVED")])
                ),
                thread_node(
                    "mine",
                    false,
                    false,
                    json!(7),
                    json!([comment_node("me", "draft", "PENDING")])
                ),
            ]),
            None,
        );
        let out = parse_review_threads(&page, "me");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "open");
        assert_eq!(out[0].line, Some(7));
        assert_eq!(out[0].comments[0].author, "bob");
        assert_eq!(out[0].url(), "https://github.com/o/r/pull/1#discussion_r1");
    }

    /// Someone else's pending comment is not ours to edit, and a thread we
    /// answered keeps the answer.
    #[test]
    fn another_authors_draft_and_our_answers_stay() {
        let page = threads_page(
            json!([
                thread_node(
                    "theirs",
                    false,
                    false,
                    json!(7),
                    json!([comment_node("bob", "hmm", "PENDING")])
                ),
                thread_node(
                    "answered",
                    false,
                    false,
                    json!(7),
                    json!([
                        comment_node("bob", "why?", "APPROVED"),
                        comment_node("me", "because", "COMMENTED")
                    ]),
                ),
            ]),
            None,
        );
        let out = parse_review_threads(&page, "me");
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].comments.len(), 2);
    }

    /// An outdated thread stays, and one the diff cannot place any more keeps
    /// the line it was written on.
    #[test]
    fn an_outdated_thread_keeps_its_original_line() {
        let page = threads_page(
            json!([thread_node(
                "old",
                false,
                true,
                json!(null),
                json!([comment_node("bob", "stale", "APPROVED")])
            )]),
            None,
        );
        let out = parse_review_threads(&page, "me");
        assert!(out[0].outdated);
        assert_eq!(out[0].line, None);
        assert_eq!(out[0].original_line, Some(42));
    }

    /// Pagination: every page adds to the list, in the order GitHub serves it.
    #[test]
    fn the_pages_add_up() {
        let first = threads_page(
            json!([thread_node(
                "t1",
                false,
                false,
                json!(1),
                json!([comment_node("bob", "a", "APPROVED")])
            )]),
            Some("cursor"),
        );
        let second = threads_page(
            json!([thread_node(
                "t2",
                false,
                false,
                json!(2),
                json!([comment_node("ann", "b", "APPROVED")])
            )]),
            None,
        );
        assert_eq!(first["pageInfo"]["hasNextPage"], json!(true));
        assert_eq!(first["pageInfo"]["endCursor"], json!("cursor"));
        let mut all = parse_review_threads(&first, "me");
        all.extend(parse_review_threads(&second, "me"));
        let ids: Vec<&str> = all.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["t1", "t2"]);
        assert_eq!(second["pageInfo"]["hasNextPage"], json!(false));
    }

    /// A thread with nothing left to read is not a thread.
    #[test]
    fn a_thread_of_our_own_draft_alone_disappears() {
        let page = threads_page(
            json!([thread_node(
                "mine",
                false,
                false,
                json!(7),
                json!([comment_node("me", "draft", "PENDING")])
            )]),
            None,
        );
        assert!(parse_review_threads(&page, "me").is_empty());
        // Without a login there is no draft of ours to take out.
        assert_eq!(parse_review_threads(&page, "").len(), 1);
    }

    /// A rebase rewrites every commit and every blob sha, and we ask git for
    /// eight lines of context where GitHub serves three. None of that is a
    /// change, and a mark must survive all of it.
    #[test]
    fn the_same_change_reads_the_same_through_context_and_rebase() {
        let ours = "diff --git a/a.rs b/a.rs\n\
                    index 1111111..2222222 100644\n\
                    --- a/a.rs\n\
                    +++ b/a.rs\n\
                    @@ -1,9 +1,9 @@\n\
                     ctx1\n\
                     ctx2\n\
                     ctx3\n\
                    -gone\n\
                    +added\n\
                     ctx4";
        let theirs = "diff --git a/a.rs b/a.rs\n\
                      index 9999999..8888888 100644\n\
                      --- a/a.rs\n\
                      +++ b/a.rs\n\
                      @@ -4,3 +4,3 @@\n\
                       ctx3\n\
                      -gone\n\
                      +added\n\
                       ctx4";
        assert_eq!(
            changed_lines(diff_of(&[("a.rs", ours)]).get("a.rs")),
            changed_lines(diff_of(&[("a.rs", theirs)]).get("a.rs")),
        );
    }

    /// And a real difference has to read as one, in either direction.
    #[test]
    fn a_changed_line_and_a_file_only_one_side_has_both_count() {
        let base = "@@ -1 +1 @@\n-gone\n+added";
        let moved = "@@ -1 +1 @@\n-gone\n+added twice";
        assert_ne!(
            changed_lines(diff_of(&[("a.rs", base)]).get("a.rs")),
            changed_lines(diff_of(&[("a.rs", moved)]).get("a.rs")),
        );
        // A file the other side does not mention at all.
        assert_ne!(
            changed_lines(diff_of(&[("a.rs", base)]).get("a.rs")),
            changed_lines(None)
        );
        assert!(changed_lines(None).is_empty());
    }

    /// The `+++`/`---` header lines start with the same characters as a change
    /// and are not one.
    #[test]
    fn the_file_headers_are_not_counted_as_changes() {
        let only_headers = "--- a/a.rs\n+++ b/a.rs";
        assert!(changed_lines(diff_of(&[("a.rs", only_headers)]).get("a.rs")).is_empty());
    }

    fn log(records: &[&str]) -> String {
        // git ends every record with the separator and puts a newline between
        // them, so the stream has a trailing one too.
        records.iter().map(|r| format!("{r}\x1e\n")).collect()
    }

    /// A commit body has newlines and a headline can hold anything, so the
    /// fields are read by separator, never by line.
    #[test]
    fn a_commit_log_survives_bodies_and_headlines_with_newlines() {
        let raw = log(&[
            "aaa111\0feat: a || b\0why\n\nand more\0Ada\x002026-09-07T10:00:00+02:00",
            "bbb222\0fix: c\0\0Bo\x002026-09-06T10:00:00+02:00",
        ]);
        let commits = parse_commit_log(&raw, &HashSet::new());
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].oid, "aaa111");
        assert_eq!(commits[0].headline, "feat: a || b");
        assert_eq!(commits[0].body, "why\n\nand more");
        assert_eq!(commits[0].author, "Ada");
        assert_eq!(commits[0].date, "2026-09-07T10:00:00+02:00");
        assert_eq!(commits[1].oid, "bbb222");
        assert_eq!(
            commits[1].body, "",
            "an empty body is empty, not the next field"
        );
    }

    /// The whole point of reading the log: what is not on a remote is still
    /// local work, and the pane says so.
    #[test]
    fn the_commits_no_remote_has_are_marked_unpushed() {
        let raw = log(&["aaa111\0new\0\0Ada\0d", "bbb222\0old\0\0Ada\0d"]);
        let unpushed: HashSet<String> = ["aaa111".to_string()].into_iter().collect();
        let commits = parse_commit_log(&raw, &unpushed);
        assert!(!commits[0].pushed);
        assert!(commits[1].pushed);
    }

    #[test]
    fn an_empty_log_is_no_commits_rather_than_one_blank_one() {
        assert!(parse_commit_log("", &HashSet::new()).is_empty());
        assert!(parse_commit_log("\n", &HashSet::new()).is_empty());
    }

    /// GitHub only ever hands us commits it has, so they are pushed by
    /// definition — and it lists them oldest first, where the pane wants the
    /// newest at the top.
    #[test]
    fn githubs_commits_are_pushed_and_come_back_newest_first() {
        let v = serde_json::json!([
            {"oid": "old", "messageHeadline": "first", "messageBody": "", "authoredDate": "d",
             "authors": [{"login": "ada"}]},
            {"oid": "new", "messageHeadline": "second", "messageBody": "", "authoredDate": "d",
             "authors": [{"name": "Bo"}]},
        ]);
        let commits = commits_from_gh(&v);
        assert_eq!(commits[0].oid, "new");
        assert_eq!(commits[1].author, "ada");
        assert_eq!(
            commits[0].author, "Bo",
            "a name stands in for a missing login"
        );
        assert!(commits.iter().all(|c| c.pushed));
    }

    #[test]
    fn local_comment_json_round_trip() {
        let c = PendingComment {
            path: "src/a.rs".into(),
            body: "line\nwith newline".into(),
            line: 42,
            side: "RIGHT".into(),
            comment_id: "local-123".into(),
            start_line: Some(40),
            start_side: "RIGHT".into(),
        };
        let back = comment_from_json(&comment_to_json(&c)).unwrap();
        assert_eq!(back.path, c.path);
        assert_eq!(back.line, c.line);
        assert_eq!(back.side, c.side);
        assert_eq!(back.comment_id, c.comment_id);
        assert_eq!(back.start_line, c.start_line);
        assert_eq!(back.start_side, c.start_side);
        assert_eq!(back.body, c.body);
    }

    #[test]
    fn local_comment_json_defaults() {
        // A single-line comment with no range.
        let c = PendingComment {
            path: "f".into(),
            body: "b".into(),
            line: 1,
            side: "RIGHT".into(),
            comment_id: "local-1".into(),
            start_line: None,
            start_side: String::new(),
        };
        let v = comment_to_json(&c);
        let back = comment_from_json(&v).unwrap();
        assert_eq!(back.start_line, None);
    }
}

#[cfg(test)]
mod worktree_sharing_tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repo with one extra worktree, standing in for one dashdoc-manager
    /// created for the same branch.
    fn fixture(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("ghr-share-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "--initial-branch=dev"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "initial"]);

        let wt = root.join("elsewhere/feat-x");
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/x",
                wt.to_str().unwrap(),
            ],
        );
        (root, repo)
    }

    #[test]
    fn a_branch_checked_out_elsewhere_is_found() {
        let (root, repo) = fixture("found");
        let found = worktree_for_branch(repo.to_str().unwrap(), "feat/x");
        assert_eq!(
            found.map(|p| std::fs::canonicalize(p).unwrap()),
            Some(std::fs::canonicalize(root.join("elsewhere/feat-x")).unwrap())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_branch_nobody_has_checked_out_is_not_found() {
        let (root, repo) = fixture("missing");
        assert_eq!(
            worktree_for_branch(repo.to_str().unwrap(), "feat/nope"),
            None
        );
        // The main checkout's own branch is still reported, since it is a
        // worktree too.
        assert!(worktree_for_branch(repo.to_str().unwrap(), "dev").is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_repo_that_is_not_one_yields_nothing_rather_than_failing() {
        assert_eq!(worktree_for_branch("/nonexistent/xyz", "feat/x"), None);
    }

    /// A checkout with an `origin`, standing in for the worktree a PR is open
    /// in. The process runs in another directory, which is the whole point.
    fn checkout_fixture(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("ghr-checkout-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--initial-branch=dev"]);
        std::fs::write(origin.join("a.txt"), "a\n").unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-qm", "initial"]);

        let clone = root.join("clone");
        git(
            &origin,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["checkout", "-q", "-b", "feat/x"]);
        std::fs::write(clone.join("a.txt"), "b\n").unwrap();
        git(&clone, &["commit", "-qam", "feat: local work"]);
        (root, clone)
    }

    #[test]
    fn batch_output_pairs_with_what_was_asked() {
        let asked: Vec<String> = ["aaa1111", "bbb2222", "ccc3333", "ddd4444"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"aaa1111111111111111111111111111111111111 blob 6\nhello\n\n");
        out.extend_from_slice(b"bbb2222 missing\n");
        out.extend_from_slice(b"ccc3333333333333333333333333333333333333 tree 4\nnope\n");
        out.extend_from_slice(b"ddd4444444444444444444444444444444444444 blob 3\nbye\n");
        let found = parse_cat_file_batch(&out, &asked);
        // The map is keyed by the abbreviated hash the diff named.
        assert_eq!(found.get("aaa1111").map(|t| &**t), Some("hello\n"));
        assert_eq!(found.get("ddd4444").map(|t| &**t), Some("bye"));
        // A missing object and anything that is not a file are left out, and
        // neither costs the objects after it their place.
        assert!(!found.contains_key("bbb2222"));
        assert!(!found.contains_key("ccc3333"));
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn batch_output_leaves_out_what_it_cannot_read() {
        let asked = vec!["aaa1111".to_string(), "bbb2222".to_string()];
        // Binary content is no use to a text highlighter.
        let mut out = Vec::new();
        out.extend_from_slice(b"aaa1111111111111111111111111111111111111 blob 3\n");
        out.extend_from_slice(&[0xff, 0xfe, 0x00]);
        out.extend_from_slice(b"\nbbb2222222222222222222222222222222222222 blob 2\nok\n");
        let found = parse_cat_file_batch(&out, &asked);
        assert!(!found.contains_key("aaa1111"));
        assert_eq!(found.get("bbb2222").map(|t| &**t), Some("ok"));
        // A truncated answer ends the reading instead of misplacing it.
        let cut = b"aaa1111111111111111111111111111111111111 blob 90\nshort";
        assert!(parse_cat_file_batch(cut, &asked).is_empty());
        assert!(parse_cat_file_batch(b"", &asked).is_empty());
    }

    /// The panes describe the checkout the PR was opened in, which is not the
    /// directory this process was started in.
    #[test]
    fn the_branch_and_its_commits_come_from_the_given_checkout() {
        let (root, clone) = checkout_fixture("branch");
        let wt = clone.to_str().unwrap();
        assert_eq!(current_branch(wt).as_deref(), Some("feat/x"));

        let commits = local_commits(wt, "dev").unwrap();
        assert_eq!(commits.len(), 1, "only what the branch added to dev");
        assert_eq!(commits[0].headline, "feat: local work");
        assert!(!commits[0].pushed, "no remote has it");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod range_diff_tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(dir: &std::path::Path, file: &str, text: &str, msg: &str) -> String {
        std::fs::write(dir.join(file), text).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", msg]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A branch of two commits, with `dev` merged into it between them. Dev
    /// meanwhile changed two files of its own. Returns the branch's commits,
    /// oldest first, with the merge in the middle.
    fn fixture(name: &str) -> (std::path::PathBuf, [String; 3]) {
        let root = std::env::temp_dir().join(format!("ghr-range-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "--initial-branch=dev"]);
        commit(&root, "shared.txt", "v1\n", "initial");
        git(&root, &["checkout", "-qb", "feat"]);
        let first = commit(&root, "feat.txt", "feat\n", "feat: one");
        git(&root, &["checkout", "-q", "dev"]);
        commit(&root, "dev1.txt", "dev\n", "dev: one");
        commit(&root, "dev2.txt", "dev\n", "dev: two");
        git(&root, &["checkout", "-q", "feat"]);
        git(&root, &["merge", "-q", "--no-edit", "--no-ff", "dev"]);
        let merge = git(&root, &["rev-parse", "HEAD"]);
        let last = commit(&root, "shared.txt", "v2\n", "feat: two");
        (root, [first, merge, last])
    }

    #[test]
    fn the_whole_branch_diffs_from_what_it_merged_in() {
        let (root, [first, _, last]) = fixture("whole");
        let (diff, _) = load_diff_range(root.to_str().unwrap(), &first, &last, false).unwrap();
        let mut files: Vec<&String> = diff.keys().collect();
        files.sort();
        assert_eq!(files, ["feat.txt", "shared.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_range_after_the_merge_side_keeps_to_its_own_paths() {
        let (root, [_, merge, last]) = fixture("partial");
        let (diff, _) = load_diff_range(root.to_str().unwrap(), &merge, &last, false).unwrap();
        let files: Vec<&String> = diff.keys().collect();
        assert_eq!(files, ["shared.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_merge_alone_shows_nothing_of_the_other_side() {
        let (root, [_, merge, _]) = fixture("merge");
        let (diff, _) = load_diff_range(root.to_str().unwrap(), &merge, &merge, false).unwrap();
        assert!(diff.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_merge_in_the_history_shows_what_it_brought_in() {
        let (root, [first, merge, last]) = fixture("history");
        let wt = root.to_str().unwrap();
        let (diff, _) = load_history_range(wt, &merge, &merge, false).unwrap();
        let mut files: Vec<&String> = diff.keys().collect();
        files.sort();
        assert_eq!(files, ["dev1.txt", "dev2.txt"]);
        let (diff, _) = load_history_range(wt, &first, &last, false).unwrap();
        assert_eq!(diff.len(), 4);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_range_without_a_merge_diffs_from_the_commit_before() {
        let (root, [first, _, _]) = fixture("plain");
        let (diff, _) = load_diff_range(root.to_str().unwrap(), &first, &first, false).unwrap();
        let files: Vec<&String> = diff.keys().collect();
        assert_eq!(files, ["feat.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hiding_whitespace_keeps_a_whitespace_only_file_as_a_header() {
        let root = std::env::temp_dir().join(format!("ghr-range-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(root.join("code.py"), "if x:\n    a()\n").unwrap();
        commit(&root, "indent.txt", "a\n", "initial");
        std::fs::write(root.join("code.py"), "if x:\n    if y:\n        a()\n").unwrap();
        let last = commit(&root, "indent.txt", "  a\n", "indent");
        let wt = root.to_str().unwrap();

        let (diff, info) = load_diff_range(wt, &last, &last, true).unwrap();
        let changed = |p: &str| -> Vec<String> {
            diff[p]
                .iter()
                .filter(|l| crate::diff::is_add(l) || crate::diff::is_del(l))
                .cloned()
                .collect()
        };
        assert_eq!(changed("code.py"), ["+    if y:"]);
        assert!(changed("indent.txt").is_empty());
        assert!(diff["indent.txt"][0].starts_with("diff --git "));
        assert_eq!(diff["indent.txt"].len(), info["indent.txt"].len());

        let (full, _) = load_diff_range(wt, &last, &last, false).unwrap();
        assert_eq!(
            full["code.py"]
                .iter()
                .filter(|l| crate::diff::is_del(l))
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
