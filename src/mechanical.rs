//! Mechanical changes: the change blocks a reviewer can skip, as Claude sees them.
//!
//! A verdict is one flag per change block of a file's diff, keyed by the
//! diff's own text. The same diff in another commit range reuses it, and any
//! change to the file asks again.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{bail, Context};

use crate::diff::compute_hunks;
use crate::models::LineInfo;

/// Part of every key, so a new prompt does not reuse the old verdicts.
const PROMPT_VERSION: &str = "v1";
const CONTEXT: usize = 3;
/// The diff text one Claude call reads at most.
const BATCH_CHARS: usize = 60_000;
const MODEL: &str = "sonnet";

pub type Verdicts = HashMap<u64, Vec<bool>>;

pub struct FileDiff {
    pub key: u64,
    pub path: String,
    pub lines: Vec<String>,
}

pub fn key(path: &str, lines: &[String]) -> u64 {
    let body = lines.iter().skip_while(|l| !l.starts_with("@@")).map(String::as_str);
    let parts: Vec<&str> = [PROMPT_VERSION, path].into_iter().chain(body).collect();
    crate::seen::fnv(&parts)
}

/// The diff without its mechanical blocks. Each block that stays keeps its
/// context, under a new `@@` header. The info rows keep the real line
/// numbers, so comments and highlighting still land on the right lines.
pub fn filter(lines: &[String], info: &[LineInfo], mechanical: &[bool]) -> (Vec<String>, Vec<LineInfo>) {
    let blocks = compute_hunks(lines);
    if blocks.len() != mechanical.len() || info.len() != lines.len() || !mechanical.contains(&true) {
        return (lines.to_vec(), info.to_vec());
    }
    let header_end = lines.iter().position(|l| l.starts_with("@@")).unwrap_or(lines.len());
    let mut tops = vec![0; lines.len()];
    let mut bottoms = vec![lines.len(); lines.len()];
    for i in 1..lines.len() {
        tops[i] = if lines[i].starts_with("@@") { i } else { tops[i - 1] };
    }
    for i in (0..lines.len().saturating_sub(1)).rev() {
        bottoms[i] = if lines[i + 1].starts_with("@@") { i + 1 } else { bottoms[i + 1] };
    }
    let mut keep = vec![false; lines.len()];
    for (&(start, end), _) in blocks.iter().zip(mechanical).filter(|(_, &m)| !m) {
        let (top, bottom) = (tops[start], bottoms[start]);
        let lo = start.saturating_sub(CONTEXT).max(top + 1);
        let hi = (end + CONTEXT).min(bottom);
        keep[lo..hi].iter_mut().for_each(|k| *k = true);
    }
    let mut out_lines = lines[..header_end].to_vec();
    let mut out_info = info[..header_end].to_vec();
    let mut i = header_end;
    while i < lines.len() {
        if !keep[i] {
            i += 1;
            continue;
        }
        let top = tops[i];
        let mut end = i;
        while end < lines.len() && keep[end] && !lines[end].starts_with("@@") {
            end += 1;
        }
        out_lines.push(segment_header(&lines[top], &info[top..i], &info[i..end]));
        out_info.push((None, None));
        out_lines.extend_from_slice(&lines[i..end]);
        out_info.extend_from_slice(&info[i..end]);
        i = end;
    }
    (out_lines, out_info)
}

fn segment_header(section: &str, before: &[LineInfo], rows: &[LineInfo]) -> String {
    let (old0, new0) = crate::diff::parse_hunk_header(section).unwrap_or((1, 1));
    let last_before = |side: fn(&LineInfo) -> Option<i64>, start: i64| {
        before.iter().rev().find_map(side).unwrap_or(start - 1)
    };
    let range = |side: fn(&LineInfo) -> Option<i64>, start: i64| {
        let count = rows.iter().filter_map(side).count();
        match rows.iter().find_map(side) {
            Some(first) => format!("{first},{count}"),
            None => format!("{},0", last_before(side, start)),
        }
    };
    format!("@@ -{} +{} @@", range(|r| r.0, old0), range(|r| r.1, new0))
}

/// True when the verdict hides every change block of the file.
pub fn all_mechanical(verdict: &[bool]) -> bool {
    !verdict.is_empty() && verdict.iter().all(|&m| m)
}

fn cache_path(key: u64) -> PathBuf {
    let cache = std::env::var("XDG_CACHE_HOME")
        .unwrap_or_else(|_| format!("{}/.cache", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(cache).join("gh-review-ui").join("mechanical").join(format!("{key:016x}.json"))
}

pub fn load_cached(key: u64) -> Option<Vec<bool>> {
    serde_json::from_str(&std::fs::read_to_string(cache_path(key)).ok()?).ok()
}

fn save_cached(key: u64, verdict: &[bool]) {
    let path = cache_path(key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Ok(s) = serde_json::to_string(verdict) {
        std::fs::write(&path, s).ok();
    }
}

/// Files in groups small enough for one call. A file too big for a call
/// alone gets no verdict, and shows whole.
pub fn batches(files: Vec<FileDiff>) -> (Vec<Vec<FileDiff>>, Vec<FileDiff>) {
    let mut out: Vec<Vec<FileDiff>> = Vec::new();
    let mut too_big = Vec::new();
    let mut size = 0;
    for f in files {
        let n: usize = f.lines.iter().map(|l| l.len() + 1).sum();
        if n > BATCH_CHARS {
            too_big.push(f);
            continue;
        }
        if out.is_empty() || size + n > BATCH_CHARS {
            out.push(Vec::new());
            size = 0;
        }
        size += n;
        out.last_mut().unwrap().push(f);
    }
    (out, too_big)
}

/// Ask Claude about one batch, and keep its verdicts on disk.
pub fn classify(files: &[FileDiff]) -> anyhow::Result<Verdicts> {
    let answer = ask_claude(&prompt(files))?;
    let mechanical = parse_answer(&answer)?;
    let verdicts: Verdicts = files
        .iter()
        .enumerate()
        .map(|(fi, f)| {
            let n = compute_hunks(&f.lines).len();
            let flags = (0..n).map(|bi| mechanical.contains(&block_id(fi, bi))).collect();
            (f.key, flags)
        })
        .collect();
    for (key, flags) in &verdicts {
        save_cached(*key, flags);
    }
    Ok(verdicts)
}

/// Files that get no verdict from Claude still need one on disk, so they are
/// not asked for again.
pub fn keep_whole(files: &[FileDiff]) -> Verdicts {
    files
        .iter()
        .map(|f| {
            let flags = vec![false; compute_hunks(&f.lines).len()];
            save_cached(f.key, &flags);
            (f.key, flags)
        })
        .collect()
}

fn block_id(file: usize, block: usize) -> String {
    format!("f{file}b{block}")
}

const SYSTEM: &str = "You sort the change blocks of a code review diff. \
You answer with one JSON object and nothing else.";

const RULES: &str = r#"A reviewer wants to skip the mechanical change blocks and read only the real changes.

Each change block starts with a marker line such as `<<f0b2>>` (file 0, block 2). The marker is not part of the diff. The lines around a block are context.

A block is MECHANICAL in application code only when it cannot change behaviour:
- a rename of a function, method, class, variable, property, argument, module or file, and the updates of its uses;
- added, removed, reordered or moved imports;
- formatting: whitespace, line wrapping, trailing commas, quote style;
- comments and docstrings;
- type annotations alone;
- code moved without change.

In a test file (marked `test`), a block is also MECHANICAL when the test still checks the same behaviour:
- setup, fixtures or helpers that follow a rename, a signature change or a moved module;
- a refactor of the test structure that keeps the same assertions;
- a new name for a test or a factory.
A test block is NOT mechanical when it adds a test, removes a test, or changes what a test asserts or the data that drives the assertion.

Everything else is a real change: new logic, a changed condition, a changed value, a new call, a changed query, a new or removed feature. When you are not sure, the block is a real change.

Answer with this JSON object only, with the ids of the mechanical blocks:
{"mechanical": ["f0b2", "f1b0"]}
"#;

fn prompt(files: &[FileDiff]) -> String {
    let mut out = String::from(RULES);
    for (fi, f) in files.iter().enumerate() {
        let test = if crate::tree::is_test_path(&f.path) { " (test)" } else { "" };
        out.push_str(&format!("\n=== file {fi}: {}{test} ===\n", f.path));
        let blocks = compute_hunks(&f.lines);
        let starts: HashMap<usize, usize> = blocks.iter().enumerate().map(|(bi, &(s, _))| (s, bi)).collect();
        for (i, line) in f.lines.iter().enumerate().skip_while(|(_, l)| !l.starts_with("@@")) {
            if let Some(bi) = starts.get(&i) {
                out.push_str(&format!("<<{}>>\n", block_id(fi, *bi)));
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn ask_claude(prompt: &str) -> anyhow::Result<String> {
    let mut child = Command::new("claude")
        .args(["-p", "--model", MODEL, "--tools", "", "--no-session-persistence"])
        .args(["--strict-mcp-config", "--disable-slash-commands", "--system-prompt", SYSTEM])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot start claude")?;
    child.stdin.take().context("no stdin")?.write_all(prompt.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("claude failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_answer(answer: &str) -> anyhow::Result<std::collections::HashSet<String>> {
    let (Some(lo), Some(hi)) = (answer.find('{'), answer.rfind('}')) else {
        bail!("claude gave no JSON: {}", answer.trim());
    };
    let value: serde_json::Value = serde_json::from_str(&answer[lo..=hi]).context("claude gave bad JSON")?;
    Ok(value["mechanical"]
        .as_array()
        .map(|ids| ids.iter().filter_map(|id| id.as_str().map(str::to_string)).collect())
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> (Vec<String>, Vec<LineInfo>) {
        let (d, i) = crate::diff::parse_diff(raw);
        (d["f"].clone(), i["f"].clone())
    }

    const RAW: &str = "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n\
        @@ -1,12 +1,12 @@\n-import a\n+import b\n c1\n c2\n c3\n c4\n c5\n c6\n c7\n c8\n-old\n+new\n c9\n";

    #[test]
    fn a_mechanical_block_leaves_the_diff_with_its_context() {
        let (lines, info) = parse(RAW);
        let (out, out_info) = filter(&lines, &info, &[true, false]);
        let body: Vec<&str> = out.iter().skip(4).map(String::as_str).collect();
        assert_eq!(body, ["@@ -7,5 +7,5 @@", " c6", " c7", " c8", "-old", "+new", " c9"]);
        assert_eq!(out_info[out.iter().position(|l| l == "+new").unwrap()], (None, Some(10)));
    }

    #[test]
    fn a_diff_with_no_mechanical_block_stays_whole() {
        let (lines, info) = parse(RAW);
        let (out, _) = filter(&lines, &info, &[false, false]);
        assert_eq!(out, lines);
    }

    #[test]
    fn the_answer_names_the_mechanical_blocks() {
        let ids = parse_answer("sure\n{\"mechanical\": [\"f0b1\"]}").unwrap();
        assert!(ids.contains("f0b1"));
    }
}
