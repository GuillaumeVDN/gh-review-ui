//! Domain data types and the central [`State`].

use std::collections::{HashMap, HashSet};

use crate::textbuffer::TextArea;

/// (old_line_no, new_line_no) for a diff row; `None` where the row doesn't
/// exist on that side.
pub type LineInfo = (Option<i64>, Option<i64>);
/// A hunk/block range into a file's diff-line list: `[start, end)`.
pub type Range = (usize, usize);
/// Per-file diff lines / line info / change blocks.
pub type DiffMap = HashMap<String, Vec<String>>;
pub type InfoMap = HashMap<String, Vec<LineInfo>>;
pub type HunkMap = HashMap<String, Vec<Range>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    /// The PR currently checked out in the local repo (reviewed in-place).
    CheckedOut,
    Review,
    Mine,
    /// Opened by number: none of the searches lists it.
    Other,
    /// A branch opened by name. It has no PR: `number` is [`Pr::branch_number`]
    /// and `head` is the branch.
    Branch,
}

#[derive(Clone, Debug)]
pub struct Pr {
    pub number: i64,
    pub title: String,
    pub head: String,
    pub author: String,
    pub node_id: String,
    pub category: Category,
    pub created_at: String,
    pub updated_at: String,
}

impl Pr {
    pub fn is_branch(&self) -> bool {
        self.category == Category::Branch
    }

    /// The name the panes show: `#123`, or the branch.
    pub fn label(&self) -> String {
        if self.is_branch() { self.head.clone() } else { format!("#{}", self.number) }
    }

    /// A stable, negative stand-in for the PR number of `branch`. The local
    /// stores key on it, so it must not change between sessions or builds.
    pub fn branch_number(branch: &str) -> i64 {
        let h = crate::seen::fnv(&[branch]);
        -((h >> 2) as i64) - 1
    }
}

#[derive(Clone, Debug)]
pub struct Commit {
    pub oid: String,
    pub headline: String,
    pub body: String,
    pub author: String,
    pub date: String,
    /// Whether the commit is on a remote. A local one is still rewritable, and
    /// is invisible to anyone reading the PR on GitHub.
    pub pushed: bool,
}

impl Commit {
    pub fn short(&self) -> &str {
        let n = self.oid.len().min(7);
        &self.oid[..n]
    }
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: String,
    pub viewed: bool,
}

/// Viewed marks that wait for a pause in the marking, so that one request
/// carries them all.
#[derive(Debug, Clone)]
pub struct QueuedMarks {
    pub pr_id: String,
    pub target_by_path: std::collections::BTreeMap<String, bool>,
    pub due: std::time::Instant,
}

/// The kind of local worktree change for a [`EditEntry`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EditKind {
    Added,
    Deleted,
    Modified,
}

impl EditKind {
    pub fn sigil(self) -> &'static str {
        match self {
            EditKind::Added => "A",
            EditKind::Deleted => "D",
            EditKind::Modified => "M",
        }
    }
}

/// A file changed locally in the PR worktree (vs the checked-out PR head).
#[derive(Clone, Debug)]
pub struct EditEntry {
    pub path: String,
    pub kind: EditKind,
}

/// How much of a locally-changed file sits in the git index — the [4] pane's
/// equivalent of the Files pane's "viewed" mark.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StageState {
    Unstaged,
    /// Some hunks staged, some not (the [0] pane splits into two columns).
    Partial,
    Staged,
}

impl StageState {
    pub fn mark(self) -> &'static str {
        match self {
            StageState::Unstaged => " ",
            StageState::Partial => "~",
            StageState::Staged => "✔",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PendingComment {
    pub path: String,
    pub body: String,
    pub line: i64,
    pub side: String, // "RIGHT" | "LEFT"
    pub comment_id: String,
    pub start_line: Option<i64>,
    pub start_side: String,
}

/// The comments one submit, refusal, or hand-off wrote to the PR's archive.
#[derive(Clone, Debug)]
pub struct ArchiveBatch {
    /// Seconds since the epoch when the batch was archived.
    pub at: i64,
    /// Why it was archived: `posted`, `refused`, `dropped`, or `claude`.
    pub kind: String,
    pub comments: Vec<PendingComment>,
}

/// One comment inside a GitHub review thread.
#[derive(Clone, Debug)]
pub struct ThreadComment {
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub url: String,
}

/// An unresolved review thread on the active PR, shown read-only in the diff.
#[derive(Clone, Debug)]
pub struct ReviewThread {
    pub id: String,
    pub path: String,
    /// Where the thread anchors on the current diff. `None` for an outdated
    /// thread the diff no longer holds a line for.
    pub line: Option<i64>,
    pub start_line: Option<i64>,
    pub side: String, // "RIGHT" | "LEFT"
    pub start_side: String,
    pub outdated: bool,
    /// The line the thread was written on, for a thread with no anchor.
    pub original_line: Option<i64>,
    pub comments: Vec<ThreadComment>,
}

impl ReviewThread {
    /// The web page of the thread: its first comment's own URL.
    pub fn url(&self) -> &str {
        self.comments.first().map_or("", |c| c.url.as_str())
    }
}

/// A tree row for the Files pane.
#[derive(Clone, Debug)]
pub enum TreeRow {
    Dir { depth: usize, name: String, path: String, collapsed: bool },
    File { depth: usize, name: String, index: usize },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Prs,
    Commits,
    Files,
    Edits,
    Pending,
}

/// Tab-cycle order (matches top-to-bottom pane layout).
pub const FOCUS_ORDER: [Focus; 5] = [Focus::Prs, Focus::Commits, Focus::Files, Focus::Edits, Focus::Pending];

impl Focus {
    pub fn next(self) -> Focus {
        let i = FOCUS_ORDER.iter().position(|&f| f == self).unwrap_or(0);
        FOCUS_ORDER[(i + 1) % FOCUS_ORDER.len()]
    }
    pub fn prev(self) -> Focus {
        let i = FOCUS_ORDER.iter().position(|&f| f == self).unwrap_or(0);
        FOCUS_ORDER[(i + FOCUS_ORDER.len() - 1) % FOCUS_ORDER.len()]
    }
    pub fn from_digit(d: char) -> Option<Focus> {
        match d {
            '1' => Some(Focus::Prs),
            '2' => Some(Focus::Commits),
            '3' => Some(Focus::Files),
            '4' => Some(Focus::Edits),
            '5' => Some(Focus::Pending),
            _ => None,
        }
    }
}

/// The submit dialog's choices, in display order. `CLAUDE` hands the comments to
/// a local Claude; the others post to the PR and submit the review with that event.
pub const SUBMIT_CHOICES: [(&str, &str); 4] = [
    ("CLAUDE", "Send to Claude"),
    ("COMMENT", "Comment"),
    ("REQUEST_CHANGES", "Request changes"),
    ("APPROVE", "Approve"),
];

/// A modal overlay drawn on top of the panes and owning keyboard input.
#[derive(Clone, Debug)]
pub enum Overlay {
    None,
    /// New comment on the picked line/range.
    Comment {
        ta: TextArea,
        path: String,
        line: i64,
        side: String,
        start_line: Option<i64>,
        start_side: String,
    },
    /// Edit an existing pending comment.
    Edit { ta: TextArea, comment_id: String, path: String, line: i64 },
    /// Finish-review: description editor (top) + event choice (bottom).
    Review { ta: TextArea, editing: bool, choice: usize },
    /// Commit message for the pending worktree edits (commit + push).
    CommitMsg { ta: TextArea, kind: CommitKind },
    /// A commit's hooks, running: their output as it arrives.
    ///
    /// Closes itself when they pass — there is nothing to read in a green run.
    /// A failure keeps it open, in red, holding the output that explains why.
    Hooks { title: String, lines: Vec<String>, failed: bool, scroll: usize },
    /// Free-text question to launch a Claude session about the selected hunk.
    Ask { ta: TextArea },
    /// The number or URL of a PR to open, or the name of a branch, for one
    /// the list does not show.
    PrNumber { ta: TextArea },
    /// A yes/no confirmation before a destructive action.
    Confirm { prompt: String, kind: ConfirmKind },
    /// The PR's archived comments, newest batch first; Enter puts a batch
    /// back in the pending review.
    Archive { batches: Vec<ArchiveBatch>, idx: usize, scroll: usize },
}

/// What a commit message overlay will produce.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitKind {
    /// A new commit, running the repo's hooks.
    New,
    /// A new commit with the hooks skipped.
    NoVerify,
    /// Fold the staged work into HEAD, running the hooks.
    Amend,
}

impl CommitKind {
    pub fn runs_hooks(self) -> bool {
        !matches!(self, CommitKind::NoVerify)
    }

    /// The word for what is about to happen, for titles and statuses.
    pub fn verb(self) -> &'static str {
        match self {
            CommitKind::Amend => "Amend",
            _ => "Commit",
        }
    }
}

/// The action a [`Overlay::Confirm`] performs when accepted.
#[derive(Clone, Debug)]
pub enum ConfirmKind {
    /// Revert a local edit (discard uncommitted changes to a file).
    RevertEdit { path: String, added: bool },
    /// Push a branch whose history was rewritten, which the remote will only
    /// take as a force.
    ForcePush,
    /// Reset the worktree to the remote head, dropping local commits and edits.
    ResetHead,
    /// Throw away one hunk of a local diff.
    ///
    /// The patch is built when the question is asked rather than when it is
    /// answered, so what gets reverted is what was on screen.
    RevertHunk { path: String, patch: String, staged: bool },
}

/// What the last render of the review diff showed.
#[derive(Clone, Copy, Default, Debug)]
pub struct DiffView {
    /// First diff line on screen.
    pub start_line: usize,
    /// First diff line not drawn whole.
    pub end_line: usize,
}

/// Where the last render drew a modal's text, so a mouse cell maps back to a
/// buffer position.
#[derive(Clone, Copy, Default, Debug)]
pub struct ModalText {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// First wrapped row on screen.
    pub first: usize,
}

/// A mouse selection in a modal's text, as (line, char column) buffer
/// positions. Both ends are inclusive.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TextSelect {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
}

/// A code column of the diff as the last render drew it, cell by cell, so a
/// mouse drag copies what the screen shows.
#[derive(Clone, Default, Debug)]
pub struct CodePane {
    pub rect: ratatui::layout::Rect,
    pub rows: Vec<Vec<String>>,
}

/// A mouse selection in one code pane, as (row, column) cells relative to
/// the pane. Both ends are inclusive.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CodeSelect {
    pub pane: usize,
    pub anchor: (u16, u16),
    pub head: (u16, u16),
}

/// `M` cycles through these, in this order.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum MechanicalFilter {
    #[default]
    Off,
    /// Show the real changes alone.
    Hide,
    /// Show the mechanical changes alone.
    Only,
}

impl MechanicalFilter {
    pub fn next(self) -> MechanicalFilter {
        match self {
            MechanicalFilter::Off => MechanicalFilter::Hide,
            MechanicalFilter::Hide => MechanicalFilter::Only,
            MechanicalFilter::Only => MechanicalFilter::Off,
        }
    }

    pub fn is_on(self) -> bool {
        self != MechanicalFilter::Off
    }

    /// The blocks to hide, from one flag per block that is true when the
    /// block is mechanical.
    pub fn hidden(self, verdict: &[bool]) -> Vec<bool> {
        verdict.iter().map(|&m| self.is_on() && (m == (self == MechanicalFilter::Hide))).collect()
    }
}

#[derive(Default)]
pub struct State {
    pub repo_owner: String,
    pub repo_name: String,
    pub repo_root: String,
    pub viewer: String,

    pub prs: Vec<Pr>,
    /// PRs and branches opened by `o`, kept in the list across refreshes.
    pub extra_prs: Vec<Pr>,
    pub pr_idx: usize,
    pub pr_offset: usize,
    pub active_pr: Option<Pr>,
    pub active_worktree: String,
    /// The active PR is the locally checked-out one: reviewed in the main repo
    /// (no worktree), comments stored locally, editor is the main nvim.
    pub local_mode: bool,

    pub commits: Vec<Commit>,
    /// The commits are a branch's first-parent history rather than its own work.
    pub commit_history: bool,
    pub commit_selected: HashSet<String>,
    pub commit_idx: usize,
    pub commit_offset: usize,

    pub files: Vec<FileEntry>,
    /// The PR's own changed files (from GitHub); `files` is this plus any
    /// edit-only local files merged in for display.
    pub pr_files: Vec<FileEntry>,
    /// The paths the PR has on GitHub, as reported when it loaded. Kept apart
    /// from `pr_files`, which the panes narrow and widen for display: only
    /// these can be marked viewed there, and that answer must not move.
    pub pr_paths: HashSet<String>,
    pub viewed_by_path: HashMap<String, bool>,
    /// The paths marked viewed in this session, on the active PR. GitHub hands
    /// these marks back on every reload, and only this set tells them apart
    /// from the marks made against the PR's own version.
    pub marked_here: HashSet<String>,
    /// The keys of the changed lines seen per file, from [`crate::seen`].
    pub seen_lines: HashMap<String, HashSet<u64>>,
    /// The key of each line of `diff_by_file`.
    pub line_keys: HashMap<String, Vec<Option<u64>>>,
    pub partial_paths: HashSet<String>,
    /// In-flight optimistic viewed changes, oldest first: (paths, target value),
    /// so a failed mark can be reverted. The single worker answers them in order.
    pub viewed_inflight: std::collections::VecDeque<(Vec<String>, bool)>,
    pub viewed_queue: Option<QueuedMarks>,
    pub collapsed_dirs: HashSet<String>,
    /// Hides the test files from the [3] and [4] trees.
    pub hide_tests: bool,
    /// Which change blocks of the review diff show, by Claude's verdicts.
    pub mechanical_filter: MechanicalFilter,
    /// Verdicts by [`crate::mechanical::key`], loaded or asked for this session.
    pub mechanical: crate::mechanical::Verdicts,
    pub mechanical_inflight: HashSet<u64>,
    /// The review files the mechanical filter hides every block of.
    pub mechanical_hidden_files: HashSet<String>,
    pub tree: Vec<TreeRow>,
    pub file_idx: usize,
    pub file_offset: usize,

    // Pending edits: local worktree changes vs the checked-out PR head.
    pub edit_files: Vec<EditEntry>,
    pub edit_collapsed: HashSet<String>,
    pub edit_tree: Vec<TreeRow>,
    pub edit_idx: usize,
    pub edit_offset: usize,
    /// Set when `space` stages from [4]: the jump to the next unstaged file
    /// waits for the reload, because git decides what is staged.
    pub stage_advance: bool,
    /// Everything changed vs HEAD (staged + unstaged), shown whenever a file
    /// sits entirely on one side of the index.
    pub edit_diff_by_file: DiffMap,
    pub edit_info_by_file: InfoMap,
    pub edit_hunks_by_file: HunkMap,
    /// Paths with something on one side of the index, for the [4] marks.
    pub unstaged_paths: HashSet<String>,
    pub staged_paths: HashSet<String>,
    /// The worktree and its HEAD at the last edits scan. A commit made
    /// outside the TUI moves HEAD, and the PR has to be read again.
    pub edits_head: (String, String),
    /// Path → local change kind, for coloring edited files in [3] and [4].
    pub edit_kind_by_path: HashMap<String, EditKind>,

    /// Per-worktree Neovim sockets we launched (value = confirmed-alive at least
    /// once), and whether we created the Hyprland window group ourselves — both
    /// used to tear things down on exit / when the editor is closed.
    pub worktree_editors: HashMap<String, bool>,
    /// A file another tool asked us to show, held until the edit list has
    /// loaded and we can actually select it.
    pub pending_open_file: Option<String>,
    /// The commits another tool asked us to review, held until a PR is loaded.
    pub pending_open_commit: Option<Vec<String>>,
    /// Someone asked for the Pending-edits pane on this checkout's PR.
    pub pending_open_edits: bool,
    /// Set by an amend: the branch's history was rewritten, so the next push
    /// has to be a lease-force or the remote refuses it as non-fast-forward.
    pub amended: bool,
    pub entered_group: bool,

    /// The review diff as git gave it. `diff_by_file` is what the pane shows.
    pub full_diff_by_file: DiffMap,
    pub full_info_by_file: InfoMap,
    /// The line keys of the full diff: a mark covers the hidden lines too.
    pub full_line_keys: HashMap<String, Vec<Option<u64>>>,
    pub diff_by_file: DiffMap,
    pub info_by_file: InfoMap,
    /// Syntax colors of the diffs on screen, parsed once per file.
    pub highlight: crate::syntax::Highlighter,
    /// File contents by blob hash, so a diff is colored against the whole file
    /// instead of the fragment a hunk shows.
    pub blobs: crate::syntax::Blobs,
    pub hunks_by_file: HunkMap,
    pub diff_scroll: usize,
    pub diff_hunk_idx: usize,
    /// Which navigation stop the diff pane sits on: the change blocks and the
    /// comments drawn inline, in diff order.
    pub diff_stop_idx: usize,
    /// Set when a keyboard action should scroll the selected hunk/comment into
    /// view on the next render; free scrolling (mouse/PgUp/Dn) leaves it unset.
    pub diff_reveal_pending: bool,
    /// The reveal shows the bottom of the stop: a move up lands on the end of
    /// a tall block, which is the part next to where the move came from.
    pub diff_reveal_tail: bool,
    /// The file the diff pane showed at the last draw. Another file starts
    /// again on its first stop.
    pub diff_shown_path: Option<String>,
    pub diff_view: DiffView,
    /// The review diff draws side by side (old left, new right) instead of
    /// inline. `diff_scroll` counts side-by-side rows while this is set.
    pub side_by_side: bool,
    /// The review diff hides the changes that only touch whitespace.
    pub ignore_whitespace: bool,

    // In-hunk comment picker.
    pub comment_mode: bool,
    pub comment_line: usize,
    pub comment_start: Option<usize>,
    /// In-progress comment text, keyed by file path, so a draft survives closing
    /// the editor and switching files. Restored when commenting that file again;
    /// dropped when the comment is submitted (or emptied).
    pub comment_drafts: HashMap<String, String>,
    /// (file path, end diff-line index) of the last submitted comment, so the
    /// next `c` on that file starts on the following line.
    pub last_comment: Option<(String, usize)>,

    pub pr_details: HashMap<i64, Option<serde_json::Value>>,
    pub details_scroll: usize,

    pub pending: Vec<PendingComment>,
    pub pending_idx: usize,
    pub pending_offset: usize,

    /// Unresolved review threads of the active PR, from any author.
    pub threads: Vec<ReviewThread>,

    pub focus: Focus,
    pub status: String,
    pub busy: HashSet<String>,
    pub overlay: Overlay,
    pub modal_text: Option<ModalText>,
    pub text_select: Option<TextSelect>,
    pub code_panes: Vec<CodePane>,
    pub code_select: Option<CodeSelect>,
    pub should_quit: bool,
}

impl Default for Focus {
    fn default() -> Self {
        Focus::Prs
    }
}

impl Default for Overlay {
    fn default() -> Self {
        Overlay::None
    }
}
