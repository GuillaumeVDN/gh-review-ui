//! Ratatui rendering of the panes + modal overlays.

use std::collections::HashSet;

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::markdown::{format_pr_details, wrap_styled};
use crate::models::{
    ArchiveBatch, CodePane, CommitKind, DiffView, Focus, LineInfo, ModalText, Overlay,
    PendingComment, ReviewThread, StageState, State, TextSelect, TreeRow, SUBMIT_CHOICES,
};
use crate::navigation::{
    current_hunk_range, diff_path, focused_stop, hunk_for_comment, is_local_diff, source_maps,
    stage_state, stop_reveal, thread_anchor, Stop,
};
use crate::syntax::{Painted, StyledLine};
use crate::textbuffer;
use crate::theme;
use crate::theme::DiffKind;

/// Rectangles of the five left panes + the right pane (for mouse hit-testing).
pub struct PaneRects {
    pub prs: Rect,
    pub commits: Rect,
    pub files: Rect,
    pub edits: Rect,
    pub pending: Rect,
    pub right: Rect,
    pub body: Rect,
}

/// Whether the [0] pane draws its diff side by side, which takes the extra
/// width from the left column.
pub fn shows_sbs_diff(st: &State) -> bool {
    st.side_by_side
        && match st.focus {
            Focus::Files | Focus::Edits => diff_path(st).is_some(),
            _ => false,
        }
}

pub fn compute_layout(area: Rect, st: &State) -> (PaneRects, Rect, Rect) {
    compute_layout_at(area, st.focus, shows_sbs_diff(st))
}

pub fn compute_layout_at(area: Rect, focus: Focus, split: bool) -> (PaneRects, Rect, Rect) {
    let root = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    let (body, status, help) = (root[0], root[1], root[2]);
    // Two diff columns need the room: shrink the left panes while one is shown.
    let left_w = if split {
        (area.width / 5).max(30)
    } else {
        (area.width / 3).max(38)
    }
    .min(area.width.saturating_sub(20));
    let cols = Layout::horizontal([Constraint::Length(left_w), Constraint::Min(0)]).split(body);
    let (left, right) = (cols[0], cols[1]);
    // The focused left pane expands to fill the column; the others shrink to a
    // compact height. Left-pane order: PRs, Commits, Files, Edits, Pending.
    let expanded = match focus {
        Focus::Prs => 0,
        Focus::Commits => 1,
        Focus::Files => 2,
        Focus::Edits => 3,
        Focus::Pending => 4,
    };
    let small = [6u16, 5, 5, 4, 4];
    let constraints: Vec<Constraint> = (0..5)
        .map(|i| {
            if i == expanded {
                Constraint::Min(3)
            } else {
                Constraint::Length(small[i])
            }
        })
        .collect();
    let rows = Layout::vertical(constraints).split(left);
    (
        PaneRects {
            prs: rows[0],
            commits: rows[1],
            files: rows[2],
            edits: rows[3],
            pending: rows[4],
            right,
            body,
        },
        status,
        help,
    )
}

fn clamp_view(idx: usize, offset: usize, vh: usize, total: usize) -> usize {
    if total == 0 {
        return 0;
    }
    if idx < offset {
        return idx;
    }
    if vh > 0 && idx >= offset + vh {
        return idx + 1 - vh;
    }
    let max_off = total.saturating_sub(vh);
    offset.min(max_off)
}

/// How many times a draw may scroll again to reveal a stop.
const REVEAL_TRIES: usize = 6;

/// The scroll the stop `[lo, hi)` needs, from what the draw really showed.
///
/// A unit takes more rows than one: a line wraps, a local edit follows it and a
/// comment hangs under it. So the draw reports `drawn`, the unit past the last
/// one it finished, and the next scroll comes from that. The result stops at
/// `lo`, so a stop taller than the pane starts at the top, unless `tail` asks
/// for its bottom. `None` ends the retry: the stop is on screen, or the scroll
/// cannot move any further.
fn reveal_again(
    scroll: usize,
    (lo, hi): (usize, usize),
    drawn: usize,
    tail: bool,
) -> Option<usize> {
    if drawn >= hi {
        return None;
    }
    let next = scroll + (hi - drawn);
    let next = if tail { next } else { next.min(lo) };
    (next != scroll).then_some(next)
}

/// `j` / `k` move the diff stop from the Files and Pending-edits panes.
fn shows_stop(st: &State) -> bool {
    matches!(st.focus, Focus::Files | Focus::Edits)
}

/// The scroll a stop starts its reveal from: the draw itself moves it on.
fn reveal_start(scroll: usize, target: Option<(usize, usize)>, len: usize) -> usize {
    target
        .map_or(scroll, |(lo, _)| scroll.min(lo))
        .min(len.saturating_sub(1))
}

/// True while a PR checkout is in flight (worktree fetch + active load), so the
/// panes read "Loading…" instead of stale/empty content.
fn is_loading(st: &State) -> bool {
    st.busy.contains("worktree") || st.busy.contains("active")
}

fn block(title: &str, focused: bool, busy: bool) -> Block<'static> {
    let bs = if focused {
        theme::border_focused()
    } else {
        theme::border_dim()
    };
    let ts = if focused {
        theme::border_focused()
    } else {
        theme::title()
    };
    let label = format!(" {title}{} ", if busy { " ⏳" } else { "" });
    Block::default()
        .borders(Borders::ALL)
        .border_style(bs)
        .title(Span::styled(label, ts))
}

fn pad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n >= w {
        s.chars().take(w).collect()
    } else {
        format!("{s}{}", " ".repeat(w - n))
    }
}

/// Hard-wrap a string into rows of at most `width` chars (column-based, so long
/// code lines are split rather than truncated). Empty input yields one empty row.
fn wrap_hard(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

/// Hard-wrap styled pieces into rows of at most `width` columns, splitting a
/// piece that straddles a row edge. Empty input yields one empty row.
fn wrap_styled_hard(spans: &[(Style, String)], width: usize) -> Vec<Vec<(Style, String)>> {
    let width = width.max(1);
    let mut rows: Vec<Vec<(Style, String)>> = vec![Vec::new()];
    let mut col = 0usize;
    for (style, text) in spans {
        let mut chars = text.chars().peekable();
        while chars.peek().is_some() {
            if col == width {
                rows.push(Vec::new());
                col = 0;
            }
            let piece: String = chars.by_ref().take(width - col).collect();
            col += piece.chars().count();
            match rows.last_mut().expect("one row is always open").last_mut() {
                Some((s, t)) if s == style => t.push_str(&piece),
                _ => rows
                    .last_mut()
                    .expect("one row is always open")
                    .push((*style, piece)),
            }
        }
    }
    rows
}

/// Hard-wrap a code row so the continuation rows hang under the code, past the
/// `+`/`-`/` ` marker column. A drag over the code column then copies no marker.
fn wrap_code(spans: &[(Style, String)], width: usize) -> Vec<Vec<(Style, String)>> {
    let Some((style, first)) = spans.first() else {
        return wrap_styled_hard(spans, width);
    };
    let mut chars = first.chars();
    let marker = match chars.next() {
        Some(c @ ('+' | '-' | ' ')) if width > 1 => c,
        _ => return wrap_styled_hard(spans, width),
    };
    let mut rest = vec![(*style, chars.as_str().to_string())];
    rest.extend(spans[1..].iter().cloned());
    let mut rows = wrap_styled_hard(&rest, width - 1);
    for (k, row) in rows.iter_mut().enumerate() {
        let lead = if k == 0 {
            (*style, marker.to_string())
        } else {
            (Style::default(), " ".to_string())
        };
        row.insert(0, lead);
    }
    rows
}

/// The pieces of one diff row's text column: the `+`/`-`/` ` marker, then the
/// code with its syntax colors (plain when the language is unknown).
fn code_spans(line: &str, hl: Option<&StyledLine>, current: bool) -> Vec<(Style, String)> {
    let kind = theme::classify_diff_line(line);
    if !matches!(kind, DiffKind::Add | DiffKind::Del | DiffKind::Context) {
        return vec![(
            theme::diff_line_style(line, false),
            line.replace('\t', "    "),
        )];
    }
    let (marker, rest) = match line.chars().next() {
        Some(c @ ('+' | '-' | ' ')) => (c, &line[1..]),
        _ => (' ', line),
    };
    let mut out = vec![(theme::diff_marker_style(kind, current), marker.to_string())];
    match hl {
        Some(h) if !h.is_empty() => {
            let p = theme::palette();
            out.extend(
                h.iter()
                    .map(|(token, text)| (p.token(*token), text.clone())),
            );
        }
        _ => out.push((Style::default(), rest.replace('\t', "    "))),
    }
    out
}

/// One diff line to draw: its text, its syntax colors and what it is to the
/// reader right now (focused block, comment picker, locally deleted).
struct DiffRow<'a> {
    line: &'a str,
    hl: Option<&'a StyledLine>,
    nos: &'a [Option<i64>],
    current: bool,
    selected: bool,
    local_del: bool,
    /// A changed line looked at before: it sits on a fainter band.
    seen: bool,
}

/// Emit the display rows of one diff line: the marker column, the line-number
/// gutter, then the code wrapped to `tw`. The background carries the `+`/`-`
/// meaning, so the code keeps its syntax colors.
fn push_diff_rows(
    out: &mut Vec<Line<'static>>,
    vh: usize,
    row: &DiffRow,
    nw: usize,
    tw: usize,
    with_marker: bool,
) {
    let kind = theme::classify_diff_line(row.line);
    let bg = match row.seen {
        true => theme::diff_seen_row_style(kind, row.current),
        false => theme::diff_row_style(kind, row.current),
    };
    let text_style = if row.selected {
        bg.patch(theme::picked())
    } else {
        bg
    };
    let spans = if row.local_del {
        vec![(theme::local_del(), row.line.replace('\t', "    "))]
    } else {
        code_spans(row.line, row.hl, row.current)
    };
    let (marker, m_style) = if row.selected {
        ("▶", theme::focus())
    } else if row.local_del {
        ("▎", theme::local_marker())
    } else if row.current {
        ("▌", theme::hunk_marker())
    } else {
        (" ", Style::default())
    };
    let num_style = if row.local_del {
        theme::local_marker()
    } else {
        theme::diff_number_style(kind, row.current)
    };
    let g = gutter(row.nos, nw);
    let gw = g.chars().count();
    for (k, chunk) in wrap_code(&spans, tw.max(1)).into_iter().enumerate() {
        if out.len() >= vh {
            return;
        }
        let mut parts: Vec<Span<'static>> = Vec::new();
        if with_marker {
            parts.push(Span::styled(
                if k == 0 { marker } else { " " },
                m_style.patch(bg),
            ));
        }
        parts.push(Span::styled(
            if k == 0 { g.clone() } else { " ".repeat(gw) },
            num_style.patch(bg),
        ));
        let mut used = 0usize;
        for (style, text) in chunk {
            used += text.chars().count();
            parts.push(Span::styled(text, style.patch(text_style)));
        }
        if used < tw {
            parts.push(Span::styled(" ".repeat(tw - used), text_style));
        }
        out.push(Line::from(parts));
    }
}

/// Columns one line number takes in a diff gutter, from the file's largest one.
fn num_width(info: Option<&Vec<LineInfo>>) -> usize {
    let max = info.map_or(0, |inf| {
        inf.iter()
            .map(|&(o, n)| o.unwrap_or(0).max(n.unwrap_or(0)))
            .max()
            .unwrap_or(0)
    });
    max.to_string().len().max(3)
}

/// One right-aligned line number, blank where the row has none.
fn num(no: Option<i64>, w: usize) -> String {
    match no {
        Some(n) => format!("{n:>w$}"),
        None => " ".repeat(w),
    }
}

/// The gutter of a diff row, and the blank of the same width for the
/// continuation rows of a wrapped line. `nos` is one number per column.
fn gutter(nos: &[Option<i64>], w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    nos.iter().map(|&n| format!("{} ", num(n, w))).collect()
}

/// Line-number width that leaves the text at least `keep` columns, else 0 (the
/// gutter is dropped rather than squeezing the code out of a narrow pane).
fn fit_num_width(w: usize, columns: usize, text_w: usize, keep: usize) -> usize {
    if text_w >= columns * (w + 1) + keep {
        w
    } else {
        0
    }
}

/// Shared tree/list renderer: given one `(text, base_style)` per row, handle
/// the scroll window and the selection pastille. Used by the Files and
/// Pending-edits panes.
fn render_rows(
    f: &mut Frame,
    inner: Rect,
    rows: &[(String, Style)],
    sel_idx: usize,
    offset: &mut usize,
    focused: bool,
) {
    let (vh, iw) = (inner.height as usize, inner.width as usize);
    *offset = clamp_view(sel_idx, *offset, vh, rows.len());
    let mut lines = Vec::new();
    for (i, (text, base)) in rows.iter().enumerate().skip(*offset).take(vh) {
        let selected = i == sel_idx && focused;
        lines.push(list_row(selected, text, *base, iw));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Word-wrap `body` to `width`, prefixing the first line with `prefix` and each
/// continuation line with a hanging indent the width of `prefix` (so wrapped
/// text lines up under the title). Over-long words are hard-split.
fn wrap_indented(prefix: &str, body: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let plen = prefix.chars().count();
    let avail = width.saturating_sub(plen).max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let cur_len = |s: &str| s.chars().count();
    for word in body.split(' ') {
        if cur_len(word) > avail {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            let chars: Vec<char> = word.chars().collect();
            for chunk in chars.chunks(avail) {
                lines.push(chunk.iter().collect());
            }
            cur = lines.pop().unwrap_or_default(); // keep the tail to append onto
            continue;
        }
        let would = if cur.is_empty() {
            cur_len(word)
        } else {
            cur_len(&cur) + 1 + cur_len(word)
        };
        if would > avail && !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    let indent = " ".repeat(plen);
    lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| {
            if i == 0 {
                format!("{prefix}{l}")
            } else {
                format!("{indent}{l}")
            }
        })
        .collect()
}

/// Render a list whose rows may span several display lines. `rows` is the full
/// flattened set of display lines; `sel_line` is the display-line index to keep
/// visible. Each row is `(marker, marker_style, text, text_style)`.
fn render_line_list(
    f: &mut Frame,
    inner: Rect,
    rows: &[(&'static str, Style, String, Style)],
    sel_line: usize,
    offset: &mut usize,
) {
    let (vh, iw) = (inner.height as usize, inner.width as usize);
    *offset = clamp_view(sel_line, *offset, vh, rows.len());
    let mut out = Vec::new();
    for (marker, mstyle, text, tstyle) in rows.iter().skip(*offset).take(vh) {
        out.push(Line::from(vec![
            Span::styled(*marker, *mstyle),
            Span::styled(pad(text, iw.saturating_sub(1)), *tstyle),
        ]));
    }
    f.render_widget(Paragraph::new(out), inner);
}

/// A list row with a colored left-bar "pastille" when selected (no full-row
/// highlight — lazygit-style), otherwise the item's base style.
fn list_row(selected: bool, text: &str, base: Style, iw: usize) -> Line<'static> {
    let mark = if selected { "▌" } else { " " };
    let style = if selected {
        base.add_modifier(Modifier::BOLD)
    } else {
        base
    };
    Line::from(vec![
        Span::styled(mark.to_string(), theme::sel_marker()),
        Span::styled(pad(text, iw.saturating_sub(1)), style),
    ])
}

/// Section rows for the PRs pane: header labels + PR indices.
pub fn pr_rows(st: &State) -> Vec<(bool, String, usize)> {
    // (is_header, text, pr_index)
    use crate::models::Category;
    let mut rows = Vec::new();
    let mut last: Option<Category> = None;
    for (i, pr) in st.prs.iter().enumerate() {
        if last != Some(pr.category) {
            let (label, cat) = match pr.category {
                Category::CheckedOut => ("Checked out PR", Category::CheckedOut),
                Category::Mine => ("My PRs", Category::Mine),
                Category::Review => ("Requested review", Category::Review),
                Category::Other => ("Other PRs", Category::Other),
                Category::Branch => ("Branches", Category::Branch),
            };
            let n = st.prs.iter().filter(|p| p.category == cat).count();
            rows.push((true, format!("{label} ({n})"), 0));
            last = Some(pr.category);
        }
        rows.push((false, String::new(), i));
    }
    rows
}

pub fn render(f: &mut Frame, st: &mut State) {
    let (rects, status_area, help_area) = compute_layout(f.area(), st);
    st.code_panes.clear();
    render_prs(f, st, rects.prs);
    render_commits(f, st, rects.commits);
    render_files(f, st, rects.files);
    render_edits(f, st, rects.edits);
    render_pending(f, st, rects.pending);
    match st.focus {
        Focus::Prs => render_pr_details(f, st, rects.right),
        Focus::Commits => render_commit_detail(f, st, rects.right),
        Focus::Pending => render_pending_detail(f, st, rects.right),
        _ => render_diff(f, st, rects.right),
    }
    snapshot_code_panes(f, st);

    let status = if st.status.is_empty() {
        "Ready."
    } else {
        &st.status
    };
    f.render_widget(
        Paragraph::new(status.to_string()).style(theme::status()),
        status_area,
    );
    f.render_widget(
        Paragraph::new(shortcuts_for(st)).style(theme::keys()),
        help_area,
    );

    st.modal_text = render_overlay(f, st);
}

fn shortcuts_for(st: &State) -> String {
    let common =
        "g: open web · D: deep review · L: test locally · w: terminal · R: refresh · q: quit";
    match st.focus {
        Focus::Prs => format!("Enter: open (worktree) · o: open PR/branch · C: checkout local · {common}"),
        Focus::Commits => format!("Space: toggle · a: all/none · Enter: apply range · {common}"),
        Focus::Pending => format!("j/k · Alt+j/k/z: next file · Enter: submit · e: edit · d: delete · H: history · {common}"),
        Focus::Files => match focused_stop(st) {
            Some(Stop::Pending(_)) => format!("j/k: stop · J/K: row · Enter/e: edit comment · d: discard · c: comment · Space: viewed+next · s/W · {common}"),
            Some(Stop::Thread(_)) => format!("j/k: stop · J/K: row · Enter: answer · o: open in browser · c: comment · Space: viewed+next · s/W · {common}"),
            _ => format!("j/k: block · J/K: row · Space: viewed+next · c: comment · a: ask Claude · e: editor · s: side by side · W: whitespace · z/Z: fold+next/prev · U: unfold all · T: hide tests · Alt+j/k: file · ←↑↓→: tree · {common}"),
        },
        Focus::Edits => format!("j/k: block · J/K: row · Space: stage+next · d: revert block · X: revert file · c: commit+push · A: amend · W: no hooks · P: push · e: editor · s: side by side · z/Z: fold+next/prev · U: unfold all · T: hide tests · Alt+j/k: file · ←↑↓→: tree · {common}"),
    }
}

fn render_prs(f: &mut Frame, st: &mut State, area: Rect) {
    let title = format!("[1] PRs [{}/{}]", st.repo_owner, st.repo_name);
    let focused = st.focus == Focus::Prs;
    let b = block(&title, focused, st.busy.contains("prs"));
    let inner = b.inner(area);
    f.render_widget(b, area);
    let iw = inner.width as usize;
    let tw = iw.saturating_sub(1);

    let mut rows: Vec<(&'static str, Style, String, Style)> = Vec::new();
    let mut sel_line = 0;
    for (is_hdr, text, idx) in pr_rows(st) {
        if is_hdr {
            rows.push((" ", theme::section_header(), text, theme::section_header()));
            continue;
        }
        let pr = &st.prs[idx];
        let active = st
            .active_pr
            .as_ref()
            .map_or(false, |a| a.number == pr.number);
        let selected = idx == st.pr_idx && focused;
        let marker = if active { "● " } else { "  " };
        let prefix = if pr.is_branch() {
            marker.to_string()
        } else {
            format!("{marker}#{} ", pr.number)
        };
        let mut base = if active {
            theme::active_pr()
        } else {
            Style::default()
        };
        if selected {
            base = base.add_modifier(Modifier::BOLD);
        }
        for (li, line) in wrap_indented(&prefix, &pr.title, tw)
            .into_iter()
            .enumerate()
        {
            let first = li == 0;
            if selected && first {
                sel_line = rows.len();
            }
            let marker = if selected && first { "▌" } else { " " };
            rows.push((marker, theme::sel_marker(), line, base));
        }
    }
    if !focused {
        sel_line = st.pr_offset;
    }
    render_line_list(f, inner, &rows, sel_line, &mut st.pr_offset);
}

fn render_commits(f: &mut Frame, st: &mut State, area: Rect) {
    let title = if st.commits.is_empty() {
        "[2] Commits".to_string()
    } else {
        format!(
            "[2] Commits ({}/{})",
            st.commit_selected.len(),
            st.commits.len()
        )
    };
    let busy = st.busy.contains("active") || st.busy.contains("commitdiff");
    let focused = st.focus == Focus::Commits;
    let b = block(&title, focused, busy);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let tw = (inner.width as usize).saturating_sub(1);
    if st.commits.is_empty() {
        let msg = if is_loading(st) {
            "Loading…"
        } else {
            "No commits"
        };
        f.render_widget(Paragraph::new(Line::styled(msg, theme::dim())), inner);
        return;
    }
    let mut rows: Vec<(&'static str, Style, String, Style)> = Vec::new();
    let mut sel_line = 0;
    for (i, c) in st.commits.iter().enumerate() {
        let checked = st.commit_selected.contains(&c.oid);
        let selected = i == st.commit_idx && focused;
        let prefix = format!("[{}] {} ", if checked { "x" } else { " " }, c.short());
        let mut base = if c.pushed {
            Style::default()
        } else {
            theme::unpushed_commit()
        };
        if !checked {
            base = base.add_modifier(Modifier::DIM);
        }
        if selected {
            base = base.add_modifier(Modifier::BOLD);
        }
        for (li, line) in wrap_indented(&prefix, &c.headline, tw)
            .into_iter()
            .enumerate()
        {
            let first = li == 0;
            if selected && first {
                sel_line = rows.len();
            }
            let marker = if selected && first { "▌" } else { " " };
            rows.push((marker, theme::sel_marker(), line, base));
        }
    }
    if !focused {
        sel_line = st.commit_offset;
    }
    render_line_list(f, inner, &rows, sel_line, &mut st.commit_offset);
}

fn tests_hidden_note(st: &State) -> &'static str {
    if st.hide_tests {
        "  · tests hidden"
    } else {
        ""
    }
}

fn render_files(f: &mut Frame, st: &mut State, area: Rect) {
    let mut title = "[3] Files".to_string();
    if let Some(pr) = &st.active_pr {
        let shown: Vec<_> = st
            .files
            .iter()
            .filter(|f| !crate::tree::is_hidden(st, &f.path))
            .collect();
        let n = shown.iter().filter(|f| f.viewed).count();
        title = format!("[3] Files {}  {}/{} viewed", pr.label(), n, shown.len());
        let partial = shown
            .iter()
            .filter(|f| !f.viewed && st.partial_paths.contains(&f.path))
            .count();
        if partial > 0 {
            title.push_str(&format!(" · {partial} partly"));
        }
        title.push_str(tests_hidden_note(st));
    }
    let busy = st.busy.contains("active") || st.busy.contains("viewed");
    let b = block(&title, st.focus == Focus::Files, busy);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let focused = st.focus == Focus::Files;
    if st.tree.is_empty() {
        let msg = if is_loading(st) {
            "Loading…"
        } else {
            "No files"
        };
        f.render_widget(Paragraph::new(Line::styled(msg, theme::dim())), inner);
        return;
    }
    let rows: Vec<(String, Style)> = st
        .tree
        .iter()
        .map(|row| match row {
            TreeRow::Dir {
                depth,
                name,
                collapsed,
                ..
            } => (
                format!(
                    "{}{} {}/",
                    "  ".repeat(*depth),
                    if *collapsed { "▶" } else { "▼" },
                    name
                ),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            TreeRow::File { depth, name, index } => {
                let path = &st.files[*index].path;
                let viewed = st.files[*index].viewed;
                let partly = !viewed && st.partial_paths.contains(path);
                let edit = st.edit_kind_by_path.get(path).copied();
                // Locally-edited files are colored (like [4]) to stand out from
                // already-pushed changes; the change kind is shown as a sigil.
                let base = match edit {
                    Some(k) => theme::edit_kind_style(k),
                    None if viewed => theme::dim(),
                    None => Style::default(),
                };
                let sigil = edit.map(|k| format!(" {}", k.sigil())).unwrap_or_default();
                (
                    format!(
                        "{}[{}] {}{sigil}",
                        "  ".repeat(*depth),
                        if viewed {
                            "✔"
                        } else if partly {
                            "◐"
                        } else {
                            " "
                        },
                        name
                    ),
                    base,
                )
            }
        })
        .collect();
    render_rows(f, inner, &rows, st.file_idx, &mut st.file_offset, focused);
}

fn render_edits(f: &mut Frame, st: &mut State, area: Rect) {
    let shown: Vec<_> = st
        .edit_files
        .iter()
        .filter(|e| !crate::tree::is_hidden(st, &e.path))
        .collect();
    let staged = shown
        .iter()
        .filter(|e| stage_state(st, &e.path) != StageState::Unstaged)
        .count();
    let title = if st.edit_files.is_empty() {
        "[4] Pending edits".to_string()
    } else if staged > 0 {
        format!(
            "[4] Pending edits ({}·{staged}✔){}",
            shown.len(),
            tests_hidden_note(st)
        )
    } else {
        format!(
            "[4] Pending edits ({}){}",
            shown.len(),
            tests_hidden_note(st)
        )
    };
    let busy = st.busy.contains("edits") || st.busy.contains("editcommit");
    let b = block(&title, st.focus == Focus::Edits, busy);
    let inner = b.inner(area);
    f.render_widget(b, area);
    if st.edit_files.is_empty() {
        let msg = if is_loading(st) || st.busy.contains("edits") {
            "Loading…"
        } else {
            "No local changes"
        };
        f.render_widget(Paragraph::new(Line::styled(msg, theme::dim())), inner);
        return;
    }
    let focused = st.focus == Focus::Edits;
    let rows: Vec<(String, Style)> = st
        .edit_tree
        .iter()
        .map(|row| match row {
            TreeRow::Dir {
                depth,
                name,
                collapsed,
                ..
            } => (
                format!(
                    "{}{} {}/",
                    "  ".repeat(*depth),
                    if *collapsed { "▶" } else { "▼" },
                    name
                ),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            TreeRow::File { depth, name, index } => {
                let entry = &st.edit_files[*index];
                let stage = stage_state(st, &entry.path);
                // Fully staged reads as "done" (like a viewed PR file); a partial
                // stage keeps the change color so it still asks for attention.
                let style = if stage == StageState::Staged {
                    theme::dim()
                } else {
                    theme::edit_kind_style(entry.kind)
                };
                (
                    format!(
                        "{}[{}] {} {}",
                        "  ".repeat(*depth),
                        stage.mark(),
                        entry.kind.sigil(),
                        name
                    ),
                    style,
                )
            }
        })
        .collect();
    render_rows(f, inner, &rows, st.edit_idx, &mut st.edit_offset, focused);
}

fn render_pending(f: &mut Frame, st: &mut State, area: Rect) {
    let title = if st.pending.is_empty() {
        "[5] Pending comments".to_string()
    } else {
        format!("[5] Pending comments ({})", st.pending.len())
    };
    let busy = st.busy.contains("review") || st.busy.contains("pending");
    let b = block(&title, st.focus == Focus::Pending, busy);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let focused = st.focus == Focus::Pending;
    if st.pending.is_empty() {
        let msg = if is_loading(st) {
            "Loading…"
        } else {
            "No pending comments · H: history"
        };
        f.render_widget(Paragraph::new(Line::styled(msg, theme::dim())), inner);
        return;
    }
    // Group comments into a file tree; each file's comments hang under it.
    let mut paths: Vec<String> = st.pending.iter().map(|c| c.path.clone()).collect();
    paths.sort();
    paths.dedup();
    let tree = crate::tree::build_tree_from_paths(&paths, &HashSet::new());
    // rows: (text, style, Some(comment_idx) for selectable leaves)
    let mut rows: Vec<(String, Style, Option<usize>)> = Vec::new();
    for row in &tree {
        match row {
            TreeRow::Dir { depth, name, .. } => rows.push((
                format!("{}{}/", "  ".repeat(*depth), name),
                Style::default().add_modifier(Modifier::BOLD),
                None,
            )),
            TreeRow::File { depth, name, index } => {
                rows.push((
                    format!("{}{}", "  ".repeat(*depth), name),
                    theme::title(),
                    None,
                ));
                let path = &paths[*index];
                for (ci, c) in st.pending.iter().enumerate() {
                    if &c.path != path {
                        continue;
                    }
                    let first = c.body.lines().next().unwrap_or("");
                    let loc = match c.start_line {
                        Some(s) => format!("{}-{}", s.min(c.line), s.max(c.line)),
                        None => c.line.to_string(),
                    };
                    rows.push((
                        format!("{}{loc}: {first}", "  ".repeat(depth + 1)),
                        Style::default(),
                        Some(ci),
                    ));
                }
            }
        }
    }
    let sel_row = if focused {
        rows.iter()
            .position(|(_, _, ci)| *ci == Some(st.pending_idx))
            .unwrap_or(0)
    } else {
        st.pending_offset
    };
    let (vh, iw) = (inner.height as usize, inner.width as usize);
    st.pending_offset = clamp_view(sel_row, st.pending_offset, vh, rows.len());
    let mut lines = Vec::new();
    for (text, style, ci) in rows.iter().skip(st.pending_offset).take(vh) {
        let selected = focused && ci.is_some() && *ci == Some(st.pending_idx);
        lines.push(list_row(selected, text, *style, iw));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// One column of one side-by-side row: the line-number gutter and the wrapped
/// text, plus the styling the line carries (hunk band, comment picker, local
/// overlay).
struct SbsCell {
    gutter: String,
    num_style: Style,
    rows: Vec<Vec<(Style, String)>>,
    /// Background of the whole cell (the `+`/`-` tint), plus the comment
    /// picker's reverse video.
    row_style: Style,
    marker: &'static str,
    m_style: Style,
}

impl SbsCell {
    /// An empty column: the side the change does not touch.
    fn blank(nw: usize) -> Self {
        SbsCell {
            gutter: gutter(&[None], nw),
            num_style: theme::dim(),
            rows: vec![Vec::new()],
            row_style: Style::default(),
            marker: " ",
            m_style: Style::default(),
        }
    }

    /// One plain-text column, in a single style (a local worktree edit).
    fn plain(
        gutter: String,
        text: &str,
        width: usize,
        style: Style,
        marker: &'static str,
        m_style: Style,
    ) -> Self {
        SbsCell {
            gutter,
            num_style: m_style,
            rows: wrap_code(&[(style, text.to_string())], width.max(1)),
            row_style: Style::default(),
            marker,
            m_style,
        }
    }
}

/// Push one side-by-side row, wrapping both columns and keeping them aligned:
/// the shorter column pads out to the taller one's height.
fn push_sbs_row(
    out: &mut Vec<Line<'static>>,
    vh: usize,
    w: (usize, usize),
    l: SbsCell,
    r: SbsCell,
) {
    let blank = " ".repeat(l.gutter.chars().count());
    let cell = |k: usize, c: &SbsCell, width: usize, parts: &mut Vec<Span<'static>>| {
        parts.push(Span::styled(if k == 0 { c.marker } else { " " }, c.m_style));
        let g = if k == 0 {
            c.gutter.clone()
        } else {
            blank.clone()
        };
        parts.push(Span::styled(g, c.num_style));
        let mut used = 0usize;
        for (style, text) in c.rows.get(k).into_iter().flatten() {
            used += text.chars().count();
            parts.push(Span::styled(text.clone(), style.patch(c.row_style)));
        }
        if used < width {
            parts.push(Span::styled(" ".repeat(width - used), c.row_style));
        }
    };
    for k in 0..l.rows.len().max(r.rows.len()) {
        if out.len() >= vh {
            return;
        }
        let mut parts: Vec<Span<'static>> = Vec::new();
        cell(k, &l, w.0, &mut parts);
        parts.push(Span::styled("│", theme::dim()));
        cell(k, &r, w.1, &mut parts);
        out.push(Line::from(parts));
    }
}

/// Push a row that spans both columns: a file or `@@` header.
fn push_sbs_wide(
    out: &mut Vec<Line<'static>>,
    vh: usize,
    ln: &str,
    iw: usize,
    gw: usize,
    nw: usize,
) {
    let style = theme::diff_line_style(ln, false);
    let tw = iw.saturating_sub(1 + gw);
    for chunk in wrap_hard(&ln.replace('\t', "    "), tw.max(1)) {
        if out.len() >= vh {
            break;
        }
        out.push(Line::from(vec![
            Span::raw(" "),
            Span::styled(gutter(&[None], nw), theme::dim()),
            Span::styled(pad(&chunk, tw), style),
        ]));
    }
}

/// The column widths of a side-by-side diff: one marker column, the gutter and
/// the text on each side, with a 1-column separator between them. Returns
/// `(gutter width, left text width, right text width, number width)`.
fn sbs_widths(iw: usize, info: Option<&Vec<LineInfo>>) -> (usize, usize, usize, usize) {
    let half = iw.saturating_sub(1) / 2;
    let (lw, rw) = (half, iw.saturating_sub(1 + half));
    let nw = fit_num_width(num_width(info), 1, lw.min(rw).saturating_sub(1), 12);
    let gw = if nw == 0 { 0 } else { nw + 1 };
    (gw, lw.saturating_sub(1 + gw), rw.saturating_sub(1 + gw), nw)
}

/// The review diff side by side: the old side left, the new side right.
///
/// Deletions pair with the additions that replace them, so a rewritten line
/// reads across. File and `@@` headers and pending comments span both columns;
/// local worktree edits stay on the new side. `diff_scroll` counts rows here,
/// not diff lines.
fn render_sbs_diff(f: &mut Frame, st: &mut State, inner: Rect, path: &str) {
    let (vh, iw) = (inner.height as usize, inner.width as usize);
    let n_lines = source_maps(st, path).0.get(path).map_or(0, Vec::len);
    if n_lines == 0 {
        st.diff_scroll = 0;
        st.diff_reveal_pending = false;
        st.diff_reveal_tail = false;
        st.diff_reveal_tail = false;
        let msg = Line::styled("(no diff — binary, removed, or too large)", theme::dim());
        f.render_widget(Paragraph::new(msg), inner);
        return;
    }
    let no_lines = Vec::new();
    let diff_lines: &[String] = source_maps(st, path).0.get(path).unwrap_or(&no_lines);
    let rows = crate::diff::side_by_side(diff_lines);
    let row_by_line = crate::diff::sbs_row_by_line(&rows, n_lines);

    let stop_shown = shows_stop(st);
    let sel = if stop_shown && !st.comment_mode {
        focused_stop(st)
    } else {
        None
    };
    let on_comment = matches!(sel, Some(Stop::Pending(_) | Stop::Thread(_)));
    let cur_hr = match stop_shown && !on_comment {
        true => current_hunk_range(st, path),
        false => None,
    };
    // Only recenter after a keyboard navigation; mouse/PgUp/Dn scroll freely.
    let target = if !st.diff_reveal_pending {
        None
    } else if st.comment_mode {
        Some((st.comment_line, st.comment_line + 1))
    } else if stop_shown {
        stop_reveal(st, path)
    } else {
        None
    };
    // The scroll counts rows here, so the stop becomes a row range.
    let target = target.map(|(s, e)| {
        let lo = row_by_line.get(s).copied().unwrap_or(0);
        let hi = row_by_line.get(e.saturating_sub(1)).copied().unwrap_or(lo);
        (lo, hi + 1)
    });
    let mut scroll = reveal_start(st.diff_scroll, target, rows.len());

    let (sel_lo, sel_hi) = if st.comment_mode {
        let anchor = st.comment_start.unwrap_or(st.comment_line);
        (anchor.min(st.comment_line), anchor.max(st.comment_line))
    } else {
        (1usize, 0usize) // empty
    };

    let pending_here: Vec<(usize, &PendingComment)> = st
        .pending
        .iter()
        .enumerate()
        .filter(|(_, c)| c.path == path)
        .collect();
    let threads_here: Vec<(usize, &ReviewThread)> = st
        .threads
        .iter()
        .enumerate()
        .filter(|(_, t)| t.path == path)
        .collect();
    let top = top_threads(st, path);
    let now = now_epoch();
    let info_here = source_maps(st, path).1.get(path);
    // The rows down to the stop name the diff lines to color: the reveal can
    // still carry the scroll on to them.
    let end = target.map_or(scroll, |(_, hi)| hi.max(scroll)) + vh;
    let seen = rows.iter().take(end);
    let upto = seen
        .flat_map(|r| [r.left, r.right])
        .flatten()
        .max()
        .map_or(0, |i| i + 1);
    let hl = st
        .highlight
        .paint(path, diff_lines, info_here, &st.blobs, upto);
    // The local diff already is the edits, so there is nothing to overlay on it.
    let overlay = match (
        is_local_diff(st, path),
        st.edit_diff_by_file.get(path),
        st.edit_info_by_file.get(path),
    ) {
        (false, Some(l), Some(inf)) if !l.is_empty() => Some(crate::diff::local_overlay(l, inf)),
        _ => None,
    };
    // A locally re-added line that the PR deleted is a restore, not an addition.
    let pr_deleted: HashSet<&str> = diff_lines
        .iter()
        .filter(|l| l.starts_with('-') && !l.starts_with("---"))
        .map(|l| &l[1..])
        .collect();

    let (gw, ltw, rtw, nw) = sbs_widths(iw, info_here);

    let new_side = |i: usize| info_here.and_then(|inf| inf.get(i)).and_then(|&(_, n)| n);
    let cell = |idx: Option<usize>, tw: usize, is_new: bool| -> SbsCell {
        let Some(i) = idx else {
            return SbsCell::blank(nw);
        };
        let ln = &diff_lines[i];
        let (old, new) = info_here
            .and_then(|inf| inf.get(i))
            .copied()
            .unwrap_or((None, None));
        let current = cur_hr.map_or(false, |(s, e)| s <= i && i < e);
        let selected = sel_lo <= i && i <= sel_hi;
        // Only the new side can hold a line the worktree has since removed.
        let local_del = is_new
            && overlay
                .as_ref()
                .zip(new_side(i))
                .map_or(false, |(ov, l)| ov.deleted_heads.contains(&l));
        let seen = !is_local_diff(st, path) && line_seen(st, path, i);
        let kind = theme::classify_diff_line(ln);
        let bg = match seen {
            true => theme::diff_seen_row_style(kind, current),
            false => theme::diff_row_style(kind, current),
        };
        if local_del {
            return SbsCell::plain(
                gutter(&[if is_new { new } else { old }], nw),
                &ln.replace('\t', "    "),
                tw,
                theme::local_del(),
                "▎",
                theme::local_marker(),
            );
        }
        SbsCell {
            gutter: gutter(&[if is_new { new } else { old }], nw),
            num_style: theme::diff_number_style(kind, current).patch(bg),
            rows: wrap_code(&code_spans(ln, hl.row(i), current), tw.max(1)),
            row_style: if selected {
                bg.patch(theme::picked())
            } else {
                bg
            },
            marker: if selected {
                "▶"
            } else if current {
                "▌"
            } else {
                " "
            },
            m_style: if selected {
                theme::focus()
            } else if current {
                theme::hunk_marker().patch(bg)
            } else {
                bg
            },
        }
    };
    // Local additions belong to the new side, so they fill the right column.
    let local_cell = |add: &str| -> SbsCell {
        let prefix = if pr_deleted.contains(add) { ' ' } else { '+' };
        SbsCell::plain(
            gutter(&[None], nw), // the worktree has not numbered it yet
            &format!("{prefix}{}", add.replace('\t', "    ")),
            rtw,
            theme::local_add(),
            "▎",
            theme::local_marker(),
        )
    };

    let mut out: Vec<Line> = Vec::new();
    let mut whole = scroll;
    for _ in 0..REVEAL_TRIES {
        out = Vec::new();
        let mut top_done = false;
        let mut drawn = scroll;
        // A thread the diff cannot anchor any more reads at the top of the file.
        if scroll == 0 {
            for (ti, t) in &top {
                push_rows(
                    &mut out,
                    vh,
                    thread_rows(t, iw, sel == Some(Stop::Thread(*ti)), now),
                );
            }
        }
        for (r, row) in rows.iter().enumerate().skip(scroll) {
            if out.len() >= vh {
                break;
            }
            drawn = r + 1;
            // Local additions anchored before the first head line show once, up top.
            if let (Some(ov), false) = (&overlay, top_done) {
                if row.right.and_then(new_side).is_some() {
                    for add in &ov.adds_top {
                        push_sbs_row(
                            &mut out,
                            vh,
                            (ltw, rtw),
                            SbsCell::blank(nw),
                            local_cell(add),
                        );
                    }
                    top_done = true;
                }
            }
            if row.wide {
                let Some(i) = row.line() else { continue };
                push_sbs_wide(&mut out, vh, &diff_lines[i], iw, gw, nw);
            } else {
                push_sbs_row(
                    &mut out,
                    vh,
                    (ltw, rtw),
                    cell(row.left, ltw, false),
                    cell(row.right, rtw, true),
                );
            }
            // Local additions inserted after this head line (orange, new side).
            if let (Some(ov), Some(l)) = (&overlay, row.right.and_then(new_side)) {
                for add in ov.adds_after.get(&l).into_iter().flatten() {
                    push_sbs_row(
                        &mut out,
                        vh,
                        (ltw, rtw),
                        SbsCell::blank(nw),
                        local_cell(add),
                    );
                }
            }
            // Comments anchored to either side, spanning both columns.
            let mut seen = None;
            for i in [row.left, row.right].into_iter().flatten() {
                if seen == Some(i) {
                    continue;
                }
                seen = Some(i);
                let Some(&(old, new)) = info_here.and_then(|inf| inf.get(i)) else {
                    continue;
                };
                let hit = |line: Option<i64>, side: &str| match side {
                    "LEFT" => old == line,
                    _ => new == line,
                };
                for (ci, c) in &pending_here {
                    if hit(Some(c.line), &c.side) {
                        push_rows(
                            &mut out,
                            vh,
                            pending_rows(c, iw, sel == Some(Stop::Pending(*ci))),
                        );
                    }
                }
                for (ti, t) in &threads_here {
                    if t.line.is_some() && hit(t.line, &t.side) {
                        push_rows(
                            &mut out,
                            vh,
                            thread_rows(t, iw, sel == Some(Stop::Thread(*ti)), now),
                        );
                    }
                }
            }
        }
        let drawn = if out.len() >= vh {
            drawn.saturating_sub(1)
        } else {
            drawn
        };
        whole = drawn;
        match target.and_then(|t| reveal_again(scroll, t, drawn, st.diff_reveal_tail)) {
            Some(next) => scroll = next,
            None => break,
        }
    }
    let first_line = |r: usize| {
        rows.get(r)
            .and_then(|r| [r.left, r.right].into_iter().flatten().min())
    };
    st.diff_view = DiffView {
        start_line: first_line(scroll).unwrap_or(0),
        end_line: first_line(whole).unwrap_or(n_lines),
    };
    st.diff_scroll = scroll;
    st.diff_reveal_pending = false;
    st.diff_reveal_tail = false;
    f.render_widget(Paragraph::new(out), inner);
    add_code_pane(st, inner, 2 + gw, ltw);
    add_code_pane(st, inner, 1 + gw + ltw + 1 + 2 + gw, rtw);
}

/// Mark the code column `text_w` wide, `x` cells into `inner`, as one the
/// mouse can select. The column starts past the diff marker.
fn add_code_pane(st: &mut State, inner: Rect, x: usize, text_w: usize) {
    let rect = Rect {
        x: inner.x + x as u16,
        width: text_w.saturating_sub(1) as u16,
        ..inner
    };
    if rect.width > 0 && rect.right() <= inner.right() {
        st.code_panes.push(CodePane {
            rect,
            rows: Vec::new(),
        });
    }
}

/// Keep what the code panes show, for a drag to copy, and paint the selection.
fn snapshot_code_panes(f: &mut Frame, st: &mut State) {
    let buf = f.buffer_mut();
    for pane in &mut st.code_panes {
        let r = pane.rect;
        pane.rows = (r.y..r.bottom())
            .map(|y| {
                (r.x..r.right())
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect();
    }
    let Some(sel) = st.code_select.filter(|s| s.anchor != s.head) else {
        return;
    };
    let Some(pane) = st.code_panes.get(sel.pane) else {
        return;
    };
    let (from, to) = if sel.anchor <= sel.head {
        (sel.anchor, sel.head)
    } else {
        (sel.head, sel.anchor)
    };
    let r = pane.rect;
    for y in from.0..=to.0.min(r.height.saturating_sub(1)) {
        let lo = if y == from.0 { from.1 } else { 0 };
        let hi = if y == to.0 {
            to.1
        } else {
            r.width.saturating_sub(1)
        };
        for x in lo..=hi.min(r.width.saturating_sub(1)) {
            let cell = &mut buf[(r.x + x, r.y + y)];
            cell.set_style(theme::selection());
        }
    }
}

/// The text between two inclusive (row, column) cells of a pane, in reading
/// order. Each row drops the padding after its code.
pub fn selected_cells(rows: &[Vec<String>], a: (u16, u16), b: (u16, u16)) -> String {
    let (from, to) = if a <= b { (a, b) } else { (b, a) };
    let mut lines = Vec::new();
    for y in from.0..=to.0 {
        let Some(row) = rows.get(y as usize) else {
            break;
        };
        let lo = if y == from.0 { from.1 as usize } else { 0 };
        let hi = if y == to.0 {
            to.1 as usize + 1
        } else {
            row.len()
        };
        let text: String = row[lo.min(row.len())..hi.min(row.len())].concat();
        lines.push(text.trim_end().to_string());
    }
    lines.join("\n")
}

/// Body rows an unfocused review thread keeps, before it folds.
const THREAD_FOLD: usize = 12;

/// Now, in seconds since the epoch.
fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Days from 1970-01-01 to `y-m-d`, by Howard Hinnant's civil-calendar formula.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The `y-m-d` of a day count from 1970-01-01, the inverse of [`days_from_civil`].
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// An epoch stamp as `2024-05-01 12:34` UTC.
pub fn format_stamp(at: i64) -> String {
    let (y, m, d) = civil_from_days(at.div_euclid(86_400));
    let secs = at.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// Seconds since the epoch of an ISO-8601 UTC stamp (`2024-05-01T12:34:56Z`).
fn epoch_seconds(iso: &str) -> Option<i64> {
    let (date, rest) = iso.split_once('T')?;
    let mut d = date.split('-');
    let next = |d: &mut std::str::Split<char>| d.next()?.parse::<i64>().ok();
    let (y, m, day) = (next(&mut d)?, next(&mut d)?, next(&mut d)?);
    let mut t = rest.trim_end_matches('Z').split(':');
    let (h, min) = (next(&mut t)?, next(&mut t)?);
    let s: i64 = t
        .next()
        .and_then(|v| v.split('.').next()?.parse().ok())
        .unwrap_or(0);
    Some(days_from_civil(y, m, day) * 86_400 + h * 3600 + min * 60 + s)
}

/// How old a timestamp is, in one short word.
pub fn relative_time(iso: &str, now: i64) -> String {
    let Some(then) = epoch_seconds(iso) else {
        return String::new();
    };
    let d = (now - then).max(0);
    match d {
        0..=59 => "just now".to_string(),
        60..=3_599 => format!("{}m ago", d / 60),
        3_600..=86_399 => format!("{}h ago", d / 3_600),
        86_400..=2_591_999 => format!("{}d ago", d / 86_400),
        2_592_000..=31_535_999 => format!("{}mo ago", d / 2_592_000),
        _ => format!("{}y ago", d / 31_536_000),
    }
}

/// Fold a thread's rows: the header always shows, and the rest gives way to a
/// count once it passes `max`. Returns the rows kept and how many are hidden.
fn fold_thread<T>(mut rows: Vec<T>, max: usize) -> (Vec<T>, usize) {
    if rows.len() <= max + 1 {
        return (rows, 0);
    }
    let hidden = rows.len() - max - 1;
    rows.truncate(max + 1);
    (rows, hidden)
}

/// One row of an inline note: a marker column carrying the focus, then the text
/// across the rest of the pane.
fn note_row(text: &str, iw: usize, style: Style, focused: bool) -> Line<'static> {
    let style = if focused {
        style.patch(theme::picked())
    } else {
        style
    };
    let (marker, m_style) = if focused {
        ("▌", style.patch(theme::focus()))
    } else {
        (" ", style)
    };
    Line::from(vec![
        Span::styled(marker, m_style),
        Span::styled(pad(text, iw.saturating_sub(1)), style),
    ])
}

/// The rows a pending comment of ours adds under the line it anchors to.
fn pending_rows(c: &PendingComment, iw: usize, focused: bool) -> Vec<Line<'static>> {
    let tag = match c.start_line {
        Some(s) => format!("[{}-{}] ", s.min(c.line), s.max(c.line)),
        None => String::new(),
    };
    c.body
        .lines()
        .enumerate()
        .map(|(i, bl)| {
            let gutter = if i == 0 { "▏💬 " } else { "▏   " };
            let tag = if i == 0 { tag.as_str() } else { "" };
            let text = format!("{gutter}{tag}{}", bl.replace('\t', "    "));
            note_row(&text, iw, theme::comment_inline(), focused)
        })
        .collect()
}

/// The markdown body of a thread comment, wrapped and indented under its header.
fn thread_body_rows(body: &str, indent: &str, width: usize) -> Vec<(String, Style)> {
    let avail = width.saturating_sub(indent.chars().count()).max(4);
    wrap_styled(crate::markdown::markdown_lines(body), avail)
        .into_iter()
        .map(|(text, kind)| {
            (
                format!("{indent}{}", text.replace('\t', "    ")),
                theme::thread_body().patch(theme::kind_style(kind)),
            )
        })
        .collect()
}

/// The rows an unresolved review thread adds under the line it anchors to.
///
/// The header names the author and the age; a reply hangs under it. A thread
/// the cursor is not on folds, so a long discussion never buries the code.
fn thread_rows(t: &ReviewThread, iw: usize, focused: bool, now: i64) -> Vec<Line<'static>> {
    let tw = iw.saturating_sub(1);
    let mut rows: Vec<(String, Style)> = Vec::new();
    for (i, c) in t.comments.iter().enumerate() {
        let age = relative_time(&c.created_at, now);
        let (head, indent) = if i == 0 {
            (format!("▏● @{} · {age}{}", c.author, thread_tag(t)), "▏  ")
        } else {
            (format!("▏  ↳ @{} · {age}", c.author), "▏    ")
        };
        rows.push((head, theme::thread_header()));
        rows.extend(thread_body_rows(&c.body, indent, tw));
    }
    let (mut rows, hidden) = fold_thread(rows, if focused { usize::MAX - 1 } else { THREAD_FOLD });
    if hidden > 0 {
        rows.push((format!("▏  … {hidden} more lines"), theme::thread_header()));
    }
    rows.iter()
        .map(|(text, style)| note_row(text, iw, *style, focused))
        .collect()
}

/// What a thread header says about a thread the diff has moved past.
fn thread_tag(t: &ReviewThread) -> String {
    let mut tag = String::new();
    if t.outdated {
        tag.push_str(" (outdated)");
    }
    if t.line.is_none() {
        if let Some(l) = t.original_line {
            tag.push_str(&format!(" · was line {l}"));
        }
    }
    tag
}

/// Push as many of `rows` as the pane still has room for.
fn push_rows(out: &mut Vec<Line<'static>>, vh: usize, rows: Vec<Line<'static>>) {
    for row in rows {
        if out.len() >= vh {
            return;
        }
        out.push(row);
    }
}

/// The threads of `path` the current diff cannot place, which show at the top
/// of the file instead.
fn top_threads<'a>(st: &'a State, path: &str) -> Vec<(usize, &'a ReviewThread)> {
    st.threads
        .iter()
        .enumerate()
        .filter(|(_, t)| t.path == path && thread_anchor(st, path, t).is_none())
        .collect()
}

fn line_seen(st: &State, path: &str, i: usize) -> bool {
    let key = st
        .line_keys
        .get(path)
        .and_then(|ks| ks.get(i))
        .copied()
        .flatten();
    key.zip(st.seen_lines.get(path))
        .is_some_and(|(k, seen)| seen.contains(&k))
}

fn render_diff(f: &mut Frame, st: &mut State, area: Rect) {
    let path = diff_path(st);
    let local = path.as_ref().map_or(false, |p| is_local_diff(st, p));
    let has_overlay = !local
        && path
            .as_ref()
            .map_or(false, |p| st.edit_diff_by_file.contains_key(p));
    let sbs = st.side_by_side && path.is_some();
    let title = match (&path, local) {
        (Some(p), true) => {
            format!(
                "[0] Local diff — {p}{}",
                if sbs { "  · HEAD | worktree" } else { "" }
            )
        }
        (Some(p), false) => {
            let threads = st.threads.iter().filter(|t| &t.path == p).count();
            format!(
                "[0] Diff — {p}{}{}{}{}",
                if sbs { "  · old | new" } else { "" },
                if st.ignore_whitespace {
                    "  · whitespace hidden"
                } else {
                    ""
                },
                if has_overlay { "  · +local edits" } else { "" },
                match threads {
                    0 => String::new(),
                    n => format!("  · {n} thread{}", if n == 1 { "" } else { "s" }),
                }
            )
        }
        (None, _) => "[0] Diff".to_string(),
    };
    let b = block(&title, false, false);
    let inner = b.inner(area);
    f.render_widget(b, area);
    if sbs && !(is_loading(st) && st.diff_by_file.is_empty()) {
        let p = path.unwrap();
        render_sbs_diff(f, st, inner, &p);
        return;
    }
    let (vh, iw) = (inner.height as usize, inner.width as usize);

    if is_loading(st) && st.diff_by_file.is_empty() {
        f.render_widget(
            Paragraph::new(Line::styled("Loading…", theme::dim())),
            inner,
        );
        return;
    }

    let stop_shown = shows_stop(st);
    // The picker runs inside the selected block, so the block keeps the band.
    let sel = if stop_shown && !st.comment_mode {
        focused_stop(st)
    } else {
        None
    };
    let on_comment = matches!(sel, Some(Stop::Pending(_) | Stop::Thread(_)));
    let cur_hr = match stop_shown && !on_comment {
        true => path.as_ref().and_then(|p| current_hunk_range(st, p)),
        false => None,
    };
    // Only recenter after a keyboard navigation; mouse/PgUp/Dn scroll freely.
    let target = if !st.diff_reveal_pending {
        None
    } else if st.comment_mode {
        Some((st.comment_line, st.comment_line + 1))
    } else {
        path.as_ref()
            .filter(|_| stop_shown)
            .and_then(|p| stop_reveal(st, p))
    };
    // Scroll is by diff-line index; allow reaching the last line (which may wrap
    // into several rows) rather than clamping to len - vh.
    let n_lines = path
        .as_ref()
        .and_then(|p| source_maps(st, p).0.get(p))
        .map_or(0, Vec::len);
    let mut scroll = reveal_start(st.diff_scroll, target, n_lines);

    let empty = Vec::new();
    let lines_vec = path
        .as_ref()
        .and_then(|p| source_maps(st, p).0.get(p))
        .unwrap_or(&empty);
    let placeholder;
    let diff_lines: &[String] = if lines_vec.is_empty() && path.is_some() {
        placeholder = vec!["(no diff — binary, removed, or too large)".to_string()];
        &placeholder
    } else {
        lines_vec
    };

    let (sel_lo, sel_hi) = if st.comment_mode {
        let anchor = st.comment_start.unwrap_or(st.comment_line);
        (anchor.min(st.comment_line), anchor.max(st.comment_line))
    } else {
        (1usize, 0usize) // empty
    };

    // Comments to show inline (matched to the shown diff via info_here).
    let inline_notes = !local;
    let pending_here: Vec<(usize, &PendingComment)> = match &path {
        Some(p) if inline_notes => st
            .pending
            .iter()
            .enumerate()
            .filter(|(_, c)| &c.path == p)
            .collect(),
        _ => Vec::new(),
    };
    let threads_here: Vec<(usize, &ReviewThread)> = match &path {
        Some(p) if inline_notes => st
            .threads
            .iter()
            .enumerate()
            .filter(|(_, t)| &t.path == p)
            .collect(),
        _ => Vec::new(),
    };
    let top = match &path {
        Some(p) if inline_notes => top_threads(st, p),
        _ => Vec::new(),
    };
    let now = now_epoch();
    let info_here = path.as_ref().and_then(|p| source_maps(st, p).1.get(p));
    let seen = |i: usize| !local && path.as_ref().is_some_and(|p| line_seen(st, p, i));

    // Local (uncommitted) worktree edits to overlay in orange on the PR diff. The
    // local diff already *is* the edits, so no overlay there.
    let overlay = if local {
        None
    } else {
        path.as_ref().and_then(|p| {
            match (st.edit_diff_by_file.get(p), st.edit_info_by_file.get(p)) {
                (Some(l), Some(inf)) if !l.is_empty() => Some(crate::diff::local_overlay(l, inf)),
                _ => None,
            }
        })
    };

    // PR-deleted line contents: a locally re-added line matching one is a
    // *restore* (shown like context, leading space) rather than a new `+` line.
    let pr_deleted: HashSet<&str> = diff_lines
        .iter()
        .filter(|l| l.starts_with('-') && !l.starts_with("---"))
        .map(|l| &l[1..])
        .collect();

    // The lines down to the stop want their colors too: the reveal can still
    // carry the scroll on to them.
    let upto = target.map_or(scroll, |(_, hi)| hi.max(scroll)) + vh;
    let hl = match &path {
        Some(p) => st
            .highlight
            .paint(p, diff_lines, info_here, &st.blobs, upto),
        None => Painted::default(),
    };

    // The gutter carries both line numbers, old then new; the text column takes
    // what is left after the marker.
    let nw = fit_num_width(num_width(info_here), 2, iw.saturating_sub(1), 16);
    let gw = if nw == 0 { 0 } else { 2 * (nw + 1) };
    let blank = gutter(&[None, None], nw);
    let tw = iw.saturating_sub(1 + gw); // text width (1 col for the marker)
                                        // Emit local additions (orange, "▎" marker) — as many wrapped rows as fit.
                                        // Keep the diff column aligned: real additions/edits get a `+`, a restored
                                        // line gets a space so it lines up with the surrounding context. The
                                        // worktree has not numbered them yet, so their gutter stays blank.
    let push_adds = |out: &mut Vec<Line>, adds: &[String]| {
        for add in adds {
            let prefix = if pr_deleted.contains(add.as_str()) {
                ' '
            } else {
                '+'
            };
            let shown = format!("{prefix}{}", add.replace('\t', "    "));
            for (k, row) in wrap_code(&[(Style::default(), shown)], tw)
                .into_iter()
                .enumerate()
            {
                if out.len() >= vh {
                    return;
                }
                let chunk: String = row.into_iter().map(|(_, t)| t).collect();
                let marker = if k > 0 { " " } else { "▎" };
                out.push(Line::from(vec![
                    Span::styled(marker, theme::local_marker()),
                    Span::styled(blank.clone(), theme::dim()),
                    Span::styled(pad(&chunk, tw), theme::local_add()),
                ]));
            }
        }
    };

    let mut out: Vec<Line> = Vec::new();
    let mut whole = scroll;
    for _ in 0..REVEAL_TRIES {
        out = Vec::new();
        let mut top_done = false;
        let mut i = scroll;
        // A thread the diff cannot anchor any more reads at the top of the file.
        if i == 0 {
            for (ti, t) in &top {
                push_rows(
                    &mut out,
                    vh,
                    thread_rows(t, iw, sel == Some(Stop::Thread(*ti)), now),
                );
            }
        }
        while out.len() < vh && i < diff_lines.len() {
            let ln = &diff_lines[i];
            let new_side = info_here.and_then(|info| info.get(i)).and_then(|&(_, n)| n);
            let current = cur_hr.map_or(false, |(s, e)| s <= i && i < e);
            let selected = sel_lo <= i && i <= sel_hi;
            // A head line removed locally: draw it struck-through in orange.
            let local_del = overlay
                .as_ref()
                .zip(new_side)
                .map_or(false, |(ov, l)| ov.deleted_heads.contains(&l));

            // Local additions anchored before the first head line show once, up top.
            if let (Some(ov), false) = (&overlay, top_done) {
                if new_side.is_some() {
                    push_adds(&mut out, &ov.adds_top);
                    top_done = true;
                }
            }

            // Long lines wrap onto continuation rows so nothing is cut off.
            let nos = info_here
                .and_then(|info| info.get(i))
                .copied()
                .unwrap_or((None, None));
            let row = DiffRow {
                line: ln,
                hl: hl.row(i),
                nos: &[nos.0, nos.1],
                current,
                selected,
                local_del,
                seen: seen(i),
            };
            push_diff_rows(&mut out, vh, &row, nw, tw, true);
            // Local additions inserted after this head line (orange).
            if let (Some(ov), Some(l)) = (&overlay, new_side) {
                if let Some(adds) = ov.adds_after.get(&l) {
                    push_adds(&mut out, adds);
                }
            }
            // Inline any comment or thread anchored to this line.
            if let Some(&(old, new)) = info_here.and_then(|info| info.get(i)) {
                let hit = |line: Option<i64>, side: &str| match side {
                    "LEFT" => old == line,
                    _ => new == line,
                };
                for (ci, c) in &pending_here {
                    if hit(Some(c.line), &c.side) {
                        push_rows(
                            &mut out,
                            vh,
                            pending_rows(c, iw, sel == Some(Stop::Pending(*ci))),
                        );
                    }
                }
                for (ti, t) in &threads_here {
                    if t.line.is_some() && hit(t.line, &t.side) {
                        push_rows(
                            &mut out,
                            vh,
                            thread_rows(t, iw, sel == Some(Stop::Thread(*ti)), now),
                        );
                    }
                }
            }
            i += 1;
        }
        let drawn = if out.len() >= vh {
            i.saturating_sub(1)
        } else {
            i
        };
        whole = drawn;
        match target.and_then(|t| reveal_again(scroll, t, drawn, st.diff_reveal_tail)) {
            Some(next) => scroll = next,
            None => break,
        }
    }
    st.diff_view = DiffView {
        start_line: scroll,
        end_line: whole,
    };
    st.diff_scroll = scroll;
    st.diff_reveal_pending = false;
    st.diff_reveal_tail = false;
    f.render_widget(Paragraph::new(out), inner);
    if path.is_some() {
        add_code_pane(st, inner, 2 + gw, tw);
    }
}

fn render_pr_details(f: &mut Frame, st: &mut State, area: Rect) {
    let pr = st.prs.get(st.pr_idx);
    if let Some(p) = pr.filter(|p| p.is_branch()) {
        let b = block(&format!("Branch {}", p.head), false, false);
        let inner = b.inner(area);
        f.render_widget(b, area);
        let out = vec![
            Line::styled(
                format!("Last commit by {}, {}", p.author, p.updated_at),
                theme::dim(),
            ),
            Line::from(""),
            Line::from(
                "No PR. Enter opens the branch: its commits since the default branch, or the",
            ),
            Line::from("last commits of the default branch itself. Comments stay local."),
        ];
        f.render_widget(Paragraph::new(out), inner);
        return;
    }
    let (title, data) = match pr {
        Some(p) => (
            format!("PR #{} · {}", p.number, p.title),
            st.pr_details.get(&p.number),
        ),
        None => ("PR details".to_string(), None),
    };
    let busy = matches!(data, Some(None));
    let b = block(&title, false, busy);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let (vh, iw) = (inner.height as usize, inner.width as usize);
    match data {
        Some(Some(v)) => {
            let lines = wrap_styled(format_pr_details(v), iw.saturating_sub(1));
            st.details_scroll = st.details_scroll.min(lines.len().saturating_sub(vh));
            let out: Vec<Line> = lines
                .iter()
                .skip(st.details_scroll)
                .take(vh)
                .map(|(t, k)| Line::styled(t.replace('\t', "    "), theme::kind_style(*k)))
                .collect();
            f.render_widget(Paragraph::new(out), inner);
        }
        _ => f.render_widget(
            Paragraph::new(Line::styled("Loading…", theme::dim())),
            inner,
        ),
    }
}

fn render_commit_detail(f: &mut Frame, st: &State, area: Rect) {
    // Not focused: the focus is on the list this previews, and two lit borders
    // read as two places the keys apply.
    let b = block("Commit", false, false);
    let inner = b.inner(area);
    f.render_widget(b, area);
    if st.commits.is_empty() {
        f.render_widget(
            Paragraph::new(Line::styled("No commits", theme::dim())),
            inner,
        );
        return;
    }
    let c = &st.commits[st.commit_idx.min(st.commits.len() - 1)];
    let mut out = vec![
        Line::styled(format!("{}  {}", c.short(), c.headline), theme::title()),
        Line::styled(format!("{}   {}", c.author, c.date), theme::dim()),
        Line::from(""),
    ];
    for bl in c.body.lines() {
        out.push(Line::from(bl.to_string()));
    }
    f.render_widget(Paragraph::new(out), inner);
}

fn render_pending_detail(f: &mut Frame, st: &State, area: Rect) {
    let b = block("Pending comment", false, false);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let iw = inner.width as usize;
    if st.pending.is_empty() {
        f.render_widget(
            Paragraph::new(Line::styled("No pending comments", theme::dim())),
            inner,
        );
        return;
    }
    let c = &st.pending[st.pending_idx.min(st.pending.len() - 1)];
    let mut out = vec![Line::styled(
        format!("{}:{}", c.path, c.line),
        theme::title(),
    )];
    let (hunk_lines, target) = hunk_for_comment(st, c);
    if hunk_lines.is_empty() {
        out.push(Line::styled("(hunk not in current diff)", theme::dim()));
    } else {
        for (j, ln) in hunk_lines.iter().enumerate() {
            let is_t = target == Some(j);
            let marker = if is_t { "▌" } else { " " };
            out.push(Line::from(vec![
                Span::styled(marker, theme::comment_marker()),
                Span::styled(ln.replace('\t', "    "), theme::diff_line_style(ln, false)),
            ]));
        }
    }
    out.push(Line::styled("─".repeat(iw.saturating_sub(1)), theme::dim()));
    out.push(Line::styled("Comment:", theme::focus()));
    for bl in c.body.lines() {
        out.push(Line::from(bl.to_string()));
    }
    f.render_widget(Paragraph::new(out), inner);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// The wrapped text of a modal, scrolled to keep the cursor in view, with the
/// mouse selection highlighted.
fn draw_text(
    f: &mut Frame,
    ta: &textbuffer::TextArea,
    rect: Rect,
    sel: Option<TextSelect>,
    cursor: bool,
) -> ModalText {
    let height = rect.height as usize;
    let (visual, cur_vrow, cur_vcol) = textbuffer::wrap(ta, rect.width.max(1) as usize);
    let first = cur_vrow.saturating_sub(height.saturating_sub(1));
    let range = sel
        .filter(|s| s.anchor != s.head)
        .map(|s| textbuffer::select_range(s.anchor, s.head));
    let out: Vec<Line> = visual
        .iter()
        .skip(first)
        .take(height)
        .map(|(lrow, start, text)| selectable_row(*lrow, *start, text, range))
        .collect();
    f.render_widget(Paragraph::new(out), rect);
    if cursor && cur_vrow - first < height {
        let cx = rect.x + (cur_vcol as u16).min(rect.width.saturating_sub(1));
        f.set_cursor_position((cx, rect.y + (cur_vrow - first) as u16));
    }
    ModalText {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
        first,
    }
}

fn selectable_row(
    lrow: usize,
    start: usize,
    text: &str,
    range: Option<((usize, usize), (usize, usize))>,
) -> Line<'static> {
    let Some((from, to)) = range else {
        return Line::from(text.to_string());
    };
    let spans: Vec<Span> = text
        .chars()
        .enumerate()
        .map(|(i, ch)| {
            let at = (lrow, start + i);
            let style = if from <= at && at < to {
                theme::selection()
            } else {
                Style::default()
            };
            Span::styled(ch.to_string(), style)
        })
        .collect();
    Line::from(spans)
}

fn draw_editor(
    f: &mut Frame,
    ta: &textbuffer::TextArea,
    sel: Option<TextSelect>,
    inner: Rect,
    help: &str,
) -> ModalText {
    let text = draw_text(
        f,
        ta,
        Rect {
            height: inner.height.saturating_sub(1),
            ..inner
        },
        sel,
        true,
    );
    let help_y = inner.y + inner.height.saturating_sub(1);
    f.render_widget(
        Paragraph::new(help.to_string()).style(theme::keys()),
        Rect {
            x: inner.x,
            y: help_y,
            width: inner.width,
            height: 1,
        },
    );
    text
}

/// The shared comment-editor modal (used by both new-comment and edit-comment):
/// a centered box with a title, the wrapped text editor and a shortcuts line.
fn draw_modal_editor(
    f: &mut Frame,
    area: Rect,
    ta: &textbuffer::TextArea,
    sel: Option<TextSelect>,
    title: &str,
    help: &str,
) -> ModalText {
    let rect = centered(
        area,
        120.min(area.width.saturating_sub(4)),
        18.min(area.height.saturating_sub(4)),
    );
    let b = block(title, true, false);
    let inner = b.inner(rect);
    f.render_widget(Clear, rect);
    f.render_widget(b, rect);
    draw_editor(f, ta, sel, inner, help)
}

/// A commit's hooks while they run, and what they said if they refused.
///
/// Tall and wide: hook output is the kind of thing you scroll back through, and
/// a five-line window turns a stack trace into a puzzle. Red when it failed —
/// that is the whole signal, since a passing run closes itself.
fn render_hooks(
    f: &mut Frame,
    area: Rect,
    title: &str,
    lines: &[String],
    failed: bool,
    scroll: usize,
) {
    let rect = centered(
        area,
        100.min(area.width.saturating_sub(4)),
        26.min(area.height.saturating_sub(2)),
    );
    let bs = if failed {
        theme::hook_failed()
    } else {
        theme::border_focused()
    };
    let label = format!(" {title}{} ", if failed { "" } else { " ⏳" });
    let b = Block::default()
        .borders(Borders::ALL)
        .border_style(bs)
        .title(Span::styled(label, bs));
    let inner = b.inner(rect);
    f.render_widget(Clear, rect);
    f.render_widget(b, rect);

    let body_h = inner.height.saturating_sub(1) as usize;
    // Follows the tail while it runs; a failure stops so the error stays put.
    let start = if failed {
        scroll.min(lines.len().saturating_sub(1))
    } else {
        lines.len().saturating_sub(body_h)
    };
    let shown: Vec<Line> = lines
        .iter()
        .skip(start)
        .take(body_h)
        .map(|l| Line::from(Span::raw(l.clone())))
        .collect();
    f.render_widget(
        Paragraph::new(shown),
        Rect {
            height: body_h as u16,
            ..inner
        },
    );

    let help = if failed {
        "j/k: scroll · Esc: close"
    } else {
        "running… · Esc: hide (they carry on)"
    };
    let help_y = inner.y + inner.height.saturating_sub(1);
    f.render_widget(
        Paragraph::new(help).style(theme::keys()),
        Rect {
            x: inner.x,
            y: help_y,
            width: inner.width,
            height: 1,
        },
    );
}

/// The archive modal: the batches on the left, the selected batch's comments
/// on the right.
fn render_archive(f: &mut Frame, area: Rect, batches: &[ArchiveBatch], idx: usize, scroll: usize) {
    let rect = centered(
        area,
        110.min(area.width.saturating_sub(4)),
        30.min(area.height.saturating_sub(4)),
    );
    let b = block("Comment history", true, false);
    let inner = b.inner(rect);
    f.render_widget(Clear, rect);
    f.render_widget(b, rect);
    let body_h = inner.height.saturating_sub(1) as usize;
    let list_w = 34.min(inner.width / 2);
    let list = Rect {
        width: list_w,
        height: body_h as u16,
        ..inner
    };
    let detail_x = inner.x + list_w + 1;
    let detail = Rect {
        x: detail_x,
        width: inner.width.saturating_sub(list_w + 1),
        height: body_h as u16,
        ..inner
    };

    let idx = idx.min(batches.len().saturating_sub(1));
    let first = idx.saturating_sub(body_h.saturating_sub(1));
    let mut rows = Vec::new();
    for (i, batch) in batches.iter().enumerate().skip(first).take(body_h) {
        let n = batch.comments.len();
        let text = format!("{} {:<7} {n}", format_stamp(batch.at), batch.kind);
        let style = if i == idx {
            theme::selection()
        } else {
            archive_kind_style(&batch.kind)
        };
        rows.push(Line::styled(pad(&text, list_w as usize), style));
    }
    f.render_widget(Paragraph::new(rows), list);
    for y in inner.y..inner.y + body_h as u16 {
        f.render_widget(
            Paragraph::new(Line::styled("│", theme::dim())),
            Rect {
                x: inner.x + list_w,
                y,
                width: 1,
                height: 1,
            },
        );
    }

    if let Some(batch) = batches.get(idx) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        for c in &batch.comments {
            let loc = match c.start_line {
                Some(s) => format!("{}:{s}-{}", c.path, c.line),
                None => format!("{}:{}", c.path, c.line),
            };
            lines.push(Line::styled(loc, theme::focus()));
            for (text, style) in thread_body_rows(&c.body, "  ", detail.width.max(1) as usize) {
                lines.push(Line::styled(text, style));
            }
            lines.push(Line::from(""));
        }
        let scroll = scroll.min(lines.len().saturating_sub(1));
        let shown: Vec<Line<'static>> = lines.into_iter().skip(scroll).take(body_h).collect();
        f.render_widget(Paragraph::new(shown), detail);
    }

    let help_y = inner.y + inner.height.saturating_sub(1);
    f.render_widget(
        Paragraph::new("j/k: batch · J/K: scroll · Enter: restore to pending · Esc: close")
            .style(theme::keys()),
        Rect {
            x: inner.x,
            y: help_y,
            width: inner.width,
            height: 1,
        },
    );
}

fn archive_kind_style(kind: &str) -> Style {
    match kind {
        "posted" => theme::local_add(),
        "refused" | "dropped" => theme::local_del(),
        _ => theme::dim(),
    }
}

fn render_overlay(f: &mut Frame, st: &State) -> Option<ModalText> {
    let area = f.area();
    let sel = st.text_select;
    match &st.overlay {
        Overlay::None => None,
        Overlay::Comment {
            ta,
            path,
            line,
            side,
            start_line,
            ..
        } => {
            let where_ = match start_line {
                Some(s) => format!("{path}:{s}-{line}"),
                None => format!("{path}:{line} ({side})"),
            };
            Some(draw_modal_editor(f, area, ta, sel, &format!("Comment on {where_}"),
                "Enter: add · Alt+Enter: newline · Ctrl+S: suggestion · Ctrl+Bksp: del word · Esc: back"))
        }
        Overlay::Edit { ta, path, line, .. } => Some(draw_modal_editor(
            f,
            area,
            ta,
            sel,
            &format!("Edit comment on {path}:{line}"),
            "Enter: save · Alt+Enter: newline · Ctrl+S: suggestion · Ctrl+D: delete · Esc: cancel",
        )),
        Overlay::CommitMsg { ta, kind } => {
            let n = st.edit_files.len();
            let what = match kind {
                CommitKind::Amend => format!("Amend HEAD with {n} file(s)"),
                CommitKind::NoVerify => format!("Commit {n} file(s) locally · no hooks"),
                CommitKind::New => format!("Commit {n} file(s) locally"),
            };
            Some(draw_modal_editor(
                f,
                area,
                ta,
                sel,
                &what,
                "Enter: commit · Alt+Enter: newline · Ctrl+Bksp: del word · Esc: cancel",
            ))
        }
        Overlay::Hooks {
            title,
            lines,
            failed,
            scroll,
        } => {
            render_hooks(f, area, title, lines, *failed, *scroll);
            None
        }
        Overlay::Ask { ta } => Some(draw_modal_editor(
            f,
            area,
            ta,
            sel,
            "Ask Claude about this hunk",
            "Enter: launch Claude · Alt+Enter: newline · Ctrl+Bksp: del word · Esc: cancel",
        )),
        Overlay::PrNumber { ta } => Some(draw_modal_editor(
            f,
            area,
            ta,
            sel,
            "Open a PR by number or URL, or a branch by name",
            "Enter: open · Esc: cancel",
        )),
        Overlay::Confirm { prompt, .. } => {
            let w = (prompt.chars().count() as u16 + 6).clamp(30, area.width.saturating_sub(4));
            let rect = centered(area, w, 5);
            let b = block("Confirm", true, false);
            let inner = b.inner(rect);
            f.render_widget(Clear, rect);
            f.render_widget(b, rect);
            f.render_widget(Paragraph::new(prompt.clone()), inner);
            let help_y = inner.y + inner.height.saturating_sub(1);
            f.render_widget(
                Paragraph::new("y: confirm · any other key: cancel").style(theme::keys()),
                Rect {
                    x: inner.x,
                    y: help_y,
                    width: inner.width,
                    height: 1,
                },
            );
            None
        }
        Overlay::Archive {
            batches,
            idx,
            scroll,
        } => {
            render_archive(f, area, batches, *idx, *scroll);
            None
        }
        Overlay::Review {
            ta,
            editing,
            choice,
        } => {
            let rect = centered(
                area,
                90.min(area.width.saturating_sub(4)),
                22.min(area.height.saturating_sub(4)),
            );
            let title = format!(
                "Finish review · {} pending comment{}",
                st.pending.len(),
                if st.pending.len() == 1 { "" } else { "s" }
            );
            let b = block(&title, true, false);
            let inner = b.inner(rect);
            f.render_widget(Clear, rect);
            f.render_widget(b, rect);
            let choices_h = SUBMIT_CHOICES.len() as u16;
            let editor_h = inner.height.saturating_sub(choices_h + 2);
            let text = draw_text(
                f,
                ta,
                Rect {
                    height: editor_h,
                    ..inner
                },
                sel,
                *editing,
            );
            // divider
            let div_y = inner.y + editor_h;
            f.render_widget(
                Paragraph::new(Line::styled("─".repeat(inner.width as usize), theme::dim())),
                Rect {
                    x: inner.x,
                    y: div_y,
                    width: inner.width,
                    height: 1,
                },
            );
            // choices
            for (i, (_, label)) in SUBMIT_CHOICES.iter().enumerate() {
                let focused_choice = !*editing && i == *choice;
                let style = if focused_choice {
                    theme::selection()
                } else if !*editing {
                    theme::focus()
                } else {
                    theme::dim()
                };
                let marker = if focused_choice { "▸ " } else { "  " };
                f.render_widget(
                    Paragraph::new(Line::styled(
                        pad(&format!("{marker}{label}"), inner.width as usize),
                        style,
                    )),
                    Rect {
                        x: inner.x,
                        y: div_y + 1 + i as u16,
                        width: inner.width,
                        height: 1,
                    },
                );
            }
            let help = if *editing {
                "Shift+Enter: newline · Enter: choose event · Esc: cancel"
            } else {
                "j/k: select · Enter: submit · k at top: back · Esc: cancel"
            };
            let help_y = inner.y + inner.height.saturating_sub(1);
            f.render_widget(
                Paragraph::new(help.to_string()).style(theme::keys()),
                Rect {
                    x: inner.x,
                    y: help_y,
                    width: inner.width,
                    height: 1,
                },
            );
            Some(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_age_of_a_comment_reads_in_one_word() {
        let t0 = epoch_seconds("2024-05-01T12:00:00Z").unwrap();
        assert_eq!(t0, 1_714_564_800);
        assert_eq!(relative_time("2024-05-01T12:00:00Z", t0 + 30), "just now");
        assert_eq!(relative_time("2024-05-01T12:00:00Z", t0 + 5 * 60), "5m ago");
        assert_eq!(
            relative_time("2024-05-01T12:00:00Z", t0 + 2 * 3600),
            "2h ago"
        );
        assert_eq!(
            relative_time("2024-05-01T12:00:00Z", t0 + 3 * 86_400),
            "3d ago"
        );
        assert_eq!(
            relative_time("2024-05-01T12:00:00Z", t0 + 70 * 86_400),
            "2mo ago"
        );
        assert_eq!(
            relative_time("2024-05-01T12:00:00Z", t0 + 800 * 86_400),
            "2y ago"
        );
        // A clock that is behind the server does not read as the future.
        assert_eq!(relative_time("2024-05-01T12:00:00Z", t0 - 500), "just now");
        // Fractional seconds and a stamp we cannot read.
        assert_eq!(relative_time("2024-05-01T12:00:00.250Z", t0 + 60), "1m ago");
        assert_eq!(relative_time("yesterday", t0), "");
    }

    #[test]
    fn an_archive_stamp_reads_as_a_date_and_time() {
        assert_eq!(format_stamp(1_714_564_800), "2024-05-01 12:00");
        assert_eq!(format_stamp(0), "1970-01-01 00:00");
        assert_eq!(
            format_stamp(epoch_seconds("2031-12-31T23:59:59Z").unwrap()),
            "2031-12-31 23:59"
        );
    }

    #[test]
    fn a_long_thread_folds_to_a_count() {
        let rows: Vec<String> = (0..20).map(|i| format!("row {i}")).collect();
        let (kept, hidden) = fold_thread(rows.clone(), 12);
        assert_eq!(kept.len(), 13, "the header plus twelve rows");
        assert_eq!(kept[0], "row 0");
        assert_eq!(hidden, 7);

        // A thread that fits shows whole.
        let (kept, hidden) = fold_thread(rows[..5].to_vec(), 12);
        assert_eq!(kept.len(), 5);
        assert_eq!(hidden, 0);

        // The focused stop asks for everything.
        let (kept, hidden) = fold_thread(rows.clone(), usize::MAX - 1);
        assert_eq!(kept.len(), 20);
        assert_eq!(hidden, 0);
    }

    #[test]
    fn clamp_keeps_selection_visible() {
        assert_eq!(clamp_view(0, 5, 10, 100), 0);
        assert_eq!(clamp_view(20, 0, 10, 100), 11);
        assert_eq!(clamp_view(3, 0, 10, 100), 0);
        assert_eq!(clamp_view(0, 0, 10, 0), 0);
    }

    #[test]
    fn wrap_indented_hangs_continuation() {
        let out = wrap_indented("● #42 ", "alpha beta gamma delta", 14);
        // First line carries the prefix; continuations align under the title.
        assert_eq!(out[0], "● #42 alpha");
        assert!(out.len() >= 2);
        for l in &out[1..] {
            assert!(
                l.starts_with("      "),
                "continuation should be indented: {l:?}"
            );
        }
        // Nothing exceeds the width.
        assert!(out.iter().all(|l| l.chars().count() <= 14));
    }

    #[test]
    fn wrap_indented_hard_splits_long_word() {
        let out = wrap_indented("x ", "supercalifragilistic", 8);
        assert!(out.iter().all(|l| l.chars().count() <= 8));
        assert_eq!(out[0], "x superc");
    }

    #[test]
    fn wrap_hard_splits_long_lines() {
        assert_eq!(wrap_hard("abcdefg", 3), ["abc", "def", "g"]);
        assert_eq!(wrap_hard("abc", 3), ["abc"]);
        assert_eq!(wrap_hard("", 5), [""]);
    }

    #[test]
    fn wrap_styled_hard_splits_a_span_across_rows() {
        use ratatui::style::Color;
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);
        let rows = wrap_styled_hard(&[(red, "abcd".into()), (blue, "efgh".into())], 3);
        let shown: Vec<Vec<(Option<Color>, &str)>> = rows
            .iter()
            .map(|r| r.iter().map(|(s, t)| (s.fg, t.as_str())).collect())
            .collect();
        assert_eq!(
            shown,
            vec![
                vec![(Some(Color::Red), "abc")],
                vec![(Some(Color::Red), "d"), (Some(Color::Blue), "ef")],
                vec![(Some(Color::Blue), "gh")],
            ]
        );
    }

    #[test]
    fn wrap_styled_hard_matches_the_plain_wrap() {
        let s = Style::default();
        for (text, width) in [("abcdefg", 3), ("abc", 3), ("", 5), ("aé😀b", 2)] {
            let rows = wrap_styled_hard(&[(s, text.to_string())], width);
            let joined: Vec<String> = rows
                .iter()
                .map(|r| r.iter().map(|(_, t)| t.as_str()).collect())
                .collect();
            assert_eq!(joined, wrap_hard(text, width), "{text:?} at {width}");
        }
    }

    #[test]
    fn a_wrapped_code_row_hangs_past_the_marker() {
        let rows = wrap_code(&[(Style::default(), "+abcdef".into())], 4);
        let shown: Vec<String> = rows
            .iter()
            .map(|r| r.iter().map(|(_, t)| t.as_str()).collect())
            .collect();
        assert_eq!(shown, ["+abc", " def"]);
        assert_eq!(
            wrap_code(&[(Style::default(), "@@ -1 +1 @@".into())], 6).len(),
            2
        );
    }

    #[test]
    fn a_cell_selection_reads_rows_in_order_without_padding() {
        let rows: Vec<Vec<String>> = ["let a  ", "  b;   "]
            .iter()
            .map(|r| r.chars().map(String::from).collect())
            .collect();
        assert_eq!(selected_cells(&rows, (0, 4), (1, 2)), "a\n  b");
        assert_eq!(selected_cells(&rows, (1, 2), (0, 4)), "a\n  b");
        assert_eq!(selected_cells(&rows, (0, 0), (0, 2)), "let");
    }

    #[test]
    fn a_changed_line_colors_the_marker_apart_from_the_code() {
        let spans = code_spans("+let x = 1;", None, false);
        assert_eq!(spans[0].1, "+");
        assert_eq!(spans[0].0, theme::diff_marker_style(DiffKind::Add, false));
        assert_eq!(spans[1].1, "let x = 1;");
        // A header line stays one span, in its own style.
        assert_eq!(code_spans("@@ -1 +1 @@", None, false).len(), 1);
    }

    #[test]
    fn a_row_nobody_has_colored_yet_keeps_its_marker_and_gutter() {
        let mut out: Vec<Line<'static>> = Vec::new();
        let row = DiffRow {
            line: "+let x = 1;",
            hl: None,
            nos: &[None, Some(42)],
            current: true,
            selected: false,
            local_del: false,
            seen: false,
        };
        push_diff_rows(&mut out, 10, &row, 4, 24, true);
        assert_eq!(out.len(), 1);
        let text: String = out[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.starts_with("▌"), "{text:?}");
        assert!(text.contains("  42 "), "{text:?}");
        assert!(text.contains("+let x = 1;"), "{text:?}");
        // The whole row still sits on the added-line tint.
        assert!(out[0].spans.iter().all(|s| s.style.bg.is_some()));
    }

    #[test]
    fn reveal_asks_for_more_scroll_until_the_stop_shows() {
        // The draw stopped short of the stop: scroll on by what it missed.
        assert_eq!(reveal_again(0, (15, 18), 12, false), Some(6));
        // The stop is drawn: nothing more to do.
        assert_eq!(reveal_again(6, (15, 18), 20, false), None);
        // A stop taller than the pane keeps its first line at the top.
        assert_eq!(reveal_again(0, (5, 40), 20, false), Some(5));
        assert_eq!(reveal_again(5, (5, 40), 20, false), None);
        // A move up into it shows its last line instead.
        assert_eq!(reveal_again(5, (5, 40), 20, true), Some(25));
        assert_eq!(reveal_again(25, (5, 40), 40, true), None);
    }

    #[test]
    fn reveal_starts_no_further_down_than_the_stop() {
        assert_eq!(reveal_start(20, Some((5, 8)), 100), 5); // above → to it
        assert_eq!(reveal_start(3, Some((5, 8)), 100), 3); // below → the draw moves it
        assert_eq!(reveal_start(9, None, 100), 9);
        assert_eq!(reveal_start(9, None, 4), 3); // clamped to the last line
    }

    #[test]
    fn pr_rows_groups_with_headers() {
        use crate::models::{Category, Pr};
        let mut st = State::default();
        st.prs = vec![
            Pr {
                number: 3,
                title: "a".into(),
                head: "h".into(),
                author: "me".into(),
                node_id: String::new(),
                category: Category::Mine,
                created_at: String::new(),
                updated_at: String::new(),
            },
            Pr {
                number: 5,
                title: "b".into(),
                head: "h".into(),
                author: "x".into(),
                node_id: String::new(),
                category: Category::Review,
                created_at: String::new(),
                updated_at: String::new(),
            },
        ];
        let rows = pr_rows(&st);
        assert!(rows[0].0 && rows[0].1.starts_with("My PRs"));
        assert!(!rows[1].0 && rows[1].2 == 0);
        assert!(rows[2].0 && rows[2].1.starts_with("Requested review"));
        assert!(!rows[3].0 && rows[3].2 == 1);
    }
}
