//! External-editor integration (open a file at a line in a running nvim).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::gh::sh;
use crate::models::{State, TreeRow};
use crate::navigation::{current_hunk_editor_line, diff_path};

fn cache_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME")
        .unwrap_or_else(|_| format!("{}/.cache", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(base).join("gh-review-ui")
}

/// Launch a new Ghostty window running an interactive `claude` seeded with
/// `prompt`, in `cwd` (the PR worktree, so Claude can open the real files).
///
/// The window opens as a tab beside the TUI, so the TUI window has to form a
/// Hyprland group first.
///
/// The prompt is written to a temp file and read back into claude's argument
/// (`claude "$(cat file)"`) so a large multi-line diff survives intact without
/// depending on env-var propagation; the file is removed once read.
pub fn ask_claude(st: &mut State, prompt: &str, cwd: &str) -> Result<(), String> {
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let file = dir.join(format!("ask-{ts}.txt"));
    std::fs::write(&file, prompt).map_err(|e| e.to_string())?;
    let fp = file.display().to_string();
    // Read the prompt, delete the temp file, then hand off to claude in
    // auto-mode (skip permission prompts so it can read files freely).
    let script =
        format!("{}p=\"$(cat '{fp}')\"; rm -f '{fp}'; exec claude --dangerously-skip-permissions \"$p\"", telemetry_env_sh(st));
    if !in_group() {
        hypr_toggle_group();
        st.entered_group = true;
    }
    Command::new("ghostty")
        .arg("-e")
        .arg("bash")
        .arg("-lc")
        .arg(script)
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Launch a new Ghostty window with an interactive shell in `cwd`, as a tab
/// beside the TUI.
pub fn open_terminal(st: &mut State, cwd: &str) -> Result<(), String> {
    if !in_group() {
        hypr_toggle_group();
        st.entered_group = true;
    }
    Command::new("ghostty")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Open a PR in the default web browser (fire-and-forget).
pub fn open_pr_in_browser(owner: &str, name: &str, number: i64) {
    let repo = format!("{owner}/{name}");
    let _ = Command::new("gh")
        .args(["-R", &repo, "pr", "view", &number.to_string(), "--web"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Open any URL in the desktop's browser. `gh` opens a PR of its own, and a
/// review thread is a plain link it has no command for.
///
/// Only `https` links go through: the URL can come from the API, and
/// `xdg-open` would also run a `file:` link or read a leading `-` as an option.
pub fn open_url(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    let _ = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Put text on the system clipboard. Without `wl-copy`, the terminal gets an
/// OSC 52 request, which also reaches the local clipboard over SSH.
pub fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    if let Ok(mut child) = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
        return;
    }
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()));
    let _ = out.flush();
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The github.com page of a branch. A branch name can hold `#`, `?` or `%`,
/// which would cut the link short if they were not encoded.
pub fn github_tree_url(owner: &str, name: &str, branch: &str) -> String {
    format!("https://github.com/{}/{}/tree/{}", url_encode(owner), url_encode(name), url_encode(branch))
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

const REVIEW_TITLE: &str = "ghr-review-claude";

const REVIEW_INSTRUCTION: &str = "Lis {file} et traite tous les commentaires de revue qu'il décrit.";

pub const ASK_INSTRUCTION: &str = "Lis {file} et réponds à la question qu'il contient.";

fn has_cmd(cmd: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {cmd}"))
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn window_exists(title: &str) -> bool {
    Command::new("hyprctl")
        .args(["clients", "-j"])
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        .and_then(|v| v.as_array().map(|a| a.iter().any(|w| w["title"].as_str() == Some(title))))
        .unwrap_or(false)
}

/// The worktree to name in a prompt when the chat that gets it runs outside
/// the checkout: a manager's chat, or a Claude of our window group started
/// elsewhere.
pub fn chat_outside(st: &State) -> Option<String> {
    let root = review_cwd(st);
    if let Some(manager) = [st.active_worktree.as_str(), st.repo_root.as_str()]
        .into_iter()
        .find(|root| !root.is_empty() && crate::ipc::manager_listening(root))
    {
        return crate::ipc::manager_outside(manager).then(|| manager.to_string());
    }
    let claude = group_claude()?;
    (!std::path::Path::new(&claude.cwd).starts_with(&root)).then_some(root)
}

fn review_cwd(st: &State) -> String {
    if st.active_worktree.is_empty() { st.repo_root.clone() } else { st.active_worktree.clone() }
}

/// A Claude that runs in another window of our Hyprland group.
pub struct GroupClaude {
    address: String,
    cwd: String,
}

/// The Claude of our Hyprland group that had the focus last, if there is one.
///
/// Each terminal window owns its process tree, so a window holds a Claude when
/// a `claude` process descends from the window's pid.
pub fn group_claude() -> Option<GroupClaude> {
    let own = own_window_address()?;
    let out = Command::new("hyprctl").args(["clients", "-j"]).output().ok()?;
    let clients: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let clients = clients.as_array()?;
    let me = clients.iter().find(|c| c["address"].as_str() == Some(own.as_str()))?;
    let group: Vec<&str> = me["grouped"].as_array()?.iter().filter_map(|a| a.as_str()).collect();
    let claudes = claude_processes();
    let mut found: Vec<(i64, GroupClaude)> = clients
        .iter()
        .filter(|c| c["address"].as_str().is_some_and(|a| a != own && group.contains(&a)))
        .filter_map(|c| {
            let window_pid = c["pid"].as_u64()? as u32;
            let (pid, _) = claudes.iter().find(|(_, ancestors)| ancestors.contains(&window_pid))?;
            let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?.display().to_string();
            let address = c["address"].as_str()?.to_string();
            Some((c["focusHistoryID"].as_i64().unwrap_or(i64::MAX), GroupClaude { address, cwd }))
        })
        .collect();
    found.sort_by_key(|(focus, _)| *focus);
    found.into_iter().next().map(|(_, claude)| claude)
}

/// Every running `claude` process, with its ancestors' pids.
fn claude_processes() -> Vec<(u32, Vec<u32>)> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "claude")
        })
        .map(|pid| {
            let mut ancestors = Vec::new();
            let mut cur = pid;
            for _ in 0..12 {
                match parent_pid(cur) {
                    Some(p) if p > 1 => {
                        ancestors.push(p);
                        cur = p;
                    }
                    _ => break,
                }
            }
            (pid, ancestors)
        })
        .collect()
}

/// Type an instruction that points at `prompt` into a Claude of our window
/// group. Returns whether there was one to type into.
pub fn send_to_group_claude(prompt: &str, file_name: &str, instruction: &str) -> Result<bool, String> {
    if !has_cmd("wtype") {
        return Ok(false);
    }
    let Some(claude) = group_claude() else { return Ok(false) };
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(file_name);
    std::fs::write(&file, prompt).map_err(|e| e.to_string())?;
    let text = instruction.replace("{file}", &file.display().to_string());
    type_into(format!("address:{}", claude.address), text);
    Ok(true)
}

/// Focus `selector` and type `text` then Enter into it.
fn type_into(selector: String, text: String) {
    // The sleep lets the focus land before the keys go out, and it must not
    // block the UI thread.
    std::thread::spawn(move || {
        hypr_focus(&selector);
        std::thread::sleep(std::time::Duration::from_millis(200));
        run_quiet(Command::new("wtype").arg("--").arg(&text));
        run_quiet(Command::new("wtype").args(["-k", "Return"]));
    });
}

/// Hand `prompt` to the chat of a dashdoc-manager card open on this checkout.
///
/// A card open on this checkout means an agent is already working in it.
/// A second window would be a second agent on the same worktree, which is
/// how two of them end up editing the same file.
pub fn send_to_manager(st: &State, prompt: &str, file_name: &str) -> Result<bool, String> {
    let manager = [st.active_worktree.as_str(), st.repo_root.as_str()]
        .into_iter()
        .find(|root| !root.is_empty() && crate::ipc::manager_listening(root));
    let Some(root) = manager else { return Ok(false) };
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(file_name);
    std::fs::write(&file, prompt).map_err(|e| e.to_string())?;
    Ok(crate::ipc::send_prompt(root, &file.display().to_string()))
}

/// Hand a whole review (all pending comments) to a local Claude.
///
/// In order: a dashdoc-manager with this card open already has a Claude in its
/// chat pane, so the prompt goes there; then a Claude in another window of our
/// Hyprland group; then a review-Claude window of our own,
/// focused and driven through `wtype`; then a fresh window seeded with the
/// prompt (worktree PR: grouped beside the TUI; local PR: workspace 4).
pub fn send_review_to_claude(st: &mut State, prompt: &str) -> Result<&'static str, String> {
    let cwd = if st.active_worktree.is_empty() { st.repo_root.clone() } else { st.active_worktree.clone() };
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    if send_to_manager(st, prompt, "review-latest.txt")? {
        return Ok("the manager's chat");
    }

    if send_to_group_claude(prompt, "review-latest.txt", REVIEW_INSTRUCTION)? {
        return Ok("the Claude of this window group");
    }

    // Reuse a running review window if we can drive the keyboard.
    if window_exists(REVIEW_TITLE) && has_cmd("wtype") {
        let file = dir.join("review-latest.txt");
        std::fs::write(&file, prompt).map_err(|e| e.to_string())?;
        let instruction = REVIEW_INSTRUCTION.replace("{file}", &file.display().to_string());
        type_into(format!("title:^{REVIEW_TITLE}$"), instruction);
        return Ok("the review's Claude window");
    }

    // Otherwise open a fresh window seeded with the whole prompt.
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let file = dir.join(format!("review-{ts}.txt"));
    std::fs::write(&file, prompt).map_err(|e| e.to_string())?;
    let fp = file.display().to_string();
    let script =
        format!("{}p=\"$(cat '{fp}')\"; rm -f '{fp}'; exec claude --dangerously-skip-permissions \"$p\"", telemetry_env_sh(st));
    if st.local_mode {
        // Place it on workspace 4 silently via a window rule matched on the title.
        let _ = Command::new("hyprctl")
            .args(["keyword", "windowrulev2", &format!("workspace 4 silent, title:^{REVIEW_TITLE}$")])
            .output();
    } else if !in_group() {
        hypr_toggle_group();
        st.entered_group = true;
    }
    Command::new("ghostty")
        .arg(format!("--title={REVIEW_TITLE}"))
        .arg("-e")
        .arg("bash")
        .arg("-lc")
        .arg(script)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| "a new Claude window")
        .map_err(|e| e.to_string())
}

/// Claude Code ignores telemetry settings from a project's config, so Dashdoc
/// sessions get them from the environment. The file comes from
/// `~/Dropbox/custom/dashdoc-ai-telemetry-setup`; without it Claude still starts.
fn telemetry_env_sh(st: &State) -> &'static str {
    if st.repo_owner.eq_ignore_ascii_case("dashdoc") && st.repo_name.eq_ignore_ascii_case("dashdoc") {
        "f=~/.config/dashdoc/ai-telemetry.env; [ -f \"$f\" ] && { set -a; . \"$f\"; set +a; }; "
    } else {
        ""
    }
}

fn run_quiet(cmd: &mut Command) {
    let _ = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// A stable per-checkout id (…/worktrees/owner__repo/pr-N → owner__repo__pr-N,
/// …/Projects/gh-review-ui → Projects__gh-review-ui).
fn worktree_id(root: &str) -> String {
    crate::ipc::checkout_id(root)
}

/// Whether a nvim server is already listening on `sock`.
fn nvim_server_alive(sock: &str) -> bool {
    Command::new("nvim")
        .args(["--server", sock, "--remote-expr", "1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Whether the focused Hyprland window is already part of a group.
fn in_group() -> bool {
    Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        .and_then(|v| v["grouped"].as_array().map(|a| !a.is_empty()))
        .unwrap_or(false)
}

/// Whether a per-worktree Neovim socket file still exists (cheap liveness proxy;
/// Neovim removes it on exit).
pub fn socket_exists(sock: &str) -> bool {
    std::path::Path::new(sock).exists()
}

/// Ask a per-worktree Neovim to quit (closes its Ghostty window).
pub fn close_worktree_editor(sock: &str) {
    let _ = Command::new("nvim")
        .args(["--server", sock, "--remote-send", "<C-\\><C-N>:qa!<CR>"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Bring our own window forward.
///
/// Another tool handing us a file expects to see the result, and it is the one
/// that had focus when it asked.
/// Bring our own window forward.
///
/// Hyprland knows the *terminal's* pid, not ours: a TUI is a child of the
/// window, so `pid:<our own>` matches nothing at all. The window is found by
/// walking up to whichever ancestor owns one.
pub fn focus_self() {
    let Some(address) = own_window_address() else { return };
    hypr_focus(&format!("address:{address}"));
}

/// The Hyprland address of the window we are running inside, if any.
fn own_window_address() -> Option<String> {
    // A terminal, a shell, a multiplexer: a handful of hops is plenty, and the
    // bound stops a broken /proc from spinning.
    let mut ancestors = Vec::new();
    let mut pid = std::process::id();
    for _ in 0..12 {
        ancestors.push(pid);
        match parent_pid(pid) {
            Some(p) if p > 1 => pid = p,
            _ => break,
        }
    }
    let out = Command::new("hyprctl").args(["clients", "-j"]).output().ok()?;
    let clients: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    clients
        .as_array()?
        .iter()
        .find(|c| c["pid"].as_u64().is_some_and(|p| ancestors.contains(&(p as u32))))
        .and_then(|c| c["address"].as_str().map(str::to_string))
}

fn parent_pid(pid: u32) -> Option<u32> {
    parse_ppid(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The parent pid out of a `/proc/<pid>/stat` line.
///
/// Read after the last `)`: the second field is the executable name, which can
/// itself contain spaces and parentheses, so counting fields from the left
/// gets the wrong one for a process named `(foo bar)`.
fn parse_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}


/// Run a Hyprland dispatcher, in the shape the running compositor understands.
///
/// Hyprland 0.56 routes `hyprctl dispatch` through a Lua evaluator, so the
/// string form every version took until then (`focuswindow title:^x$`) no
/// longer parses: it has to be a Lua call, `hl.dsp.focus({window = ...})`.
/// Nothing announces which shape a machine speaks and hyprctl exits non-zero on
/// the one it does not, so the new form goes first and the old one is the
/// fallback. Reading (`clients -j`, `activewindow -j`) is untouched.
fn hypr_dispatch(lua: &str, legacy: &[&str]) -> bool {
    let run = |args: &[&str]| {
        Command::new("hyprctl")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    if run(&["dispatch", lua]) {
        return true;
    }
    let mut args = vec!["dispatch"];
    args.extend_from_slice(legacy);
    run(&args)
}

fn hypr_focus(selector: &str) {
    hypr_dispatch(&format!("hl.dsp.focus({{window = \"{selector}\"}})"), &["focuswindow", selector]);
}

fn hypr_toggle_group() {
    hypr_dispatch("hl.dsp.group.toggle({})", &["togglegroup"]);
}

fn hypr_close(selector: &str) {
    hypr_dispatch(
        &format!("hl.dsp.window.close({{window = \"{selector}\"}})"),
        &["closewindow", selector],
    );
}

/// Close the Claude window this checkout spawned, if it is still around.
pub fn close_review_claude() {
    if window_exists(REVIEW_TITLE) {
        hypr_close(&format!("title:^{REVIEW_TITLE}$"));
    }
}

/// Dissolve the current Hyprland group if the active window is grouped.
pub fn ungroup_active() {
    if in_group() {
        hypr_toggle_group();
    }
}

/// Open `abs_path` at `line` in a per-checkout Neovim, launched in its own
/// Ghostty window (grouped as a tab beside the TUI) the first time. Subsequent
/// opens reuse that Neovim over its dedicated socket. Rooted at `root` (a review
/// worktree or the main repo) so project-wide search/replace works.
pub fn open_in_dedicated_editor(st: &mut State, root: &str, abs_path: &str, line: i64) {
    let id = worktree_id(root);
    let sock = format!("/tmp/nvim-ghr-{id}.sock");
    let title = format!("ghr:{id}");
    st.worktree_editors.entry(sock.clone()).or_insert(false);
    if nvim_server_alive(&sock) {
        run_quiet(Command::new("nvim").args(remote_edit_args(&sock, abs_path, line)));
        hypr_focus(&format!("title:{title}"));
        return;
    }
    // First open for this checkout: make sure the TUI window forms a group so the
    // new terminal opens as a tab beside it, then launch Ghostty + Neovim.
    if !in_group() {
        hypr_toggle_group();
        st.entered_group = true;
    }
    let _ = Command::new("ghostty")
        .arg(format!("--title={title}"))
        .arg("-e")
        .arg("nvim")
        .arg("--listen")
        .arg(&sock)
        .arg("-c")
        .arg("set notitle")
        .arg(format!("+{line}"))
        // Once startup has settled (file loaded, its own cursor-restore autocmds
        // done), open the file tree, return focus to the file, and re-apply the
        // target line — otherwise a config's "restore last position" autocmd wins.
        .arg("-c")
        .arg(format!(
            "lua vim.defer_fn(function() \
               pcall(vim.cmd,'NvimTreeOpen'); \
               pcall(vim.cmd,'wincmd p'); \
               pcall(vim.api.nvim_win_set_cursor,0,{{{line},0}}); \
               pcall(vim.cmd,'normal! zz') \
             end, 150)"
        ))
        .arg("--")
        .arg(abs_path)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// The `nvim` arguments that make the server at `sock` open `path` at `line`.
///
/// The path comes from a PR, so it never becomes part of a command line or of
/// keys sent to Neovim, where `|`, `<CR>` or a newline would chain a `:!cmd`.
/// It travels as a string of `\x` byte escapes, which hold no character that
/// Vim can read as syntax, and `fnameescape()` protects it from `:edit`.
fn remote_edit_args(sock: &str, path: &str, line: i64) -> Vec<String> {
    let expr = format!("execute(['stopinsert', 'edit +{line} ' .. fnameescape({})])", vim_bytes_literal(path));
    vec!["--server".into(), sock.into(), "--remote-expr".into(), expr]
}

fn vim_bytes_literal(s: &str) -> String {
    let escaped: String = s.bytes().map(|b| format!("\\x{b:02x}")).collect();
    format!("\"{escaped}\"")
}

fn git_head(dir: &str) -> Option<String> {
    sh(&["git", "-C", dir, "rev-parse", "HEAD"]).ok().map(|s| s.trim().to_string())
}

/// Local checkouts that might already hold the PR head: the repo the app was
/// launched from, and the conventional `~/Projects/<repo-name>` clone.
fn candidate_checkouts(st: &State) -> Vec<String> {
    let mut v = Vec::new();
    let repo = st.repo_root.trim_end_matches('/').to_string();
    if !repo.is_empty() {
        v.push(repo);
    }
    if !st.repo_name.is_empty() {
        if let Ok(home) = std::env::var("HOME") {
            let p = format!("{home}/Projects/{}", st.repo_name);
            if !v.contains(&p) {
                v.push(p);
            }
        }
    }
    v
}

/// Where to open the file for editing.
///
/// Prefer a local checkout already sitting on the PR's head commit (ignoring
/// uncommitted changes) — the repo the app was launched from, or the matching
/// `~/Projects/<repo-name>` clone — since that's the same code the user works
/// on. Otherwise fall back to the PR's review worktree.
fn editor_root(st: &State) -> String {
    let wt = st.active_worktree.trim_end_matches('/').to_string();
    // PR head = the commit the worktree is checked out at.
    let pr_head = st
        .commits
        .first()
        .map(|c| c.oid.clone())
        .or_else(|| if wt.is_empty() { None } else { git_head(&wt) });
    if let Some(head) = pr_head {
        for cand in candidate_checkouts(st) {
            if git_head(&cand).as_deref() == Some(head.as_str()) {
                return cand;
            }
        }
    }
    if !wt.is_empty() {
        wt
    } else if !st.repo_root.is_empty() {
        st.repo_root.trim_end_matches('/').to_string()
    } else {
        ".".to_string()
    }
}

/// Open the selected pending-edit file in the worktree (where the change lives,
/// so further edits stay detectable and committable on the PR's safe branch).
pub fn open_current_edit_in_editor(st: &mut State) {
    let Some(TreeRow::File { index, .. }) = st.edit_tree.get(st.edit_idx).cloned() else {
        st.status = "No file selected.".into();
        return;
    };
    let Some(entry) = st.edit_files.get(index).cloned() else { return };
    if st.active_worktree.is_empty() {
        st.status = "No worktree.".into();
        return;
    }
    let wt = st.active_worktree.trim_end_matches('/').to_string();
    let abs = format!("{}/{}", wt, entry.path);
    let line = current_hunk_editor_line(st, &entry.path);
    open_in_dedicated_editor(st, &wt, &abs, line);
    st.status = format!("Opening {}:{line} in editor…", entry.path);
}

/// Open the selected file — at the top, or at the current hunk's line.
///
/// Always in a dedicated Neovim window grouped beside the TUI, whether the file
/// resolves to the review worktree or to a local checkout already on the PR head
/// (the launch repo / `~/Projects/<repo>`).
pub fn open_current_in_editor(st: &mut State, top: bool) {
    let Some(path) = diff_path(st) else {
        st.status = "No file selected.".into();
        return;
    };
    let line = if top { 1 } else { current_hunk_editor_line(st, &path) };
    let root = editor_root(st).trim_end_matches('/').to_string();
    let abs = format!("{root}/{path}");
    open_in_dedicated_editor(st, &root, &abs, line);
    st.status = format!("Opening {path}:{line} in editor…");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parent_pid_survives_an_awkward_process_name() {
        assert_eq!(parse_ppid("42 (bash) S 7 42 42 0 -1 4194304"), Some(7));
        assert_eq!(parse_ppid("42 (my prog (v2)) S 1234 42 42"), Some(1234));
        assert_eq!(parse_ppid("nonsense"), None);
    }

    /// Our own parent exists, whatever it is.
    #[test]
    fn we_can_walk_up_from_ourselves() {
        assert!(parent_pid(std::process::id()).is_some_and(|p| p > 0));
    }

    #[test]
    fn base64_pads_the_last_group() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }

    const HOSTILE: &[&str] = &[
        "a$(touch x).rs",
        "a`touch x`.rs",
        "a\"b.rs",
        "a'b.rs",
        "a|!touch x",
        "a<CR>:!touch x<CR>.rs",
        "a\n:!touch x\n.rs",
        "-x.rs",
        "+x.rs",
        "a %#.rs",
    ];

    /// Only `\x` escapes reach Neovim, so nothing in a name is read as syntax.
    #[test]
    fn a_hostile_path_leaves_no_raw_byte_in_the_expression() {
        for name in HOSTILE {
            let path = format!("/r/{name}");
            let args = remote_edit_args("/tmp/s.sock", &path, 7);
            assert_eq!(args[..3], ["--server", "/tmp/s.sock", "--remote-expr"]);
            let literal = vim_bytes_literal(&path);
            assert_eq!(args[3], format!("execute(['stopinsert', 'edit +7 ' .. fnameescape({literal})])"));
            let inner = &literal[1..literal.len() - 1];
            assert!(inner.chars().all(|c| c == '\\' || c == 'x' || c.is_ascii_hexdigit()), "{inner}");
            assert_eq!(inner.len(), path.len() * 4);
        }
    }

    /// A real Neovim opens each hostile name as a file, and runs nothing.
    #[test]
    fn neovim_opens_hostile_paths_and_runs_nothing() {
        if Command::new("nvim").arg("--version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ghr-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("nvim.sock").display().to_string();
        let mut server = Command::new("nvim")
            .args(["--headless", "--clean", "--listen", &sock])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if nvim_server_alive(&sock) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for name in HOSTILE {
            let path = dir.join(name).display().to_string();
            std::fs::write(&path, "1\n2\n3\n").unwrap();
            let out = Command::new("nvim").args(remote_edit_args(&sock, &path, 2)).current_dir(&dir).output().unwrap();
            assert!(out.status.success(), "{name}: {}", String::from_utf8_lossy(&out.stderr));
            let ask = |expr: &str| {
                let out = Command::new("nvim").args(["--server", &sock, "--remote-expr", expr]).output().unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            assert_eq!(ask("bufname()"), path, "{name}");
            assert_eq!(ask("line('.')"), "2", "{name}");
        }
        let _ = Command::new("nvim").args(["--server", &sock, "--remote-send", "<C-\\><C-N>:qa!<CR>"]).status();
        let _ = server.wait();
        let ran = dir.join("x").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!ran, "a hostile name ran a command");
    }

    #[test]
    fn a_branch_url_encodes_what_would_cut_it_short() {
        assert_eq!(github_tree_url("o", "r", "feat/a-b_c.d"), "https://github.com/o/r/tree/feat/a-b_c.d");
        assert_eq!(
            github_tree_url("o", "r", "a$(x)#?%`'\"|<\n"),
            "https://github.com/o/r/tree/a%24%28x%29%23%3F%25%60%27%22%7C%3C%0A"
        );
    }

    #[test]
    fn worktree_id_from_path() {
        assert_eq!(worktree_id("/x/worktrees/owner__repo/pr-35"), "owner__repo__pr-35");
        assert_eq!(worktree_id("/x/worktrees/owner__repo/pr-35/"), "owner__repo__pr-35");
    }
}
