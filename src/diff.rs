//! Unified-diff parsing and change-block indexing (pure).

use std::collections::{HashMap, HashSet};

use crate::models::{EditEntry, EditKind, LineInfo, Range};

/// Parse `@@ -old[,n] +new[,n] @@` → (old_start, new_start).
pub fn parse_hunk_header(line: &str) -> Option<(i64, i64)> {
    let rest = line.strip_prefix("@@ -")?;
    let mut parts = rest.splitn(2, " +");
    let old_part = parts.next()?;
    let new_part = parts.next()?;
    let old = old_part.split(',').next()?.trim();
    let new = new_part.split([',', ' ']).next()?.trim();
    Some((old.parse().ok()?, new.parse().ok()?))
}

pub fn is_add(line: &str) -> bool {
    line.starts_with('+') && !line.starts_with("+++")
}
pub fn is_del(line: &str) -> bool {
    line.starts_with('-') && !line.starts_with("---")
}

/// Split a `git diff` into per-file line lists and per-file line info.
///
/// `per_info[path][i]` is `(old_line_no?, new_line_no?)` for diff row `i`.
pub fn parse_diff(raw: &str) -> (HashMap<String, Vec<String>>, HashMap<String, Vec<LineInfo>>) {
    let mut per_file: HashMap<String, Vec<String>> = HashMap::new();
    let mut per_info: HashMap<String, Vec<LineInfo>> = HashMap::new();

    let mut current: Option<String> = None;
    let mut buf: Vec<String> = Vec::new();
    let mut info: Vec<LineInfo> = Vec::new();
    let mut old_no = 0i64;
    let mut new_no = 0i64;
    let mut in_hunk = false;

    macro_rules! flush {
        () => {
            if let Some(path) = current.take() {
                // `split('\n')` leaves a trailing empty row on a diff that ends
                // with a newline. It is not a line of the file.
                if buf.len() > 1 && buf.last().map_or(false, String::is_empty) {
                    buf.pop();
                    info.pop();
                }
                per_file.insert(path.clone(), std::mem::take(&mut buf));
                per_info.insert(path, std::mem::take(&mut info));
            }
        };
    }

    for line in raw.split('\n') {
        if line.starts_with("diff --git ") {
            flush!();
            buf = vec![line.to_string()];
            info = vec![(None, None)];
            current = line.split(" b/").nth(1).map(str::to_string);
            in_hunk = false;
            old_no = 0;
            new_no = 0;
            continue;
        }
        if current.is_none() {
            continue;
        }
        buf.push(line.to_string());
        if line.starts_with("@@") {
            if let Some((o, n)) = parse_hunk_header(line) {
                old_no = o;
                new_no = n;
                in_hunk = true;
            }
            info.push((None, None));
            continue;
        }
        if !in_hunk {
            info.push((None, None));
            continue;
        }
        if is_add(line) {
            info.push((None, Some(new_no)));
            new_no += 1;
        } else if is_del(line) {
            info.push((Some(old_no), None));
            old_no += 1;
        } else if line.starts_with('\\') {
            info.push((None, None)); // "\ No newline at end of file"
        } else {
            info.push((Some(old_no), Some(new_no)));
            old_no += 1;
            new_no += 1;
        }
    }
    flush!();
    (per_file, per_info)
}

/// The blob hashes of a file's two sides, from the `index <old>..<new>` line.
///
/// `0000000` stands for a side that does not exist, and a diff that carries no
/// `index` line (a pure rename) names no blob at all.
pub fn blob_hashes(diff_lines: &[String]) -> Option<(String, String)> {
    let line = diff_lines
        .iter()
        .take_while(|l| !l.starts_with("@@"))
        .find_map(|l| l.strip_prefix("index "))?;
    let (old, rest) = line.split_once("..")?;
    let new = rest.split_whitespace().next()?;
    let hash = |h: &str| {
        let named =
            h.len() >= 4 && h.chars().all(|c| c.is_ascii_hexdigit()) && h.chars().any(|c| c != '0');
        if named {
            h.to_string()
        } else {
            String::new()
        }
    };
    Some((hash(old.trim()), hash(new)))
}

/// Classify one file's diff block as added / deleted / modified from its
/// `new file mode` / `deleted file mode` markers (else a content change).
pub fn edit_kind(diff_lines: &[String]) -> EditKind {
    for l in diff_lines {
        if l.starts_with("new file mode") {
            return EditKind::Added;
        }
        if l.starts_with("deleted file mode") {
            return EditKind::Deleted;
        }
    }
    EditKind::Modified
}

/// Parse a `git diff` of the worktree into the list of changed files (sorted,
/// with their change kind). This is exactly the set that will be committed, so
/// it must never pick up anything outside the diff.
pub fn classify_edits(raw: &str) -> Vec<EditEntry> {
    let (per_file, _) = parse_diff(raw);
    let mut out: Vec<EditEntry> = per_file
        .iter()
        .map(|(path, lines)| EditEntry {
            path: path.clone(),
            kind: edit_kind(lines),
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn strip_diff_marker(l: &str) -> &str {
    if l.starts_with(['+', '-', ' ']) {
        &l[1..]
    } else {
        l
    }
}

/// How to overlay a *local* diff (PR head → worktree) onto the PR review diff.
///
/// The local diff's old side is the PR head, which is exactly the review diff's
/// new side — so we key everything by head line number:
/// - `deleted_heads`: head lines removed/replaced locally (drawn struck-through);
/// - `adds_after`: new local content to insert right after a given head line;
/// - `adds_top`: local content added before the first head line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalOverlay {
    pub deleted_heads: HashSet<i64>,
    pub adds_after: HashMap<i64, Vec<String>>,
    pub adds_top: Vec<String>,
}

pub fn local_overlay(lines: &[String], info: &[LineInfo]) -> LocalOverlay {
    let mut ov = LocalOverlay::default();
    let mut last_head = 0i64;
    for (i, &(old, new)) in info.iter().enumerate() {
        match (old, new) {
            (Some(h), None) => {
                // Head line removed (or the old half of a modification).
                ov.deleted_heads.insert(h);
                last_head = h;
            }
            (None, Some(_)) => {
                // New local content — anchor it after the last head line seen.
                let content =
                    strip_diff_marker(lines.get(i).map(String::as_str).unwrap_or("")).to_string();
                if last_head == 0 {
                    ov.adds_top.push(content);
                } else {
                    ov.adds_after.entry(last_head).or_default().push(content);
                }
            }
            (Some(h), Some(_)) => last_head = h, // unchanged head line
            (None, None) => {}                   // header / hunk / marker line
        }
    }
    ov
}

/// One row of a side-by-side diff, as diff-line indices: the old side on the
/// left, the new side on the right. A `wide` row (file header, `@@` header,
/// `\ No newline`) carries its index on the left and spans both columns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SbsRow {
    pub left: Option<usize>,
    pub right: Option<usize>,
    pub wide: bool,
}

impl SbsRow {
    /// The diff line the row starts on.
    pub fn line(self) -> Option<usize> {
        self.left.or(self.right)
    }
}

/// Pair each deletion of a unified diff with the addition that replaces it, so
/// one row holds both sides of the same change.
///
/// A run of `-` lines followed by a run of `+` lines pairs up index by index,
/// and the longer side keeps the extra rows to itself. A context line sits in
/// both columns. Anything else spans the two columns.
pub fn side_by_side(lines: &[String]) -> Vec<SbsRow> {
    fn flush(rows: &mut Vec<SbsRow>, dels: &mut Vec<usize>, adds: &mut Vec<usize>) {
        for k in 0..dels.len().max(adds.len()) {
            rows.push(SbsRow {
                left: dels.get(k).copied(),
                right: adds.get(k).copied(),
                wide: false,
            });
        }
        dels.clear();
        adds.clear();
    }

    let mut rows: Vec<SbsRow> = Vec::new();
    let (mut dels, mut adds): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    for (i, l) in lines.iter().enumerate() {
        if is_del(l) {
            if !adds.is_empty() {
                flush(&mut rows, &mut dels, &mut adds); // a new block starts
            }
            dels.push(i);
        } else if is_add(l) {
            adds.push(i);
        } else {
            flush(&mut rows, &mut dels, &mut adds);
            let context = l.is_empty() || l.starts_with(' ');
            rows.push(SbsRow {
                left: Some(i),
                right: context.then_some(i),
                wide: !context,
            });
        }
    }
    flush(&mut rows, &mut dels, &mut adds);
    rows
}

/// Row index of every diff line, so a scroll position keeps its place across a
/// switch between the inline and side-by-side views.
pub fn sbs_row_by_line(rows: &[SbsRow], n_lines: usize) -> Vec<usize> {
    let mut out = vec![0usize; n_lines];
    for (r, row) in rows.iter().enumerate() {
        for i in [row.left, row.right].into_iter().flatten() {
            if i < n_lines {
                out[i] = r;
            }
        }
    }
    out
}

/// Contiguous runs of changed (`+`/`-`) lines — the app's navigable "hunks".
///
/// Context lines, `@@` headers and file headers break a run, so extended
/// context around edits never merges separate changes into one giant block.
pub fn compute_hunks(diff_lines: &[String]) -> Vec<Range> {
    let mut blocks = Vec::new();
    let mut start: Option<usize> = None;
    for (i, ln) in diff_lines.iter().enumerate() {
        let changed = is_add(ln) || is_del(ln);
        if changed {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            blocks.push((s, i));
        }
    }
    if let Some(s) = start {
        blocks.push((s, diff_lines.len()));
    }
    blocks
}

/// The `@@` section (header row included, `[start, end)`) containing diff row
/// `idx`, or `None` if `idx` sits before the first hunk header.
fn section_of(lines: &[String], idx: usize) -> Option<Range> {
    let start = (0..=idx.min(lines.len().saturating_sub(1)))
        .rev()
        .find(|&i| lines[i].starts_with("@@"))?;
    let end = ((start + 1)..lines.len())
        .find(|&i| lines[i].starts_with("@@"))
        .unwrap_or(lines.len());
    Some((start, end))
}

/// Build a patch that carries *only* the change block `block` of one file's
/// diff, ready for `git apply --cached` (`reverse = false`: stage the block) or
/// `git apply --cached --reverse` (`reverse = true`: unstage it).
///
/// The other changes of the same `@@` section have to be neutralised so the
/// patch still applies to the index: whichever side of them the index already
/// holds becomes context, the other side is dropped. Staging keeps the *old*
/// side (the index is the unstaged diff's old side); unstaging keeps the *new*
/// side (the index is the staged diff's new side).
pub fn build_hunk_patch(lines: &[String], block: Range, reverse: bool) -> Option<String> {
    let (hs, he) = section_of(lines, block.0)?;
    let (old_start, new_start) = parse_hunk_header(&lines[hs])?;
    let start = if reverse { new_start } else { old_start };

    let mut body: Vec<String> = Vec::new();
    let (mut old_count, mut new_count) = (0i64, 0i64);
    let mut kept_last = false;
    for (i, l) in lines.iter().enumerate().take(he).skip(hs + 1) {
        if l.is_empty() {
            continue; // trailing artifact of the split, not a diff row
        }
        if l.starts_with('\\') {
            // "\ No newline at end of file" belongs to the row just above.
            if kept_last {
                body.push(l.clone());
            }
            continue;
        }
        let in_block = block.0 <= i && i < block.1;
        let (keep, as_context) = match l.chars().next() {
            Some('+') => (in_block || reverse, !in_block),
            Some('-') => (in_block || !reverse, !in_block),
            Some(' ') => (true, true),
            _ => return None, // binary / malformed — not stageable by hunk
        };
        kept_last = keep;
        if !keep {
            continue;
        }
        let row = if as_context {
            format!(" {}", &l[1..])
        } else {
            l.clone()
        };
        if !row.starts_with('+') {
            old_count += 1;
        }
        if !row.starts_with('-') {
            new_count += 1;
        }
        body.push(row);
    }
    if body.is_empty() {
        return None;
    }
    let os = if old_count == 0 { start } else { start.max(1) };
    let ns = if new_count == 0 { start } else { start.max(1) };

    let mut out: Vec<String> = lines[..hs].to_vec(); // diff --git / index / --- / +++
    out.push(format!("@@ -{os},{old_count} +{ns},{new_count} @@"));
    out.extend(body);
    out.push(String::new()); // trailing newline
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        [
            "diff --git a/foo.py b/foo.py",
            "index 111..222 100644",
            "--- a/foo.py",
            "+++ b/foo.py",
            "@@ -1,3 +1,4 @@",
            " ctx",
            "-old line",
            "+new line",
            "+added line",
            "@@ -10,2 +11,2 @@",
            " keep",
            "-gone",
            "+fresh",
        ]
        .join("\n")
            + "\n"
    }

    #[test]
    fn splits_files_and_maps_lines() {
        let (files, info) = parse_diff(&sample());
        assert!(files.contains_key("foo.py"));
        let fl = &files["foo.py"];
        let fi = &info["foo.py"];
        let i = fl.iter().position(|l| l == "+new line").unwrap();
        assert_eq!(fi[i], (None, Some(2)));
        let j = fl.iter().position(|l| l == "-old line").unwrap();
        assert_eq!(fi[j], (Some(2), None));
        let k = fl.iter().position(|l| l == " ctx").unwrap();
        assert_eq!(fi[k], (Some(1), Some(1)));
    }

    #[test]
    fn the_trailing_newline_is_not_a_line() {
        let (files, info) = parse_diff(&sample());
        assert_eq!(files["foo.py"].last().map(String::as_str), Some("+fresh"));
        assert_eq!(info["foo.py"].len(), files["foo.py"].len());
    }

    #[test]
    fn hunks_are_change_blocks() {
        let (files, _) = parse_diff(&sample());
        let fl = &files["foo.py"];
        let hunks = compute_hunks(fl);
        assert_eq!(hunks.len(), 2);
        for &(s, e) in &hunks {
            for ln in &fl[s..e] {
                assert!(
                    (ln.starts_with('+') || ln.starts_with('-'))
                        && !ln.starts_with("+++")
                        && !ln.starts_with("---")
                );
            }
        }
        assert_eq!(fl[hunks[0].0], "-old line");
        assert_eq!(fl[hunks[1].0], "-gone");
    }

    #[test]
    fn context_splits_adjacent_changes() {
        let raw = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,4 +1,4 @@\n\
-test\n+test2\n context\n-test3\n+test4\n";
        let (files, _) = parse_diff(raw);
        assert_eq!(compute_hunks(&files["f"]).len(), 2);
    }

    #[test]
    fn empty() {
        let (f, i) = parse_diff("");
        assert!(f.is_empty() && i.is_empty());
        assert!(compute_hunks(&[]).is_empty());
    }

    fn added_file() -> &'static str {
        "diff --git a/new.txt b/new.txt\n\
         new file mode 100644\n\
         index 0000000..e69de29\n\
         --- /dev/null\n\
         +++ b/new.txt\n\
         @@ -0,0 +1,2 @@\n\
         +hello\n\
         +world\n"
    }
    fn deleted_file() -> &'static str {
        "diff --git a/gone.txt b/gone.txt\n\
         deleted file mode 100644\n\
         index e69de29..0000000\n\
         --- a/gone.txt\n\
         +++ /dev/null\n\
         @@ -1 +0,0 @@\n\
         -bye\n"
    }
    fn modified_file() -> &'static str {
        "diff --git a/mod.txt b/mod.txt\n\
         index 1111111..2222222 100644\n\
         --- a/mod.txt\n\
         +++ b/mod.txt\n\
         @@ -1 +1 @@\n\
         -old\n\
         +new\n"
    }

    #[test]
    fn index_lines_name_the_two_blobs() {
        let of = |raw: &str| {
            let (f, _) = parse_diff(raw);
            blob_hashes(f.values().next().unwrap())
        };
        assert_eq!(
            of(modified_file()),
            Some(("1111111".to_string(), "2222222".to_string()))
        );
        // A new file has no old side, a deleted one no new side.
        assert_eq!(
            of(added_file()),
            Some((String::new(), "e69de29".to_string()))
        );
        assert_eq!(
            of(deleted_file()),
            Some(("e69de29".to_string(), String::new()))
        );
        // The mode is optional, and full hashes read the same.
        let no_mode =
            "diff --git a/f b/f\nindex abc1234..def5678\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            of(no_mode),
            Some(("abc1234".to_string(), "def5678".to_string()))
        );
        let full = format!(
            "diff --git a/f b/f\nindex {}..{} 100644\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n",
            "a".repeat(40),
            "b".repeat(40)
        );
        assert_eq!(of(&full), Some(("a".repeat(40), "b".repeat(40))));
        // A pure rename carries no index line.
        let rename = "diff --git a/old.txt b/new.txt\nsimilarity index 100%\nrename from old.txt\nrename to new.txt\n";
        assert_eq!(of(rename), None);
        // The `index` of a later file never leaks into this one.
        assert_eq!(
            blob_hashes(&[
                "diff --git a/f b/f".to_string(),
                "@@ -1 +1 @@".to_string(),
                "index 1..2".to_string()
            ]),
            None
        );
    }

    #[test]
    fn edit_kind_from_markers() {
        let (f, _) = parse_diff(added_file());
        assert_eq!(edit_kind(&f["new.txt"]), EditKind::Added);
        let (f, _) = parse_diff(deleted_file());
        assert_eq!(edit_kind(&f["gone.txt"]), EditKind::Deleted);
        let (f, _) = parse_diff(modified_file());
        assert_eq!(edit_kind(&f["mod.txt"]), EditKind::Modified);
    }

    #[test]
    fn classify_edits_lists_only_diffed_files() {
        let raw = format!("{}{}{}", added_file(), deleted_file(), modified_file());
        let edits = classify_edits(&raw);
        assert_eq!(
            edits
                .iter()
                .map(|e| (e.path.as_str(), e.kind))
                .collect::<Vec<_>>(),
            vec![
                ("gone.txt", EditKind::Deleted),
                ("mod.txt", EditKind::Modified),
                ("new.txt", EditKind::Added),
            ]
        );
    }

    #[test]
    fn classify_edits_empty_is_nothing() {
        // No diff → nothing to commit.
        assert!(classify_edits("").is_empty());
        assert!(classify_edits("\n").is_empty());
    }

    #[test]
    fn classify_edits_rename_keeps_only_new_path() {
        // A rename lists the new path (what will be committed), not the old one.
        let raw = "diff --git a/old.txt b/new.txt\n\
                   similarity index 100%\n\
                   rename from old.txt\n\
                   rename to new.txt\n";
        let edits = classify_edits(raw);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].path, "new.txt");
        assert_eq!(edits[0].kind, EditKind::Modified);
    }

    #[test]
    fn local_overlay_maps_changes() {
        // Local diff: modify head line 47, delete head line 49.
        let raw = "diff --git a/f b/f\n--- a/f\n+++ b/f\n\
                   @@ -46,5 +46,4 @@\n ctx46\n-old47\n+new47\n ctx48\n-gone49\n";
        let (files, info) = parse_diff(raw);
        let ov = local_overlay(&files["f"], &info["f"]);
        assert!(ov.deleted_heads.contains(&47) && ov.deleted_heads.contains(&49));
        assert_eq!(ov.deleted_heads.len(), 2);
        assert_eq!(ov.adds_after.get(&47), Some(&vec!["new47".to_string()]));
        assert!(ov.adds_top.is_empty());
    }

    #[test]
    fn local_overlay_top_addition() {
        // A pure addition before any head line lands in `adds_top`.
        let raw = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1,2 @@\n+first\n+second\n";
        let (files, info) = parse_diff(raw);
        let ov = local_overlay(&files["f"], &info["f"]);
        assert_eq!(ov.adds_top, vec!["first".to_string(), "second".to_string()]);
        assert!(ov.deleted_heads.is_empty() && ov.adds_after.is_empty());
    }

    #[test]
    fn classify_edits_binary_is_modified() {
        let raw = "diff --git a/img.png b/img.png\n\
                   index 1111111..2222222 100644\n\
                   Binary files a/img.png and b/img.png differ\n";
        let edits = classify_edits(raw);
        assert_eq!(
            edits
                .iter()
                .map(|e| (e.path.as_str(), e.kind))
                .collect::<Vec<_>>(),
            vec![("img.png", EditKind::Modified)]
        );
    }

    fn two_block_file() -> (Vec<String>, Vec<Range>) {
        let raw = "diff --git a/f b/f\nindex 111..222 100644\n--- a/f\n+++ b/f\n\
                   @@ -1,4 +1,4 @@\n-test\n+test2\n context\n-test3\n+test4\n";
        let (files, _) = parse_diff(raw);
        let lines = files["f"].clone();
        let hunks = compute_hunks(&lines);
        (lines, hunks)
    }

    #[test]
    fn hunk_patch_keeps_only_the_block_forward() {
        let (lines, hunks) = two_block_file();
        let patch = build_hunk_patch(&lines, hunks[1], false).unwrap();
        // The other block's `-` side stays as context (it's in the index), its
        // `+` side is dropped (it isn't).
        assert!(patch.starts_with("diff --git a/f b/f\nindex 111..222 100644\n--- a/f\n+++ b/f\n"));
        assert!(patch.ends_with("@@ -1,3 +1,3 @@\n test\n context\n-test3\n+test4\n"));
    }

    #[test]
    fn hunk_patch_keeps_only_the_block_reversed() {
        let (lines, hunks) = two_block_file();
        // Unstaging matches against the index, i.e. the diff's *new* side.
        let patch = build_hunk_patch(&lines, hunks[1], true).unwrap();
        assert!(patch.ends_with("@@ -1,3 +1,3 @@\n test2\n context\n-test3\n+test4\n"));
    }

    #[test]
    fn hunk_patch_of_a_new_file_starts_the_new_side_at_one() {
        let (files, _) = parse_diff(added_file());
        let lines = files["new.txt"].clone();
        let hunks = compute_hunks(&lines);
        let patch = build_hunk_patch(&lines, (hunks[0].0, hunks[0].0 + 1), false).unwrap();
        assert!(patch.ends_with("@@ -0,0 +1,1 @@\n+hello\n"), "{patch}");
    }

    #[test]
    fn hunk_patch_rejects_a_binary_diff() {
        let raw = "diff --git a/img.png b/img.png\nindex 1..2 100644\n\
                   Binary files a/img.png and b/img.png differ\n";
        let (files, _) = parse_diff(raw);
        assert!(build_hunk_patch(&files["img.png"], (2, 3), false).is_none());
    }

    #[test]
    fn side_by_side_pairs_a_replacement() {
        let (files, _) = parse_diff(&sample());
        let lines = &files["foo.py"];
        let rows = side_by_side(lines);
        let shown: Vec<(Option<&str>, Option<&str>, bool)> = rows
            .iter()
            .map(|r| {
                (
                    r.left.map(|i| lines[i].as_str()),
                    r.right.map(|i| lines[i].as_str()),
                    r.wide,
                )
            })
            .collect();
        assert_eq!(
            shown,
            vec![
                (Some("diff --git a/foo.py b/foo.py"), None, true),
                (Some("index 111..222 100644"), None, true),
                (Some("--- a/foo.py"), None, true),
                (Some("+++ b/foo.py"), None, true),
                (Some("@@ -1,3 +1,4 @@"), None, true),
                (Some(" ctx"), Some(" ctx"), false),
                (Some("-old line"), Some("+new line"), false),
                (None, Some("+added line"), false),
                (Some("@@ -10,2 +11,2 @@"), None, true),
                (Some(" keep"), Some(" keep"), false),
                (Some("-gone"), Some("+fresh"), false),
            ]
        );
    }

    #[test]
    fn side_by_side_splits_two_blocks_of_one_hunk() {
        // `-a +A ctx -b +B` is two separate replacements, not one four-line block.
        let raw = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n+A\n ctx\n-b\n+B\n";
        let (files, _) = parse_diff(raw);
        let lines = &files["f"];
        let rows = side_by_side(lines);
        let pairs: Vec<(Option<usize>, Option<usize>)> = rows
            .iter()
            .filter(|r| !r.wide)
            .map(|r| (r.left, r.right))
            .collect();
        let i = |s: &str| lines.iter().position(|l| l == s).unwrap();
        assert_eq!(
            pairs,
            vec![
                (Some(i("-a")), Some(i("+A"))),
                (Some(i(" ctx")), Some(i(" ctx"))),
                (Some(i("-b")), Some(i("+B"))),
            ]
        );
    }

    #[test]
    fn side_by_side_keeps_an_unpaired_side_alone() {
        let changed = |lines: &[String], rows: Vec<SbsRow>| -> Vec<SbsRow> {
            let is_change =
                |i: Option<usize>| i.map_or(false, |i| is_add(&lines[i]) || is_del(&lines[i]));
            rows.into_iter()
                .filter(|r| is_change(r.left) || is_change(r.right))
                .collect()
        };

        let (files, _) = parse_diff(added_file());
        let adds = changed(&files["new.txt"], side_by_side(&files["new.txt"]));
        assert_eq!(adds.len(), 2);
        assert!(
            adds.iter().all(|r| r.left.is_none() && r.right.is_some()),
            "{adds:?}"
        );

        let (files, _) = parse_diff(deleted_file());
        let dels = changed(&files["gone.txt"], side_by_side(&files["gone.txt"]));
        assert_eq!(dels.len(), 1);
        assert!(dels[0].left.is_some() && dels[0].right.is_none());
    }

    #[test]
    fn side_by_side_row_map_covers_every_line() {
        let (files, _) = parse_diff(&sample());
        let lines = &files["foo.py"];
        let rows = side_by_side(lines);
        let by_line = sbs_row_by_line(&rows, lines.len());
        assert_eq!(by_line.len(), lines.len());
        for (i, &r) in by_line.iter().enumerate() {
            assert!(
                rows[r].left == Some(i) || rows[r].right == Some(i),
                "line {i} maps to row {r}"
            );
        }
    }

    #[test]
    fn side_by_side_empty() {
        assert!(side_by_side(&[]).is_empty());
        assert!(sbs_row_by_line(&[], 0).is_empty());
    }

    #[test]
    fn hunk_header_parsing() {
        // both start at line 1 (new-side START, not count)
        assert_eq!(parse_hunk_header("@@ -1,3 +1,4 @@ ctx"), Some((1, 1)));
        assert_eq!(parse_hunk_header("@@ -10 +11 @@"), Some((10, 11)));
    }
}
