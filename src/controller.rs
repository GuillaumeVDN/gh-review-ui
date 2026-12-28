//! State transitions and job orchestration (glue between UI and worker).

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::api;
use crate::diff::compute_hunks;
use crate::editor;
use crate::models::{
    Category, CommitKind, ConfirmKind, FileEntry, Focus, MechanicalFilter, Overlay, PendingComment, Pr, QueuedMarks,
    StageState, State, TreeRow, SUBMIT_CHOICES,
};
use crate::navigation::{
    cur_file_path, current_hunk_range, diff_path, first_change_index,
    hunk_comment_indices, is_local_diff, line_target, stage_state, Stop,
};
use crate::textbuffer::TextArea;
use crate::tree;
use crate::worker::{job_tag, Job, Msg};

pub fn submit(st: &mut State, tx: &Sender<Job>, job: Job) {
    // These jobs read the marks GitHub holds, or make it drop some, so it needs ours first.
    if matches!(job, Job::LoadActive { .. } | Job::LoadBranchActive { .. } | Job::PushEdits { .. }) {
        flush_marks(st, tx);
    }
    st.busy.insert(job_tag(&job).to_string());
    let _ = tx.send(job);
}

fn set_diff(
    st: &mut State,
    diff: std::collections::HashMap<String, Vec<String>>,
    info: std::collections::HashMap<String, Vec<crate::models::LineInfo>>,
) {
    st.full_line_keys = diff.iter().map(|(p, l)| (p.clone(), crate::seen::line_keys(l))).collect();
    st.partial_paths = crate::seen::partial(&st.full_line_keys, &st.seen_lines);
    st.full_diff_by_file = diff;
    st.full_info_by_file = info;
    show_diff(st);
    st.diff_scroll = 0;
    st.diff_hunk_idx = 0;
    st.diff_stop_idx = 0;
    st.diff_reveal_pending = true;
    st.comment_mode = false;
    st.comment_start = None;
    st.last_comment = None; // line indices don't survive a new diff
    st.blobs.clear();
    st.highlight.reset();
}

/// Derive the diff the pane shows from the full one, through the mechanical
/// filter.
fn show_diff(st: &mut State) {
    let mut diff = st.full_diff_by_file.clone();
    let mut info = st.full_info_by_file.clone();
    st.mechanical_hidden_files.clear();
    if st.mechanical_filter.is_on() {
        for (path, lines) in diff.iter_mut() {
            let Some(verdict) = st.mechanical.get(&crate::mechanical::key(path, lines)) else { continue };
            let hide = st.mechanical_filter.hidden(verdict);
            if crate::mechanical::hides_all(&hide) {
                st.mechanical_hidden_files.insert(path.clone());
            }
            let rows = info.entry(path.clone()).or_default();
            (*lines, *rows) = crate::mechanical::filter(lines, rows, &hide);
        }
    }
    st.hunks_by_file = diff.iter().map(|(p, l)| (p.clone(), compute_hunks(l))).collect();
    st.line_keys = diff.iter().map(|(p, l)| (p.clone(), crate::seen::line_keys(l))).collect();
    st.diff_by_file = diff;
    st.info_by_file = info;
}

/// Ask Claude about the files of the review diff that have no verdict yet.
fn request_mechanical(st: &mut State, tx: &Sender<Job>) {
    if !st.mechanical_filter.is_on() {
        return;
    }
    let mut files = Vec::new();
    let mut loaded = false;
    for (path, lines) in &st.full_diff_by_file {
        if compute_hunks(lines).is_empty() {
            continue;
        }
        let key = crate::mechanical::key(path, lines);
        if st.mechanical.contains_key(&key) || st.mechanical_inflight.contains(&key) {
            continue;
        }
        match crate::mechanical::load_cached(key) {
            Some(verdict) => {
                st.mechanical.insert(key, verdict);
                loaded = true;
            }
            None => files.push(crate::mechanical::FileDiff { key, path: path.clone(), lines: lines.clone() }),
        }
    }
    if loaded {
        show_diff(st);
    }
    if files.is_empty() {
        return;
    }
    st.mechanical_inflight.extend(files.iter().map(|f| f.key));
    submit(st, tx, Job::ClassifyMechanical { files });
}

/// Run `change` on the review panes and keep the cursor on the same file. The
/// position in the diff resets when the file left the tree or its diff changed.
fn keep_file_selected(st: &mut State, change: impl FnOnce(&mut State)) {
    let file_at = |tree: &[TreeRow], idx: usize| match tree.get(idx) {
        Some(TreeRow::File { index, .. }) => Some(*index),
        _ => None,
    };
    let file = file_at(&st.tree, st.file_idx);
    let edit = file_at(&st.edit_tree, st.edit_idx);
    let path = diff_path(st);
    let shown = path.as_ref().and_then(|p| st.diff_by_file.get(p)).cloned();
    change(st);
    let row_of = |tree: &[TreeRow], target: Option<usize>| {
        tree.iter()
            .position(|row| matches!(row, TreeRow::File { index, .. } if Some(*index) == target))
    };
    let mut file_lost = false;
    match row_of(&st.tree, file) {
        Some(ti) => st.file_idx = ti,
        None => file_lost = file.is_some(),
    }
    match row_of(&st.edit_tree, edit) {
        Some(ti) => st.edit_idx = ti,
        None => file_lost |= edit.is_some(),
    }
    let changed = path.as_ref().and_then(|p| st.diff_by_file.get(p)) != shown.as_ref();
    if file_lost || changed {
        st.diff_scroll = 0;
        st.diff_hunk_idx = 0;
        st.diff_stop_idx = 0;
        st.diff_reveal_pending = true;
    }
}

/// `M` in the [3] pane: show the real changes alone, then the mechanical
/// changes alone, then everything.
pub fn cycle_mechanical_filter(st: &mut State, tx: &Sender<Job>) {
    st.mechanical_filter = st.mechanical_filter.next();
    request_mechanical(st, tx);
    keep_file_selected(st, |st| {
        show_diff(st);
        tree::rebuild(st);
    });
    st.status = match (st.mechanical_filter, st.mechanical_inflight.is_empty()) {
        (MechanicalFilter::Off, _) => "All changes shown.".into(),
        (_, false) => format!("Asking Claude about {} file(s)…", st.mechanical_inflight.len()),
        (MechanicalFilter::Hide, true) => "Real changes alone: mechanical changes hidden.".into(),
        (MechanicalFilter::Only, true) => "Mechanical changes alone: real changes hidden.".into(),
    };
}

/// Ask for the file contents the diff names, so every hunk is colored against
/// the whole file. Until they arrive each hunk is colored on its own.
fn request_blobs(st: &mut State, tx: &Sender<Job>) {
    let mut hashes: Vec<String> = st
        .diff_by_file
        .values()
        .filter_map(|lines| crate::diff::blob_hashes(lines))
        .flat_map(|(old, new)| [old, new])
        .filter(|h| !h.is_empty())
        .collect();
    hashes.sort();
    hashes.dedup();
    if hashes.is_empty() {
        return;
    }
    let wt = if st.active_worktree.is_empty() { st.repo_root.clone() } else { st.active_worktree.clone() };
    submit(st, tx, Job::LoadBlobs { wt, hashes });
}

/// Wipe the previous PR's panels so they read "Loading…", and focus Files.
fn reset_review_panels(st: &mut State) {
    st.files.clear();
    st.tree.clear();
    st.file_idx = 0;
    st.file_offset = 0;
    st.commits.clear();
    st.commit_history = false;
    st.commit_selected.clear();
    st.commit_idx = 0;
    st.commit_offset = 0;
    st.pending.clear();
    st.pending_idx = 0;
    st.pending_offset = 0;
    st.threads.clear();
    st.edit_files.clear();
    st.edit_tree.clear();
    st.edit_diff_by_file.clear();
    st.edit_info_by_file.clear();
    st.unstaged_paths.clear();
    st.staged_paths.clear();
    st.edit_idx = 0;
    st.edit_offset = 0;
    // Whose history we rewrote is a fact about the branch we are leaving: kept,
    // it would force-push the next one.
    st.amended = false;
    set_diff(st, Default::default(), Default::default());
    st.focus = Focus::Files;
}

/// Check out a PR in a worktree, focus Files, and kick off the open.
pub fn begin_open_pr(st: &mut State, tx: &Sender<Job>, pr: Pr) {
    reset_review_panels(st);
    st.local_mode = false;
    st.status = format!("Opening #{} in a worktree…", pr.number);
    let (repo_root, owner, name) = (st.repo_root.clone(), st.repo_owner.clone(), st.repo_name.clone());
    submit(st, tx, Job::OpenPr { repo_root, owner, name, number: pr.number, head: pr.head.clone() });
}

/// Open the locally checked-out PR in place (main repo, no worktree).
pub fn begin_open_local_pr(st: &mut State, tx: &Sender<Job>, pr: Pr) {
    reset_review_panels(st);
    st.local_mode = true;
    st.active_worktree = st.repo_root.clone();
    st.active_pr = Some(pr.clone());
    st.status = format!("Reviewing #{} locally…", pr.number);
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    let wt = st.active_worktree.clone();
    let ignore_ws = st.ignore_whitespace;
    submit(st, tx, Job::LoadActive { wt, owner, name, login, number: Some(pr.number), local: true, ignore_ws });
}

pub fn confirm_pr_number(st: &mut State, tx: &Sender<Job>) {
    let Overlay::PrNumber { ta } = &st.overlay else { return };
    let text = ta.text();
    let (number, job) = if let Some(number) = api::parse_pr_number(&text) {
        st.status = format!("Loading #{number}…");
        (number, Job::LoadPr(number))
    } else if let Some(branch) = api::parse_branch_name(&text) {
        st.status = format!("Fetching {branch}…");
        let (repo_root, owner, name) = (st.repo_root.clone(), st.repo_owner.clone(), st.repo_name.clone());
        (Pr::branch_number(&branch), Job::LoadBranch { repo_root, owner, name, branch })
    } else {
        st.status = "Not a PR number, PR URL or branch.".into();
        return;
    };
    st.overlay = Overlay::None;
    st.focus = Focus::Prs;
    if let Some(pr) = st.prs.iter().find(|p| p.number == number).cloned() {
        show_extra_pr(st, tx, pr);
        return;
    }
    submit(st, tx, job);
}

/// Select `pr` in the list, adding it when no search lists it, and open it.
fn show_extra_pr(st: &mut State, tx: &Sender<Job>, pr: Pr) {
    let idx = match st.prs.iter().position(|p| p.number == pr.number) {
        Some(i) => i,
        None => {
            st.extra_prs.retain(|p| p.number != pr.number);
            st.extra_prs.push(pr.clone());
            st.prs.push(pr.clone());
            branches_last(&mut st.prs);
            st.prs.iter().position(|p| p.number == pr.number).unwrap_or(0)
        }
    };
    st.pr_idx = idx;
    if st.busy.contains("worktree") || st.busy.contains("active") {
        st.status = format!("{} selected; another PR is still opening.", pr.label());
        return;
    }
    let pr = st.prs[idx].clone();
    switch_to_pr(st, tx, pr);
}

pub fn switch_to_pr(st: &mut State, tx: &Sender<Job>, pr: Pr) {
    // Switching PRs closes any worktree editor left in the group.
    close_worktree_editors(st);
    match pr.category {
        Category::CheckedOut => begin_open_local_pr(st, tx, pr),
        Category::Branch => begin_open_branch(st, tx, pr),
        _ => begin_open_pr(st, tx, pr),
    }
}

/// The extras join the list in the order they were opened, and a group shows
/// once only when its entries are next to each other.
fn branches_last(prs: &mut [Pr]) {
    prs.sort_by_key(Pr::is_branch);
}

/// Check out a branch in a worktree, focus Files, and kick off the open. The
/// branch has no PR, so its comments stay local.
fn begin_open_branch(st: &mut State, tx: &Sender<Job>, pr: Pr) {
    reset_review_panels(st);
    st.local_mode = true;
    st.status = format!("Opening {} in a worktree…", pr.head);
    submit(st, tx, open_branch_job(st, &pr));
}

fn open_branch_job(st: &State, pr: &Pr) -> Job {
    Job::OpenBranch {
        repo_root: st.repo_root.clone(),
        owner: st.repo_owner.clone(),
        name: st.repo_name.clone(),
        number: pr.number,
        branch: pr.head.clone(),
    }
}

/// The job that reads `pr` from the checkout in `st.active_worktree`.
fn load_active_job(st: &State, pr: &Pr) -> Job {
    let (wt, owner, name) = (st.active_worktree.clone(), st.repo_owner.clone(), st.repo_name.clone());
    let ignore_ws = st.ignore_whitespace;
    if pr.is_branch() {
        let repo_root = st.repo_root.clone();
        return Job::LoadBranchActive { wt, repo_root, owner, name, number: pr.number, ignore_ws };
    }
    let login = st.viewer.clone();
    Job::LoadActive { wt, owner, name, login, number: Some(pr.number), local: st.local_mode, ignore_ws }
}

/// `R` on the open PR: fetch it again, then read it.
pub fn refresh_active(st: &mut State, tx: &Sender<Job>) {
    let Some(pr) = st.active_pr.clone() else { return };
    if st.local_mode && !pr.is_branch() {
        if !st.busy.contains("active") {
            let job = load_active_job(st, &pr);
            submit(st, tx, job);
        }
    } else if !st.busy.contains("worktree") && !st.busy.contains("active") {
        let job = if pr.is_branch() {
            open_branch_job(st, &pr)
        } else {
            let (repo_root, owner, name) = (st.repo_root.clone(), st.repo_owner.clone(), st.repo_name.clone());
            Job::OpenPr { repo_root, owner, name, number: pr.number, head: pr.head.clone() }
        };
        submit(st, tx, job);
    }
}

/// Close the per-worktree Neovim windows we launched and leave the group (the
/// TUI is still focused here). Used when switching PRs so dead editors don't
/// pile up in the group.
fn close_worktree_editors(st: &mut State) {
    if st.entered_group {
        editor::ungroup_active();
        st.entered_group = false;
    }
    for sock in st.worktree_editors.keys() {
        editor::close_worktree_editor(sock);
    }
    st.worktree_editors.clear();
}

pub fn maybe_load_details(st: &mut State, tx: &Sender<Job>) {
    if st.prs.is_empty() || st.busy.contains("details") {
        return;
    }
    let pr = &st.prs[st.pr_idx.min(st.prs.len() - 1)];
    let n = pr.number;
    if !pr.is_branch() && !st.pr_details.contains_key(&n) {
        st.pr_details.insert(n, None);
        submit(st, tx, Job::LoadPrDetails(n));
    }
}

/// Recompute the diff/files for the selected commit range (contiguous).
pub fn apply_commit_selection(st: &mut State, tx: &Sender<Job>) {
    if st.active_pr.is_none() || st.commits.is_empty() {
        return;
    }
    let picked: Vec<usize> = st
        .commits
        .iter()
        .enumerate()
        .filter(|(_, c)| st.commit_selected.contains(&c.oid))
        .map(|(i, _)| i)
        .collect();
    if picked.is_empty() {
        st.status = "Select at least one commit to review.".into();
        return;
    }
    let (lo, hi) = (picked[0], picked[picked.len() - 1]);
    st.commit_selected = (lo..=hi).map(|i| st.commits[i].oid.clone()).collect();
    if st.busy.contains("commitdiff") {
        return;
    }
    let (oldest, newest) = (st.commits[hi].clone(), st.commits[lo].clone());
    let n = hi - lo + 1;
    st.status = format!(
        "Reviewing {n} commit{} ({}..{})…",
        if n == 1 { "" } else { "s" },
        oldest.short(),
        newest.short()
    );
    let wt = st.active_worktree.clone();
    let ignore_ws = st.ignore_whitespace;
    submit(st, tx, Job::LoadCommitDiff { wt, first: oldest.oid, last: newest.oid, ignore_ws, history: st.commit_history });
}

pub fn apply_msg(st: &mut State, msg: Msg, tx: &Sender<Job>) {
    match msg {
        Msg::Prs(mut prs) => {
            for extra in &st.extra_prs {
                if !prs.iter().any(|p| p.number == extra.number) {
                    prs.push(extra.clone());
                }
            }
            branches_last(&mut prs);
            st.prs = prs;
            st.busy.remove("prs");
            if st.pr_idx >= st.prs.len() {
                st.pr_idx = st.prs.len().saturating_sub(1);
            }
            // Backfill the active PR's head branch (needed to push edits) when it
            // was opened before the list — e.g. reopened from last session.
            let head = st
                .active_pr
                .as_ref()
                .filter(|a| a.head.is_empty())
                .and_then(|a| st.prs.iter().find(|p| p.number == a.number).map(|p| p.head.clone()));
            if let (Some(h), Some(a)) = (head, st.active_pr.as_mut()) {
                a.head = h;
            }
        }
        Msg::ExtraPr(pr) => {
            st.busy.remove("pr");
            show_extra_pr(st, tx, pr);
        }
        Msg::Active { number, pr_id, files, diff, info, pending, threads, commits, stale_viewed, history } => {
            let here = cur_file_path(st);
            st.busy.remove("active");
            st.pending = pending;
            st.threads = threads;
            if st.pending_idx >= st.pending.len() {
                st.pending_idx = st.pending.len().saturating_sub(1);
            }
            match number {
                None => {
                    st.active_pr = None;
                    st.active_worktree.clear();
                    st.files.clear();
                    st.pr_files.clear();
                    st.pr_paths.clear();
                    st.viewed_by_path.clear();
                    st.marked_here.clear();
                    st.seen_lines.clear();
                    st.commits.clear();
                    st.commit_history = false;
                    st.commit_selected.clear();
                    st.commit_idx = 0;
                    st.commit_offset = 0;
                    set_diff(st, Default::default(), Default::default());
                }
                Some(n) => {
                    // Opening a *different* PR expands the whole tree so every
                    // file shows — even ones already viewed/folded last session.
                    if st.active_pr.as_ref().map_or(true, |p| p.number != n) {
                        st.collapsed_dirs.clear();
                        st.viewed_by_path.clear();
                        st.marked_here.clear();
                        st.seen_lines = api::load_seen(&st.repo_owner, &st.repo_name, n);
                    }
                    let matched = st.prs.iter().find(|p| p.number == n).cloned();
                    let mut pr = matched.unwrap_or(Pr {
                        number: n,
                        title: format!("#{n}"),
                        head: String::new(),
                        author: String::new(),
                        node_id: pr_id.clone(),
                        category: Category::Review,
                        created_at: String::new(),
                        updated_at: String::new(),
                    });
                    pr.node_id = pr_id.clone();
                    st.active_pr = Some(pr);
                    // Cleared here rather than downstream, so the marks, the
                    // PR list and the pane all read the same thing.
                    // What GitHub has, which is what it accepts a mark for.
                    st.pr_paths = files.iter().map(|f| f.path.clone()).collect();
                    // The old map, so a mark on a file only the checkout has
                    // survives a refresh — GitHub cannot hold that one for us.
                    let mut files = files_the_diff_shows(files, &diff, &st.viewed_by_path);
                    // The load can start before a mark that still waits.
                    if let Some(queue) = st.viewed_queue.as_ref().filter(|q| q.pr_id == pr_id) {
                        for f in files.iter_mut() {
                            f.viewed = *queue.target_by_path.get(&f.path).unwrap_or(&f.viewed);
                        }
                    }
                    let unviewed = clear_stale_marks(&mut files, &stale_viewed, &st.marked_here, &st.viewed_by_path);
                    st.viewed_by_path = files.iter().map(|f| (f.path.clone(), f.viewed)).collect();
                    st.pr_files = files.clone();
                    st.files = files;
                    let picked = if history { &commits[..commits.len().min(1)] } else { &commits[..] };
                    st.commit_selected = picked.iter().map(|c| c.oid.clone()).collect();
                    st.commits = commits;
                    st.commit_history = history;
                    st.commit_idx = 0;
                    st.commit_offset = 0;
                    set_diff(st, diff, info);
                    request_mechanical(st, tx);
                    viewed_from_seen(st);
                    // A file marked viewed elsewhere, or before this store
                    // existed, has no lines on record yet.
                    let unrecorded: Vec<String> = st
                        .files
                        .iter()
                        .filter(|f| f.viewed && !st.seen_lines.contains_key(&f.path))
                        .map(|f| f.path.clone())
                        .collect();
                    for p in &unrecorded {
                        record_seen(st, p, true);
                    }
                    if !unrecorded.is_empty() {
                        save_seen(st);
                    }
                    request_blobs(st, tx);
                    let label = st.active_pr.as_ref().map(Pr::label).unwrap_or_default();
                    st.status = format!(
                        "{label} · {} file{} · {} commit{}{}",
                        st.files.len(),
                        if st.files.len() == 1 { "" } else { "s" },
                        st.commits.len(),
                        if st.commits.len() == 1 { "" } else { "s" },
                        match unviewed {
                            0 => String::new(),
                            n => format!(" · {n} unviewed again, not what the PR has"),
                        },
                    );
                }
            }
            st.file_offset = 0;
            tree::rebuild(st);
            // A reload runs after every commit, and the cursor stays on the
            // file being worked on rather than jumping to the top of the tree.
            st.file_idx = here.and_then(|p| file_row(st, &p)).unwrap_or(0);
            reload_edits(st, tx);
        }
        Msg::Blobs(blobs) => {
            st.busy.remove("blobs");
            st.blobs.extend(blobs);
        }
        Msg::Painted(painting) => st.highlight.absorb(painting),
        Msg::Mechanical { keys, verdicts, error } => {
            for key in &keys {
                st.mechanical_inflight.remove(key);
            }
            if st.mechanical_inflight.is_empty() {
                st.busy.remove("mechanical");
            }
            st.mechanical.extend(verdicts);
            if st.mechanical_filter.is_on() {
                keep_file_selected(st, |st| {
                    show_diff(st);
                    tree::rebuild(st);
                });
            }
            st.status = match error {
                Some(e) => format!("Mechanical changes: {e}"),
                None if st.mechanical_inflight.is_empty() => "Mechanical changes sorted.".into(),
                None => format!("Mechanical changes: {} file(s) to go…", st.mechanical_inflight.len()),
            };
        }
        Msg::CommitDiff { diff, info } => {
            let here = cur_file_path(st);
            st.busy.remove("commitdiff");
            let mut paths: Vec<String> = diff.keys().cloned().collect();
            paths.sort();
            st.files = paths
                .iter()
                .map(|p| FileEntry { path: p.clone(), viewed: *st.viewed_by_path.get(p).unwrap_or(&false) })
                .collect();
            st.pr_files = st.files.clone();
            set_diff(st, diff, info);
            request_mechanical(st, tx);
            viewed_from_seen(st);
            request_blobs(st, tx);
            st.file_offset = 0;
            tree::rebuild(st);
            st.file_idx = here.and_then(|p| file_row(st, &p)).unwrap_or(0);
            st.status = format!("Reviewing {} file{} in selected commits", st.files.len(), if st.files.len() == 1 { "" } else { "s" });
        }
        Msg::PrOpened { number, path } => {
            st.active_worktree = path;
            st.busy.remove("worktree");
            let pr = st.prs.iter().find(|p| p.number == number).cloned().unwrap_or_else(|| Pr {
                number,
                title: String::new(),
                head: String::new(),
                author: String::new(),
                node_id: String::new(),
                category: Category::Review,
                created_at: String::new(),
                updated_at: String::new(),
            });
            st.status = format!("Worktree ready for {} — loading…", pr.label());
            if !pr.is_branch() {
                api::save_last_pr(&st.repo_owner, &st.repo_name, number);
            }
            let job = load_active_job(st, &pr);
            submit(st, tx, job);
        }
        Msg::ViewedBulk { done, viewed, errs } => {
            if let Some((paths, target)) = st.viewed_inflight.pop_front() {
                let (done, failed): (Vec<String>, Vec<String>) = paths.into_iter().partition(|p| done.contains(p));
                settle_marks(st, &done, target);
                revert_viewed(st, &failed, target);
            }
            settle_viewed(st);
            st.status = format!(
                "{} {} file{} on GitHub{}",
                if viewed { "Marked" } else { "Unmarked" },
                done.len(),
                if done.len() == 1 { "" } else { "s" },
                errs.first().map(|e| format!(", {} failed: {e}", errs.len())).unwrap_or_default(),
            );
        }
        Msg::PrDetails { number, data } => {
            st.pr_details.insert(number, Some(data));
            st.busy.remove("details");
        }
        Msg::PendingList { pending, status } => {
            st.pending = pending;
            if st.pending_idx >= st.pending.len() {
                st.pending_idx = st.pending.len().saturating_sub(1);
            }
            st.busy.remove("pending");
            st.status = status;
        }
        Msg::ReviewSubmitted(event) => {
            st.pending.clear();
            st.pending_idx = 0;
            st.busy.remove("review");
            st.status = format!("Review submitted ({event})");
        }
        Msg::ReviewHeld { kept, posted, reasons, archive, submitted } => {
            st.busy.remove("review");
            st.pending = kept;
            st.pending_idx = 0;
            st.status = match submitted {
                true => format!("Review submitted — GitHub dropped {} comment(s)", reasons.len()),
                false => format!(
                    "Review NOT submitted — GitHub refused {} of {} comment(s)",
                    reasons.len(),
                    reasons.len() + posted
                ),
            };
            // A one-line status cannot carry which comment failed and why, and
            // that is what the reviewer needs to fix them.
            let mut lines = vec![
                match submitted {
                    true => format!("{posted} comment(s) went out with the review."),
                    false => format!("{posted} comment(s) are waiting in the review on GitHub."),
                },
                format!("{} comment(s) stay pending here:", reasons.len()),
                String::new(),
            ];
            lines.extend(reasons);
            lines.push(String::new());
            lines.push("Move them onto a line the PR diff holds, then submit again.".into());
            lines.push(format!("Every comment is also in {archive}"));
            st.overlay =
                Overlay::Hooks { title: st.status.clone(), lines, failed: true, scroll: 0 };
        }
        Msg::Edits(edits) => {
            st.busy.remove("edits");
            let api::Edits { files, combined, unstaged, staged, head } = edits;
            let seen = std::mem::replace(&mut st.edits_head, (st.active_worktree.clone(), head));
            if seen.0 == st.edits_head.0 && !seen.1.is_empty() && seen.1 != st.edits_head.1 {
                reload_active(st, tx);
            }
            st.edit_hunks_by_file = combined.0.iter().map(|(p, l)| (p.clone(), compute_hunks(l))).collect();
            st.edit_kind_by_path = files.iter().map(|e| (e.path.clone(), e.kind)).collect();
            st.edit_files = files;
            (st.edit_diff_by_file, st.edit_info_by_file) = combined;
            (st.unstaged_paths, st.staged_paths) = (unstaged, staged);
            tree::rebuild_edits(st);
            if st.edit_idx >= st.edit_tree.len() {
                st.edit_idx = st.edit_tree.len().saturating_sub(1);
            }
            // Merge edit-only files (new/deleted/renamed, not in the PR diff) into
            // the Files tree so [3] shows them too (item 7).
            merge_edit_files_into_tree(st);
            // The staging this reload carries came from `space` in [4], which
            // moves on like `z` once git confirms the file is staged.
            if std::mem::take(&mut st.stage_advance) {
                fold_staged(st, 1);
            }
        }
        Msg::HookLine(line) => {
            if let Overlay::Hooks { lines, .. } = &mut st.overlay {
                lines.push(line);
            }
        }
        Msg::HooksFailed { status } => {
            st.busy.remove("editcommit");
            // The window stays, in red, holding what the hooks said: closing it
            // on failure would take the explanation with it.
            if let Overlay::Hooks { failed, title, scroll, lines } = &mut st.overlay {
                *failed = true;
                *title = status.clone();
                // Land on the tail, which is where the reason usually is.
                *scroll = lines.len().saturating_sub(1);
            }
            st.status = status;
        }
        Msg::EditsCommitted { status, amended, committed } => {
            st.busy.remove("editcommit");
            // Rewriting HEAD is what makes the next push need a lease-force.
            st.amended |= amended;
            // Nothing to read in a green run.
            if matches!(st.overlay, Overlay::Hooks { .. }) {
                st.overlay = Overlay::None;
            }
            st.status = status;
            reload_edits(st, tx); // now clean
            if committed {
                // The change is in the branch now, so the commit list and the
                // range diff have to be read again to hold it.
                reload_active(st, tx);
                // A commit made here is meant for the PR, and a commit sitting
                // unpushed is one the reviewers cannot see. Plain, never
                // forced: an amend rewrote the remote's history and asks
                // before it lands.
                submit_push(st, tx, false);
            }
        }
        Msg::Done { kind, msg } => {
            st.busy.remove(&kind);
            st.status = msg;
            if kind == "editsync" {
                // A reset matches the remote, so nothing is rewritten any more.
                st.amended = false;
                reload_edits(st, tx);
                reload_active(st, tx);
            }
            if kind == "editpush" {
                // The remote now has the rewritten history.
                st.amended = false;
                reload_edits(st, tx); // committed edits are gone from the worktree
                // Every commit is pushed now, and GitHub holds the marks the
                // push re-made, so both lists are read again.
                reload_active(st, tx);
            }
        }
        Msg::Error { kind, msg } => {
            if kind != "viewed" {
                st.busy.remove(&kind);
            }
            if kind == "edits" {
                st.stage_advance = false;
            }
            // git itself failed rather than the hooks; the window still holds
            // the output, so it stays and turns red like any other refusal.
            if kind == "editcommit" {
                if let Overlay::Hooks { failed, title, .. } = &mut st.overlay {
                    *failed = true;
                    *title = msg.clone();
                }
            }
            if kind == "viewed" {
                if let Some((paths, target)) = st.viewed_inflight.pop_front() {
                    revert_viewed(st, &paths, target);
                }
                settle_viewed(st);
            }
            st.status = format!("[{kind}] {msg}");
        }
    }
}

// ---- ask Claude about a hunk ----

/// Open the "ask Claude" modal for the currently selected hunk.
pub fn begin_ask(st: &mut State) {
    if diff_path(st).is_none() {
        st.status = "No file/hunk selected.".into();
        return;
    }
    st.overlay = Overlay::Ask { ta: TextArea::new("") };
}

/// Build a prompt from the selected hunk + question and hand it to the
/// manager's chat when a card is open on this checkout, else to a Claude of our
/// Hyprland group, else to Claude in a new Ghostty window.
pub fn confirm_ask(st: &mut State) {
    let Overlay::Ask { ta } = &st.overlay else { return };
    let question = ta.text().trim().to_string();
    let path = diff_path(st);

    // A few context lines of diff around the selected change block (local diff if
    // that's what's on screen, else the PR diff).
    let mut snippet = String::new();
    if let Some(p) = &path {
        let src = if is_local_diff(st, p) { &st.edit_diff_by_file } else { &st.diff_by_file };
        if let (Some(lines), Some((s, e))) = (src.get(p), current_hunk_range(st, p)) {
            let lo = s.saturating_sub(6);
            let hi = (e + 6).min(lines.len());
            for l in &lines[lo..hi] {
                snippet.push_str(l);
                snippet.push('\n');
            }
        }
    }
    st.overlay = Overlay::None;
    if question.is_empty() {
        st.status = "Ask cancelled (empty question).".into();
        return;
    }

    let subject = review_subject(st);
    let file = path.as_deref().unwrap_or("?");
    let place = match editor::chat_outside(st) {
        Some(root) => format!("Son worktree est `{root}` : ouvre ce fichier là pour tout le contexte."),
        None => "Tu tournes dans son worktree, tu peux donc ouvrir ce fichier pour tout le contexte."
            .to_string(),
    };
    let prompt = format!(
        "Je relis {subject} et j'ai une question sur une modification.\n\n\
         Fichier : {file}\n\
         {place}\n\n\
         Le hunk de diff concerné :\n\
         ```diff\n{snippet}```\n\n\
         Ma question :\n{question}\n"
    );
    match editor::send_to_manager(st, &prompt, "ask-latest.txt") {
        Ok(true) => {
            st.status = "Sent the question to the manager's chat.".into();
            return;
        }
        Ok(false) => {}
        Err(e) => {
            st.status = format!("Failed to send to the manager: {e}");
            return;
        }
    }
    if editor::send_to_group_claude(&prompt) {
        st.status = "Pasted the question into the Claude of this window group, unsent.".into();
        return;
    }
    let cwd = if st.active_worktree.is_empty() { st.repo_root.clone() } else { st.active_worktree.clone() };
    match editor::ask_claude(st, &prompt, &cwd) {
        Ok(()) => st.status = "Launched Claude in a new terminal…".into(),
        Err(e) => st.status = format!("Failed to launch Claude: {e}"),
    }
}

const DEEP_REVIEW: &str = "\
Je relis la PR GitHub #{num} ({title}). Tu tournes dans le worktree de la PR. \
Ne modifie rien : fais seulement un rapport.

# 1. Le contexte

Lis la PR avec `gh pr view {num} --comments` : la description, la branche de base et les \
tickets liés. Fais un fetch de la base, puis lis tout le diff avec `git diff origin/<base>...HEAD`. \
Ouvre les fichiers touchés pour avoir la vue complète.

Explique quel problème la PR résout, et pourquoi. Puis explique comment la modification est \
organisée : les pièces principales, comment elles s'assemblent, et dans quel ordre lire les fichiers.

";

const DEEP_REVIEW_BRANCH: &str = "\
Je relis {count} de la branche `{branch}`, de {first} à {last}. Tu tournes dans un worktree de \
cette branche. Ne modifie rien : fais seulement un rapport.

# 1. Le contexte

Lis les messages des commits avec `git log {log_flags}{first}^..{last}`, puis tout leur diff avec \
`git diff {first}^ {last}`. Un commit de merge apporte le travail d'une autre branche : \
`git log <merge>^1..<merge>` liste ses commits. Ouvre les fichiers touchés pour avoir la vue complète.

Explique quel problème ces commits résolvent, et pourquoi. Puis explique comment la modification \
est organisée : les pièces principales, comment elles s'assemblent, et dans quel ordre lire les \
fichiers.

";

const DEEP_REVIEW_AUDIT: &str = "\
# 2. La revue approfondie

Audite la qualité d'implémentation des modifications. Signale d'abord les bugs de correction dont \
tu es sûr, avec le scénario qui échoue.

Cherche des restructurations qui gardent le comportement et simplifient fortement le code : des \
branches, helpers, modes ou couches entiers qui disparaissent. Préfère supprimer la complexité \
plutôt que la réarranger.

Sois exigeant sur les nouvelles conditions ad hoc et les cas particuliers isolés greffés sur des \
flux sans rapport : c'est un problème de conception, pas un détail. Sois exigeant sur un fichier \
qui dépasse 1k lignes sans raison solide. Sois exigeant sur l'optionalité inutile, `any`, le code \
plein de casts, et les fallbacks silencieux qui masquent des invariants flous. Sois exigeant sur la \
logique métier qui fuit dans des chemins partagés, et sur du code sur mesure qui duplique un helper \
existant.

Classe les constats par gravité : bugs, puis régressions structurelles, puis simplifications \
manquées, puis code spaghetti, puis frontières et types, puis taille des fichiers, puis lisibilité. \
Quelques constats très sûrs valent mieux qu'une longue liste de détails. Donne pour chacun un \
fichier et une ligne, et un remède concret.
";

/// The context part of a deep review of a branch: the commits the Commits
/// pane has selected, since a branch has no PR to describe the change.
fn branch_review_context(st: &State, branch: &str) -> Option<String> {
    let picked: Vec<&crate::models::Commit> =
        st.commits.iter().filter(|c| st.commit_selected.contains(&c.oid)).collect();
    let (newest, oldest) = (picked.first()?, picked.last()?);
    let count = match picked.len() {
        1 => "1 commit".to_string(),
        n => format!("{n} commits"),
    };
    Some(
        DEEP_REVIEW_BRANCH
            .replace("{count}", &count)
            .replace("{branch}", branch)
            .replace("{first}", oldest.short())
            .replace("{last}", newest.short())
            .replace("{log_flags}", if st.commit_history { "--first-parent " } else { "" }),
    )
}

/// Launch Claude on the open PR: explain its context, then review it. On a
/// branch, the review covers the selected commits.
pub fn deep_review(st: &mut State) {
    let Some(pr) = st.active_pr.as_ref() else {
        st.status = "No PR open.".into();
        return;
    };
    let context = if pr.is_branch() {
        let Some(context) = branch_review_context(st, &pr.head) else {
            st.status = "Select at least one commit to review.".into();
            return;
        };
        context
    } else {
        DEEP_REVIEW.replace("{num}", &pr.number.to_string()).replace("{title}", &pr.title)
    };
    let prompt = context + DEEP_REVIEW_AUDIT;
    let cwd = if st.active_worktree.is_empty() { st.repo_root.clone() } else { st.active_worktree.clone() };
    match editor::ask_claude(st, &prompt, &cwd) {
        Ok(()) => st.status = "Launched a deep review in a new terminal…".into(),
        Err(e) => st.status = format!("Failed to launch Claude: {e}"),
    }
}

const TEST_LOCALLY: &str = "\
Je veux tester la PR GitHub #{num} ({title}) à la main, en local. Travaille depuis son worktree \
`{cwd}`. Fais toutes les étapes sans t'arrêter à mi-chemin.
1. Lis la PR avec `gh pr view {num}` et son diff avec `gh pr diff {num}`. Déduis-en le cas \
d'usage à tester : ce qui change pour l'utilisateur, et sur quelle page.
2. Lance la stack du worktree avec `./dd.py up --stack <stack>`, en arrière-plan, si elle ne tourne \
pas déjà. Choisis la plus petite stack qui sert le cas d'usage : `ui` pour une page, `ui-pdf` pour \
un PDF, `full` quand il faut les workers Celery. Le skill `local-development` décrit l'outillage. \
Attends que le backend et le frontend répondent.
3. Nettoie la base de ce worktree : supprime les données qu'un test précédent de ce cas d'usage a \
laissées. Ne touche à aucune autre base, et jamais à staging ou à la prod.
4. Crée dans cette base des données de test pertinentes pour le cas d'usage : le cas nominal, puis \
les cas limites que le diff traite. Rattache-les à une entreprise où un manager non staff peut se \
connecter.
5. Lis le port du gateway, `DD_GATEWAY_PORT`, dans `.dd/instances/<nom>/instance.env`. Ouvre la \
page du cas d'usage dans mon navigateur avec `xdg-open http://localhost:<port>/app/<chemin>`.
Termine avec l'URL, le compte avec lequel me connecter, les données créées, et les étapes à suivre \
pour tester.
";

/// Hand Claude the open PR to serve locally, seeded for its use case, and
/// opened on its page: in the manager's chat when a card is open on this
/// checkout, else in a new terminal.
pub fn test_locally(st: &mut State) {
    let Some(pr) = st.active_pr.as_ref().filter(|p| !p.is_branch()) else {
        st.status = "No PR open.".into();
        return;
    };
    let cwd = if st.active_worktree.is_empty() { st.repo_root.clone() } else { st.active_worktree.clone() };
    let prompt = TEST_LOCALLY
        .replace("{num}", &pr.number.to_string())
        .replace("{title}", &pr.title)
        .replace("{cwd}", &cwd);
    match editor::send_to_manager(st, &prompt, "test-locally-latest.txt") {
        Ok(true) => {
            st.status = "Sent the local test to the manager's chat.".into();
            return;
        }
        Ok(false) => {}
        Err(e) => {
            st.status = format!("Failed to send to the manager: {e}");
            return;
        }
    }
    match editor::ask_claude(st, &prompt, &cwd) {
        Ok(()) => st.status = "Launched a local test in a new terminal…".into(),
        Err(e) => st.status = format!("Failed to launch Claude: {e}"),
    }
}

pub fn open_terminal(st: &mut State) {
    if st.active_pr.is_none() {
        st.status = "No PR open.".into();
        return;
    }
    let cwd = if st.active_worktree.is_empty() { st.repo_root.clone() } else { st.active_worktree.clone() };
    match editor::open_terminal(st, &cwd) {
        Ok(()) => st.status = format!("Opened a terminal in {cwd}"),
        Err(e) => st.status = format!("Failed to open a terminal: {e}"),
    }
}

// ---- comment line picker ----

/// From the picker, confirm on the current line: edit the comment anchored on
/// that exact line if there is one, otherwise start a new comment.
pub fn begin_comment_or_edit(st: &mut State) {
    if let Some(path) = cur_file_path(st) {
        if let Some(idx) = comment_at_diff_index(st, &path, st.comment_line) {
            st.comment_mode = false;
            st.pending_idx = idx;
            begin_edit_pending(st);
            return;
        }
    }
    begin_comment(st);
}

/// Index into `st.pending` of a comment anchored exactly on diff-line `idx`.
fn comment_at_diff_index(st: &State, path: &str, idx: usize) -> Option<usize> {
    let (old, new) = crate::navigation::info_lines(st, path)?.get(idx).copied()?;
    st.pending.iter().position(|c| {
        c.path == path && if c.side == "LEFT" { old == Some(c.line) } else { new == Some(c.line) }
    })
}

pub fn enter_comment_mode(st: &mut State) {
    if st.active_pr.is_none() {
        st.status = "No active PR.".into();
        return;
    }
    let Some(path) = diff_path(st) else { return };
    let idxs = hunk_comment_indices(st, &path);
    if idxs.is_empty() {
        st.status = "No commentable line in the current hunk.".into();
        return;
    }
    st.comment_mode = true;
    st.comment_start = None;
    // Keep any saved draft for this file — commenting it again restores it.
    st.diff_reveal_pending = true;
    // If the last comment was in the *currently selected* hunk, continue on the
    // next commentable line of that hunk; otherwise start at the hunk's first line.
    let same_hunk_next = match (&st.last_comment, current_hunk_range(st, &path)) {
        (Some((p, idx)), Some((s, e))) if *p == path && s <= *idx && *idx < e => {
            idxs.iter().copied().find(|&i| i > *idx)
        }
        _ => None,
    };
    st.comment_line = same_hunk_next
        .or_else(|| first_change_index(st, &path))
        .unwrap_or(idxs[0]);
    st.status = "Comment: j/k line · Shift+J/K range · Enter: comment/edit · Esc cancel".into();
}

pub fn move_comment(st: &mut State, direction: i64, extend: bool) {
    let Some(path) = diff_path(st) else { return };
    let idxs = hunk_comment_indices(st, &path);
    if idxs.is_empty() {
        return;
    }
    let mut pos = idxs.iter().position(|&i| i == st.comment_line).unwrap_or(0);
    pos = ((pos as i64 + direction).clamp(0, idxs.len() as i64 - 1)) as usize;
    if extend {
        if st.comment_start.is_none() {
            st.comment_start = Some(st.comment_line);
        }
    } else {
        st.comment_start = None;
    }
    st.comment_line = idxs[pos];
    st.diff_reveal_pending = true;
}

/// From the picker, open the comment editor overlay on the selected line/range.
pub fn begin_comment(st: &mut State) {
    st.comment_mode = false;
    let Some(path) = diff_path(st) else { return };
    let Some((mut line, mut side)) = line_target(st, &path, st.comment_line) else {
        st.status = "No commentable line selected.".into();
        return;
    };
    let (mut start_line, mut start_side) = (None, String::new());
    if let Some(anchor) = st.comment_start {
        if anchor != st.comment_line {
            let (lo, hi) = (anchor.min(st.comment_line), anchor.max(st.comment_line));
            if let (Some(lt), Some(ht)) = (line_target(st, &path, lo), line_target(st, &path, hi)) {
                start_line = Some(lt.0);
                start_side = lt.1;
                line = ht.0;
                side = ht.1;
            }
        }
    }
    // Restore this file's saved draft so re-opening keeps what was written.
    let draft = st.comment_drafts.get(&path).cloned().unwrap_or_default();
    let ta = TextArea::new(&draft);
    st.overlay = Overlay::Comment { ta, path, line, side, start_line, start_side };
}

fn stash_draft(st: &mut State, path: &str, text: String) {
    if text.trim().is_empty() {
        st.comment_drafts.remove(path);
    } else {
        st.comment_drafts.insert(path.to_string(), text);
    }
}

fn strip_diff_prefix(l: &str) -> &str {
    if l.starts_with(['+', '-', ' ']) {
        &l[1..]
    } else {
        l
    }
}

/// New-side (added/context) code for the diff-line index range `lo..=hi`.
/// Only lines present on the new side are kept — that's what a suggestion replaces.
fn code_by_diff_idx(st: &State, path: &str, lo: usize, hi: usize) -> Vec<String> {
    let (Some(lines), Some(info)) = (st.diff_by_file.get(path), st.info_by_file.get(path)) else {
        return Vec::new();
    };
    (lo..=hi)
        .filter_map(|i| match (lines.get(i), info.get(i)) {
            (Some(l), Some(&(_, Some(_)))) => Some(strip_diff_prefix(l).to_string()),
            _ => None,
        })
        .collect()
}

/// New-side code whose new-side line number falls in `[lo_line, hi_line]`.
fn code_by_new_line(st: &State, path: &str, lo_line: i64, hi_line: i64) -> Vec<String> {
    let (Some(lines), Some(info)) = (st.diff_by_file.get(path), st.info_by_file.get(path)) else {
        return Vec::new();
    };
    info.iter()
        .enumerate()
        .filter_map(|(i, &(_, new))| {
            let n = new?;
            (n >= lo_line && n <= hi_line)
                .then(|| lines.get(i).map(|l| strip_diff_prefix(l).to_string()))
                .flatten()
        })
        .collect()
}

/// Insert a GitHub ```suggestion block prefilled with the commented code (the
/// new-side content of the target line/range) into the open editor. Works both
/// for a new comment (`Overlay::Comment`) and an edited one (`Overlay::Edit`).
pub fn insert_suggestion(st: &mut State) {
    let code = match &st.overlay {
        Overlay::Comment { path, .. } => {
            let path = path.clone();
            let anchor = st.comment_start.unwrap_or(st.comment_line);
            let (lo, hi) = (anchor.min(st.comment_line), anchor.max(st.comment_line));
            code_by_diff_idx(st, &path, lo, hi)
        }
        Overlay::Edit { path, line, comment_id, .. } => {
            let path = path.clone();
            let hi_line = *line;
            // Recover the range's start line from the matching pending comment.
            let lo_line = st
                .pending
                .iter()
                .find(|c| &c.comment_id == comment_id)
                .and_then(|c| c.start_line)
                .unwrap_or(hi_line);
            code_by_new_line(st, &path, lo_line.min(hi_line), lo_line.max(hi_line))
        }
        _ => return,
    };
    let block = format!("```suggestion\n{}\n```", code.join("\n"));
    if let Overlay::Comment { ta, .. } | Overlay::Edit { ta, .. } = &mut st.overlay {
        ta.insert_str(&block);
    }
}

/// Close the comment editor back to the line picker, saving the draft (per file)
/// and keeping the current selection.
pub fn comment_to_picker(st: &mut State) {
    let overlay = std::mem::replace(&mut st.overlay, Overlay::None);
    if let Overlay::Comment { ta, path, .. } = overlay {
        stash_draft(st, &path, ta.text());
        st.comment_mode = true; // resume selection with the same line/range
        st.diff_reveal_pending = true;
        st.status = "Line selection — Enter: resume editing · j/k/Shift+J/K: adjust · Esc: cancel".into();
    }
}

pub fn confirm_comment(st: &mut State, tx: &Sender<Job>) {
    let overlay = std::mem::replace(&mut st.overlay, Overlay::None);
    let Overlay::Comment { ta, path, line, side, start_line, start_side } = overlay else {
        return;
    };
    let body = ta.text().trim().to_string();
    if body.is_empty() {
        return;
    }
    st.comment_drafts.remove(&path); // submitted — drop this file's draft
    // Remember the end line so the next `c` on this file continues below it.
    let end_idx = st.comment_start.map_or(st.comment_line, |s| s.max(st.comment_line));
    st.last_comment = Some((path.clone(), end_idx));
    let Some(pr) = st.active_pr.clone() else { return };
    if st.local_mode {
        // Store locally, never touch the PR.
        let comment = PendingComment {
            path: path.clone(),
            body,
            line,
            side,
            comment_id: local_comment_id(),
            start_line,
            start_side,
        };
        st.pending.push(comment);
        save_local(st);
        st.status = format!("Saved comment on {path}:{line} locally");
        return;
    }
    let comment = PendingComment {
        path: path.clone(),
        body,
        line,
        side,
        comment_id: String::new(),
        start_line,
        start_side,
    };
    st.pending.push(comment.clone()); // optimistic; the reload replaces it
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    submit(st, tx, Job::AddPending { owner, name, number: pr.number, login, pr_id: pr.node_id, comment });
    st.status = format!("Adding comment on {path}:{line} to pending review…");
}

/// A unique id for a locally-stored comment.
fn local_comment_id() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("local-{n}")
}

/// Persist the current pending comments to the local store (local PR mode).
fn save_local(st: &State) {
    if let Some(pr) = &st.active_pr {
        api::save_local_comments(&st.repo_owner, &st.repo_name, pr.number, &st.pending);
    }
}

// ---- edit pending ----

pub fn begin_edit_pending(st: &mut State) {
    if st.pending_idx >= st.pending.len() {
        return;
    }
    let c = st.pending[st.pending_idx].clone();
    if c.comment_id.is_empty() {
        st.status = "Comment not saved on GitHub yet — try again in a moment.".into();
        return;
    }
    st.overlay = Overlay::Edit {
        ta: TextArea::new(&c.body),
        comment_id: c.comment_id,
        path: c.path,
        line: c.line,
    };
}

pub fn confirm_edit(st: &mut State, tx: &Sender<Job>) {
    let overlay = std::mem::replace(&mut st.overlay, Overlay::None);
    let Overlay::Edit { ta, comment_id, path, line } = overlay else { return };
    let body = ta.text().trim().to_string();
    if body.is_empty() {
        return;
    }
    let Some(pr) = st.active_pr.clone() else { return };
    for c in st.pending.iter_mut() {
        if c.comment_id == comment_id {
            c.body = body.clone();
        }
    }
    if st.local_mode {
        save_local(st);
        st.status = format!("Updated comment on {path}:{line} locally");
        return;
    }
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    submit(st, tx, Job::EditPending { owner, name, number: pr.number, login, comment_id, body });
    st.status = format!("Updating comment on {path}:{line}…");
}

// ---- the stop the diff pane sits on ----

/// The pending comment the diff pane's cursor sits on.
fn focused_pending(st: &State) -> Option<usize> {
    match crate::navigation::focused_stop(st) {
        Some(Stop::Pending(i)) => Some(i),
        _ => None,
    }
}

/// The review thread the diff pane's cursor sits on.
fn focused_thread(st: &State) -> Option<usize> {
    match crate::navigation::focused_stop(st) {
        Some(Stop::Thread(i)) => Some(i),
        _ => None,
    }
}

/// `e` in [0]: edit the pending comment under the cursor. Says whether it did,
/// so the key falls through to the editor on a change block.
pub fn edit_focused_comment(st: &mut State) -> bool {
    let Some(i) = focused_pending(st) else { return false };
    st.pending_idx = i;
    begin_edit_pending(st);
    true
}

/// `d` in [0]: discard the pending comment under the cursor.
pub fn discard_focused_comment(st: &mut State, tx: &Sender<Job>) -> bool {
    let Some(i) = focused_pending(st) else { return false };
    st.pending_idx = i;
    discard_selected_comment(st, tx);
    true
}

/// `Enter` in [0]: edit our own comment, or answer a thread.
pub fn enter_focused_stop(st: &mut State) {
    if edit_focused_comment(st) {
        return;
    }
    answer_focused_thread(st);
}

/// `o` in [0]: read the focused thread on github.com.
pub fn open_focused_thread(st: &mut State) {
    let Some(i) = focused_thread(st) else { return };
    let url = st.threads[i].url().to_string();
    if url.is_empty() {
        st.status = "That thread has no page to open.".into();
        return;
    }
    editor::open_url(&url);
    st.status = "Opening the thread in the browser…".into();
}

/// Answer the focused thread with a comment of our own on the same line.
///
/// The tool never posts to a thread: an answer is one more comment of the
/// pending review, which stays private until the review is submitted.
fn answer_focused_thread(st: &mut State) {
    let Some(i) = focused_thread(st) else { return };
    let t = st.threads[i].clone();
    let Some(line) = t.line else {
        st.status = "That thread has no line on this diff to answer on.".into();
        return;
    };
    let draft = st.comment_drafts.get(&t.path).cloned().unwrap_or_default();
    st.overlay = Overlay::Comment {
        ta: TextArea::new(&draft),
        path: t.path,
        line,
        side: t.side,
        start_line: None,
        start_side: String::new(),
    };
}

/// Discard the selected pending comment (the `d` key in [5]).
pub fn discard_selected_comment(st: &mut State, tx: &Sender<Job>) {
    if st.pending_idx >= st.pending.len() || st.busy.contains("pending") || st.active_pr.is_none() {
        return;
    }
    let removed = st.pending.remove(st.pending_idx);
    st.pending_idx = st.pending_idx.min(st.pending.len().saturating_sub(1));
    if st.local_mode {
        save_local(st);
        st.status = format!("Deleted comment on {}:{} locally", removed.path, removed.line);
        return;
    }
    let pr = st.active_pr.clone().unwrap();
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    submit(
        st,
        tx,
        Job::DiscardPending { owner, name, number: pr.number, login, comment_id: removed.comment_id },
    );
    st.status = format!("Discarding comment on {}:{}…", removed.path, removed.line);
}

/// Drop every pending comment, once they have been handed somewhere else.
///
/// Local ones are a file we own, so emptying it is the whole job. GitHub-side
/// drafts are not: clearing only the list here would bring all of them back on
/// the next load, so each is discarded through the same call `d` uses.
fn clear_pending_comments(st: &mut State, tx: &Sender<Job>) {
    let comments = std::mem::take(&mut st.pending);
    st.pending_idx = 0;
    if st.local_mode {
        save_local(st);
        return;
    }
    let Some(pr) = st.active_pr.clone() else { return };
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    submit(st, tx, Job::DiscardSent { owner, name, number: pr.number, login, comments });
}

/// Delete the comment currently open in the Edit modal (Ctrl+D).
pub fn delete_editing_comment(st: &mut State, tx: &Sender<Job>) {
    let Overlay::Edit { comment_id, path, line, .. } = &st.overlay else { return };
    let (comment_id, path, line) = (comment_id.clone(), path.clone(), *line);
    st.overlay = Overlay::None;
    if let Some(pos) = st.pending.iter().position(|c| c.comment_id == comment_id) {
        st.pending.remove(pos);
        if st.pending_idx >= st.pending.len() {
            st.pending_idx = st.pending.len().saturating_sub(1);
        }
    }
    if st.local_mode {
        save_local(st);
        st.status = format!("Deleted comment on {path}:{line} locally");
        return;
    }
    if comment_id.is_empty() {
        return;
    }
    let Some(pr) = st.active_pr.clone() else { return };
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    submit(st, tx, Job::DiscardPending { owner, name, number: pr.number, login, comment_id });
    st.status = format!("Deleting comment on {path}:{line}…");
}

// ---- archive ----

/// Open the PR's archive: every comment a submit, a refusal, or a hand-off to
/// Claude wrote to disk.
pub fn open_archive(st: &mut State) {
    let Some(pr) = st.active_pr.as_ref() else {
        st.status = "No active PR.".into();
        return;
    };
    let batches = api::load_archive(&st.repo_owner, &st.repo_name, pr.number);
    if batches.is_empty() {
        st.status = "No archived comments for this PR.".into();
        return;
    }
    st.overlay = Overlay::Archive { batches, idx: 0, scroll: 0 };
}

pub fn archive_move(st: &mut State, delta: i64) {
    if let Overlay::Archive { batches, idx, scroll } = &mut st.overlay {
        let last = batches.len().saturating_sub(1) as i64;
        *idx = (*idx as i64 + delta).clamp(0, last) as usize;
        *scroll = 0;
    }
}

pub fn archive_scroll(st: &mut State, delta: i64) {
    if let Overlay::Archive { scroll, .. } = &mut st.overlay {
        *scroll = (*scroll as i64 + delta).max(0) as usize;
    }
}

/// Put the selected batch back in the pending review, so a submit that went
/// wrong can go out again.
pub fn restore_archive_batch(st: &mut State, tx: &Sender<Job>) {
    let overlay = std::mem::replace(&mut st.overlay, Overlay::None);
    let Overlay::Archive { batches, idx, .. } = overlay else { return };
    let Some(batch) = batches.into_iter().nth(idx) else { return };
    let Some(pr) = st.active_pr.clone() else { return };
    let n = batch.comments.len();
    if st.local_mode {
        for mut c in batch.comments {
            c.comment_id = local_comment_id();
            st.pending.push(c);
        }
        save_local(st);
        st.status = format!("Restored {n} archived comment(s)");
        return;
    }
    let comments: Vec<PendingComment> = batch
        .comments
        .into_iter()
        .map(|mut c| {
            c.comment_id = String::new();
            c
        })
        .collect();
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    st.status = format!("Restoring {n} archived comment(s) to the pending review…");
    submit(st, tx, Job::RestorePending { owner, name, number: pr.number, login, pr_id: pr.node_id, comments });
}

// ---- finish review ----

pub fn begin_review(st: &mut State) {
    if st.active_pr.is_none() {
        st.status = "No active PR.".into();
        return;
    }
    st.overlay = Overlay::Review { ta: TextArea::new(""), editing: true, choice: 0 };
}

pub fn confirm_review(st: &mut State, tx: &Sender<Job>) {
    let overlay = std::mem::replace(&mut st.overlay, Overlay::None);
    let Overlay::Review { ta, choice, .. } = overlay else { return };
    let Some(pr) = st.active_pr.clone() else { return };
    let event = SUBMIT_CHOICES[choice.min(SUBMIT_CHOICES.len() - 1)].0.to_string();
    let body = ta.text();

    if event == "CLAUDE" {
        if st.pending.is_empty() && body.trim().is_empty() {
            st.status = "No comments to send.".into();
            return;
        }
        let prompt = build_review_prompt(st, &body);
        match editor::send_review_to_claude(st, &prompt) {
            Ok(where_) => {
                let n = st.pending.len();
                // Claude can lose the prompt, and the clear below is final, so
                // the archive keeps a copy of what the reviewer wrote.
                let archive =
                    api::archive_comments(&st.repo_owner, &st.repo_name, pr.number, "claude", &st.pending);
                // They are Claude's job now. Left pending they come back on
                // every reload, and — worse — ride along on the next review
                // that is actually submitted.
                clear_pending_comments(st, tx);
                st.status =
                    format!("Sent {n} comment(s) to {where_} · copy in {}", archive.display());
            }
            Err(e) => st.status = format!("Failed to launch Claude: {e}"),
        }
        return;
    }

    if pr.is_branch() {
        st.status = "A branch has no PR to review: only Send to Claude applies.".into();
        return;
    }
    let (owner, name, login) = (st.repo_owner.clone(), st.repo_name.clone(), st.viewer.clone());
    if st.local_mode {
        // Comments live locally — post them all to the PR, then submit the review.
        let comments = st.pending.clone();
        st.status = format!("Posting {} comment(s) and submitting review ({event})…", comments.len());
        submit(st, tx, Job::PostLocalReview {
            owner, name, number: pr.number, login, pr_id: pr.node_id, comments, event, body,
        });
        return;
    }
    st.status = format!("Submitting review ({event})…");
    submit(st, tx, Job::SubmitReview { owner, name, number: pr.number, login, pr_id: pr.node_id, event, body });
}

/// What the Claude prompts say is under review.
fn review_subject(st: &State) -> String {
    match &st.active_pr {
        Some(p) if p.is_branch() => format!("la branche `{}`", p.head),
        Some(p) => format!("la PR GitHub #{} ({})", p.number, p.title),
        None => "une PR GitHub".to_string(),
    }
}

/// Assemble a prompt handing all pending review comments (with diff context) to
/// Claude to address in the checkout.
fn build_review_prompt(st: &State, body: &str) -> String {
    let subject = review_subject(st);
    let place = match editor::chat_outside(st) {
        Some(root) => format!("Tu tournes hors de son checkout : travaille dans son worktree `{root}`."),
        None => "Tu es dans son checkout.".to_string(),
    };
    let mut s = format!(
        "Je relis {subject}. {place} \
         Traite ces commentaires de revue en modifiant le code, ou réponds à un commentaire quand \
         c'est une question plutôt qu'une demande claire de modification :\n\n"
    );
    if !body.trim().is_empty() {
        s.push_str(&format!("Note générale : {}\n\n", body.trim()));
    }
    for c in &st.pending {
        let loc = match c.start_line {
            Some(sl) => format!("{}-{}", sl.min(c.line), sl.max(c.line)),
            None => c.line.to_string(),
        };
        s.push_str(&format!("### {}:{loc}\n", c.path));
        let excerpt = diff_excerpt(st, c);
        if !excerpt.is_empty() {
            s.push_str("```diff\n");
            for l in &excerpt {
                s.push_str(l);
                s.push('\n');
            }
            s.push_str("```\n");
        }
        s.push_str(&format!("Commentaire : {}\n\n", c.body));
    }
    s
}

/// Lines of diff kept on each side of a comment in the prompt.
const PROMPT_CONTEXT: usize = 3;

/// The commented lines with a few lines of diff around them. A whole hunk is
/// mostly noise to Claude, and a long one buries the comment.
fn diff_excerpt(st: &State, c: &PendingComment) -> Vec<String> {
    let (hunk, Some(end)) = crate::navigation::hunk_for_comment(st, c) else { return Vec::new() };
    let start = match c.start_line {
        Some(sl) => {
            let first = PendingComment { line: sl, side: c.start_side.clone(), ..c.clone() };
            match crate::navigation::hunk_for_comment(st, &first) {
                (h, Some(i)) if h.len() == hunk.len() && h[0] == hunk[0] => i.min(end),
                _ => end,
            }
        }
        None => end,
    };
    let lo = start.saturating_sub(PROMPT_CONTEXT);
    let hi = (end + PROMPT_CONTEXT + 1).min(hunk.len());
    hunk[lo..hi].to_vec()
}

// ---- files pane helpers ----

pub fn toggle_collapse(st: &mut State, path: &str) {
    if st.collapsed_dirs.contains(path) {
        st.collapsed_dirs.remove(path);
    } else {
        st.collapsed_dirs.insert(path.to_string());
    }
    tree::rebuild(st);
}

/// `T` in the [3] and [4] panes: one switch hides the test files from both trees.
pub fn toggle_hide_tests(st: &mut State) {
    keep_file_selected(st, |st| {
        st.hide_tests = !st.hide_tests;
        tree::rebuild(st);
        tree::rebuild_edits(st);
    });
    st.status = if st.hide_tests { "Test files hidden." } else { "Test files shown." }.into();
}

/// The same, on the Pending-edits tree, which keeps its own folded set.
pub fn toggle_collapse_edit(st: &mut State, path: &str) {
    if st.edit_collapsed.contains(path) {
        st.edit_collapsed.remove(path);
    } else {
        st.edit_collapsed.insert(path.to_string());
    }
    tree::rebuild_edits(st);
}

/// Whether the PR on GitHub has this path.
///
/// It rejects a mark on one it does not — `Filepath must be part of pull
/// request` — and the pane lists plenty of those: a file an unpushed commit
/// touches, or one that exists only as a pending edit.
fn pr_has_path(st: &State, path: &str) -> bool {
    st.pr_paths.contains(path)
}

/// What to say about marks GitHub was not told about.
///
/// They are not lost: the mark is how you keep your place in a review, so it
/// stands for the session, and pushing re-marks the pushed files for real.
fn local_mark_note(local_only: usize) -> String {
    match local_only {
        0 => String::new(),
        n => format!(" · {n} not on the PR yet, marked here only"),
    }
}

pub fn mark_viewed(st: &mut State, tx: &Sender<Job>) {
    if apply_mark(st, tx) == Some(true) {
        fold_viewed(st, 1);
    }
}

/// The mark itself. `Some(true)` when it turned the target viewed, which is
/// what makes the cursor move on.
fn apply_mark(st: &mut State, tx: &Sender<Job>) -> Option<bool> {
    if st.file_idx >= st.tree.len() || st.active_pr.is_none() {
        return None;
    }
    let pr_id = st.active_pr.as_ref().unwrap().node_id.clone();
    match st.tree[st.file_idx].clone() {
        crate::models::TreeRow::File { index, .. } => {
            let path = st.files[index].path.clone();
            let new_v = !tree::is_done(st, index);
            let github_v = mark_lines(st, &path, new_v);
            save_seen(st);
            if github_v == st.files[index].viewed {
                st.status = format!(
                    "{} the shown changes of {path} · the mechanical ones are left",
                    if new_v { "Marked" } else { "Unmarked" }
                );
                return Some(new_v);
            }
            let new_v = github_v;
            // Optimistic: reflect it now so a following `z`/navigation sees it.
            st.files[index].viewed = new_v;
            st.viewed_by_path.insert(path.clone(), new_v);
            remember_mark(st, &path, new_v);
            if !pr_has_path(st, &path) {
                st.status = format!(
                    "{} {path}{}",
                    if new_v { "Marked" } else { "Unmarked" },
                    local_mark_note(1)
                );
                return Some(new_v);
            }
            st.status = format!("{} {path}", if new_v { "Marked" } else { "Unmarked" });
            queue_marks(st, tx, pr_id, vec![path], new_v);
            Some(new_v)
        }
        crate::models::TreeRow::Dir { path, .. } => {
            let idxs = tree::files_under_dir(st, &path);
            if idxs.is_empty() {
                return None;
            }
            let all_done = idxs.iter().all(|&i| tree::is_done(st, i));
            let target = !all_done;
            let flips: Vec<usize> = idxs.into_iter().filter(|&i| tree::is_done(st, i) != target).collect();
            if flips.is_empty() {
                return None;
            }
            let mut paths: Vec<String> = Vec::new();
            for i in flips {
                let path = st.files[i].path.clone();
                if mark_lines(st, &path, target) != st.files[i].viewed {
                    paths.push(path);
                }
            }
            save_seen(st);
            if paths.is_empty() {
                let verb = if target { "Marked" } else { "Unmarked" };
                st.status = format!("{verb} the shown changes in {path}/ · the mechanical ones are left");
                return Some(target);
            }
            // Every file left in `paths` turns to the same state: a full mark
            // when the target is viewed, an unmark otherwise.
            let new_v = target;
            for f in st.files.iter_mut() {
                if paths.contains(&f.path) {
                    f.viewed = new_v;
                }
            }
            for p in &paths {
                st.viewed_by_path.insert(p.clone(), new_v);
                remember_mark(st, p, new_v);
            }
            // One rejected path fails the batch it is in, so the folder's local
            // files never reach GitHub at all.
            let (on_pr, local_only): (Vec<String>, Vec<String>) =
                paths.into_iter().partition(|p| pr_has_path(st, p));
            let note = local_mark_note(local_only.len());
            let verb = if new_v { "Marked" } else { "Unmarked" };
            if on_pr.is_empty() {
                st.status = format!("{verb} {} files in {path}/{note}", local_only.len());
                return Some(new_v);
            }
            st.status = format!("{verb} {} files in {path}/{note}", on_pr.len());
            queue_marks(st, tx, pr_id, on_pr, new_v);
            Some(new_v)
        }
    }
}

const MARKS_DEBOUNCE: Duration = Duration::from_secs(5);

/// Hold the marks until no mark comes for [`MARKS_DEBOUNCE`]. The last mark on
/// a path wins.
fn queue_marks(st: &mut State, tx: &Sender<Job>, pr_id: String, paths: Vec<String>, viewed: bool) {
    if st.viewed_queue.as_ref().is_some_and(|q| q.pr_id != pr_id) {
        flush_marks(st, tx);
    }
    let due = Instant::now() + MARKS_DEBOUNCE;
    let queue = st.viewed_queue.get_or_insert_with(|| QueuedMarks { pr_id, target_by_path: Default::default(), due });
    queue.due = due;
    queue.target_by_path.extend(paths.into_iter().map(|p| (p, viewed)));
}

pub fn flush_due_marks(st: &mut State, tx: &Sender<Job>) {
    if st.viewed_queue.as_ref().is_some_and(|q| q.due <= Instant::now()) {
        flush_marks(st, tx);
    }
}

pub fn flush_marks(st: &mut State, tx: &Sender<Job>) {
    let Some(QueuedMarks { pr_id, target_by_path, .. }) = st.viewed_queue.take() else { return };
    for viewed in [true, false] {
        let paths: Vec<String> =
            target_by_path.iter().filter(|(_, v)| **v == viewed).map(|(p, _)| p.clone()).collect();
        if !paths.is_empty() {
            st.viewed_inflight.push_back((paths.clone(), viewed));
            submit(st, tx, Job::MarkViewedBulk { pr_id: pr_id.clone(), paths, viewed });
        }
    }
}

/// Undo the optimistic mark on `paths` that the server refused.
fn revert_viewed(st: &mut State, paths: &[String], target: bool) {
    for p in settle_marks(st, paths, !target) {
        remember_mark(st, &p, !target);
    }
}

/// Show `paths` in the state GitHub answered, and return the paths this
/// changed. A mark that still waits for a path is the newer intent, so that
/// path keeps its value.
fn settle_marks(st: &mut State, paths: &[String], viewed: bool) -> Vec<String> {
    let waits = |p: &String| {
        st.viewed_inflight.iter().any(|(paths, _)| paths.contains(p))
            || st.viewed_queue.as_ref().is_some_and(|q| q.target_by_path.contains_key(p))
    };
    let settled: Vec<String> = paths.iter().filter(|p| !waits(p)).cloned().collect();
    for f in st.files.iter_mut() {
        if settled.contains(&f.path) {
            f.viewed = viewed;
        }
    }
    for p in &settled {
        st.viewed_by_path.insert(p.clone(), viewed);
    }
    settled
}

/// Mark or unmark the changed lines the pane shows, and return the viewed
/// state GitHub should hold. Under the mechanical filter, a mark covers the
/// shown lines alone, and GitHub learns of it once every line of the file is
/// seen.
fn mark_lines(st: &mut State, path: &str, done: bool) -> bool {
    if !st.mechanical_filter.is_on() {
        record_seen(st, path, done);
        return done;
    }
    let shown: Vec<u64> = st.line_keys.get(path).map(|k| k.iter().flatten().copied().collect()).unwrap_or_default();
    let seen = st.seen_lines.entry(path.to_string()).or_default();
    if done {
        seen.extend(shown);
    } else {
        shown.iter().for_each(|k| {
            seen.remove(k);
        });
    }
    if seen.is_empty() {
        st.seen_lines.remove(path);
    }
    st.partial_paths = crate::seen::partial(&st.full_line_keys, &st.seen_lines);
    done && tree::all_seen(st, path, &st.full_line_keys)
}

/// A mark adds the lines on screen to the ones seen before, because a diff of
/// some commits only shows part of the file. An unmark asks for the whole
/// file again.
fn record_seen(st: &mut State, path: &str, viewed: bool) {
    if !viewed {
        st.seen_lines.remove(path);
    } else if let Some(keys) = st.full_line_keys.get(path) {
        st.seen_lines.entry(path.to_string()).or_default().extend(keys.iter().flatten());
    }
    st.partial_paths = crate::seen::partial(&st.full_line_keys, &st.seen_lines);
}

/// A branch has no PR to hold its viewed marks, so a file counts as viewed
/// when every changed line it shows was seen.
fn viewed_from_seen(st: &mut State) {
    if !st.active_pr.as_ref().is_some_and(Pr::is_branch) {
        return;
    }
    for f in st.files.iter_mut() {
        let keys: Vec<u64> = st.full_line_keys.get(&f.path).map(|k| k.iter().flatten().copied().collect()).unwrap_or_default();
        if keys.is_empty() {
            continue;
        }
        f.viewed = st.seen_lines.get(&f.path).is_some_and(|seen| keys.iter().all(|k| seen.contains(k)));
        st.viewed_by_path.insert(f.path.clone(), f.viewed);
    }
    st.pr_files = st.files.clone();
}

fn save_seen(st: &State) {
    // Without a repo the file name collides across repos, and only tests run that way.
    if st.repo_owner.is_empty() {
        return;
    }
    if let Some(pr) = &st.active_pr {
        api::save_seen(&st.repo_owner, &st.repo_name, pr.number, &st.seen_lines);
    }
}

fn remember_mark(st: &mut State, path: &str, viewed: bool) {
    if viewed {
        st.marked_here.insert(path.to_string());
    } else {
        st.marked_here.remove(path);
    }
}

fn settle_viewed(st: &mut State) {
    if st.viewed_inflight.is_empty() {
        st.busy.remove("viewed");
    }
}

/// `direction` picks which way the jump goes: `1` for `z`, `-1` for `Z`.
pub fn fold_viewed(st: &mut State, direction: i64) {
    // Capture the cursor context before folding collapses rows away (so we keep
    // the underlying file index / dir path, not the volatile row position).
    let (dir, file_anchor) = match st.tree.get(st.file_idx) {
        Some(TreeRow::Dir { path, .. }) => (Some(path.clone()), None),
        Some(TreeRow::File { index, .. }) => (None, Some(*index)),
        None => (None, None),
    };
    let folded = tree::fold_viewed_dirs(st);
    let jumped = match dir {
        // On a folder: dive to the first unviewed file inside it; only if it has
        // none (fully viewed → just folded) fall back to jumping onward from it.
        Some(path) if direction > 0 => tree::first_unviewed_in_dir(st, &path).or_else(|| {
            let anchor = tree::files_under_dir(st, &path).into_iter().next();
            tree::next_unviewed_index(st, anchor, direction)
        }),
        Some(path) => {
            let anchor = tree::files_under_dir(st, &path).into_iter().next();
            tree::next_unviewed_index(st, anchor, direction)
        }
        None => tree::next_unviewed_index(st, file_anchor, direction),
    };
    let stayed = jumped.is_some_and(|ti| {
        file_anchor.is_some() && matches!(st.tree.get(ti), Some(TreeRow::File { index, .. }) if Some(*index) == file_anchor)
    });
    if let Some(ti) = jumped {
        st.file_idx = ti;
        if !stayed {
            st.diff_scroll = 0;
            st.diff_hunk_idx = 0;
            st.diff_stop_idx = 0;
        }
    }
    st.status = format!(
        "Folded {folded} viewed folder{}{}",
        if folded == 1 { "" } else { "s" },
        match (jumped, direction > 0) {
            (None, _) => " · no unviewed files",
            _ if stayed => " · no other unviewed file that way",
            (Some(_), true) => " · jumped to next unviewed file",
            (Some(_), false) => " · jumped to previous unviewed file",
        }
    );
}

/// `z` in the Pending-edits pane: fold what is done and go to what is not.
///
/// The same gesture as `z` in the Files pane, reading "fully staged" as that
/// pane reads "viewed" — both say there is nothing left to do in that file.
pub fn fold_staged(st: &mut State, direction: i64) {
    // Captured before folding collapses rows away, so the anchor is the file,
    // not the row it happened to sit on.
    let (dir, file_anchor) = match st.edit_tree.get(st.edit_idx) {
        Some(TreeRow::Dir { path, .. }) => (Some(path.clone()), None),
        Some(TreeRow::File { index, .. }) => (None, Some(*index)),
        None => (None, None),
    };
    let folded = tree::fold_staged_dirs(st);
    let jumped = match dir {
        // On a folder: dive to the first unstaged file inside it, and only if
        // it has none (fully staged → just folded) carry on past it.
        Some(path) if direction > 0 => tree::first_unstaged_in_dir(st, &path).or_else(|| {
            let anchor = tree::edit_files_under_dir(st, &path).into_iter().next();
            tree::next_unstaged_index(st, anchor, direction)
        }),
        Some(path) => {
            let anchor = tree::edit_files_under_dir(st, &path).into_iter().next();
            tree::next_unstaged_index(st, anchor, direction)
        }
        None => tree::next_unstaged_index(st, file_anchor, direction),
    };
    let stayed = jumped.is_some_and(|ti| {
        file_anchor.is_some()
            && matches!(st.edit_tree.get(ti), Some(TreeRow::File { index, .. }) if Some(*index) == file_anchor)
    });
    if let Some(ti) = jumped {
        st.edit_idx = ti;
    }
    st.status = format!(
        "Folded {folded} staged folder{}{}",
        if folded == 1 { "" } else { "s" },
        match (jumped, direction > 0) {
            (None, _) => " · nothing left unstaged",
            _ if stayed => " · no other unstaged file that way",
            (Some(_), true) => " · jumped to next unstaged file",
            (Some(_), false) => " · jumped to previous unstaged file",
        }
    );
}

// ---- pending edits (local worktree changes) ----

/// Rebuild the Files list as the PR files plus everything local that the PR
/// does not have — files only the diff touches, and edit-only ones (new /
/// deleted / renamed) — so [3] shows them too (item 7).
fn merge_edit_files_into_tree(st: &mut State) {
    // `pr_files` holds what GitHub said when the PR loaded, so a file marked
    // viewed since would come back unviewed every time this rebuilds. What the
    // session knows lives in `viewed_by_path`, which is what the marks write
    // to, so it decides.
    let viewed_now = |f: &FileEntry| *st.viewed_by_path.get(&f.path).unwrap_or(&f.viewed);
    let files: Vec<FileEntry> = st
        .pr_files
        .iter()
        .map(|f| FileEntry { path: f.path.clone(), viewed: viewed_now(f) })
        .collect();
    // The same display rule the PR load applies: a file only an unpushed commit
    // touches is in the diff and nowhere else, and rebuilding from `pr_files`
    // alone would drop it.
    let mut files = files_the_diff_shows(files, &st.diff_by_file, &st.viewed_by_path);
    for e in &st.edit_files {
        if !files.iter().any(|f| f.path == e.path) {
            let viewed = *st.viewed_by_path.get(&e.path).unwrap_or(&false);
            files.push(FileEntry { path: e.path.clone(), viewed });
        }
    }
    st.files = files;
    tree::rebuild(st);
}

/// Paths of the pending edits under `dir` (its whole subtree).
fn edit_paths_under_dir(st: &State, dir: &str) -> Vec<String> {
    let prefix = format!("{dir}/");
    st.edit_files.iter().filter(|e| e.path.starts_with(&prefix)).map(|e| e.path.clone()).collect()
}

/// Stage / unstage the selected file (or whole folder) in [4] — the pending
/// edits' equivalent of marking a PR file viewed.
pub fn toggle_stage(st: &mut State, tx: &Sender<Job>) {
    if st.active_worktree.is_empty() || st.busy.contains("edits") {
        return;
    }
    let (paths, label) = match st.edit_tree.get(st.edit_idx).cloned() {
        Some(TreeRow::File { index, .. }) => match st.edit_files.get(index) {
            Some(e) => (vec![e.path.clone()], e.path.clone()),
            None => return,
        },
        Some(TreeRow::Dir { path, .. }) => (edit_paths_under_dir(st, &path), format!("{path}/")),
        None => return,
    };
    if paths.is_empty() {
        return;
    }
    // A folder (or a partly-staged file) stages first, and only unstages once
    // everything under it is staged.
    let unstage = paths.iter().all(|p| stage_state(st, p) == StageState::Staged);
    // Optimistic wording: a failure comes back as an Error and overwrites this.
    st.status = format!("{} {label}", if unstage { "Unstaged" } else { "Staged" });
    st.stage_advance = !unstage;
    let wt = st.active_worktree.clone();
    submit(st, tx, Job::Stage { wt, paths, unstage });
}
/// `d` on a block of a local diff: ask, then throw that block away.
///
/// It asks for the same reason `d` in `[4]` does, the work is not recoverable,
/// and the patch is built now rather than on the answer, so what disappears is
/// what was on screen when the question was asked.
///
/// The block goes back to what HEAD holds. A file with something staged loses
/// it from the index as well as from the disk, since leaving a copy in the
/// index would put the change back on the next commit.
pub fn begin_discard_hunk(st: &mut State) {
    if st.active_worktree.is_empty() || st.busy.contains("edits") {
        return;
    }
    let Some(path) = diff_path(st) else { return };
    if !is_local_diff(st, &path) {
        st.status = "Reverting a hunk only applies to the local diff of the [4] pane.".into();
        return;
    }
    let staged = stage_state(st, &path) != StageState::Unstaged;
    let Some(block) = current_hunk_range(st, &path) else { return };
    let Some(lines) = crate::navigation::diff_lines(st, &path) else { return };
    // Built against the *post-image* side, the way unstaging builds it: what we
    // are undoing the change to is the content that already has it. A patch
    // built forwards has its context on the pre-image side and would refuse to
    // apply whenever another block of the same file is still there.
    let Some(patch) = crate::diff::build_hunk_patch(lines, block, true) else {
        st.status = "That block can't be reverted by hunk.".into();
        return;
    };
    st.overlay = Overlay::Confirm {
        prompt: format!("Discard this hunk of {path}?  (y/n)"),
        kind: ConfirmKind::RevertHunk { path, patch, staged },
    };
}

/// `s`: old side on the left, new side on the right, for the diff on screen.
pub fn toggle_side_by_side(st: &mut State) {
    let sbs = !st.side_by_side;
    let carry = |lines: &[String], scroll: usize| {
        let rows = crate::diff::side_by_side(lines);
        if sbs {
            crate::diff::sbs_row_by_line(&rows, lines.len()).get(scroll).copied().unwrap_or(0)
        } else {
            rows.get(scroll).and_then(|r| r.line()).unwrap_or(0)
        }
    };
    let scroll = diff_path(st)
        .and_then(|p| crate::navigation::diff_lines(st, &p).map(|lines| carry(lines, st.diff_scroll)));
    if let Some(scroll) = scroll {
        st.diff_scroll = scroll;
    }
    st.side_by_side = sbs;
    st.diff_reveal_pending = true;
    st.status = if sbs { "Diff side by side." } else { "Diff inline." }.into();
}

/// `w`: hide or show the changes that only touch whitespace in the review diff.
///
/// The diff comes from git again, for the commits the pane has selected.
pub fn toggle_whitespace(st: &mut State, tx: &Sender<Job>) {
    if st.active_pr.is_none() || st.busy.contains("active") || st.busy.contains("commitdiff") {
        return;
    }
    st.ignore_whitespace = !st.ignore_whitespace;
    st.status = if st.ignore_whitespace { "Hiding whitespace changes…" } else { "Showing whitespace changes…" }.into();
    if st.commit_selected.len() < st.commits.len() {
        apply_commit_selection(st, tx);
    } else {
        reload_active(st, tx);
    }
}

/// Enter in the Pending-edits pane folds the folder under the cursor.
pub fn fold_edit_dir(st: &mut State) {
    if let Some(TreeRow::Dir { path, .. }) = st.edit_tree.get(st.edit_idx).cloned() {
        toggle_collapse_edit(st, &path);
    }
}

/// Refresh the pending-edits list from the worktree (no-op without a worktree).
pub fn reload_edits(st: &mut State, tx: &Sender<Job>) {
    if st.active_worktree.is_empty() || st.busy.contains("edits") {
        return;
    }
    let wt = st.active_worktree.clone();
    submit(st, tx, Job::LoadEdits { wt });
}

/// Re-read the PR: its commits, its diff and its viewed state.
///
/// A commit or a push moves a change out of the Pending-edits pane and into
/// the branch. Both panes read the same checkout, so the commit list and the
/// range diff have to be read again, or the change belongs to neither and the
/// file it touches has nothing left to show.
pub fn reload_active(st: &mut State, tx: &Sender<Job>) {
    let Some(pr) = st.active_pr.clone() else { return };
    if st.busy.contains("active") {
        return;
    }
    let job = load_active_job(st, &pr);
    submit(st, tx, job);
}

/// Ask to revert the selected file's local change (confirmation before the
/// destructive discard).
pub fn begin_discard_edit(st: &mut State) {
    if st.busy.contains("edits") || st.active_worktree.is_empty() {
        return;
    }
    let Some(TreeRow::File { index, .. }) = st.edit_tree.get(st.edit_idx).cloned() else {
        return;
    };
    let Some(entry) = st.edit_files.get(index).cloned() else { return };
    let added = entry.kind == crate::models::EditKind::Added;
    let verb = if added { "Delete new file" } else { "Discard local changes to" };
    st.overlay = Overlay::Confirm {
        prompt: format!("{verb} {}?  (y/n)", entry.path),
        kind: ConfirmKind::RevertEdit { path: entry.path, added },
    };
}

/// Perform the confirmed action from an [`Overlay::Confirm`].
pub fn confirm_action(st: &mut State, tx: &Sender<Job>) {
    let overlay = std::mem::replace(&mut st.overlay, Overlay::None);
    let Overlay::Confirm { kind, .. } = overlay else { return };
    match kind {
        ConfirmKind::RevertEdit { path, added } => {
            if st.active_worktree.is_empty() {
                return;
            }
            let wt = st.active_worktree.clone();
            st.status = format!("Reverting local changes to {path}…");
            submit(st, tx, Job::DiscardEdit { wt, path, added });
        }
        ConfirmKind::ForcePush => submit_push(st, tx, true),
        ConfirmKind::ResetHead => submit_sync(st, tx, true),
        ConfirmKind::RevertHunk { path, patch, staged } => {
            let wt = st.active_worktree.clone();
            if wt.is_empty() {
                return;
            }
            st.status = format!("Discarding a hunk of {path}…");
            submit(st, tx, Job::RevertHunk { wt, patch, staged });
        }
    }
}

/// Open the commit-message modal for the pending edits (`c` in [4]).
pub fn begin_commit_edits(st: &mut State, kind: CommitKind) {
    if st.active_worktree.is_empty() {
        st.status = "No worktree — nothing to commit.".into();
        return;
    }
    // An amend can reword a commit with nothing staged; the others cannot.
    if st.edit_files.is_empty() && kind != CommitKind::Amend {
        st.status = "No local changes to commit.".into();
        return;
    }
    // An amend starts from the message it is replacing: it is usually the same
    // commit, said better, and retyping it invites losing what was there.
    let seed = if kind == CommitKind::Amend {
        crate::api::head_message(&st.active_worktree)
    } else {
        String::new()
    };
    st.overlay = Overlay::CommitMsg { ta: TextArea::new(&seed), kind };
}

/// Commit the pending edits with the entered message (no push).
pub fn confirm_commit_edits(st: &mut State, tx: &Sender<Job>) {
    let Overlay::CommitMsg { ta, kind } = &st.overlay else { return };
    let (message, kind) = (ta.text().trim().to_string(), *kind);
    if message.is_empty() {
        st.status = "Commit message is empty.".into();
        return;
    }
    if st.active_worktree.is_empty() || (st.edit_files.is_empty() && kind != CommitKind::Amend) {
        return;
    }
    let paths: Vec<String> = st.edit_files.iter().map(|e| e.path.clone()).collect();
    // The hooks get a window of their own, so their output has somewhere to go
    // while it is still arriving. A skipped-hooks commit has nothing to show.
    st.overlay = if kind.runs_hooks() {
        Overlay::Hooks {
            title: format!("{} · running hooks", kind.verb()),
            lines: Vec::new(),
            failed: false,
            scroll: 0,
        }
    } else {
        Overlay::None
    };
    st.status = format!("{}ting {} file(s)…", kind.verb(), paths.len());
    submit(st, tx, Job::CommitEdits { wt: st.active_worktree.clone(), message, paths, kind });
}

/// Push the committed edits to the PR branch (`P` in [4]); re-mark the pushed
/// files as viewed if they were already viewed (so they don't reappear as new).
pub fn push_edits(st: &mut State, tx: &Sender<Job>) {
    if st.busy.contains("editpush") {
        return;
    }
    let Some(pr) = st.active_pr.clone() else { return };
    if pr.head.is_empty() {
        st.status = "Unknown PR head branch — cannot push.".into();
        return;
    }
    if st.active_worktree.is_empty() {
        return;
    }
    // An amend rewrote what the remote already has, so this push can only land
    // as a force. That is not something to do on the user's behalf without
    // saying so, even with a lease: whoever else pulled that branch keeps the
    // old commits.
    if st.amended {
        st.overlay = Overlay::Confirm {
            prompt: format!(
                "HEAD was amended — force-with-lease push to {}? (it rewrites the branch)",
                pr.head
            ),
            kind: ConfirmKind::ForcePush,
        };
        return;
    }
    submit_push(st, tx, false);
}

/// Fast-forward the worktree to the remote head of the PR (`p`).
pub fn pull_head(st: &mut State, tx: &Sender<Job>) {
    submit_sync(st, tx, false);
}

/// Ask before the worktree is reset to the remote head of the PR (`H`).
pub fn begin_reset_head(st: &mut State) {
    let Some(pr) = st.active_pr.as_ref() else { return };
    if st.active_worktree.is_empty() {
        return;
    }
    st.overlay = Overlay::Confirm {
        prompt: format!(
            "Reset {} to the remote head? Local commits and edits are lost.  (y/n)",
            pr.label()
        ),
        kind: ConfirmKind::ResetHead,
    };
}

fn submit_sync(st: &mut State, tx: &Sender<Job>, hard: bool) {
    if st.busy.contains("editsync") || st.active_worktree.is_empty() {
        return;
    }
    let Some(pr) = st.active_pr.clone() else { return };
    if pr.is_branch() && pr.head.is_empty() {
        return;
    }
    st.status = format!("{} {}…", if hard { "Resetting" } else { "Pulling" }, pr.label());
    submit(
        st,
        tx,
        Job::SyncHead {
            wt: st.active_worktree.clone(),
            repo_root: st.repo_root.clone(),
            owner: st.repo_owner.clone(),
            name: st.repo_name.clone(),
            src: crate::api::head_ref(pr.number, &pr.head, pr.is_branch()),
            hard,
        },
    );
}

/// Send the push, forced or not. Split out so the confirmation path and the
/// ordinary one cannot drift apart in what they send.
fn submit_push(st: &mut State, tx: &Sender<Job>, force: bool) {
    let Some(pr) = st.active_pr.clone() else { return };
    if pr.head.is_empty() || st.active_worktree.is_empty() {
        return;
    }
    let viewed: Vec<String> = st
        .viewed_by_path
        .iter()
        .filter(|(_, v)| **v)
        .map(|(p, _)| p.clone())
        .collect();
    st.status = format!("Pushing to {}…", pr.head);
    submit(
        st,
        tx,
        Job::PushEdits {
            wt: st.active_worktree.clone(),
            repo_root: st.repo_root.clone(),
            owner: st.repo_owner.clone(),
            name: st.repo_name.clone(),
            branch: pr.head,
            pr_id: pr.node_id,
            viewed,
            force,
        },
    );
}


/// Select the file another tool asked us to show, once we can.
///
/// The request can arrive before the edit list has loaded, so it is held and
/// retried rather than dropped. A file that is not in the list — because it has
/// no uncommitted changes — clears the request instead of retrying forever.
/// Open the PR of the branch checked out here, for a request that needs one.
///
/// A `--file` or `--commit` request is about a PR by definition, but we start
/// on the PR list with nothing open — so the request would sit there waiting
/// for the user to press Enter on a PR that is already the top of the list.
///
/// Returns whether one is now opening, so the caller waits rather than
/// deciding the request cannot be served.
fn opening_checked_out_pr(st: &mut State, tx: &std::sync::mpsc::Sender<Job>) -> bool {
    if st.active_pr.is_some() {
        return false;
    }
    if st.busy.contains("active") || st.busy.contains("worktree") {
        return true; // already on its way
    }
    let Some(pr) = st.prs.iter().find(|p| p.category == Category::CheckedOut).cloned() else {
        // The list may simply not have arrived yet.
        return st.busy.contains("prs");
    };
    // In place, not in a worktree: this checkout is already on that branch.
    begin_open_local_pr(st, tx, pr);
    true
}

pub fn try_open_pending_file(st: &mut State, tx: &std::sync::mpsc::Sender<Job>) {
    let Some(wanted) = st.pending_open_file.clone() else { return };
    if st.active_pr.is_none() && opening_checked_out_pr(st, tx) {
        return;
    }

    // Nothing to match against yet: ask for the edits and wait.
    if st.edit_files.is_empty() {
        if !st.busy.contains("edits") {
            reload_edits(st, tx);
        }
        return;
    }

    st.focus = Focus::Edits;
    match find_edit_row(st, &wanted) {
        Some(idx) => {
            st.pending_open_file = None;
            st.edit_idx = idx;
            st.status = format!("opened {wanted}");
        }
        None => {
            st.pending_open_file = None;
            st.status = format!("{wanted} has no uncommitted changes");
        }
    }
}

/// Land where this checkout's work is, opening its PR on the way.
///
/// Asked for by a tool that has a card open on this worktree: what it wants
/// shown is the local state, and the PR is the context it belongs to. Which
/// pane that is depends on the tree — the Pending-edits one when something is
/// uncommitted, the Files one when it is clean, since an empty edits pane says
/// nothing and costs a keypress to leave.
pub fn try_open_pending_edits(st: &mut State, tx: &std::sync::mpsc::Sender<Job>) {
    if !st.pending_open_edits {
        return;
    }
    if st.active_pr.is_none() && opening_checked_out_pr(st, tx) {
        return;
    }
    // Opening a PR resets the panels and takes the focus with it, so the move
    // waits for that to finish. A branch with no PR at all still gets the pane:
    // the edits come from the checkout, not from GitHub.
    //
    // The edits load waits too — deciding on a list still being read would
    // land on Files every time, since it starts empty.
    if st.busy.contains("active") || st.busy.contains("worktree") || st.busy.contains("edits") {
        return;
    }
    st.pending_open_edits = false;
    st.focus = if st.edit_files.is_empty() { Focus::Files } else { Focus::Edits };
}

/// Select the commit another tool asked for, once the PR holding it is loaded.
///
/// Held rather than dropped while `commits` is empty: the request can arrive
/// before (or instead of) a PR being opened, and dropping it would make the
/// caller's Enter do nothing at all.
pub fn try_open_pending_commit(st: &mut State, tx: &Sender<Job>) {
    let Some(wanted) = st.pending_open_commit.clone() else { return };
    let named = wanted.join(" ");
    if st.active_pr.is_none() {
        if opening_checked_out_pr(st, tx) {
            return;
        }
        // No PR for this branch, so there is no commit list to select in.
        // Saying so beats waiting for one that is never coming.
        st.pending_open_commit = None;
        st.status = format!("no open PR for this branch, so {named} has nothing to open in");
        return;
    }
    if st.commits.is_empty() {
        return;
    }
    // The caller has abbreviated hashes; we hold full oids.
    let found: Vec<usize> = wanted
        .iter()
        .filter_map(|w| st.commits.iter().position(|c| c.oid.starts_with(w)))
        .collect();
    match found.first().copied() {
        Some(first) => {
            st.pending_open_commit = None;
            st.focus = Focus::Commits;
            // The cursor lands on the newest of them, which is the top of the
            // range as the pane lists it.
            st.commit_idx = found.iter().copied().min().unwrap_or(first);
            st.commit_selected =
                found.iter().map(|&i| st.commits[i].oid.clone()).collect();
            apply_commit_selection(st, tx);
        }
        None => {
            st.pending_open_commit = None;
            // Not in the PR's commits — which only lists what is pushed. A
            // commit made locally is still one we can diff, since that diff
            // comes from this checkout rather than from GitHub.
            st.status = format!("{named} is not pushed yet — showing it from the checkout");
            st.focus = Focus::Files;
            // Oldest to newest, the way a range is read.
            let first = wanted.last().cloned().unwrap_or_default();
            let last = wanted.first().cloned().unwrap_or_default();
            let wt = st.active_worktree.clone();
            let ignore_ws = st.ignore_whitespace;
            let history = st.commit_history;
            submit(st, tx, Job::LoadCommitDiff { wt, first, last, ignore_ws, history });
        }
    }
}

/// Drop the viewed mark from every file whose change is not the PR's.
///
/// GitHub's answer describes the file as the PR has it. Where the checkout
/// shows a different change, that mark stands for something not on the screen,
/// and a file you have already ticked off is a file you will not look at again
/// — which is the whole point of the mark, and exactly why a stale one is
/// worse than none.
///
/// Returns how many marks the panes lose, so the load can say so.
///
/// Only the marks GitHub gave us are touched. One made in this session was
/// made *looking at* the local state, so it stands: clearing those would undo
/// a mark the moment an agent touched the file again.
fn clear_stale_marks(
    files: &mut [FileEntry],
    stale: &std::collections::HashSet<String>,
    marked_here: &std::collections::HashSet<String>,
    known: &std::collections::HashMap<String, bool>,
) -> usize {
    let mut cleared = 0;
    for f in files
        .iter_mut()
        .filter(|f| f.viewed && stale.contains(&f.path) && !marked_here.contains(&f.path))
    {
        f.viewed = false;
        // GitHub keeps the mark, so every reload clears it again. Only a file
        // the panes still showed as viewed is news.
        if known.get(&f.path) != Some(&false) {
            cleared += 1;
        }
    }
    cleared
}

/// The files the diff pane has something to show for.
///
/// The diff comes from the checkout and decides the list, because a row the
/// diff cannot fill opens on nothing. GitHub's list alone answers neither
/// side of that: it misses the files only a local commit touches, and it
/// carries the files a rebase dropped, which the branch no longer changes.
/// GitHub's entries keep their viewed state; the rest read it from `viewed`,
/// where the session's own marks live.
fn files_the_diff_shows(
    files: Vec<FileEntry>,
    diff: &std::collections::HashMap<String, Vec<String>>,
    viewed: &std::collections::HashMap<String, bool>,
) -> Vec<FileEntry> {
    let mut kept: Vec<FileEntry> = files.into_iter().filter(|f| diff.contains_key(&f.path)).collect();
    let known: std::collections::HashSet<&str> = kept.iter().map(|f| f.path.as_str()).collect();
    let mut extra: Vec<&String> = diff.keys().filter(|p| !known.contains(p.as_str())).collect();
    extra.sort();
    // `viewed` decides, not `false`: this runs again on every edits reload, and
    // a mark made since would come back undone every time.
    let extra: Vec<FileEntry> = extra
        .into_iter()
        .map(|p| FileEntry { path: p.clone(), viewed: *viewed.get(p).unwrap_or(&false) })
        .collect();
    kept.extend(extra);
    kept
}

/// The row in the file tree showing `path`.
fn file_row(st: &State, path: &str) -> Option<usize> {
    st.tree.iter().position(|row| match row {
        TreeRow::File { index, .. } => st.files.get(*index).is_some_and(|f| f.path == path),
        TreeRow::Dir { .. } => false,
    })
}

/// The row in the edit tree showing `path`.
pub fn find_edit_row(st: &State, path: &str) -> Option<usize> {
    st.edit_tree.iter().position(|row| match row {
        TreeRow::File { index, .. } => st.edit_files.get(*index).is_some_and(|e| e.path == path),
        TreeRow::Dir { .. } => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Category, EditEntry, EditKind, FileEntry, PendingComment, Pr};

    fn pr(number: i64) -> Pr {
        Pr {
            number,
            title: "T".into(),
            head: "h".into(),
            author: "a".into(),
            node_id: String::new(),
            category: Category::CheckedOut,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn review_diff_state() -> State {
        let raw = "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n\
                   @@ -1,4 +1,5 @@\n keep\n-old\n+new\n+extra\n tail\n";
        let mut st = State::default();
        st.files = vec![FileEntry { path: "f".into(), viewed: false }];
        st.tree = vec![TreeRow::File { depth: 0, name: "f".into(), index: 0 }];
        let (d, i) = crate::diff::parse_diff(raw);
        st.hunks_by_file = d.iter().map(|(p, l)| (p.clone(), compute_hunks(l))).collect();
        (st.diff_by_file, st.info_by_file) = (d, i);
        st
    }

    /// The scroll counts diff lines inline and rows side by side, so the toggle
    /// converts it and the same line stays at the top.
    #[test]
    fn the_side_by_side_toggle_carries_the_scroll_over() {
        let mut st = review_diff_state();
        let lines = st.diff_by_file["f"].clone();
        let extra = lines.iter().position(|l| l == "+extra").unwrap();

        st.diff_scroll = extra;
        toggle_side_by_side(&mut st);
        assert!(st.side_by_side);
        let rows = crate::diff::side_by_side(&lines);
        assert_eq!(rows[st.diff_scroll].right, Some(extra), "the same line tops the view");

        toggle_side_by_side(&mut st);
        assert!(!st.side_by_side);
        assert_eq!(st.diff_scroll, extra);
    }

    /// The local diff reads side by side like any other, and its scroll keeps
    /// its place across the switch.
    #[test]
    fn the_side_by_side_toggle_takes_the_local_diff_too() {
        let mut st = review_diff_state();
        let lines: Vec<String> = ["@@ -1,3 +1,3 @@", " keep", "-old", "+new", " tail"]
            .iter()
            .map(|l| l.to_string())
            .collect();
        let rows = crate::diff::side_by_side(&lines);
        st.edit_diff_by_file.insert("f".into(), lines.clone());
        st.edit_files = vec![edit("f")];
        crate::tree::rebuild_edits(&mut st);
        st.focus = Focus::Edits;
        let at = lines.iter().position(|l| l == "+new").expect("the added line");
        st.diff_scroll = at;

        toggle_side_by_side(&mut st);
        assert!(st.side_by_side);
        assert_eq!(st.diff_scroll, crate::diff::sbs_row_by_line(&rows, lines.len())[at]);

        toggle_side_by_side(&mut st);
        assert!(!st.side_by_side);
        assert_eq!(st.diff_scroll, rows[crate::diff::sbs_row_by_line(&rows, lines.len())[at]].line().unwrap());
    }

    /// Enter on a folder folds it, the way it does in the Files pane. A folder
    /// is not something to open.
    #[test]
    fn enter_on_a_folder_of_the_edits_tree_folds_it() {
        let mut st = State::default();
        st.edit_files = ["src/a.rs", "src/b.rs"]
            .iter()
            .map(|p| EditEntry { path: p.to_string(), kind: EditKind::Modified })
            .collect();
        crate::tree::rebuild_edits(&mut st);
        st.edit_idx = st
            .edit_tree
            .iter()
            .position(|r| matches!(r, TreeRow::Dir { .. }))
            .expect("a folder row");
        let before = st.edit_tree.len();

        fold_edit_dir(&mut st);
        assert!(st.edit_collapsed.contains("src"), "it folded");
        assert!(st.edit_tree.len() < before, "and its files went with it");

        fold_edit_dir(&mut st);
        assert!(!st.edit_collapsed.contains("src"), "and unfolds again");
        assert_eq!(st.edit_tree.len(), before);
    }

    fn comment(path: &str, line: i64) -> PendingComment {
        PendingComment {
            path: path.into(),
            body: "b".into(),
            line,
            side: "RIGHT".into(),
            comment_id: format!("id-{path}-{line}"),
            start_line: None,
            start_side: String::new(),
        }
    }

    #[test]
    fn a_refused_comment_stays_pending_and_the_reader_learns_why() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.pending = vec![comment("a", 1), comment("b", 2)];
        st.busy.insert("review".into());

        apply_msg(
            &mut st,
            Msg::ReviewHeld {
                kept: vec![comment("b", 2)],
                posted: 1,
                reasons: vec!["b:2 — that line is not part of the diff".into()],
                archive: "/tmp/pr-7.archive.jsonl".into(),
                submitted: false,
            },
            &tx,
        );

        // The comment the PR refused is still there to fix and send again.
        assert_eq!(st.pending.len(), 1);
        assert_eq!(st.pending[0].path, "b");
        assert!(!st.busy.contains("review"));
        let Overlay::Hooks { lines, failed, .. } = &st.overlay else {
            panic!("the reasons need a window: {:?}", st.status)
        };
        assert!(*failed);
        assert!(lines.iter().any(|l| l.contains("b:2")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("archive.jsonl")), "{lines:?}");
    }

    /// A branch with local commits touches files the PR has never seen; the
    /// diff pane holds them, so the tree has to list them. A PR file the
    /// branch does not touch goes the other way.
    #[test]
    fn the_tree_lists_what_the_diff_touches_and_only_that() {
        let pr_files = vec![
            FileEntry { path: "src/a.rs".into(), viewed: true },
            FileEntry { path: "src/b.rs".into(), viewed: false },
        ];
        let mut diff = std::collections::HashMap::new();
        diff.insert("src/a.rs".to_string(), vec![]);
        diff.insert("src/z.rs".to_string(), vec![]);
        diff.insert("src/c.rs".to_string(), vec![]);

        // A mark made this session on a file the PR does not have: it must
        // survive the rebuild, or it comes back undone on every edits reload.
        let mut viewed = std::collections::HashMap::new();
        viewed.insert("src/z.rs".to_string(), true);

        let files = files_the_diff_shows(pr_files, &diff, &viewed);
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["src/a.rs", "src/c.rs", "src/z.rs"], "src/b.rs has nothing to show");
        assert!(files[0].viewed, "the PR's own entries keep their viewed state");
        assert!(!files.iter().any(|f| f.path == "src/a.rs" && !f.viewed), "and are not doubled");
        assert!(files[2].viewed, "src/z.rs");
        assert!(!files[1].viewed, "src/c.rs was never marked");
    }

    /// A file ticked off on GitHub that a local commit has changed since: the
    /// mark stands for a version that is no longer there, and leaving it means
    /// never looking at the change.
    #[test]
    fn a_mark_github_gave_us_goes_when_a_local_commit_changes_the_file() {
        let mut files = vec![
            FileEntry { path: "touched.rs".into(), viewed: true },
            FileEntry { path: "untouched.rs".into(), viewed: true },
            FileEntry { path: "never_viewed.rs".into(), viewed: false },
        ];
        let stale: std::collections::HashSet<String> =
            ["touched.rs".to_string(), "never_viewed.rs".to_string()].into_iter().collect();

        let none = std::collections::HashSet::new();
        let fresh = std::collections::HashMap::new();
        assert_eq!(clear_stale_marks(&mut files, &stale, &none, &fresh), 1, "only a mark it had counts");
        assert!(!files[0].viewed);
        assert!(files[1].viewed, "nothing local touched it");
        assert!(!files[2].viewed);
    }

    /// A mark made in the session reaches GitHub, which hands it back on the
    /// reload that every local commit runs. It was made against the local
    /// version, so it stands.
    #[test]
    fn a_mark_made_in_the_session_survives_the_reload_after_a_local_commit() {
        let mut files = vec![FileEntry { path: "edited.rs".into(), viewed: true }];
        let stale: std::collections::HashSet<String> = ["edited.rs".to_string()].into_iter().collect();
        let marked_here: std::collections::HashSet<String> = stale.clone();
        let known = std::collections::HashMap::new();

        assert_eq!(clear_stale_marks(&mut files, &stale, &marked_here, &known), 0);
        assert!(files[0].viewed);
    }

    /// A commit that adds a line to a file seen before leaves the old lines
    /// seen, and the file reads as partly viewed.
    #[test]
    fn a_new_commit_leaves_a_viewed_file_partly_seen() {
        let mut st = State::default();
        let diff = |lines: &[&str]| -> std::collections::HashMap<String, Vec<String>> {
            [("a.rs".to_string(), lines.iter().map(|l| l.to_string()).collect())].into_iter().collect()
        };
        set_diff(&mut st, diff(&["@@ -1,3 +1,3 @@", " a", "-b", "+c", " d"]), Default::default());
        record_seen(&mut st, "a.rs", true);
        assert!(st.partial_paths.is_empty(), "everything on screen is seen");

        set_diff(&mut st, diff(&["@@ -1,3 +1,4 @@", " a", "-b", "+c", " d", "+e"]), Default::default());
        assert!(st.partial_paths.contains("a.rs"));

        record_seen(&mut st, "a.rs", false);
        assert!(st.seen_lines.is_empty(), "an unmark asks for the whole file again");
        assert!(st.partial_paths.is_empty());
    }

    /// With the mechanical changes hidden, a mark covers the shown lines. The
    /// file reads done in that view and partly seen in the full one, and
    /// GitHub hears of it only once the mechanical lines are marked too.
    #[test]
    fn a_mark_with_the_mechanical_changes_hidden_leaves_them_unseen() {
        let mut st = State::default();
        let raw = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n\
                   @@ -1,12 +1,12 @@\n-use x;\n+use y;\n c1\n c2\n c3\n c4\n c5\n c6\n c7\n c8\n-old\n+new\n c9\n";
        let (d, i) = crate::diff::parse_diff(raw);
        let key = crate::mechanical::key("a.rs", &d["a.rs"]);
        st.mechanical.insert(key, vec![true, false]);
        st.mechanical_filter = MechanicalFilter::Hide;
        st.files = vec![FileEntry { path: "a.rs".into(), viewed: false }];
        set_diff(&mut st, d, i);

        assert!(!mark_lines(&mut st, "a.rs", true), "GitHub is not told yet");
        assert!(tree::is_done(&st, 0));
        assert!(st.partial_paths.contains("a.rs"));

        st.mechanical_filter = MechanicalFilter::Off;
        show_diff(&mut st);
        assert!(!tree::is_done(&st, 0), "the full view still has the mechanical lines");
        assert!(mark_lines(&mut st, "a.rs", true));
        assert!(st.partial_paths.is_empty());
    }

    /// The real changes first, then the mechanical ones alone: the second
    /// pass completes the file, and GitHub hears of it then.
    #[test]
    fn a_pass_on_each_side_of_the_mechanical_filter_marks_the_whole_file() {
        let mut st = State::default();
        let raw = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n\
                   @@ -1,12 +1,12 @@\n-use x;\n+use y;\n c1\n c2\n c3\n c4\n c5\n c6\n c7\n c8\n-old\n+new\n c9\n";
        let (d, i) = crate::diff::parse_diff(raw);
        st.mechanical.insert(crate::mechanical::key("a.rs", &d["a.rs"]), vec![true, false]);
        st.files = vec![FileEntry { path: "a.rs".into(), viewed: false }];
        st.mechanical_filter = MechanicalFilter::Hide;
        set_diff(&mut st, d, i);
        assert!(!st.diff_by_file["a.rs"].contains(&"+use y;".to_string()));
        assert!(!mark_lines(&mut st, "a.rs", true));

        st.mechanical_filter = MechanicalFilter::Only;
        show_diff(&mut st);
        assert!(st.diff_by_file["a.rs"].contains(&"+use y;".to_string()));
        assert!(!st.diff_by_file["a.rs"].contains(&"+new".to_string()));
        assert!(!tree::is_done(&st, 0), "the mechanical lines are not seen yet");
        assert!(mark_lines(&mut st, "a.rs", true), "the whole file is seen");
        assert!(st.partial_paths.is_empty());
    }

    /// GitHub keeps a stale mark, so each reload clears it again. The panes
    /// already showed it unviewed, and the status has nothing new to report.
    #[test]
    fn a_stale_mark_cleared_before_is_not_counted_again() {
        let mut files = vec![FileEntry { path: "touched.rs".into(), viewed: true }];
        let stale: std::collections::HashSet<String> = ["touched.rs".to_string()].into_iter().collect();
        let known: std::collections::HashMap<String, bool> = [("touched.rs".to_string(), false)].into_iter().collect();

        assert_eq!(clear_stale_marks(&mut files, &stale, &std::collections::HashSet::new(), &known), 0);
        assert!(!files[0].viewed, "the mark still goes");
    }

    fn branch(name: &str) -> Pr {
        Pr { number: Pr::branch_number(name), head: name.into(), category: Category::Branch, ..pr(0) }
    }

    #[test]
    fn o_with_a_branch_name_fetches_the_branch() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.overlay = Overlay::PrNumber { ta: TextArea::new("gvdn/fix-x") };
        confirm_pr_number(&mut st, &tx);
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(matches!(&jobs[..], [Job::LoadBranch { branch, .. }] if branch == "gvdn/fix-x"));
    }

    #[test]
    fn an_opened_branch_joins_the_list_after_the_prs() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.prs = vec![pr(1)];
        apply_msg(&mut st, Msg::ExtraPr(branch("main")), &tx);
        apply_msg(&mut st, Msg::ExtraPr(Pr { number: 9, category: Category::Other, ..pr(9) }), &tx);
        let order: Vec<Category> = st.prs.iter().map(|p| p.category).collect();
        assert_eq!(order, [Category::CheckedOut, Category::Other, Category::Branch]);
        assert_eq!(st.prs[st.pr_idx].number, 9);
        assert!(rx.try_iter().any(|j| matches!(j, Job::OpenBranch { branch, .. } if branch == "main")));
    }

    /// The default branch lists its recent history, and a review of all of
    /// it at once is a review of nothing in particular.
    #[test]
    fn the_history_of_a_branch_starts_on_its_newest_commit() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        let main = branch("main");
        st.prs = vec![main.clone()];
        let msg = |history| Msg::Active {
            number: Some(main.number),
            pr_id: String::new(),
            files: vec![],
            diff: Default::default(),
            info: Default::default(),
            pending: vec![],
            threads: vec![],
            commits: vec![commit("new"), commit("old")],
            stale_viewed: Default::default(),
            history,
        };
        apply_msg(&mut st, msg(true), &tx);
        assert_eq!(st.commit_selected, ["new".to_string()].into_iter().collect());
        assert!(st.status.starts_with("main · "));

        apply_msg(&mut st, msg(false), &tx);
        assert_eq!(st.commit_selected.len(), 2, "a branch of its own work starts on all of it");
    }

    #[test]
    fn a_deep_review_of_a_branch_covers_the_selected_commits() {
        let mut st = State::default();
        st.commits = vec![commit("new"), commit("mid"), commit("old")];
        st.commit_selected = ["mid".to_string(), "old".to_string()].into_iter().collect();
        st.commit_history = true;
        let context = branch_review_context(&st, "main").unwrap();
        assert!(context.contains("2 commits de la branche `main`, de old à mid"));
        assert!(context.contains("git log --first-parent old^..mid"));
        assert!(context.contains("git diff old^ mid"));

        st.commit_selected.clear();
        assert!(branch_review_context(&st, "main").is_none());
    }

    #[test]
    fn a_branch_file_is_viewed_when_all_its_lines_were_seen() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(branch("main"));
        let lines: Vec<String> = ["@@ -1 +1 @@", "-a", "+b"].iter().map(|l| l.to_string()).collect();
        let keys: std::collections::HashSet<u64> = crate::seen::line_keys(&lines).into_iter().flatten().collect();
        st.seen_lines.insert("x.rs".into(), keys);
        let diff = [("x.rs".to_string(), lines.clone()), ("y.rs".to_string(), lines)].into_iter().collect();
        apply_msg(&mut st, Msg::CommitDiff { diff, info: Default::default() }, &tx);
        let viewed: Vec<(&str, bool)> = st.files.iter().map(|f| (f.path.as_str(), f.viewed)).collect();
        assert_eq!(viewed, [("x.rs", true), ("y.rs", false)]);
    }

    /// GitHub rejects a mark on a path the PR does not have, so those never go
    /// to the API — the mark stands here and the push carries it over.
    #[test]
    fn marking_a_file_the_pr_does_not_have_stays_out_of_githubs_way() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.pr_paths = ["on_pr.rs".to_string()].into_iter().collect();
        st.files = vec![
            FileEntry { path: "on_pr.rs".into(), viewed: false },
            FileEntry { path: "local.rs".into(), viewed: false },
        ];
        st.tree = vec![
            TreeRow::File { index: 0, depth: 0, name: "on_pr.rs".into() },
            TreeRow::File { index: 1, depth: 0, name: "local.rs".into() },
        ];

        st.file_idx = 1;
        mark_viewed(&mut st, &tx);
        assert!(st.files[1].viewed, "the mark still lands");
        assert_eq!(st.viewed_by_path.get("local.rs"), Some(&true));
        assert!(rx.try_iter().next().is_none(), "and nothing was sent to GitHub");
        assert!(st.viewed_inflight.is_empty(), "so there is nothing to revert");

        st.file_idx = st
            .tree
            .iter()
            .position(|r| matches!(r, TreeRow::File { index: 0, .. }))
            .expect("on_pr.rs is in the tree");
        mark_viewed(&mut st, &tx);
        flush_marks(&mut st, &tx);
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(
            jobs.iter().any(|j| matches!(j, Job::MarkViewedBulk { paths, .. } if paths[..] == ["on_pr.rs"])),
            "a file the PR has goes to the API as before"
        );
    }

    /// A mark does not wait for the one before it: both go to the worker, and
    /// a refusal reverts only the mark it answers.
    #[test]
    fn marks_queue_while_one_is_in_flight() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.pr_paths = ["a.rs".to_string(), "b.rs".to_string()].into_iter().collect();
        st.files = vec![
            FileEntry { path: "a.rs".into(), viewed: false },
            FileEntry { path: "b.rs".into(), viewed: false },
        ];
        st.tree = vec![
            TreeRow::File { index: 0, depth: 0, name: "a.rs".into() },
            TreeRow::File { index: 1, depth: 0, name: "b.rs".into() },
        ];

        for i in 0..2 {
            st.file_idx = st
                .tree
                .iter()
                .position(|r| matches!(r, TreeRow::File { index, .. } if *index == i))
                .unwrap();
            mark_viewed(&mut st, &tx);
            flush_marks(&mut st, &tx);
        }
        assert_eq!(rx.try_iter().count(), 2);
        assert_eq!(st.viewed_inflight.len(), 2);

        apply_msg(&mut st, Msg::Error { kind: "viewed".into(), msg: "boom".into() }, &tx);
        assert!(!st.files[0].viewed, "the refused mark is reverted");
        assert!(st.files[1].viewed, "the queued mark stands");
        assert!(st.busy.contains("viewed"));

        apply_msg(&mut st, Msg::ViewedBulk { done: vec!["b.rs".into()], viewed: true, errs: vec![] }, &tx);
        assert!(st.files[1].viewed);
        assert!(!st.busy.contains("viewed"));
    }

    fn state_with_files(paths: &[&str]) -> State {
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.pr_paths = paths.iter().map(|p| p.to_string()).collect();
        st.files = paths.iter().map(|p| FileEntry { path: p.to_string(), viewed: false }).collect();
        tree::rebuild(&mut st);
        st
    }

    fn toggle(st: &mut State, tx: &Sender<Job>, path: &str) {
        st.file_idx = file_row(st, path).unwrap();
        mark_viewed(st, tx);
    }

    #[test]
    fn marks_in_a_burst_go_out_in_one_request_after_the_pause() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = state_with_files(&["a.rs", "b.rs", "c.rs"]);
        for path in ["a.rs", "b.rs", "c.rs", "c.rs"] {
            toggle(&mut st, &tx, path);
        }
        flush_due_marks(&mut st, &tx);
        assert!(rx.try_iter().next().is_none(), "the pause is not over");

        st.viewed_queue.as_mut().unwrap().due = Instant::now();
        flush_due_marks(&mut st, &tx);
        let sent: Vec<(Vec<String>, bool)> = rx
            .try_iter()
            .map(|j| match j {
                Job::MarkViewedBulk { paths, viewed, .. } => (paths, viewed),
                _ => panic!("only marks are sent"),
            })
            .collect();
        assert_eq!(sent, [(vec!["a.rs".into(), "b.rs".into()], true), (vec!["c.rs".into()], false)]);
    }

    #[test]
    fn an_answer_does_not_undo_a_newer_mark_that_waits() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = state_with_files(&["a.rs"]);
        toggle(&mut st, &tx, "a.rs");
        flush_marks(&mut st, &tx);
        toggle(&mut st, &tx, "a.rs");

        apply_msg(&mut st, Msg::ViewedBulk { done: vec!["a.rs".into()], viewed: true, errs: vec![] }, &tx);
        assert!(!st.files[0].viewed);
    }

    #[test]
    fn a_reload_sends_the_waiting_marks_first() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = state_with_files(&["a.rs"]);
        toggle(&mut st, &tx, "a.rs");
        reload_active(&mut st, &tx);
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(matches!(jobs[..], [Job::MarkViewedBulk { .. }, Job::LoadActive { .. }]));
    }

    /// A commit made in another window moves HEAD, and the next edits scan
    /// reads the PR again.
    #[test]
    fn an_outside_commit_reloads_the_pr() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.active_worktree = "/tmp/wt".into();
        let scan = |head: &str| Msg::Edits(crate::api::Edits { head: head.into(), ..Default::default() });

        apply_msg(&mut st, scan("aaa"), &tx);
        apply_msg(&mut st, scan("aaa"), &tx);
        assert_eq!(rx.try_iter().count(), 0, "the first scan and a same HEAD read nothing");

        apply_msg(&mut st, scan("bbb"), &tx);
        assert!(matches!(rx.try_iter().collect::<Vec<_>>()[..], [Job::LoadActive { .. }]));
    }

    /// git decides what is staged, so the jump waits for the reload the stage
    /// job sends back.
    #[test]
    fn staging_a_file_lands_on_the_next_unstaged_one() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_worktree = "/tmp/wt".into();
        st.edit_files = vec![edit("a.rs"), edit("b.rs")];
        crate::tree::rebuild_edits(&mut st);
        st.edit_idx = st
            .edit_tree
            .iter()
            .position(|r| matches!(r, TreeRow::File { index: 0, .. }))
            .expect("a.rs is in the tree");

        toggle_stage(&mut st, &tx);
        assert!(st.stage_advance, "the cursor moves once git confirms");

        apply_msg(
            &mut st,
            Msg::Edits(crate::api::Edits {
                files: vec![edit("a.rs"), edit("b.rs")],
                combined: Default::default(),
                unstaged: Default::default(),
                staged: ["a.rs".to_string()].into_iter().collect(),
                head: String::new(),
            }),
            &tx,
        );
        assert!(!st.stage_advance);
        assert!(
            matches!(st.edit_tree.get(st.edit_idx), Some(TreeRow::File { index: 1, .. })),
            "b.rs is what is left to stage"
        );
    }

    /// Unstaging says "not done after all", so the cursor stays put.
    #[test]
    fn unstaging_a_file_keeps_the_cursor_where_it_is() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_worktree = "/tmp/wt".into();
        st.edit_files = vec![edit("a.rs"), edit("b.rs")];
        st.staged_paths.insert("a.rs".into());
        crate::tree::rebuild_edits(&mut st);
        st.edit_idx = st
            .edit_tree
            .iter()
            .position(|r| matches!(r, TreeRow::File { index: 0, .. }))
            .expect("a.rs is in the tree");

        toggle_stage(&mut st, &tx);
        assert!(!st.stage_advance);
    }

    /// `space` reads as "done with this one": the cursor moves on the way `z`
    /// does, so a review walks the list with one key.
    #[test]
    fn marking_a_file_viewed_lands_on_the_next_unviewed_one() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.files = vec![
            FileEntry { path: "a.rs".into(), viewed: false },
            FileEntry { path: "b.rs".into(), viewed: true },
            FileEntry { path: "c.rs".into(), viewed: false },
        ];
        st.tree = vec![
            TreeRow::File { index: 0, depth: 0, name: "a.rs".into() },
            TreeRow::File { index: 1, depth: 0, name: "b.rs".into() },
            TreeRow::File { index: 2, depth: 0, name: "c.rs".into() },
        ];

        st.file_idx = 0;
        mark_viewed(&mut st, &tx);
        assert!(st.files[0].viewed);
        assert_eq!(st.file_idx, 2, "b.rs is already viewed, so it is skipped");
    }

    /// Unmarking says "not done after all", so the cursor stays on the file.
    #[test]
    fn unmarking_a_file_keeps_the_cursor_where_it_is() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.files = vec![
            FileEntry { path: "a.rs".into(), viewed: true },
            FileEntry { path: "b.rs".into(), viewed: false },
        ];
        st.tree = vec![
            TreeRow::File { index: 0, depth: 0, name: "a.rs".into() },
            TreeRow::File { index: 1, depth: 0, name: "b.rs".into() },
        ];

        st.file_idx = 0;
        mark_viewed(&mut st, &tx);
        assert!(!st.files[0].viewed);
        assert_eq!(st.file_idx, 0);
    }

    fn edit(path: &str) -> crate::models::EditEntry {
        crate::models::EditEntry {
            path: path.into(),
            kind: crate::models::EditKind::Modified,
        }
    }

    fn commit(oid: &str) -> crate::models::Commit {
        crate::models::Commit {
            oid: oid.into(),
            headline: "H".into(),
            body: String::new(),
            author: "a".into(),
            date: String::new(),
            pushed: true,
        }
    }

    /// Handed to Claude, the drafts have done their job — left pending they
    /// come back on every reload and ride along on the next real submission.
    #[test]
    fn local_drafts_are_cleared_once_they_are_claudes_job() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.local_mode = true;
        st.repo_owner = "o".into();
        st.repo_name = "n".into();
        st.pending = vec![comment("a.rs", 1), comment("b.rs", 2)];
        st.pending_idx = 1;

        clear_pending_comments(&mut st, &tx);
        assert!(st.pending.is_empty());
        assert_eq!(st.pending_idx, 0);
        assert_eq!(rx.try_iter().count(), 0, "a local store needs no API call");
    }

    fn archive_overlay(comments: Vec<PendingComment>) -> Overlay {
        let batch = crate::models::ArchiveBatch { at: 10, kind: "posted".into(), comments };
        Overlay::Archive { batches: vec![batch], idx: 0, scroll: 0 }
    }

    /// An archived comment carries the id of a comment that is gone. Restored
    /// locally it needs a fresh local id, or an edit would look for the old one.
    #[test]
    fn a_restored_batch_joins_the_local_drafts_under_new_ids() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.local_mode = true;
        st.repo_owner = "o".into();
        st.repo_name = "n".into();
        st.pending = vec![comment("a.rs", 1)];
        st.overlay = archive_overlay(vec![comment("b.rs", 2), comment("c.rs", 3)]);

        restore_archive_batch(&mut st, &tx);
        assert!(matches!(st.overlay, Overlay::None));
        let paths: Vec<&str> = st.pending.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, vec!["a.rs", "b.rs", "c.rs"]);
        assert!(st.pending[1].comment_id.starts_with("local-"), "{}", st.pending[1].comment_id);
        assert_eq!(rx.try_iter().count(), 0, "a local store needs no API call");
    }

    /// On GitHub the batch goes back through the API, as new comments.
    #[test]
    fn a_restored_batch_is_posted_to_the_pending_review() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.local_mode = false;
        st.overlay = archive_overlay(vec![comment("b.rs", 2), comment("c.rs", 3)]);

        restore_archive_batch(&mut st, &tx);
        assert!(matches!(st.overlay, Overlay::None));
        assert!(st.busy.contains("pending"));
        let jobs: Vec<Job> = rx.try_iter().collect();
        let [Job::RestorePending { number, comments, .. }] = jobs.as_slice() else {
            panic!("one restore job, got {}", jobs.len());
        };
        assert_eq!(*number, 7);
        assert_eq!(comments.len(), 2);
        assert!(comments.iter().all(|c| c.comment_id.is_empty()), "GitHub assigns the ids");
    }

    /// A GitHub-side draft is not ours to just forget: clearing the list alone
    /// would bring every one of them back on the next load.
    #[test]
    fn github_drafts_are_discarded_one_by_one() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.local_mode = false;
        st.pending = vec![comment("a.rs", 1), comment("b.rs", 2)];

        clear_pending_comments(&mut st, &tx);
        assert!(st.pending.is_empty());
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert_eq!(
            jobs.iter().filter(|j| matches!(j, Job::DiscardPending { .. })).count(),
            2,
            "one per draft"
        );
    }

    /// A commit made here is for the PR, and one sitting unpushed is one the
    /// reviewers cannot see.
    #[test]
    fn a_commit_is_pushed_as_soon_as_it_lands() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.active_worktree = "/tmp/wt".into();

        apply_msg(
            &mut st,
            Msg::EditsCommitted {
                status: "Committed 2 file(s)".into(),
                amended: false,
                committed: true,
            },
            &tx,
        );
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(
            jobs.iter().any(|j| matches!(j, Job::PushEdits { force: false, .. })),
            "plain, never forced"
        );
        assert!(
            jobs.iter().any(|j| matches!(j, Job::LoadActive { wt, .. } if wt == "/tmp/wt")),
            "the commit list and the range diff hold the change now"
        );
    }

    /// An amend rewrote what the remote has: that push asks first.
    #[test]
    fn an_amend_is_not_pushed_on_its_own() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.active_worktree = "/tmp/wt".into();

        apply_msg(
            &mut st,
            Msg::EditsCommitted {
                status: "Amended HEAD with 1 file(s)".into(),
                amended: true,
                committed: false,
            },
            &tx,
        );
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(!jobs.iter().any(|j| matches!(j, Job::PushEdits { .. })), "it waits for P");
        assert!(st.amended, "and P will ask about the lease");
    }

    /// Nothing committed, nothing to push.
    #[test]
    fn a_commit_that_found_nothing_pushes_nothing() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.active_worktree = "/tmp/wt".into();

        apply_msg(
            &mut st,
            Msg::EditsCommitted {
                status: "No local changes to commit".into(),
                amended: false,
                committed: false,
            },
            &tx,
        );
        assert!(!rx.try_iter().any(|j| matches!(j, Job::PushEdits { .. })));
    }

    /// Rewriting history is not something to do to a shared branch on the
    /// user's behalf, lease or no lease.
    #[test]
    fn pushing_an_amended_branch_asks_first() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.active_worktree = "/tmp/wt".into();
        st.amended = true;

        push_edits(&mut st, &tx);
        assert!(
            matches!(st.overlay, Overlay::Confirm { kind: ConfirmKind::ForcePush, .. }),
            "it asked instead of pushing"
        );
        assert_eq!(rx.try_iter().count(), 0, "and nothing was sent");

        confirm_action(&mut st, &tx);
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(
            jobs.iter().any(|j| matches!(j, Job::PushEdits { force: true, .. })),
            "confirming sends the forced push"
        );
    }

    #[test]
    fn an_ordinary_push_does_not_ask() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.active_worktree = "/tmp/wt".into();

        push_edits(&mut st, &tx);
        assert!(matches!(st.overlay, Overlay::None));
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(jobs.iter().any(|j| matches!(j, Job::PushEdits { force: false, .. })));
    }

    /// The flag belongs to the branch we amended; carried over, it would force
    /// the next PR's push.
    #[test]
    fn switching_prs_forgets_that_we_amended() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.amended = true;
        begin_open_local_pr(&mut st, &tx, pr(9));
        assert!(!st.amended);
    }

    /// `r` in the manager asks for this: the PR of the checkout, on its local
    /// changes, rather than the PR list two keypresses away.
    #[test]
    fn asking_for_the_edits_opens_the_checked_out_pr_first() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.prs = vec![pr(7)]; // the helper's default category is CheckedOut
        st.pending_open_edits = true;

        try_open_pending_edits(&mut st, &tx);
        assert_eq!(st.active_pr.as_ref().map(|p| p.number), Some(7));
        assert!(st.pending_open_edits, "the pane waits for the PR to land");
        assert_ne!(st.focus, Focus::Edits, "opening a PR takes the focus itself");
        assert!(rx.try_iter().count() > 0);

        // Once it has loaded, the focus moves. Opening the PR cleared the
        // panels, so the edits arrive again the way the reload brings them.
        st.busy.remove("active");
        st.edit_files = vec![edit("a.rs")];
        try_open_pending_edits(&mut st, &tx);
        assert_eq!(st.focus, Focus::Edits);
        assert!(!st.pending_open_edits);
    }

    /// A clean tree has no edits to show, and an empty pane is a keypress to
    /// leave: the files are what there is to look at.
    #[test]
    fn asking_for_the_edits_lands_on_the_files_when_there_are_none() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.pending_open_edits = true;

        try_open_pending_edits(&mut st, &tx);
        assert_eq!(st.focus, Focus::Files);
        assert!(!st.pending_open_edits);
    }

    /// Deciding on a list still being read would land on Files every time.
    #[test]
    fn the_landing_pane_waits_for_the_edits_to_load() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.pending_open_edits = true;
        st.busy.insert("edits".into());

        try_open_pending_edits(&mut st, &tx);
        assert!(st.pending_open_edits, "still waiting");

        st.busy.remove("edits");
        st.edit_files = vec![edit("a.rs")];
        try_open_pending_edits(&mut st, &tx);
        assert_eq!(st.focus, Focus::Edits);
    }

    /// A branch with no PR still has local changes, and that pane is about the
    /// checkout rather than about GitHub.
    #[test]
    fn the_edits_pane_opens_even_with_no_pr_for_the_branch() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        let mut other = pr(3);
        other.category = Category::Review;
        st.prs = vec![other];
        st.pending_open_edits = true;
        st.edit_files = vec![edit("a.rs")];

        try_open_pending_edits(&mut st, &tx);
        assert_eq!(st.focus, Focus::Edits);
        assert!(st.active_pr.is_none());
    }

    /// A request arrives with nothing open, since we start on the PR list.
    /// Without this it waits for the user to press Enter on a PR that is
    /// already the top of the list.
    #[test]
    fn a_request_opens_the_pr_of_the_branch_checked_out_here() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        let mut other = pr(3);
        other.category = Category::Review;
        let checked_out = pr(7); // the helper's default category
        st.prs = vec![other, checked_out];
        st.pending_open_commit = Some(vec!["abc".into()]);

        try_open_pending_commit(&mut st, &tx);
        assert_eq!(st.active_pr.as_ref().map(|p| p.number), Some(7), "the checked-out one");
        assert!(st.local_mode, "in place: this checkout is already on that branch");
        assert_eq!(
            st.pending_open_commit.as_deref(),
            Some(&["abc".to_string()][..]),
            "the request waits for it"
        );
        assert!(rx.try_iter().count() > 0, "and the load was submitted");
    }

    /// A branch with no PR has no commit list to select in; waiting for one
    /// that is never coming looks like the request was lost.
    #[test]
    fn a_request_on_a_branch_with_no_pr_says_so() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        let mut other = pr(3);
        other.category = Category::Review; // someone else's, not checked out here
        st.prs = vec![other];
        st.pending_open_commit = Some(vec!["abc".into()]);

        try_open_pending_commit(&mut st, &tx);
        assert!(st.pending_open_commit.is_none());
        assert!(st.status.contains("no open PR"), "{}", st.status);
    }

    /// The list arrives asynchronously, so "no checked-out PR yet" is not the
    /// same answer as "none exists".
    #[test]
    fn a_request_waits_while_the_pr_list_is_still_loading() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.busy.insert("prs".to_string());
        st.pending_open_commit = Some(vec!["abc".into()]);

        try_open_pending_commit(&mut st, &tx);
        assert_eq!(st.pending_open_commit.as_deref(), Some(&["abc".to_string()][..]));
        assert!(st.active_pr.is_none());
    }

    /// A range selected in the manager arrives whole, and reviewing it means
    /// reviewing all of it: taking only one of them was the bug.
    #[test]
    fn a_requested_range_selects_every_commit_in_it() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(1));
        st.commits = vec![commit("aaaaaaaaaaaa"), commit("bbbbbbbbbbbb"), commit("cccccccccccc")];
        st.pending_open_commit = Some(vec!["aaaaaaa".into(), "bbbbbbb".into()]);

        try_open_pending_commit(&mut st, &tx);
        assert_eq!(st.commit_selected.len(), 2, "both of them");
        assert!(st.commit_selected.contains("aaaaaaaaaaaa"));
        assert!(st.commit_selected.contains("bbbbbbbbbbbb"));
        assert_eq!(st.commit_idx, 0, "the cursor sits on the newest of the range");
    }

    /// The manager holds abbreviated hashes; we hold full oids.
    #[test]
    fn a_requested_commit_is_matched_on_its_short_hash() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(1));
        st.commits = vec![commit("aaaaaaaaaaaa"), commit("bbbbbbbbbbbb")];
        st.pending_open_commit = Some(vec!["bbbbbbb".into()]);

        try_open_pending_commit(&mut st, &tx);
        assert_eq!(st.commit_idx, 1);
        assert_eq!(st.focus, Focus::Commits);
        assert!(st.commit_selected.contains("bbbbbbbbbbbb"));
        assert!(st.commit_selected.len() == 1, "only the one asked for");
        assert!(st.pending_open_commit.is_none(), "the request is spent");
    }

    /// The request can arrive before the PR has loaded; dropping it then would
    /// make the caller's Enter do nothing at all.
    #[test]
    fn a_commit_request_waits_for_a_pr_to_load() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(7)); // opening; its commits have not arrived
        st.pending_open_commit = Some(vec!["abc".into()]);
        try_open_pending_commit(&mut st, &tx);
        assert_eq!(st.pending_open_commit.as_deref(), Some(&["abc".to_string()][..]), "waiting");
    }

    /// The commit list is what GitHub knows, which is what has been pushed. A
    /// commit made locally is still one this checkout can diff, so it is shown
    /// rather than refused.
    #[test]
    fn a_commit_the_pr_does_not_list_is_read_from_the_checkout() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(1));
        st.commits = vec![commit("aaaaaaaaaaaa")];
        st.pending_open_commit = Some(vec!["ffffff".into()]);

        try_open_pending_commit(&mut st, &tx);
        assert!(st.pending_open_commit.is_none(), "not retried forever");
        assert!(st.status.contains("not pushed yet"), "{}", st.status);
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(
            jobs.iter().any(|j| matches!(j, Job::LoadCommitDiff { first, last, .. }
                if first == "ffffff" && last == "ffffff")),
            "the diff was asked for from the checkout"
        );
    }

    #[test]
    fn the_whitespace_toggle_reloads_the_whole_pr_or_the_selected_range() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.active_pr = Some(pr(1));
        st.commits = vec![commit("aaaaaaaaaaaa"), commit("bbbbbbbbbbbb")];
        st.commit_selected = st.commits.iter().map(|c| c.oid.clone()).collect();

        toggle_whitespace(&mut st, &tx);
        assert!(st.ignore_whitespace);
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(jobs.iter().any(|j| matches!(j, Job::LoadActive { ignore_ws: true, .. })));

        st.busy.clear();
        st.commit_selected = ["bbbbbbbbbbbb".to_string()].into_iter().collect();
        toggle_whitespace(&mut st, &tx);
        assert!(!st.ignore_whitespace);
        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(jobs.iter().any(|j| matches!(j, Job::LoadCommitDiff { first, ignore_ws: false, .. }
            if first == "bbbbbbbbbbbb")));
    }

    /// A diff that shows every one of `paths`, which is what puts a file in
    /// the tree.
    fn diff_of(paths: &[&str]) -> std::collections::HashMap<String, Vec<String>> {
        paths.iter().map(|p| ((*p).to_string(), vec![])).collect()
    }

    #[test]
    fn merge_adds_edit_only_files_without_dups() {
        let mut st = State::default();
        st.pr_files = vec![
            FileEntry { path: "a.rs".into(), viewed: true },
            FileEntry { path: "b.rs".into(), viewed: false },
        ];
        st.diff_by_file = diff_of(&["a.rs", "b.rs"]);
        st.edit_files = vec![
            EditEntry { path: "b.rs".into(), kind: EditKind::Modified }, // already a PR file
            EditEntry { path: "new.rs".into(), kind: EditKind::Added },  // edit-only
        ];
        merge_edit_files_into_tree(&mut st);
        let paths: Vec<&str> = st.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"a.rs") && paths.contains(&"b.rs") && paths.contains(&"new.rs"));
        assert_eq!(st.files.iter().filter(|f| f.path == "b.rs").count(), 1, "no duplicate");
        // Existing PR files keep their viewed flag.
        assert!(st.files.iter().find(|f| f.path == "a.rs").unwrap().viewed);
    }

    /// Editing a file rebuilds this list, and a mark made during the session
    /// lives only in `viewed_by_path`: read from `pr_files` instead, every
    /// mark disappears the moment a file is touched.
    #[test]
    fn a_rebuild_keeps_the_marks_made_since_the_pr_loaded() {
        let mut st = State::default();
        st.pr_files = vec![
            FileEntry { path: "a.rs".into(), viewed: false },
            FileEntry { path: "b.rs".into(), viewed: true },
        ];
        st.diff_by_file = diff_of(&["a.rs", "b.rs"]);
        // Marked here, unmarked there, after the PR was loaded.
        st.viewed_by_path.insert("a.rs".into(), true);
        st.viewed_by_path.insert("b.rs".into(), false);
        st.edit_files = vec![EditEntry { path: "a.rs".into(), kind: EditKind::Modified }];

        merge_edit_files_into_tree(&mut st);
        let viewed = |p: &str| st.files.iter().find(|f| f.path == p).unwrap().viewed;
        assert!(viewed("a.rs"), "the mark survives the edit");
        assert!(!viewed("b.rs"), "and so does its removal");
    }

    /// A file the session has said nothing about keeps what GitHub said.
    #[test]
    fn a_rebuild_falls_back_to_what_the_pr_said() {
        let mut st = State::default();
        st.pr_files = vec![FileEntry { path: "a.rs".into(), viewed: true }];
        st.diff_by_file = diff_of(&["a.rs"]);
        merge_edit_files_into_tree(&mut st);
        assert!(st.files[0].viewed);
    }

    /// A rebase drops a file from the branch while the PR still lists it. Its
    /// row would open on an empty diff, so the tree leaves it out.
    #[test]
    fn a_pr_file_the_checkout_no_longer_changes_is_dropped() {
        let mut st = State::default();
        st.pr_files = vec![
            FileEntry { path: "kept.rs".into(), viewed: false },
            FileEntry { path: "dropped.rs".into(), viewed: true },
        ];
        st.diff_by_file = diff_of(&["kept.rs"]);
        st.edit_files = vec![EditEntry { path: "uncommitted.rs".into(), kind: EditKind::Added }];
        merge_edit_files_into_tree(&mut st);
        let paths: Vec<&str> = st.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["kept.rs", "uncommitted.rs"], "a pending edit stays, with no diff yet");
    }

    #[test]
    fn review_prompt_lists_each_comment() {
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.pending = vec![
            PendingComment {
                path: "x.rs".into(), body: "fix this".into(), line: 10,
                side: "RIGHT".into(), comment_id: String::new(),
                start_line: None, start_side: String::new(),
            },
            PendingComment {
                path: "y.rs".into(), body: "and that".into(), line: 5,
                side: "RIGHT".into(), comment_id: String::new(),
                start_line: Some(3), start_side: "RIGHT".into(),
            },
        ];
        let p = build_review_prompt(&st, "overall note");
        assert!(p.contains("#7"));
        assert!(p.contains("overall note"));
        assert!(p.contains("x.rs:10") && p.contains("fix this"));
        assert!(p.contains("y.rs:3-5") && p.contains("and that"));
    }

    /// A manager's chat runs outside the checkout, so the prompt names the
    /// worktree instead.
    #[test]
    fn review_prompt_names_the_worktree_to_a_manager() {
        let root = format!("/x/ghr-manager-{}/wt", std::process::id());
        let socket = crate::ipc::manager_socket_path(&root);
        let marker = crate::ipc::manager_marker_path(&root);
        let _ = std::fs::remove_file(&socket);
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        st.active_worktree = root.clone();
        assert!(build_review_prompt(&st, "").contains("Tu es dans son checkout."));
        std::fs::write(&marker, "").unwrap();
        let p = build_review_prompt(&st, "");
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_file(&socket);
        assert!(p.contains(&format!("travaille dans son worktree `{root}`")), "{p}");
        assert!(!p.contains("Tu es dans son checkout"), "{p}");
    }

    /// The prompt shows the commented lines and a few around them, never the
    /// whole hunk.
    #[test]
    fn review_prompt_trims_the_hunk_around_the_comment() {
        let mut st = State::default();
        st.active_pr = Some(pr(7));
        let lines: Vec<String> = std::iter::once("@@ -1,20 +1,20 @@".to_string())
            .chain((1..=20).map(|i| format!(" line{i}")))
            .collect();
        let info: Vec<(Option<i64>, Option<i64>)> =
            std::iter::once((None, None)).chain((1..=20).map(|i| (Some(i), Some(i)))).collect();
        st.diff_by_file.insert("x.rs".into(), lines);
        st.info_by_file.insert("x.rs".into(), info);
        st.hunks_by_file.insert("x.rs".into(), vec![(0, 21)]);
        st.pending = vec![
            PendingComment {
                path: "x.rs".into(), body: "fix".into(), line: 10,
                side: "RIGHT".into(), comment_id: String::new(),
                start_line: None, start_side: String::new(),
            },
            PendingComment {
                path: "x.rs".into(), body: "range".into(), line: 16,
                side: "RIGHT".into(), comment_id: String::new(),
                start_line: Some(14), start_side: "RIGHT".into(),
            },
        ];
        let p = build_review_prompt(&st, "");
        let first = p.split("### ").nth(1).unwrap();
        assert!(first.contains(" line7\n") && first.contains(" line13\n"));
        assert!(!first.contains(" line6\n") && !first.contains(" line14\n"));
        assert!(!first.contains("@@"));
        let second = p.split("### ").nth(2).unwrap();
        assert!(second.contains(" line11\n") && second.contains(" line19\n"));
        assert!(!second.contains(" line10\n") && !second.contains(" line20\n"));
    }

    /// The socket hands us a path; finding its row is what turns that into a
    /// selection, and a directory row must never be taken for a file.
    #[test]
    fn a_pending_file_is_found_by_its_path() {
        let mut st = State::default();
        st.edit_files = vec![
            EditEntry { path: "src/a.rs".into(), kind: EditKind::Modified },
            EditEntry { path: "src/b.rs".into(), kind: EditKind::Added },
        ];
        st.edit_tree = vec![
            TreeRow::Dir { depth: 0, name: "src".into(), path: "src".into(), collapsed: false },
            TreeRow::File { depth: 1, name: "a.rs".into(), index: 0 },
            TreeRow::File { depth: 1, name: "b.rs".into(), index: 1 },
        ];
        assert_eq!(find_edit_row(&st, "src/a.rs"), Some(1));
        assert_eq!(find_edit_row(&st, "src/b.rs"), Some(2));
        assert_eq!(find_edit_row(&st, "src"), None, "a directory is not a file");
        assert_eq!(find_edit_row(&st, "src/missing.rs"), None);
    }

    /// A file with no uncommitted changes clears the request rather than
    /// retrying every frame forever.
    #[test]
    fn a_file_that_is_not_modified_clears_the_request() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.edit_files = vec![EditEntry { path: "src/a.rs".into(), kind: EditKind::Modified }];
        st.edit_tree = vec![TreeRow::File { depth: 0, name: "a.rs".into(), index: 0 }];
        st.pending_open_file = Some("src/untouched.rs".into());

        try_open_pending_file(&mut st, &tx);
        assert!(st.pending_open_file.is_none(), "it gave up rather than looping");
        assert!(st.status.contains("no uncommitted changes"), "{}", st.status);
    }

    /// Arriving before the list has loaded must hold the request, not drop it.
    #[test]
    fn a_request_that_arrives_early_is_held() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut st = State::default();
        st.pending_open_file = Some("src/a.rs".into());
        try_open_pending_file(&mut st, &tx);
        assert_eq!(st.pending_open_file.as_deref(), Some("src/a.rs"), "still waiting");
    }
}
