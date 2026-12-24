//! Background worker: runs blocking `gh`/`git` jobs off the UI thread.
//!
//! The UI sends [`Job`]s and receives [`Msg`]s over channels;
//! [`crate::controller`] owns the meaning of both.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender};

use serde_json::Value;

use crate::api;
use crate::models::{Commit, CommitKind, FileEntry, LineInfo, PendingComment, Pr, ReviewThread};

type Diff = HashMap<String, Vec<String>>;
type Info = HashMap<String, Vec<LineInfo>>;

pub enum Job {
    LoadPrs { repo_root: String },
    LoadPr(i64),
    LoadBranch { repo_root: String, owner: String, name: String, branch: String },
    /// `wt` is the checkout under review: the worktree the PR was opened in.
    LoadActive { wt: String, owner: String, name: String, login: String, number: Option<i64>, local: bool, ignore_ws: bool },
    /// `history`: the commits are a branch's first-parent history, see [`api::load_history_range`].
    LoadCommitDiff { wt: String, first: String, last: String, ignore_ws: bool, history: bool },
    /// The file contents the diff's `index` lines name, for highlighting.
    LoadBlobs { wt: String, hashes: Vec<String> },
    OpenPr { repo_root: String, owner: String, name: String, number: i64, head: String },
    OpenBranch { repo_root: String, owner: String, name: String, number: i64, branch: String },
    /// The [`Job::LoadActive`] of a branch: git alone, and comments kept locally.
    LoadBranchActive { wt: String, repo_root: String, owner: String, name: String, number: i64, ignore_ws: bool },
    MarkViewed { pr_id: String, path: String, viewed: bool },
    MarkViewedBulk { pr_id: String, paths: Vec<String>, viewed: bool },
    LoadPrDetails(i64),
    AddPending { owner: String, name: String, number: i64, login: String, pr_id: String, comment: PendingComment },
    DiscardPending { owner: String, name: String, number: i64, login: String, comment_id: String },
    /// Delete `comments` from the pending review. A comment can still lack its
    /// id when its add is in flight, so the worker matches it by its content
    /// once the adds before it are done.
    DiscardSent { owner: String, name: String, number: i64, login: String, comments: Vec<PendingComment> },
    EditPending { owner: String, name: String, number: i64, login: String, comment_id: String, body: String },
    /// Put archived comments back on the pending review.
    RestorePending { owner: String, name: String, number: i64, login: String, pr_id: String, comments: Vec<PendingComment> },
    SubmitReview { owner: String, name: String, number: i64, login: String, pr_id: String, event: String, body: String },
    PostLocalReview {
        owner: String,
        name: String,
        number: i64,
        login: String,
        pr_id: String,
        comments: Vec<PendingComment>,
        event: String,
        body: String,
    },
    LoadEdits { wt: String },
    DiscardEdit { wt: String, path: String, added: bool },
    /// Stage or unstage whole `paths`.
    Stage { wt: String, paths: Vec<String>, unstage: bool },
    CommitEdits { wt: String, message: String, paths: Vec<String>, kind: CommitKind },
    /// Undo one hunk of a local diff.
    RevertHunk { wt: String, patch: String, staged: bool },
    PushEdits {
        wt: String,
        repo_root: String,
        owner: String,
        name: String,
        branch: String,
        pr_id: String,
        force: bool,
        viewed: Vec<String>,
    },
    /// Bring the worktree to the remote head: a fast-forward, or with `hard` a
    /// reset that drops the local commits and edits.
    SyncHead { wt: String, repo_root: String, owner: String, name: String, src: String, hard: bool },
    CheckoutLocal { dir: String, owner: String, name: String, number: i64 },
    /// Ask Claude which change blocks are mechanical. It runs on its own
    /// threads, because a model call is slow and the other jobs must not wait.
    ClassifyMechanical { files: Vec<crate::mechanical::FileDiff> },
    Quit,
}

pub enum Msg {
    Prs(Vec<Pr>),
    ExtraPr(Pr),
    Active {
        number: Option<i64>,
        pr_id: String,
        files: Vec<FileEntry>,
        diff: Diff,
        info: Info,
        pending: Vec<PendingComment>,
        /// Unresolved review threads, from any author.
        threads: Vec<ReviewThread>,
        commits: Vec<Commit>,
        /// Paths GitHub's viewed state can no longer speak for, because a
        /// commit it does not have changes them.
        stale_viewed: std::collections::HashSet<String>,
        /// The commits are the recent history of a branch, not its own work,
        /// so the review starts on the newest one alone.
        history: bool,
    },
    CommitDiff { diff: Diff, info: Info },
    Blobs(crate::syntax::Blobs),
    /// Rows a file view's colors were asked for, as the highlighter finishes them.
    Painted(crate::syntax::Painting),
    PrOpened { number: i64, path: String },
    ViewedOk { paths: Vec<String>, viewed: bool },
    ViewedBulk { done: Vec<String>, viewed: bool, errs: usize },
    PrDetails { number: i64, data: Value },
    PendingList { pending: Vec<PendingComment>, status: String },
    ReviewSubmitted(String),
    /// The PR refused part of a local review, so the review stays unsubmitted
    /// and the refused comments stay pending.
    ReviewHeld { kept: Vec<PendingComment>, posted: usize, reasons: Vec<String>, archive: String, submitted: bool },
    Edits(api::Edits),
    EditsCommitted { status: String, amended: bool, committed: bool },
    /// One line of a running commit's hook output.
    HookLine(String),
    /// The hooks rejected the commit; nothing was committed.
    HooksFailed { status: String },
    /// Verdicts for some of the asked files. `keys` are the files this answer
    /// closes, with or without a verdict.
    Mechanical { keys: Vec<u64>, verdicts: crate::mechanical::Verdicts, error: Option<String> },
    /// Generic "job done" notice: clears `kind` from busy and shows `msg`.
    Done { kind: String, msg: String },
    Error { kind: String, msg: String },
}

/// The "busy" tag a job kind drives, for spinner display.
pub fn job_tag(job: &Job) -> &'static str {
    match job {
        Job::LoadPrs { .. } => "prs",
        Job::LoadPr(_) | Job::LoadBranch { .. } => "pr",
        Job::LoadActive { .. } | Job::LoadBranchActive { .. } => "active",
        Job::LoadCommitDiff { .. } => "commitdiff",
        Job::LoadBlobs { .. } => "blobs",
        Job::OpenPr { .. } | Job::OpenBranch { .. } => "worktree",
        Job::MarkViewed { .. } | Job::MarkViewedBulk { .. } => "viewed",
        Job::LoadPrDetails(_) => "details",
        Job::AddPending { .. } | Job::DiscardPending { .. } | Job::EditPending { .. } => "pending",
        Job::DiscardSent { .. } => "pending",
        Job::RestorePending { .. } => "pending",
        Job::SubmitReview { .. } | Job::PostLocalReview { .. } => "review",
        Job::LoadEdits { .. } | Job::DiscardEdit { .. } | Job::Stage { .. } => "edits",
        Job::RevertHunk { .. } => "edits",
        Job::CommitEdits { .. } => "editcommit",
        Job::PushEdits { .. } => "editpush",
        Job::SyncHead { .. } => "editsync",
        Job::CheckoutLocal { .. } => "checkout",
        Job::ClassifyMechanical { .. } => "mechanical",
        Job::Quit => "",
    }
}

fn run(job: &Job, tx: &Sender<Msg>) -> anyhow::Result<Msg> {
    Ok(match job {
        Job::LoadPrs { repo_root } => Msg::Prs(api::load_prs(repo_root)?),
        Job::LoadPr(number) => Msg::ExtraPr(api::load_pr(*number)?),
        Job::LoadBranch { repo_root, owner, name, branch } => {
            Msg::ExtraPr(api::load_branch(repo_root, owner, name, branch)?)
        }
        Job::LoadActive { wt, owner, name, login, number, local, ignore_ws } => match number {
            None => Msg::Active {
                number: None,
                pr_id: String::new(),
                files: vec![],
                diff: HashMap::new(),
                info: HashMap::new(),
                pending: vec![],
                threads: vec![],
                commits: vec![],
                stale_viewed: HashSet::new(),
                history: false,
            },
            Some(n) => {
                let (pr_id, files) = api::load_files(owner, name, *n)?;
                let commits = api::load_commits(wt, *n).unwrap_or_default();
                let (diff, info) = if let (Some(oldest), Some(newest)) = (commits.last(), commits.first()) {
                    api::load_diff_range(wt, &oldest.oid, &newest.oid, *ignore_ws)?
                } else {
                    api::load_diff(*n)?
                };
                // Only the local list holds commits no remote has, and only
                // then can what we show differ from what the PR has. It costs
                // a second diff fetch, so it is not asked for otherwise.
                let stale_viewed = if commits.iter().any(|c| !c.pushed) {
                    // GitHub's diff keeps the whitespace, so the comparison needs it too.
                    match (*ignore_ws, commits.last(), commits.first()) {
                        (true, Some(oldest), Some(newest)) => {
                            let (full, _) = api::load_diff_range(wt, &oldest.oid, &newest.oid, false)?;
                            api::diverged_from_pr(&full, *n)
                        }
                        _ => api::diverged_from_pr(&diff, *n),
                    }
                } else {
                    HashSet::new()
                };
                // Local mode: comments live in a local store, not on the PR.
                let pending = if *local {
                    api::load_local_comments(owner, name, *n)
                } else if login.is_empty() {
                    vec![]
                } else {
                    api::load_pending_comments(owner, name, *n, login).unwrap_or_default()
                };
                // The threads of a local review still come from the PR: they
                // are what other people said, not our own draft.
                let threads = api::load_review_threads(owner, name, *n, login).unwrap_or_default();
                Msg::Active {
                    number: Some(*n),
                    pr_id,
                    files,
                    diff,
                    info,
                    pending,
                    threads,
                    commits,
                    stale_viewed,
                    history: false,
                }
            }
        },
        Job::LoadBranchActive { wt, repo_root, owner, name, number, ignore_ws } => {
            let (commits, history) = api::branch_commits(wt, repo_root, owner, name)?;
            let oldest = if history { commits.first() } else { commits.last() };
            let (diff, info) = match (oldest, commits.first()) {
                (Some(oldest), Some(newest)) if history => api::load_history_range(wt, &oldest.oid, &newest.oid, *ignore_ws)?,
                (Some(oldest), Some(newest)) => api::load_diff_range(wt, &oldest.oid, &newest.oid, *ignore_ws)?,
                _ => (HashMap::new(), HashMap::new()),
            };
            Msg::Active {
                number: Some(*number),
                pr_id: String::new(),
                files: vec![],
                diff,
                info,
                pending: api::load_local_comments(owner, name, *number),
                threads: vec![],
                commits,
                stale_viewed: HashSet::new(),
                history,
            }
        }
        Job::LoadBlobs { wt, hashes } => Msg::Blobs(api::load_blobs(wt, hashes)?),
        Job::LoadCommitDiff { wt, first, last, ignore_ws, history } => {
            let (diff, info) = if *history {
                api::load_history_range(wt, first, last, *ignore_ws)?
            } else {
                api::load_diff_range(wt, first, last, *ignore_ws)?
            };
            Msg::CommitDiff { diff, info }
        }
        Job::OpenPr { repo_root, owner, name, number, head } => {
            let path = api::open_pr_worktree(repo_root, owner, name, *number, head)?;
            Msg::PrOpened { number: *number, path }
        }
        Job::OpenBranch { repo_root, owner, name, number, branch } => {
            let path = api::open_branch_worktree(repo_root, owner, name, branch)?;
            Msg::PrOpened { number: *number, path }
        }
        Job::MarkViewed { pr_id, path, viewed } => {
            api::mark_viewed_api(pr_id, path, *viewed)?;
            Msg::ViewedOk { paths: vec![path.clone()], viewed: *viewed }
        }
        Job::MarkViewedBulk { pr_id, paths, viewed } => {
            let (done, errs) = api::mark_viewed_bulk_api(pr_id, paths, *viewed);
            Msg::ViewedBulk { done, viewed: *viewed, errs: errs.len() }
        }
        Job::LoadPrDetails(n) => Msg::PrDetails { number: *n, data: api::load_pr_details(*n)? },
        Job::AddPending { owner, name, number, login, pr_id, comment } => {
            let placed = api::add_pending_comment_api(owner, name, *number, login, pr_id, comment)?;
            let pending = api::load_pending_comments(owner, name, *number, login)?;
            let status = if placed {
                "Comment added to pending review".into()
            } else {
                // The reload drops it, so the archive is all that is left of it.
                let archive = api::archive_comments(owner, name, *number, "refused", std::slice::from_ref(comment));
                format!(
                    "GitHub rejected the comment on {}:{} — that line isn't part of the diff · kept in {}",
                    comment.path,
                    comment.line,
                    archive.display()
                )
            };
            Msg::PendingList { pending, status }
        }
        Job::DiscardPending { owner, name, number, login, comment_id } => {
            if !comment_id.is_empty() {
                api::delete_pending_comment_api(comment_id)?;
            }
            let pending = api::load_pending_comments(owner, name, *number, login)?;
            Msg::PendingList { pending, status: "Discarded pending comment".into() }
        }
        Job::DiscardSent { owner, name, number, login, comments } => {
            let same = |a: &PendingComment, b: &PendingComment| {
                (!a.comment_id.is_empty() && a.comment_id == b.comment_id)
                    || (a.path == b.path && a.line == b.line && a.body == b.body)
            };
            let on_github = api::load_pending_comments(owner, name, *number, login)?;
            for c in on_github.iter().filter(|g| comments.iter().any(|c| same(c, g))) {
                api::delete_pending_comment_api(&c.comment_id)?;
            }
            let pending = api::load_pending_comments(owner, name, *number, login)?;
            Msg::PendingList { pending, status: format!("Removed {} sent comment(s) from the pending review", comments.len()) }
        }
        Job::EditPending { owner, name, number, login, comment_id, body } => {
            api::update_pending_comment_api(comment_id, body)?;
            let pending = api::load_pending_comments(owner, name, *number, login)?;
            Msg::PendingList { pending, status: "Comment updated".into() }
        }
        Job::RestorePending { owner, name, number, login, pr_id, comments } => {
            let review_id = api::ensure_pending_review(owner, name, *number, login, pr_id)?;
            let (posted, refused) = api::post_review_comments(&review_id, comments);
            let pending = api::load_pending_comments(owner, name, *number, login)?;
            let status = if refused.is_empty() {
                format!("Restored {} comment(s) to the pending review", posted.len())
            } else {
                let kept: Vec<PendingComment> = refused.iter().map(|(c, _)| c.clone()).collect();
                let archive = api::archive_comments(owner, name, *number, "refused", &kept);
                format!(
                    "Restored {} comment(s), GitHub refused {} — kept in {}",
                    posted.len(),
                    refused.len(),
                    archive.display()
                )
            };
            Msg::PendingList { pending, status }
        }
        Job::SubmitReview { owner, name, number, login, pr_id, event, body } => {
            api::submit_review_api(owner, name, *number, login, pr_id, event, body)?;
            Msg::ReviewSubmitted(event.clone())
        }
        Job::PostLocalReview { owner, name, number, login, pr_id, comments, event, body } => {
            // One read of the review id for the whole batch: two reads of it
            // can each create a review, and the comments then split in two.
            let review_id = api::ensure_pending_review(owner, name, *number, login, pr_id)?;
            let (posted, refused) = api::post_review_comments(&review_id, comments);
            api::archive_comments(owner, name, *number, "posted", &posted);
            let kept: Vec<PendingComment> = refused.iter().map(|(c, _)| c.clone()).collect();
            // The posted ones leave the store and the pane before the submit:
            // GitHub holds them in the review, so a submit that fails must not
            // send them a second time.
            api::save_local_comments(owner, name, *number, &kept);
            if !kept.is_empty() {
                let archive = api::archive_comments(owner, name, *number, "refused", &kept);
                return Ok(Msg::ReviewHeld {
                    kept,
                    posted: posted.len(),
                    reasons: refused
                        .iter()
                        .map(|(c, why)| format!("{}:{} — {why}", c.path, c.line))
                        .collect(),
                    archive: archive.display().to_string(),
                    submitted: false,
                });
            }
            let _ = tx.send(Msg::PendingList {
                pending: Vec::new(),
                status: format!("Posted {} comment(s), submitting…", posted.len()),
            });
            api::submit_review_retry(&review_id, event, body)?;
            // The review can go out lighter than it left: read it back.
            let lost = api::comments_dropped(&review_id, &posted);
            if !lost.is_empty() {
                let archive = api::archive_comments(owner, name, *number, "dropped", &lost);
                api::save_local_comments(owner, name, *number, &lost);
                return Ok(Msg::ReviewHeld {
                    posted: posted.len() - lost.len(),
                    reasons: lost
                        .iter()
                        .map(|c| format!("{}:{} — that line is outside the PR diff", c.path, c.line))
                        .collect(),
                    kept: lost,
                    archive: archive.display().to_string(),
                    submitted: true,
                });
            }
            Msg::ReviewSubmitted(event.clone())
        }
        Job::LoadEdits { wt } => Msg::Edits(api::load_edits(wt)),
        Job::DiscardEdit { wt, path, added } => {
            api::discard_edit(wt, path, *added)?;
            Msg::Edits(api::load_edits(wt))
        }
        Job::RevertHunk { wt, patch, staged } => {
            // A staged hunk has to leave the index *and* the working tree, or
            // reverting it would only unstage it and the change would still be
            // on disk. An unstaged one exists only on disk.
            let target =
                if *staged { api::PatchTarget::Both } else { api::PatchTarget::Worktree };
            api::apply_patch(wt, patch, true, target)?;
            Msg::Edits(api::load_edits(wt))
        }
        Job::Stage { wt, paths, unstage } => {
            api::stage_paths(wt, paths, *unstage)?;
            Msg::Edits(api::load_edits(wt))
        }
        Job::CommitEdits { wt, message, paths, kind } => {
            // Streamed rather than returned: hook output is worth reading while
            // it happens, and a slow hook with a blank window looks like a hang.
            let out = tx.clone();
            let mut on_line = |line: String| {
                let _ = out.send(Msg::HookLine(line));
            };
            let done = api::commit_edit_files(wt, message, paths, *kind, &mut on_line)?;
            if !done.ok {
                Msg::HooksFailed { status: format!("{} rejected by the hooks", kind.verb()) }
            } else if done.files > 0 || *kind == CommitKind::Amend {
                let status = match (kind, done.files) {
                    (CommitKind::Amend, 0) => "Reworded HEAD".to_string(),
                    (CommitKind::Amend, n) => format!("Amended HEAD with {n} file(s)"),
                    (_, n) => format!("Committed {n} file(s)"),
                };
                Msg::EditsCommitted {
                    status,
                    amended: *kind == CommitKind::Amend,
                    // An amend rewrote what the remote has, so it is not a
                    // plain push and not something to do unasked.
                    committed: *kind != CommitKind::Amend,
                }
            } else {
                Msg::EditsCommitted {
                    status: "No local changes to commit".into(),
                    amended: false,
                    committed: false,
                }
            }
        }
        Job::PushEdits { wt, repo_root, owner, name, branch, pr_id, viewed, force } => {
            let remote = api::base_remote(repo_root, owner, name);
            // Old remote tip → the files this push changes (to re-mark as viewed).
            let old = api::remote_branch_sha(wt, &remote, branch);
            let mut msg = api::push_edits(wt, &remote, branch, *force)?;
            if let Some(old_sha) = old {
                let changed = api::changed_files_since(wt, &old_sha);
                let remark: Vec<String> = changed.into_iter().filter(|p| viewed.contains(p)).collect();
                if !pr_id.is_empty() && !remark.is_empty() {
                    let (done, _errs) = api::mark_viewed_bulk_api(pr_id, &remark, true);
                    msg = format!("{msg} · re-marked {} viewed", done.len());
                }
            }
            Msg::Done { kind: "editpush".into(), msg }
        }
        Job::SyncHead { wt, repo_root, owner, name, src, hard } => {
            let remote = api::base_remote(repo_root, owner, name);
            let msg = if *hard { api::reset_head(wt, &remote, src)? } else { api::pull_head(wt, &remote, src)? };
            Msg::Done { kind: "editsync".into(), msg }
        }
        Job::CheckoutLocal { dir, owner, name, number } => {
            let msg = api::checkout_pr_local(dir, owner, name, *number)?;
            Msg::Done { kind: "checkout".into(), msg }
        }
        Job::ClassifyMechanical { .. } | Job::Quit => unreachable!(),
    })
}

fn classify_mechanical(files: Vec<crate::mechanical::FileDiff>, tx: &Sender<Msg>) {
    let (batches, too_big) = crate::mechanical::batches(files);
    if !too_big.is_empty() {
        let keys = too_big.iter().map(|f| f.key).collect();
        let verdicts = crate::mechanical::keep_whole(&too_big);
        let _ = tx.send(Msg::Mechanical { keys, verdicts, error: None });
    }
    for batch in batches {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let keys = batch.iter().map(|f| f.key).collect();
            let msg = match crate::mechanical::classify(&batch) {
                Ok(verdicts) => Msg::Mechanical { keys, verdicts, error: None },
                Err(e) => Msg::Mechanical { keys, verdicts: Default::default(), error: Some(format!("{e:#}")) },
            };
            let _ = tx.send(msg);
        });
    }
}

pub fn worker_loop(rx: Receiver<Job>, tx: Sender<Msg>) {
    while let Ok(job) = rx.recv() {
        if matches!(job, Job::Quit) {
            return;
        }
        if let Job::ClassifyMechanical { files } = job {
            classify_mechanical(files, &tx);
            continue;
        }
        let tag = job_tag(&job).to_string();
        match run(&job, &tx) {
            Ok(msg) => {
                let _ = tx.send(msg);
            }
            Err(e) => {
                let _ = tx.send(Msg::Error { kind: tag, msg: format!("{e:#}") });
            }
        }
    }
}
