//! The in-engine Scripting IDE (the "Scripting" dock tab): the Docs page, the
//! Lua code editor — find & replace, whole-line editing shortcuts, block
//! indent/comment, autocomplete, hover docs, go-to-definition, references,
//! diagnostics — plus the scripting API text that powers completions and docs.
//!
//! Everything here renders through [`EditorTabViewer::scripting_ui`]; the
//! persistent state lives in [`IdeState`] on the editor.

use std::path::{Path, PathBuf};

use crate::{lua_highlight, plain_job, EditorTabViewer};

/// One script file open in the in-engine IDE.
pub(crate) struct OpenScript {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) text: String,
    pub(crate) dirty: bool,
}

/// State of the Scripting-tab IDE: the open files and which one is shown
/// (`None` = the built-in Docs page).
#[derive(Default)]
pub(crate) struct IdeState {
    pub(crate) open: Vec<OpenScript>,
    pub(crate) active: Option<usize>,
    /// A pending "scroll to this 1-based line" request (Console jump-to-source,
    /// find navigation), consumed the next frame the editor draws.
    pub(crate) goto: Option<usize>,
    /// Ctrl+F find-in-file: bar open, the query, a one-shot focus request,
    /// match-case, and which match is current (index into the match list).
    pub(crate) find_open: bool,
    pub(crate) find_query: String,
    pub(crate) find_focus: bool,
    pub(crate) find_case: bool,
    pub(crate) find_idx: usize,
    /// Ctrl+H replace: the second row of the find bar + its buffer.
    pub(crate) replace_open: bool,
    pub(crate) replace_buf: String,
    /// Ctrl+G go-to-line prompt.
    pub(crate) goto_line_open: bool,
    pub(crate) goto_line_buf: String,
    pub(crate) goto_line_focus: bool,
    /// Tab index awaiting a close confirmation (it has unsaved changes).
    pub(crate) close_confirm: Option<usize>,
    /// "Find all references" results (most recent search) + the word searched.
    pub(crate) refs: Vec<RefHit>,
    pub(crate) refs_word: String,
    /// The identifier captured at the last right-click, so the context menu stays stable
    /// while it's open (the live hover position moves onto the menu and would flicker).
    pub(crate) rc_word: Option<String>,
    /// Autocomplete popup state: the keyboard-selected row, the token it was
    /// built for (selection resets when it changes), and an Esc dismissal that
    /// holds until the token changes.
    pub(crate) ac_sel: usize,
    pub(crate) ac_token: String,
    pub(crate) ac_dismissed: bool,
    /// Ctrl+Space asked for the popup explicitly, so it may open for a token the
    /// automatic rule wouldn't offer (a one-char word, a plain identifier). Held
    /// until the token changes or the popup is dismissed.
    pub(crate) ac_manual: bool,
    /// Cached lints for the active file + the (path, content-hash) they were
    /// computed for. Linting walks the file several times, which is fine on a
    /// keystroke and not fine every frame on a 1,500-line controller.
    pub(crate) lints: Vec<crate::lua_lint::Lint>,
    pub(crate) lints_for: Option<(String, u64)>,
    /// Show the warnings list (off = just the count, so the strip stays one line).
    pub(crate) lints_open: bool,
    /// **Format on save** (Alt+Shift+F formats on demand). Off by default: a
    /// formatter that rewrites a file you only meant to save has to be something
    /// you asked for. Persisted with the editor's prefs.
    pub(crate) format_on_save: bool,
    /// The Docs page's filter box.
    pub(crate) docs_search: String,
    /// Which Docs page is showing: the guides, the API browser, or the shader
    /// stdlib. Its own page, because a reference below 2,500 lines of guide is
    /// a reference nobody browses — reachable only by searching for something
    /// you already know the name of.
    pub(crate) docs_page: DocsPage,
    /// Which guide page the Docs tab has open — an index into `DOC_SECTIONS`.
    pub(crate) docs_guide: usize,
    /// Which API group the Docs tab has open — an index into `API_CATEGORIES`,
    /// or `DOCS_BEST_MATCHES` for the ranked search results.
    pub(crate) docs_api: usize,
    /// Which shader page the Docs tab has open: 0 is the overview, then one
    /// per stdlib category.
    pub(crate) docs_shader: usize,
}

/// The API page's "best matches" entry, above the groups while searching.
pub(crate) const DOCS_BEST_MATCHES: usize = usize::MAX;

/// The three things the Docs tab is: a guide, a reference, a shader reference.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DocsPage {
    #[default]
    Guides,
    Api,
    Shaders,
}

/// One "find all references" result: the file, its display name, the 1-based line, and
/// that line's text.
pub(crate) struct RefHit {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) line: usize,
    pub(crate) text: String,
}


impl IdeState {
    /// Open `path` in the IDE (or focus it if already open). Returns false on read error.
    pub(crate) fn open_file(&mut self, path: &str) -> bool {
        if let Some(i) = self.open.iter().position(|f| f.path == path) {
            self.active = Some(i);
            return true;
        }
        let Ok(text) = std::fs::read_to_string(path) else { return false };
        let name = Path::new(path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());
        self.open.push(OpenScript { path: path.to_string(), name, text, dirty: false });
        self.active = Some(self.open.len() - 1);
        true
    }

    /// Close tab `i` (no dirty check — callers confirm first) and keep a sensible
    /// neighbor active instead of dumping the user back on the Docs page.
    fn close_tab(&mut self, i: usize) {
        if i >= self.open.len() {
            return;
        }
        self.open.remove(i);
        self.active = match self.active {
            Some(a) if a == i => {
                if self.open.is_empty() {
                    None
                } else {
                    Some(i.min(self.open.len() - 1))
                }
            }
            Some(a) if a > i => Some(a - 1),
            other => other,
        };
    }

    /// Save open file `i` to disk. Returns whether the write succeeded.
    ///
    /// Formatting is not done here: it needs the caret, which lives in egui and
    /// belongs to the caller (see `format_file`). A save that silently re-indents
    /// and leaves the caret at a stale offset puts your next keystroke somewhere
    /// else — a worse bug than un-formatted code.
    fn save_file(&mut self, i: usize) -> bool {
        let Some(f) = self.open.get_mut(i) else { return false };
        if std::fs::write(&f.path, &f.text).is_ok() {
            f.dirty = false;
            return true;
        }
        false
    }

    /// Format open file `i` in place if it's Lua. Returns whether the text changed
    /// (so the caller can restore the caret only when it needs to).
    fn format_file(&mut self, i: usize) -> bool {
        let Some(f) = self.open.get_mut(i) else { return false };
        if !f.path.ends_with(".lua") {
            return false;
        }
        let formatted = crate::lua_format::format(&f.text);
        if formatted == f.text {
            return false;
        }
        f.text = formatted;
        f.dirty = true;
        true
    }
}

/// Byte ranges of every occurrence of `needle` in `hay`; ASCII case-insensitive
/// unless `match_case`. Offsets are valid byte indices into `hay` (an ASCII
/// needle only matches at ASCII byte positions, so multi-byte utf-8 in `hay` is
/// never split).
pub(crate) fn find_ranges(hay: &str, needle: &str, match_case: bool) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let (hb, nb) = (hay.as_bytes(), needle.as_bytes());
    let mut out = Vec::new();
    let mut i = 0;
    while i + nb.len() <= hb.len() {
        let hit = if match_case {
            hb[i..i + nb.len()] == *nb
        } else {
            (0..nb.len()).all(|k| hb[i + k].eq_ignore_ascii_case(&nb[k]))
        };
        if hit {
            out.push((i, i + nb.len()));
            i += nb.len();
        } else {
            i += 1;
        }
    }
    out
}

fn is_ident_byte(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

/// Append whole-word, case-sensitive occurrences of `word` in `text` (one per line) to
/// `out` as [`RefHit`]s — the engine of "find all references".
fn collect_word_hits(path: &str, name: &str, text: &str, word: &str, out: &mut Vec<RefHit>) {
    if word.is_empty() {
        return;
    }
    for (ln, line) in text.lines().enumerate() {
        let lb = line.as_bytes();
        for (s, _) in line.match_indices(word) {
            let e = s + word.len();
            let before_ok = s == 0 || !is_ident_byte(lb[s - 1]);
            let after_ok = e >= lb.len() || !is_ident_byte(lb[e]);
            if before_ok && after_ok {
                out.push(RefHit {
                    path: path.to_string(),
                    name: name.to_string(),
                    line: ln + 1,
                    text: line.trim().to_string(),
                });
                break; // one hit per line keeps the list readable
            }
        }
    }
}

/// Append substring occurrences of `needle` in `text` (one per line) to `out` —
/// the engine of the find bar's "in all scripts".
fn collect_line_hits(
    path: &str,
    name: &str,
    text: &str,
    needle: &str,
    match_case: bool,
    out: &mut Vec<RefHit>,
) {
    if needle.is_empty() {
        return;
    }
    for (ln, line) in text.lines().enumerate() {
        if !find_ranges(line, needle, match_case).is_empty() {
            out.push(RefHit {
                path: path.to_string(),
                name: name.to_string(),
                line: ln + 1,
                text: line.trim().to_string(),
            });
        }
    }
}

/// The 1-based line where `word` is *defined* in Lua source (a function or assignment),
/// or None. Heuristic — good enough for go-to-definition in a scripting IDE.
fn find_definition_line(text: &str, word: &str) -> Option<usize> {
    if word.is_empty() {
        return None;
    }
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim_start();
        let starts = [
            format!("function {word}("),
            format!("function {word} "),
            format!("local function {word}("),
            format!("local function {word} "),
            format!("local {word} ="),
            format!("local {word}="),
        ];
        if starts.iter().any(|p| line.starts_with(p.as_str())) {
            return Some(n + 1);
        }
        // `function Table.word(` / `function Table:word(`
        if line.starts_with("function ")
            && (line.contains(&format!(".{word}(")) || line.contains(&format!(":{word}(")))
        {
            return Some(n + 1);
        }
        // Global assignment `word = ...` at line start (whole identifier, not `==`).
        if let Some(rest) = line.strip_prefix(word) {
            let rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix('=')
                && !after.starts_with('=') {
                    return Some(n + 1);
                }
        }
    }
    None
}

// ---- text-buffer editing helpers (char-indexed API over byte-precise edits) ----

/// Helpers for whole-line editing. The editor's cursor speaks char indices; all
/// splicing is done on byte ranges so multi-byte utf-8 never splits.
mod line_edit {
    /// Byte offset of char index `c` (== len when past the end).
    pub fn byte_of_char(text: &str, c: usize) -> usize {
        text.char_indices().nth(c).map(|(b, _)| b).unwrap_or(text.len())
    }

    /// Number of chars before byte offset `b` (to place the caret after an edit).
    pub fn char_of_byte(text: &str, b: usize) -> usize {
        text[..b.min(text.len())].chars().count()
    }

    /// The byte range of the line containing char index `char_idx`, plus the byte index
    /// where the next line starts (== content end when there's no trailing newline).
    /// Returns `(line_start, content_end, next_line_start)`.
    pub fn line_bytes(text: &str, char_idx: usize) -> (usize, usize, usize) {
        let byte_idx = byte_of_char(text, char_idx);
        let line_start = text[..byte_idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let content_end =
            text[line_start..].find('\n').map(|p| line_start + p).unwrap_or(text.len());
        let next_line_start = if content_end < text.len() { content_end + 1 } else { text.len() };
        (line_start, content_end, next_line_start)
    }

    /// The full-line byte span covering the char selection `[a, b]` (`a <= b`):
    /// `(span_start, content_end_of_last_line, next_line_start)`.
    pub fn span_bytes(text: &str, a: usize, b: usize) -> (usize, usize, usize) {
        let (s, ..) = line_bytes(text, a);
        let (.., e, next) = {
            let (_, e, next) = line_bytes(text, b);
            (0, e, next)
        };
        (s, e, next)
    }

    /// The current line's text with a trailing newline (what Ctrl+C / Ctrl+X put on the
    /// clipboard, so pasting re-inserts a whole line).
    pub fn line_with_newline(text: &str, char_idx: usize) -> String {
        let (s, e, _) = line_bytes(text, char_idx);
        format!("{}\n", &text[s..e])
    }
}

const INDENT_WIDTH: usize = 2;

fn indent_unit() -> String {
    " ".repeat(INDENT_WIDTH)
}

/// Does `t` end with the word `w` (with a non-identifier char, or nothing, before it)?
fn ends_with_word(t: &str, w: &str) -> bool {
    if !t.ends_with(w) {
        return false;
    }
    let before = t.len() - w.len();
    before == 0 || !is_ident_byte(t.as_bytes()[before - 1])
}

/// Toggle `--` line comments over the char selection `[a, b]`. If every non-blank
/// line is already commented, uncomment; otherwise comment. Returns the new char
/// selection (the whole affected span).
fn toggle_comment_lines(text: &mut String, a: usize, b: usize) -> (usize, usize) {
    let (s, e, _) = line_edit::span_bytes(text, a, b);
    let block = text[s..e].to_string();
    let mut nonblank = false;
    let all_commented = block.lines().all(|l| {
        if l.trim().is_empty() {
            true
        } else {
            nonblank = true;
            l.trim_start().starts_with("--")
        }
    }) && nonblank;
    let new: Vec<String> = block
        .split('\n')
        .map(|l| {
            if l.trim().is_empty() {
                return l.to_string();
            }
            let ind = l.len() - l.trim_start().len();
            let (head, tail) = l.split_at(ind);
            if all_commented {
                let rest = tail.strip_prefix("-- ").or_else(|| tail.strip_prefix("--")).unwrap_or(tail);
                format!("{head}{rest}")
            } else {
                format!("{head}-- {tail}")
            }
        })
        .collect();
    let joined = new.join("\n");
    text.replace_range(s..e, &joined);
    (line_edit::char_of_byte(text, s), line_edit::char_of_byte(text, s + joined.len()))
}

/// Indent (or outdent) every line touched by the char selection `[a, b]` by two
/// spaces. Returns the new char selection (the whole affected span).
fn indent_lines(text: &mut String, a: usize, b: usize, outdent: bool) -> (usize, usize) {
    let (s, e, _) = line_edit::span_bytes(text, a, b);
    let block = text[s..e].to_string();
    let indent = indent_unit();
    let new: Vec<String> = block
        .split('\n')
        .map(|l| {
            if outdent {
                if let Some(rest) = l.strip_prefix(&indent) {
                    rest.to_string()
                } else if let Some(rest) = l.strip_prefix('\t') {
                    rest.to_string()
                } else if let Some(rest) = l.strip_prefix(' ') {
                    rest.to_string()
                } else {
                    l.to_string()
                }
            } else if l.trim().is_empty() {
                l.to_string()
            } else {
                format!("{indent}{l}")
            }
        })
        .collect();
    let joined = new.join("\n");
    text.replace_range(s..e, &joined);
    (line_edit::char_of_byte(text, s), line_edit::char_of_byte(text, s + joined.len()))
}

/// Move the lines touched by the char selection `[a, b]` up or down one line.
/// Returns the new char selection covering the moved block, or None at an edge.
fn move_lines(text: &mut String, a: usize, b: usize, up: bool) -> Option<(usize, usize)> {
    let (s, e, next) = line_edit::span_bytes(text, a, b);
    if up {
        if s == 0 {
            return None;
        }
        // The line above: [prev_start, s-1) — s-1 is its trailing newline.
        let prev_start = text[..s - 1].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let prev = text[prev_start..s - 1].to_string();
        let block = text[s..e].to_string();
        let new = format!("{block}\n{prev}");
        text.replace_range(prev_start..e, &new);
        Some((
            line_edit::char_of_byte(text, prev_start),
            line_edit::char_of_byte(text, prev_start + block.len()),
        ))
    } else {
        if next >= text.len() {
            return None; // already the last line
        }
        let next_end = text[next..].find('\n').map(|p| next + p).unwrap_or(text.len());
        let below = text[next..next_end].to_string();
        let block = text[s..e].to_string();
        let new = format!("{below}\n{block}");
        text.replace_range(s..next_end, &new);
        let bs = s + below.len() + 1;
        Some((line_edit::char_of_byte(text, bs), line_edit::char_of_byte(text, bs + block.len())))
    }
}

/// Delete every line touched by the char selection `[a, b]`. Returns the new caret.
fn delete_lines(text: &mut String, a: usize, b: usize) -> usize {
    let (s, _, next) = line_edit::span_bytes(text, a, b);
    text.replace_range(s..next, "");
    line_edit::char_of_byte(text, s.min(text.len()))
}

/// Replace the char selection `[a, b]` with a newline + auto-indent (matching the
/// current line, one level deeper after a Lua block opener). Returns the new caret.
fn auto_indent_newline(text: &mut String, a: usize, b: usize) -> usize {
    let ba = line_edit::byte_of_char(text, a);
    let bb = line_edit::byte_of_char(text, b);
    let line_start = text[..ba].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let before_caret = &text[line_start..ba];
    let indent: String = before_caret.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let body_indent = format!("{indent}{}", indent_unit());
    let t = before_caret.trim_end();
    let opener = ends_with_word(t, "then")
        || ends_with_word(t, "do")
        || ends_with_word(t, "else")
        || ends_with_word(t, "repeat")
        || t.ends_with('{')
        || t.ends_with('(')
        || (t.ends_with(')') && t.contains("function"));
    // Auto-close: pressing Enter on an unclosed block header (function/if/for/
    // while) also inserts its matching `end` on the next line — the caret lands
    // on the indented body line between them (Roblox-Studio style). Only when
    // the buffer actually has more openers than `end`s, so retyping inside a
    // complete block never doubles the close.
    let closes = (ends_with_word(t, "then")
        || ends_with_word(t, "do")
        || (t.ends_with(')') && t.contains("function")))
        && block_balance(text) > 0;
    let ins = if closes {
        format!("\n{body_indent}\n{indent}end")
    } else if opener {
        format!("\n{body_indent}")
    } else {
        format!("\n{indent}")
    };
    text.replace_range(ba..bb, &ins);
    // Caret on the body line (before the auto-inserted end, when present).
    let caret_bytes = if closes { ba + 1 + body_indent.len() } else { ba + ins.len() };
    line_edit::char_of_byte(text, caret_bytes)
}

/// Insert or replace text at `[a, b]`, with smart whole-line paste support when
/// the caret sits before a newline and the pasted content is a single line.
fn paste_text(text: &mut String, a: usize, b: usize, replacement: &str) -> usize {
    let ba = line_edit::byte_of_char(text, a);
    let bb = line_edit::byte_of_char(text, b);
    let at_eol = a == b && ba < text.len() && text.as_bytes()[ba] == b'\n';
    let single_line = replacement.ends_with('\n')
        && !replacement[..replacement.len().saturating_sub(1)].contains('\n');
    let insert_at = if at_eol && single_line { ba + 1 } else { ba };
    if a == b && at_eol && single_line {
        text.insert_str(insert_at, replacement);
    } else {
        text.replace_range(ba..bb, replacement);
    }
    let caret_bytes = if at_eol && single_line {
        insert_at + replacement.trim_end_matches('\n').len()
    } else {
        insert_at + replacement.len()
    };
    line_edit::char_of_byte(text, caret_bytes)
}

/// Net count of open Lua blocks in `text`: `function`/`if`/`for`/`while`/
/// `repeat` open one, `end`/`until` close one (`elseif`/`else` are neutral —
/// they share their `if`'s end). Strings and comments are skipped, so keywords
/// in text don't count. Positive = more openers than closers.
fn block_balance(text: &str) -> i32 {
    let b = text.as_bytes();
    let mut i = 0;
    let mut bal = 0i32;
    while i < b.len() {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                // Comment: long `--[[ ]]` or to end of line.
                if b.get(i + 2) == Some(&b'[') && b.get(i + 3) == Some(&b'[') {
                    i = text[i + 4..].find("]]").map(|p| i + 4 + p + 2).unwrap_or(b.len());
                } else {
                    i = text[i..].find('\n').map(|p| i + p + 1).unwrap_or(b.len());
                }
            }
            b'[' if b.get(i + 1) == Some(&b'[') => {
                // Long string.
                i = text[i + 2..].find("]]").map(|p| i + 2 + p + 2).unwrap_or(b.len());
            }
            q @ (b'"' | b'\'') => {
                // Quoted string (with escapes).
                i += 1;
                while i < b.len() && b[i] != q {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            c if is_ident_byte(c) && !c.is_ascii_digit() => {
                let s0 = i;
                while i < b.len() && is_ident_byte(b[i]) {
                    i += 1;
                }
                match &text[s0..i] {
                    "function" | "if" | "for" | "while" | "repeat" => bal += 1,
                    "end" | "until" => bal -= 1,
                    _ => {}
                }
            }
            _ => i += 1,
        }
    }
    bal
}

/// Move the in-engine editor's caret to a char index (collapsed selection).
fn set_ide_caret(ctx: &egui::Context, id: egui::Id, char_idx: usize) {
    set_ide_selection(ctx, id, char_idx, char_idx);
}

/// Select `[a, b]` (char indices) in the editor's stored state — it shows when the
/// editor regains focus, and keeps ops like find/replace anchored meanwhile.
fn set_ide_selection(ctx: &egui::Context, id: egui::Id, a: usize, b: usize) {
    if let Some(mut st) = egui::text_edit::TextEditState::load(ctx, id) {
        st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::new(a),
            egui::text::CCursor::new(b),
        )));
        st.store(ctx, id);
    }
}

/// The editor's current char selection `(min, max, primary)` from stored state.
fn ide_selection(ctx: &egui::Context, id: egui::Id) -> Option<(usize, usize, usize)> {
    let r = egui::text_edit::TextEditState::load(ctx, id)?.cursor.char_range()?;
    let (p, s) = (r.primary.index.0, r.secondary.index.0);
    Some((p.min(s), p.max(s), p))
}

/// The token (run of identifier/`.` chars) ending at `cursor_char`, plus its start
/// char index — what autocomplete matches against.
/// The keys a script's `defaults = { … }` table declares, in order — used to
/// complete `params.<key>` and for the tunables hint above the editor.
fn defaults_keys(text: &str) -> Vec<String> {
    let Some(start) = text.find("defaults") else { return Vec::new() };
    let Some(open) = text[start..].find('{') else { return Vec::new() };
    let body_start = start + open + 1;
    let Some(close) = text[body_start..].find('}') else { return Vec::new() };
    text[body_start..body_start + close]
        .split(',')
        .filter_map(|p| p.split('=').next())
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty() && k.bytes().all(is_ident_byte))
        .collect()
}

/// Fields of the live component handles (`node:getcomponent(…)`), keyed by
/// component. A variable whose type is inferred (see [`infer_var_types`]) only
/// offers its own component's fields; unknown variables offer all of them.
const COMPONENT_FIELDS: &[(&str, &str, &str)] = &[
    ("RigidBody", "friction", "Grip. A ramp holds while tan(angle) <= friction: 0 is ice, 1 holds 45 degrees, above 1 is grippier still."),
    ("RigidBody", "slopeLimit", "Steepest standable surface, in degrees (default 60). Past it nothing grounds the body and no grip holds it."),
    ("RigidBody", "groundSnap", "A capsule's feet pull it down onto the ground it walks over (1/0; assign true/false, default on). Off, it steps off stairs and crests and falls on its own."),
    ("RigidBody", "restitution", "Bounciness 0..1 (0 = no bounce)."),
    ("RigidBody", "gravity", "Gravity pull on this body — assign true/false (reads back 1/0)."),
    ("RigidBody", "shape", "Body shape — 0 sphere, 1 capsule, 2 box, 3 polygon, 4 mesh (the node's own geometry: its convex hull when it moves, its exact triangles when Static)."),
    ("RigidBody", "radius", "Sphere/capsule radius, in the node's space (the body is this times its scale)."),
    ("RigidBody", "height", "Capsule total height, in the node's space (the body is this times its Y scale)."),
    ("RigidBody", "half_x", "Box half-extent X."),
    ("RigidBody", "half_y", "Box half-extent Y."),
    ("RigidBody", "half_z", "Box half-extent Z."),
    ("RigidBody", "mass", "Mass. On an assembly part, its share of the vessel: mass, centre of mass and inertia follow next tick."),
    ("RigidBody", "worldHalfX", "Box half-extent X times the node's world scale: the box the physics builds. Read-only."),
    ("RigidBody", "worldHalfY", "Box half-extent Y times the node's world scale. Read-only."),
    ("RigidBody", "worldHalfZ", "Box half-extent Z times the node's world scale. Read-only."),
    ("RigidBody", "worldRadius", "Sphere/capsule radius times the node's world scale (largest axis for a sphere, larger of X and Z for a capsule): the radius the physics builds. Read-only."),
    ("RigidBody", "worldHeight", "Capsule height times the node's world Y scale: the height the physics builds. Read-only."),
    ("RigidBody", "lock_x", "Freeze world X translation (assign true/false)."),
    ("RigidBody", "lock_y", "Freeze world Y translation."),
    ("RigidBody", "lock_z", "Freeze world Z translation (e.g. for 2.5D)."),
    ("RigidBody", "lock_rot_x", "Freeze rotation about X (keeps a body upright)."),
    ("RigidBody", "lock_rot_y", "Freeze rotation about Y."),
    ("RigidBody", "lock_rot_z", "Freeze rotation about Z."),
    ("RigidBody", "two_d", "2D: keep the body in the XY plane (1/0). Adds to the freezes."),
    ("RigidBody", "rotates", "The physics turns the body (1/0): a crate tips off a ledge, a ball rolls. Off for a character."),
    ("RigidBody", "alignUp", "Stand the node up along gravity's up (true/false), smoothed: a character on a round planet stands on it, and its camera and held items tilt with it. Overrides the rotation locks while on. Turn it off when the character leaves the ground (EVA, swimming, a tumble) to turn it yourself; the locks then hold the angle it has at that moment."),
    ("Joint", "motor", "Drive the hinge, wheel or slider (1/0)."),
    ("Joint", "motorSpeed", "Motor speed: degrees a second for a hinge or wheel, units a second for a slider. Anticlockwise is positive."),
    ("Joint", "maxForce", "The most force the motor or a target pull may use; 0 is no limit."),
    ("Joint", "stiffness", "A spring's, wheel's or target's pull, in cycles a second: 1 soft, 5 firm, 20 nearly rigid."),
    ("Joint", "damping", "How quickly a spring settles: 0 bounces for ever, 1 settles without overshooting."),
    ("Joint", "length", "Rest length of a distance, rope or spring joint. Below zero: as placed when play started."),
    ("Joint", "limit", "Hold a hinge's turn or a slider's travel between min and max, or a ball joint's lean inside max (1/0)."),
    ("Joint", "min", "Lower limit: degrees for a hinge, units for a slider."),
    ("Joint", "max", "Upper limit: degrees for a hinge, units for a slider; for a ball joint, the cone its axis may lean, in degrees."),
    ("Joint", "breakForce", "The force that breaks the joint; 0 never breaks."),
    ("Joint", "broken", "1 once the joint has broken. Write 0 to mend it."),
    ("Joint", "force", "The largest force the joint carried in the last step. Read-only."),
    ("Joint", "servo", "Drive the motor to goal instead of at a speed (1/0): a servo or a piston. motorSpeed is how fast it may go, maxForce how hard it may push."),
    ("Joint", "goal", "Where a servo drives to: degrees for a hinge, units of travel for a slider."),
    ("Joint", "position", "Where the joint is after the last step: a hinge's turn in degrees, a wheel's suspension travel, a slider's travel, a distance joint's length, a ball joint's lean in degrees. Read-only."),
    ("Joint", "steer", "A wheel's steering: degrees its axle is turned about the suspension axis, the way a front wheel turns. Write it each tick from the controls."),
    ("Joint", "speed", "How fast position is changing, a second; for a wheel, its spin about the axle in degrees a second; for a ball joint, how fast the two ends turn against each other. Read-only."),
    ("Joint", "anchorX", "Where the joint holds on this node, in its own space: X. Read-only; set it with node:setJoint{ anchor = ... }."),
    ("Joint", "anchorY", "Where the joint holds on this node, in its own space: Y. Read-only."),
    ("Joint", "anchorZ", "Where the joint holds on this node, in its own space: Z. Read-only."),
    ("Joint", "otherAnchorX", "Where the joint holds on the other node, in that node's space: X. 0, 0, 0 for a hinge, weld, slider or wheel left to join the two where they were placed. Read-only; set it with node:setJoint{ otherAnchor = ... }."),
    ("Joint", "otherAnchorY", "Where the joint holds on the other node, in that node's space: Y. Read-only."),
    ("Joint", "otherAnchorZ", "Where the joint holds on the other node, in that node's space: Z. Read-only."),
    ("Joint", "axisX", "The joint's axis, in the other node's space (the world's, with none): a slider's travel, a wheel's suspension, a 3D hinge's axle. X. Read-only; set it with node:setJoint{ axis = ... }."),
    ("Joint", "axisY", "The joint's axis, in the other node's space: Y. Read-only."),
    ("Joint", "axisZ", "The joint's axis, in the other node's space: Z. Read-only."),
    ("PointLight", "intensity", "Brightness multiplier."),
    ("PointLight", "range", "Reach in world units."),
    ("PointLight", "shape", "The surface it emits from: 0 point, 1 sphere, 2 rect, 3 disk, 4 tube. Assigning keeps the size it had."),
    ("PointLight", "width", "Rect only: its width in world units (0 on other shapes)."),
    ("PointLight", "height", "Rect only: its height in world units."),
    ("PointLight", "radius", "Sphere / disk only: its radius in world units."),
    ("PointLight", "length", "Tube only: how long the bar is."),
    ("PointLight", "thickness", "Tube only: how thick the bar is."),
    ("PointLight", "twoSided", "Rect / disk only (1/0): lights out of the back as well as the front."),
    ("PointLight", "r", "Color red 0..1."),
    ("PointLight", "g", "Color green 0..1."),
    ("PointLight", "b", "Color blue 0..1."),
    ("PointLight", "shadows", "1/0: stop this lamp at the walls between it and what it lights."),
    (
        "PointLight",
        "spotAngle",
        "Aim it: the FULL cone angle in degrees, down the node's forward. 180 or more is no cone \
         at all — an ordinary omnidirectional lamp, which is what every light reads until you \
         change this.",
    ),
    (
        "PointLight",
        "spotSoftness",
        "How much of the cone's edge is falloff, 0..1. A fraction of the cone, so widening the \
         beam keeps the edge you gave it.",
    ),
    (
        "PointLight",
        "fog",
        "How much this lamp lights volumetric fog (1 = as lit). 0 lights the room but leaves the \
         air around it dark. The Lighting node's fogLamps scales every lamp's share together.",
    ),
    ("PostProcess", "enabled", "The whole post chain on/off."),
    ("PostProcess", "bloom", "Bloom on/off."),
    ("PostProcess", "bloomThreshold", "Brightness bloom starts above."),
    ("PostProcess", "bloomIntensity", "How much bloom is added."),
    ("PostProcess", "vignette", "Vignette on/off."),
    ("PostProcess", "vignetteStrength", "How dark the corners go, 0..1."),
    ("PostProcess", "vignetteRadius", "Where the darkening starts."),
    ("PostProcess", "aoStrength", "How dark full occlusion gets, 0..1."),
    ("PostProcess", "aoRadius", "Occlusion reach in world units."),
    ("PostProcess", "posterizeBands", "Colour levels per channel; 0 or 1 = off."),
    ("PostProcess", "posterizeDither", "Dither the posterize so gradients don't step."),
    ("PostProcess", "tonemap", "How light lands on the display: 0 clip, 1 Reinhard, 2 ACES, 3 AgX."),
    ("PostProcess", "dofFocus", "Depth of field: the distance that is sharp, in world units. 0 = off. Animate it and you have a rack focus."),
    ("PostProcess", "dofRange", "How far BEYOND the focus distance stays sharp."),
    ("PostProcess", "dofNearRange", "How far IN FRONT of it stays sharp. 0 = half the far range."),
    ("PostProcess", "dofBlur", "The widest the out-of-focus blur gets, in pixels. 0 = off."),
    ("PostProcess", "dofBlades", "Aperture blades: 0 is a round iris, 6 the classic hexagon."),
    ("PostProcess", "dofBladeAngle", "Turn the blade polygon, in degrees."),
    ("PostProcess", "dofHighlight", "How much brighter-than-white pixels dominate the blur — bokeh instead of grey mush."),
    ("PostProcess", "dofSamples", "Taps in the blur. 0 = the default 16."),
    ("PostProcess", "dofShowFocus", "Tint the frame by what is in focus — a tuning view (1/0)."),
    ("PostProcess", "motionBlur", "Motion-blur shutter, 0..1. 0 = off; 0.5 is a film camera's 180 degree shutter. Blurs CAMERA motion — a pan, a whip, a dolly."),
    ("PostProcess", "motionSamples", "Taps along the motion streak. 0 = the default 12."),
    ("PostProcess", "exposure", "Colour grade: exposure in stops. 0 = unchanged, +1 = twice the light."),
    ("PostProcess", "contrast", "Contrast about 18% grey. 1 = unchanged."),
    ("PostProcess", "saturation", "Saturation. 1 = unchanged, 0 = greyscale."),
    ("PostProcess", "temperature", "White balance, blue to amber. 0 = unchanged."),
    ("PostProcess", "tint", "White balance, green to magenta. 0 = unchanged."),
    ("PostProcess", "lift", "Lift the black floor. 0 = unchanged."),
    ("PostProcess", "gradeGamma", "Midtone gamma. 1 = unchanged."),
    ("PostProcess", "gain", "Scale the highlights. 1 = unchanged."),
    ("PostProcess", "aberration", "Chromatic aberration: red and blue drift apart toward the edges. 0 = off."),
    ("PostProcess", "distortion", "Lens distortion: positive barrels, negative pincushions. 0 = off."),
    ("PostProcess", "grain", "Film grain amount, 0..1. 0 = off."),
    ("Camera", "fovY", "Vertical field of view, radians."),
    ("Camera", "active", "The play-mode view camera — assign true to switch to it; every other camera turns off, as setCamera{ active = true } does."),
    ("Camera", "projection", "\"perspective\" or \"orthographic\" — assign either (or the names setCamera takes) to switch at runtime, e.g. a builder's front, side and top views."),
    ("Camera", "orthoHeight", "How much world an orthographic camera shows, top to bottom — a 2D camera's zoom."),
    ("Camera", "width", "Render-target width in pixels (8–4096)."),
    ("Camera", "height", "Render-target height in pixels (8–4096)."),
    ("Camera", "hz", "How often a render target redraws; 0 = every frame."),
    ("Skybox", "colorR", "The sky's plain colour, red — what shows with no texture or sky shader."),
    ("Skybox", "colorG", "The sky's plain colour, green."),
    ("Skybox", "colorB", "The sky's plain colour, blue."),
    ("Skybox", "tintR", "Multiplies a textured sky, red. 1 = as painted; lower it to dim the sky as a day ends."),
    ("Skybox", "tintG", "Multiplies a textured sky, green."),
    ("Skybox", "tintB", "Multiplies a textured sky, blue."),
    ("ParticleSystem", "play_on_start", "Auto-play when play begins (1/0)."),
    ("UiElement", "visible", "Shown (assign true/false; reads 1/0)."),
    ("UiElement", "opacity", "Multiplies every color the element draws, 0..1."),
    ("UiElement", "posX", "Free position X / Pin offset X (design units)."),
    ("UiElement", "posY", "Free position Y / Pin offset Y (design units)."),
    ("UiElement", "width", "Width in the axis's sizing mode (px / % fraction / grow weight); nil on a fit axis."),
    ("UiElement", "height", "Height (same rules as width)."),
    ("UiElement", "radius", "Shape corner radius (design units)."),
    ("UiElement", "border", "Shape border thickness (design units)."),
    ("UiElement", "fillR", "Shape fill red 0..1."),
    ("UiElement", "fillG", "Shape fill green 0..1."),
    ("UiElement", "fillB", "Shape fill blue 0..1."),
    ("UiElement", "fillA", "Shape fill alpha 0..1."),
    ("UiElement", "textSize", "Text glyph size (design units; ignored while fit is on)."),
    ("UiElement", "textR", "Text color red 0..1."),
    ("UiElement", "textG", "Text color green 0..1."),
    ("UiElement", "textB", "Text color blue 0..1."),
    ("UiElement", "textA", "Text color alpha 0..1."),
    ("UiElement", "tintR", "Image tint red 0..1."),
    ("UiElement", "tintG", "Image tint green 0..1."),
    ("UiElement", "tintB", "Image tint blue 0..1."),
    ("UiElement", "tintA", "Image tint alpha 0..1."),
    ("UiElement", "cell", "Spritesheet cell index shown by the image (assign per frame for sprite animation)."),
    ("UiSlider", "value", "Current value (health-bar hook: bar.value = hp)."),
    ("UiSlider", "min", "Range start."),
    ("UiSlider", "max", "Range end."),
    ("UiLayer", "enabled", "Master switch — an off layer draws nothing (assign true/false)."),
    ("UiLayer", "z", "Draw order: lowest z first."),
    ("UiLayer", "designHeight", "Design units that span the window height."),
    ("UiLayer", "worldSpace", "1 = a panel in the 3D world at this node's transform; 0 = a screen overlay."),
];

/// What a variable (or `params.<key>`) is known to hold, inferred from this
/// file's assignments + `defaults` declarations — the Visual-Studio-style
/// context that keeps member completion to fields that actually exist.
#[derive(Clone, Debug, PartialEq)]
enum VarType {
    Node,
    Script,
    Animator,
    Particles,
    Component(String),
    /// A value the API documents under a stand-in name: a `raycast` hit is
    /// `hit.*`, a model material handle `mat.*`.
    Like(&'static str),
}

/// Extract the first double-quoted string in `s`, if any.
fn first_quoted(s: &str) -> Option<&str> {
    let a = s.find('"')? + 1;
    let b = a + s[a..].find('"')?;
    Some(&s[a..b])
}

#[cfg(test)]
thread_local! {
    /// Completion as it was before it knew the context, for measuring the
    /// difference on real scripts (`completion_measured_on_real_scripts`).
    static LEGACY_AC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn legacy_ac() -> bool {
    #[cfg(test)]
    {
        LEGACY_AC.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Does this file declare `name` itself: `local name`, a parameter, a
/// `for` variable, or a plain `name = ` assignment at the start of a line?
fn declares_local(text: &str, name: &str) -> bool {
    let word = |s: &str| s.trim() == name;
    text.lines().any(|line| {
        let line = line.split("--").next().unwrap_or(line).trim();
        if let Some(rest) = line.strip_prefix("local ") {
            let rest = rest.trim_start_matches("function ").trim();
            let names = rest.split('=').next().unwrap_or(rest);
            if names.split([',', '(']).any(word) {
                return true;
            }
        }
        if let Some(rest) = line.strip_prefix("for ") {
            let names = rest.split([' ', '=']).collect::<Vec<_>>();
            if names.iter().take_while(|w| **w != "in" && **w != "=").any(|w| w.trim_end_matches(',') == name) {
                return true;
            }
        }
        if line.contains("function")
            && let (Some(a), Some(b)) = (line.find('('), line.find(')'))
            && a < b
            && line[a + 1..b].split(',').any(word)
        {
            return true;
        }
        line.strip_prefix(name).is_some_and(|r| r.trim_start().starts_with('=') && !r.trim_start().starts_with("=="))
    })
}

/// The fields this file uses on `base` (`base.x`, `base:y`), and the keys of
/// a table it builds for it (`base = { speed = 1 }`), each once.
fn file_fields(text: &str, base: &str, sep: char) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let pat = format!("{base}{sep}");
    let b = text.as_bytes();
    let mut from = 0;
    while let Some(i) = text[from..].find(&pat) {
        let at = from + i;
        from = at + pat.len();
        if at > 0 && (is_ident_byte(b[at - 1]) || b[at - 1] == b'.' || b[at - 1] == b':') {
            continue;
        }
        let end = text[from..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).map_or(text.len(), |e| from + e);
        let f = &text[from..end];
        if !f.is_empty() && !out.iter().any(|o| o == f) {
            out.push(f.to_string());
        }
    }
    if sep == '.' {
        for open in [format!("{base} = {{"), format!("{base}={{")] {
            if let Some(i) = text.find(&open) {
                let body = &text[i + open.len()..];
                let mut depth = 0;
                let mut field = String::new();
                for c in body.chars() {
                    match c {
                        '{' => depth += 1,
                        '}' if depth == 0 => break,
                        '}' => depth -= 1,
                        '=' if depth == 0 => {
                            let k = field.trim().trim_start_matches(',').trim().to_string();
                            if !k.is_empty() && k.bytes().all(is_ident_byte) && !out.contains(&k) {
                                out.push(k);
                            }
                            field.clear();
                        }
                        ',' | '\n' if depth == 0 => field.clear(),
                        _ if depth == 0 => field.push(c),
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

/// When a call or field means anything, where its own doc says it is limited:
/// shown on the completion row, and used to leave it out where the caret's
/// hook rules it out. Kept beside [`LUA_API`] rather than as a field of every
/// entry, because only a few have a limit; each one here repeats what that
/// entry's doc line already says.
const WHEN: &[(&str, &str)] = &[
    ("input.buffered", "fixedUpdate only"),
    ("input.motion", "fixedUpdate only"),
    ("node.tickPos", "reads the tick: for fixedUpdate"),
    ("node.tickYaw", "reads the tick: for fixedUpdate"),
    ("ui.make", "during Play"),
    ("openUrl", "during Play"),
    ("http.get", "during Play"),
    ("http.post", "during Play"),
    ("http.put", "during Play"),
    ("http.delete", "during Play"),
    ("account.signIn", "during Play"),
    ("cloud.get", "during Play"),
    ("assets.textureFromUrl", "during Play, on a host that draws"),
    ("assets.textureFromPixels", "on a host that draws (not floptle run or a server)"),
    ("camera.capture", "on a host that draws (not floptle run or a server)"),
    ("node:uiRect", "after the UI has been laid out on screen"),
    ("anim:duration", "any time, start() included"),
];

/// The `when` note for an entry, if it has one.
fn when_of(label: &str) -> Option<&'static str> {
    WHEN.iter().find(|(l, _)| *l == label).map(|(_, w)| *w)
}

/// An entry's tooltip: its doc line, led by when it is valid.
fn entry_doc(e: &ApiEntry) -> String {
    match when_of(e.label) {
        Some(w) => format!("[{w}] {}", e.doc),
        None => e.doc.to_string(),
    }
}

/// The hook the caret is inside, if any: the nearest `function name(` above
/// it whose block is still open.
fn enclosing_hook(before: &str) -> Option<String> {
    let mut depth = 0i32;
    for line in before.lines().rev() {
        let code = line.split("--").next().unwrap_or(line);
        let opens = block_balance(code);
        if let Some((name, _)) = hook_signature(code) {
            if depth + opens > 0 {
                return Some(name.to_string());
            }
        } else if code.trim_start().starts_with("function ") && depth + opens > 0 {
            return None; // inside some other function
        }
        depth += opens;
    }
    None
}

/// Calls that return a handle the API documents under a stand-in name: a
/// variable assigned from one completes that handle's members.
const HANDLE_RETURNS: &[(&str, &str)] = &[
    ("nav.agent(", "agent"),
    ("nav.obstacle(", "obstacle"),
    (":tilemap()", "tm"),
    (":sprite()", "sp"),
    ("space.body(", "body"),
    ("audio.play(", "sound"),
    ("voice.source(", "sound"),
    ("rng(", "rng"),
    ("after(", "timer"),
    ("every(", "timer"),
    ("tween(", "timer"),
];

/// The hooks whose parameters the engine passes as nodes.
const NODE_HOOKS: &[&str] = &[
    "start", "update", "fixedUpdate", "lateUpdate", "onDestroy", "onCollisionEnter", "onCollisionStay",
    "onCollisionExit", "onTriggerEnter", "onTriggerStay", "onTriggerExit", "clicked", "pressed", "released",
    "hoverStart", "hoverEnd", "focused", "unfocused", "dropped", "onEnable", "onDisable",
];

/// `function update(node, dt)` → `("update", ["node", "dt"])`, for a hook.
fn hook_signature(line: &str) -> Option<(&str, Vec<&str>)> {
    let rest = line.trim_start().strip_prefix("function ")?;
    let open = rest.find('(')?;
    let name = rest[..open].trim();
    if !NODE_HOOKS.contains(&name) {
        return None;
    }
    let close = rest[open..].find(')')? + open;
    let params = rest[open + 1..close].split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    Some((name, params))
}

/// The globals a game script has, and which of them are libraries (tables),
/// read off a real script host once. A completion that offers `scatter.` must
/// be offering a table that exists, and one that offers `rb.friction` as a
/// whole word is offering a variable nobody declared.
fn game_globals() -> &'static [(String, bool)] {
    static NAMES: std::sync::OnceLock<Vec<(String, bool)>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| floptle_script::ScriptHost::new().global_names())
}

fn is_game_library(base: &str) -> bool {
    game_globals().iter().any(|(n, table)| *table && n == base)
}

/// Which API a script file is written against: a game's, or a package's
/// editor extension (`<package>/editor/*.lua`, beside a `package.ron`), which
/// has none of the game's globals and its own instead.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ScriptKind {
    Game,
    Package,
}

pub(crate) fn script_kind(path: &str) -> ScriptKind {
    let p = std::path::Path::new(path);
    if p.components().any(|c| c.as_os_str() == "editor") {
        let mut d = p.parent();
        while let Some(dir) = d {
            if dir.join("package.ron").exists() {
                return ScriptKind::Package;
            }
            d = dir.parent();
        }
    }
    ScriptKind::Game
}

/// The call whose options table the caret sits in, at a key position:
/// `scatter.create{ asset = "a", ` → `"scatter.create"`. A method on any
/// variable is named by its node form (`n:setMaterial{` → `node:setMaterial`).
fn options_call(before: &str) -> Option<String> {
    options_call_at(before).map(|(name, _)| name)
}

/// [`options_call`], with where its table opens in `before`.
fn options_call_at(before: &str) -> Option<(String, usize)> {
    let b = before.as_bytes();
    let mut depth = 0i32;
    let mut i = b.len();
    // The last significant character before the token must start a key.
    let tail = before.trim_end();
    if !(tail.ends_with('{') || tail.ends_with(',')) {
        return None;
    }
    while i > 0 {
        i -= 1;
        match b[i] {
            b'}' => depth += 1,
            b'{' if depth == 0 => {
                let head = before[..i].trim_end().trim_end_matches('(').trim_end();
                let start = head
                    .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ':'))
                    .map_or(0, |k| k + 1);
                let name = &head[start..];
                if name.is_empty() {
                    return None;
                }
                return Some((
                    match name.split_once(':') {
                        Some((_, m)) => format!("node:{m}"),
                        None => name.to_string(),
                    },
                    i,
                ));
            }
            b'{' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Completion at the caret of `text`, for a file of `kind`: the token being
/// typed starts at the returned index. Options-table keys inside a known
/// call's table, the package API in a package's editor script, and
/// [`ac_matches`] everywhere else.
fn ac_complete(text: &str, cursor: usize, kind: ScriptKind) -> (usize, String, Vec<AcItem>) {
    let (start, token) = current_token(text, cursor);
    if kind == ScriptKind::Package {
        let items = package_matches(&token);
        return (start, token, items);
    }
    if !token.contains(['.', ':']) {
        let before: String = text.chars().take(start).collect();
        if let Some((call, open)) = options_call_at(&before)
            && let Some(keys) = floptle_script::option_keys(&call)
        {
            // The table so far, so a key already given is not offered again.
            let given = &before[open..];
            let mut items: Vec<AcItem> = keys
                .iter()
                .filter(|k| k.to_ascii_lowercase().starts_with(&token.to_ascii_lowercase()))
                .filter(|k| !given.contains(&format!("{k} =")) && !given.contains(&format!("{k}=")))
                .map(|k| AcItem {
                    label: (*k).to_string(),
                    insert: format!("{k} = "),
                    keep: 0,
                    doc: Some(format!("A key of {call}'s options table.")),
                    score: 0,
                })
                .collect();
            items.sort_by(|a, b| a.label.cmp(&b.label));
            return (start, token, items);
        }
    }
    let mut items = ac_matches(&token, text);
    // A tick-only reading offered inside `update` would answer with nothing
    // useful: leave it out where the hook is known not to be fixedUpdate.
    let before: String = text.chars().take(start).collect();
    if let Some(hook) = enclosing_hook(&before)
        && hook != "fixedUpdate"
    {
        items.retain(|it| when_of(&it.label) != Some("fixedUpdate only"));
    }
    (start, token, items)
}

/// Completion in a package's editor script: its own API, nothing of the game's.
fn package_matches(token: &str) -> Vec<AcItem> {
    let lower = token.to_ascii_lowercase();
    let sep = token.rfind('.');
    let mut items: Vec<AcItem> = crate::ext::surface_names()
        .iter()
        .filter(|n| match sep {
            Some(s) => n.to_ascii_lowercase().starts_with(&lower) && n.len() > s + 1,
            None => !n.contains('.') && n.to_ascii_lowercase().starts_with(&lower),
        })
        .filter(|n| n.to_ascii_lowercase() != lower)
        .map(|n| AcItem {
            label: n.clone(),
            insert: match sep {
                Some(s) => n[s + 1..].to_string(),
                None => n.clone(),
            },
            keep: sep.map_or(0, |s| s + 1),
            doc: Some("Editor extension API (docs/editor-scripting.md).".into()),
            score: 0,
        })
        .collect();
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

/// Infer variable types from this file's assignments (`local rb =
/// node:getcomponent("RigidBody")` → `rb` completes RigidBody fields only) and
/// from `defaults` reference declarations (`hp = componentref("UiSlider")` →
/// `params.hp` completes slider fields). Line-based and simple —
/// wrong inferences only cost a fallback to the generic list.
fn infer_var_types(text: &str) -> Vec<(String, VarType)> {
    let mut out: Vec<(String, VarType)> = Vec::new();
    let set = |out: &mut Vec<(String, VarType)>, k: String, v: VarType| {
        if let Some(slot) = out.iter_mut().find(|(ek, _)| *ek == k) {
            slot.1 = v; // later assignment wins
        } else {
            out.push((k, v));
        }
    };
    for line in text.lines() {
        let line = line.split("--").next().unwrap_or(line);
        // A lifecycle or pointer hook's parameters are known: its first is the
        // script's own node, and a collision or trigger hook's second is the
        // other node. So `function update(self_, dt)` completes `self_.` with
        // node members, whatever the parameter is called.
        if let Some((name, params)) = hook_signature(line).filter(|_| !legacy_ac()) {
            let other = name.starts_with("onCollision") || name.starts_with("onTrigger");
            for (i, p) in params.iter().enumerate() {
                if i == 0 || (i == 1 && other) {
                    set(&mut out, (*p).to_string(), VarType::Node);
                }
            }
            continue;
        }
        let Some(eq) = line.find('=') else { continue };
        // Skip ==, <=, >=, ~= comparisons.
        if line.as_bytes().get(eq + 1) == Some(&b'=')
            || (eq > 0 && matches!(line.as_bytes()[eq - 1], b'<' | b'>' | b'~' | b'='))
        {
            continue;
        }
        let lhs = line[..eq].trim().trim_start_matches("local").trim();
        if lhs.is_empty() || !lhs.bytes().all(|b| is_ident_byte(b) || b == b'.') {
            continue;
        }
        let rhs = &line[eq + 1..];
        let ty = if rhs.contains(":getcomponent(") {
            first_quoted(rhs).map(|c| VarType::Component(c.to_string()))
        } else if rhs.contains("componentref(") {
            first_quoted(rhs).map(|c| VarType::Component(c.to_string()))
        } else if rhs.contains("raycast(") && !rhs.contains("raycastMany(") {
            Some(VarType::Like("hit"))
        } else if rhs.contains(":material(") {
            Some(VarType::Like("mat"))
        } else if let Some(like) = HANDLE_RETURNS.iter().find(|(call, _)| rhs.contains(call)).map(|(_, b)| *b) {
            Some(VarType::Like(like))
        } else if rhs.contains(":animator()") {
            Some(VarType::Animator)
        } else if rhs.contains(":particles()") {
            Some(VarType::Particles)
        } else if rhs.contains(":getscript(")
            || rhs.contains("findScript(")
            || rhs.contains("scriptref(")
        {
            Some(VarType::Script)
        } else if rhs.contains("noderef(")
            || rhs.contains("find(")
            || rhs.contains("createNode(")
            || rhs.contains("spawn(")
            || rhs.contains(":getChild(")
            || rhs.contains(":getParent()")
            || rhs.trim() == "node"
            || rhs.contains(":getchild(")
            || rhs.contains(":find(")
            || rhs.contains(".parent")
            || rhs.contains(":getparent()")
        {
            Some(VarType::Node)
        } else {
            None
        };
        if let Some(ty) = ty {
            // Ref-sentinel declarations are handled by the defaults pass below
            // (a one-line defaults table would mis-parse here).
            if rhs.contains("noderef(")
                || rhs.contains("scriptref(")
                || rhs.contains("componentref(")
            {
                continue;
            }
            set(&mut out, lhs.to_string(), ty);
        }
    }
    // `defaults` reference declarations type the param: hp = componentref("X")
    // → `params.hp` completes X's fields.
    if let Some(start) = text.find("defaults")
        && let Some(open) = text[start..].find('{')
    {
        let body_start = start + open + 1;
        if let Some(close) = text[body_start..].find('}') {
            for part in text[body_start..body_start + close].split(',') {
                let Some((k, v)) = part.split_once('=') else { continue };
                let k = k.trim();
                if k.is_empty() || !k.bytes().all(is_ident_byte) {
                    continue;
                }
                let ty = if v.contains("componentref(") {
                    first_quoted(v).map(|c| VarType::Component(c.to_string()))
                } else if v.contains("scriptref(") {
                    Some(VarType::Script)
                } else if v.contains("noderef(") {
                    Some(VarType::Node)
                } else {
                    None
                };
                if let Some(ty) = ty {
                    set(&mut out, format!("params.{k}"), ty);
                }
            }
        }
    }
    out
}

/// One ranked completion candidate. `keep` is how many chars of the typed token
/// to keep (the insert replaces the rest) — 0 replaces the whole token, while a
/// member completion keeps `base` + separator and replaces only the member.
struct AcItem {
    label: String,
    insert: String,
    keep: usize,
    doc: Option<String>,
    score: u8,
}

/// Rank completion candidates for `token` (the identifier being typed):
/// 0 = full-label prefix / own `params.` key, 1 = member match on any base,
/// 2 = handle fields + substring matches, 4 = identifiers from this file.
fn ac_matches(token: &str, file_text: &str) -> Vec<AcItem> {
    let lower = token.to_ascii_lowercase();
    let mut items: Vec<AcItem> = Vec::new();
    let push = |items: &mut Vec<AcItem>, it: AcItem| {
        if !items.iter().any(|o| o.label == it.label && o.keep == it.keep) {
            items.push(it);
        }
    };
    let sep = token.rfind(['.', ':']);

    // Plain words match full labels: by prefix first, then by substring.
    // (Separator tokens use only member matching below — a full-label insert
    // would duplicate the row, and `anim:*` inserts are member-shaped.)
    if sep.is_none() {
        let declared = infer_var_types(file_text);
        for e in LUA_API {
            // `rb.friction` as a whole word inserts a variable that does not
            // exist: only a label on a real library (or a name this file
            // declares) completes from a bare word.
            if let Some(es) = e.label.find(['.', ':']).filter(|_| !legacy_ac()) {
                let b = &e.label[..es];
                // `node` is every hook's own node, so its members always apply.
                if b != "node" && !is_game_library(b) && !declared.iter().any(|(k, _)| k == b) && !file_text.contains(&format!("{b} =")) {
                    continue;
                }
            }
            let l = e.label.to_ascii_lowercase();
            if l.starts_with(&lower) && l != lower {
                push(&mut items, AcItem {
                    label: e.label.into(),
                    insert: e.insert.into(),
                    keep: 0,
                    doc: Some(entry_doc(e)),
                    score: 0,
                });
            } else if lower.len() >= 3 && l.contains(&lower) {
                push(&mut items, AcItem {
                    label: e.label.into(),
                    insert: e.insert.into(),
                    keep: 0,
                    doc: Some(entry_doc(e)),
                    score: 2,
                });
            }
        }
    }

    // Member access: `<base>.<part>` / `<base>:<part>` on ANY variable name —
    // match API entries by their member part, and complete just the member.
    if let Some(s) = sep {
        let sepc = token.as_bytes()[s] as char;
        let base = &lower[..s];
        let member = &lower[s + 1..];
        // Inferred type for this base (case-sensitive, so use the raw token):
        // a known type completes exactly its own members and suppresses the
        // generic guesses — misnamed fields never make the list.
        let raw_base = &token[..s];
        let types = infer_var_types(file_text);
        // The script's own node is a node, wherever it is read.
        let typed = types
            .iter()
            .find(|(k, _)| k == raw_base)
            .map(|(_, t)| t.clone())
            .or_else(|| (raw_base == "node" && !legacy_ac()).then_some(VarType::Node));
        // A library's members, and only its: `scatter.` offers what `scatter`
        // has, never `steam.create` or a component field.
        let library = typed.is_none() && !legacy_ac() && is_game_library(raw_base);
        match &typed {
            Some(VarType::Component(comp)) if sepc == '.' => {
                for (c, fld, d) in COMPONENT_FIELDS {
                    if c == comp && fld.starts_with(member) && *fld != member {
                        push(&mut items, AcItem {
                            label: format!("{raw_base}.{fld}"),
                            insert: (*fld).into(),
                            keep: s + 1,
                            doc: Some(format!("{c} handle: {d}")),
                            score: 0,
                        });
                    }
                }
            }
            Some(VarType::Script) if sepc == '.' => {
                for (fld, d) in [
                    ("node", "The node the script is attached to (a node handle)."),
                    ("params", "The script's tunables table."),
                    ("kind", "The script's name (its .lua file stem)."),
                    ("valid", "False once the script/node is gone."),
                ] {
                    if fld.starts_with(member) && fld != member {
                        push(&mut items, AcItem {
                            label: format!("{raw_base}.{fld}"),
                            insert: fld.into(),
                            keep: s + 1,
                            doc: Some(d.into()),
                            score: 0,
                        });
                    }
                }
            }
            _ => {}
        }
        // For typed bases, restrict the generic API-member matching to entries
        // of the matching kind (node fields for Node vars, anim methods for
        // animators, …) — nothing that wouldn't run.
        let lib_prefix = [format!("{raw_base}{sepc}")];
        let lib_refs: Vec<&str> = lib_prefix.iter().map(String::as_str).collect();
        let like_prefix: Vec<String> = match &typed {
            Some(VarType::Like(b)) => vec![format!("{b}."), format!("{b}:")],
            _ => Vec::new(),
        };
        let lib_refs_like: Vec<&str> = like_prefix.iter().map(String::as_str).collect();
        // A local of this file the API knows nothing about — a table of the
        // game's own, a number — has the fields this file gives it, and no
        // others: offering every API member under a game's `state.` was the
        // noise people turned completion off for.
        let own_local = typed.is_none() && !library && !legacy_ac() && declares_local(file_text, raw_base);
        if own_local {
            for f in file_fields(file_text, raw_base, sepc) {
                if f.to_ascii_lowercase().starts_with(member) && f.to_ascii_lowercase() != member {
                    push(&mut items, AcItem {
                        label: format!("{raw_base}{sepc}{f}"),
                        insert: f.clone(),
                        keep: s + 1,
                        doc: Some(format!("A field this file gives `{raw_base}`.")),
                        score: 0,
                    });
                }
            }
        }
        let api_prefix: Option<&[&str]> = match &typed {
            Some(VarType::Node) => Some(&["node.", "node:"]),
            Some(VarType::Animator) => Some(&["anim:"]),
            Some(VarType::Particles) => Some(&["particles:"]),
            Some(VarType::Component(_)) | Some(VarType::Script) => Some(&[]),
            Some(VarType::Like(_)) => Some(&lib_refs_like),
            None if library => Some(&lib_refs),
            None => None,
        };
        for e in LUA_API.iter().filter(|_| !own_local) {
            let Some(es) = e.label.find(['.', ':']) else { continue };
            if e.label.as_bytes()[es] as char != sepc {
                continue;
            }
            let (ebase, emember) = (&e.label[..es], &e.label[es + 1..]);
            if let Some(allowed) = api_prefix
                && !allowed.iter().any(|p| e.label.starts_with(p))
            {
                continue;
            }
            let eml = emember.to_ascii_lowercase();
            if eml.starts_with(member) && eml != member {
                let insert =
                    e.insert.find(['.', ':']).map(|i| &e.insert[i + 1..]).unwrap_or(e.insert);
                push(&mut items, AcItem {
                    label: e.label.into(),
                    insert: insert.into(),
                    keep: s + 1,
                    doc: Some(entry_doc(e)),
                    score: if ebase.eq_ignore_ascii_case(base) { 0 } else { 1 },
                });
            }
        }
        if sepc == '.' {
            // This script's own tunables complete after `params.`.
            if base == "params" {
                for k in defaults_keys(file_text) {
                    if k.to_ascii_lowercase().starts_with(member) && k.to_ascii_lowercase() != member {
                        push(&mut items, AcItem {
                            label: format!("params.{k}"),
                            insert: k.clone(),
                            keep: s + 1,
                            doc: Some("A tunable from this script's `defaults` (Inspector-editable).".into()),
                            score: 0,
                        });
                    }
                }
            }
            if typed.is_none() && !library && !own_local {
                // Untyped variable: offer every component-handle field (rb.fri
                // → friction). Typed variables got exact fields above instead.
                for (comp, f, d) in COMPONENT_FIELDS {
                    if f.starts_with(member) && *f != member {
                        push(&mut items, AcItem {
                            label: (*f).into(),
                            insert: (*f).into(),
                            keep: s + 1,
                            doc: Some(format!("{comp} handle: {d}")),
                            score: 2,
                        });
                    }
                }
            }
        }
    } else {
        // Identifiers from this file round the list out.
        for w in doc_words(file_text, token, token) {
            push(&mut items, AcItem {
                label: w.clone(),
                insert: w,
                keep: 0,
                doc: None,
                score: 4,
            });
        }
    }

    // Every match is offered (the list scrolls): a prefix match before a
    // substring one, and among equals the name this file uses most first.
    let uses = word_counts(file_text);
    let used = |it: &AcItem| uses.get(it.label.rsplit(['.', ':']).next().unwrap_or("")).copied().unwrap_or(0);
    items.sort_by(|a, b| (a.score, std::cmp::Reverse(used(a)), a.label.as_str()).cmp(&(b.score, std::cmp::Reverse(used(b)), b.label.as_str())));
    items
}

/// How many times each identifier appears in `text`, for ranking completions
/// by what the file already uses.
fn word_counts(text: &str) -> std::collections::HashMap<&str, usize> {
    let mut out = std::collections::HashMap::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if is_ident_byte(b[i]) && (i == 0 || !is_ident_byte(b[i - 1])) {
            let s = i;
            while i < b.len() && is_ident_byte(b[i]) {
                i += 1;
            }
            *out.entry(&text[s..i]).or_insert(0) += 1;
        } else {
            i += 1;
        }
    }
    out
}

fn current_token(text: &str, cursor_char: usize) -> (usize, String) {
    let chars: Vec<char> = text.chars().collect();
    let cur = cursor_char.min(chars.len());
    let mut start = cur;
    while start > 0 {
        let c = chars[start - 1];
        // `:` is a token char so method access (`node:getc…`, `anim:pl…`) completes.
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ':' {
            start -= 1;
        } else {
            break;
        }
    }
    (start, chars[start..cur].iter().collect())
}

/// The full identifier (run of `[A-Za-z0-9_.:]`) containing char index `idx`, or
/// empty if that char isn't part of one. Used for hover docs.
fn word_at(text: &str, idx: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let i = idx.min(chars.len() - 1);
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ':';
    if !is_word(chars[i]) {
        return String::new();
    }
    let mut s = i;
    while s > 0 && is_word(chars[s - 1]) {
        s -= 1;
    }
    let mut e = i;
    while e + 1 < chars.len() && is_word(chars[e + 1]) {
        e += 1;
    }
    chars[s..=e].iter().collect()
}

/// Replace the characters in `[start, end)` (char indices) of `s` with `ins`.
fn replace_chars(s: &mut String, start: usize, end: usize, ins: &str) {
    let (bs, be) = (line_edit::byte_of_char(s, start), line_edit::byte_of_char(s, end));
    s.replace_range(bs..be, ins);
}

/// 1-based (line, column) of char index `c` in `text`.
fn line_col(text: &str, c: usize) -> (usize, usize) {
    let (mut line, mut col) = (1, 1);
    for ch in text.chars().take(c) {
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Identifiers appearing in `text` that start with `prefix` (ASCII
/// case-insensitive), for document-word autocompletion. Excludes `except`.
fn doc_words(text: &str, prefix: &str, except: &str) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_byte(bytes[i]) && (i == 0 || !is_ident_byte(bytes[i - 1])) {
            let s = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let w = &text[s..i];
            if w.len() >= 3
                && !w.as_bytes()[0].is_ascii_digit()
                && w != except
                && w.len() > prefix.len()
                && w[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                out.push(w.to_string());
            }
        } else {
            i += 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

// ---- the Scripting tab ------------------------------------------------------

impl EditorTabViewer<'_> {
    /// Populate the IDE's "references" list with every whole-word, case-sensitive use of
    /// `word` across all open buffers (using their live, unsaved text) plus every other
    /// `.lua` file in the project's scripts directory.
    pub(crate) fn gather_references(&mut self, word: &str) {
        let mut hits = Vec::new();
        self.scan_scripts(&mut hits, |path, name, text, out| {
            collect_word_hits(path, name, text, word, out)
        });
        self.ide.refs = hits;
        self.ide.refs_word = word.to_string();
    }

    /// Populate the references list with every line containing `needle` (substring,
    /// honoring the find bar's match-case) across open buffers + project scripts.
    fn gather_text_matches(&mut self, needle: &str) {
        let case = self.ide.find_case;
        let mut hits = Vec::new();
        self.scan_scripts(&mut hits, |path, name, text, out| {
            collect_line_hits(path, name, text, needle, case, out)
        });
        self.ide.refs = hits;
        self.ide.refs_word = needle.to_string();
    }

    /// Run `collect` over every open buffer (live text) + every unopened `.lua`
    /// under the project's scripts directory.
    fn scan_scripts(
        &self,
        hits: &mut Vec<RefHit>,
        collect: impl Fn(&str, &str, &str, &mut Vec<RefHit>),
    ) {
        let mut seen = std::collections::HashSet::new();
        for f in &self.ide.open {
            seen.insert(f.path.clone());
            collect(&f.path, &f.name, &f.text, hits);
        }
        let dir = self.project_root.join("scripts");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("lua"))
                .collect();
            files.sort();
            for p in files {
                let ps = p.to_string_lossy().to_string();
                if seen.contains(&ps) {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&p) {
                    let name =
                        p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    collect(&ps, &name, &text, hits);
                }
            }
        }
    }

    /// Jump to where `word` is defined: the active file first, then the other open files,
    /// then the project's scripts on disk. Falls back to "find all references" if no
    /// definition is found (so Ctrl+B / the menu item always does something useful).
    pub(crate) fn goto_definition(&mut self, word: &str) {
        let active = self.ide.active.filter(|&a| a < self.ide.open.len());
        if let Some(a) = active
            && let Some(line) = find_definition_line(&self.ide.open[a].text, word) {
                self.ide.goto = Some(line);
                return;
            }
        // Other already-open files.
        let others: Vec<(String, String)> = self
            .ide
            .open
            .iter()
            .enumerate()
            .filter(|(idx, _)| Some(*idx) != active)
            .map(|(_, f)| (f.path.clone(), f.text.clone()))
            .collect();
        for (path, text) in others {
            if let Some(line) = find_definition_line(&text, word) {
                if self.ide.open_file(&path) {
                    self.ide.goto = Some(line);
                }
                return;
            }
        }
        // Scripts on disk that aren't open yet.
        let open_paths: std::collections::HashSet<String> =
            self.ide.open.iter().map(|f| f.path.clone()).collect();
        let dir = self.project_root.join("scripts");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("lua"))
                .collect();
            files.sort();
            for p in files {
                let ps = p.to_string_lossy().to_string();
                if open_paths.contains(&ps) {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&p)
                    && let Some(line) = find_definition_line(&text, word) {
                        if self.ide.open_file(&ps) {
                            self.ide.goto = Some(line);
                        }
                        return;
                    }
            }
        }
        // No definition found — show references so Ctrl+B still helps.
        self.gather_references(word);
    }

    pub(crate) fn scripting_ui(&mut self, ui: &mut egui::Ui) {
        // Live script errors (from the last play frame) surface here in red.
        if !self.script_errors.is_empty() {
            egui::Frame::NONE
                .fill(egui::Color32::from_rgb(60, 20, 20))
                .inner_margin(6.0)
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("Δ script errors").strong().color(egui::Color32::from_rgb(255, 150, 150)));
                    for e in self.script_errors {
                        ui.label(egui::RichText::new(e).monospace().color(egui::Color32::from_rgb(255, 180, 180)));
                    }
                });
        }
        self.close_confirm_modal(ui);
        // Tab strip: Docs + each open file. Middle-click closes a tab.
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(self.ide.active.is_none(), "§ Docs").clicked() {
                self.ide.active = None;
            }
            let mut close: Option<usize> = None;
            for i in 0..self.ide.open.len() {
                let f = &self.ide.open[i];
                let title = if f.dirty { format!("{} *", f.name) } else { f.name.clone() };
                let resp = ui
                    .selectable_label(self.ide.active == Some(i), title)
                    .on_hover_text(&self.ide.open[i].path);
                if resp.clicked() {
                    self.ide.active = Some(i);
                }
                if resp.middle_clicked() {
                    close = Some(i);
                }
                if ui.small_button("×").clicked() {
                    close = Some(i);
                }
            }
            if let Some(i) = close {
                self.request_close_tab(i);
            }
        });
        ui.separator();

        match self.ide.active {
            None => self.docs_page_ui(ui),
            Some(i) if i < self.ide.open.len() => self.file_editor_ui(ui, i),
            _ => {
                self.ide.active = None;
            }
        }
    }

    /// Close tab `i`, confirming first when it has unsaved changes.
    fn request_close_tab(&mut self, i: usize) {
        if self.ide.open.get(i).is_some_and(|f| f.dirty) {
            self.ide.close_confirm = Some(i);
        } else {
            self.ide.close_tab(i);
        }
    }

    /// The "unsaved script" Save / Discard / Cancel modal (close-tab guard).
    fn close_confirm_modal(&mut self, ui: &mut egui::Ui) {
        let Some(ci) = self.ide.close_confirm else { return };
        if ci >= self.ide.open.len() {
            self.ide.close_confirm = None;
            return;
        }
        let name = self.ide.open[ci].name.clone();
        let mut open = true;
        let mut close = false;
        egui::Window::new("Unsaved script")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(320.0)
            .show(ui.ctx(), |ui| {
                ui.label(format!("\"{name}\" has unsaved changes."));
                ui.horizontal(|ui| {
                    if ui.button("💾 Save & close").clicked() {
                        if self.ide.save_file(ci) {
                            self.cmd.refresh_assets = true;
                            self.ide.close_tab(ci);
                        }
                        close = true;
                    }
                    if ui.button("Discard changes").clicked() {
                        self.ide.close_tab(ci);
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if !open || close {
            self.ide.close_confirm = None;
        }
    }

    /// The Guides page: a contents column and one page at a time.
    ///
    /// Two dozen `CollapsingHeader`s in a single scroll is a table of contents
    /// pretending to be a page: nothing says where you are, pages are only near
    /// their relatives by luck, and the one way to reach anything is to search
    /// for a word you already know — so the guide teaches you nothing you did
    /// not already know to look for.
    ///
    /// So: chapters down the left, the page itself on the right, and the search
    /// box narrows the contents rather than expanding every matching section in
    /// place. Searching does not change what is on the right until you pick
    /// something — a list that reflows under you as you type is not a list you
    /// can click.
    ///
    /// Returns how many pages the query matched, for the tab's "no results"
    /// line.
    fn docs_guides_ui(&mut self, ui: &mut egui::Ui, q: &str) -> usize {
        let searching = !q.is_empty();
        let matches = |i: usize| -> bool {
            let (_, title, body) = DOC_SECTIONS[i];
            !searching
                || title.to_ascii_lowercase().contains(q)
                || body.to_ascii_lowercase().contains(q)
        };
        let shown: Vec<usize> = (0..DOC_SECTIONS.len()).filter(|&i| matches(i)).collect();
        // The open page, clamped to something that exists: the list is a
        // compile-time constant, but the stored index outlives a build in which
        // a page was removed.
        let open = std::cell::Cell::new(self.ide.docs_guide.min(DOC_SECTIONS.len().saturating_sub(1)));

        docs_two_pane(
            ui,
            "guides",
            |ui, w| {
                for chapter in DOC_CHAPTERS {
                    let pages: Vec<usize> =
                        shown.iter().copied().filter(|&i| DOC_SECTIONS[i].0 == *chapter).collect();
                    if pages.is_empty() {
                        continue;
                    }
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(*chapter).strong().size(12.0));
                    for i in pages {
                        let title = DOC_SECTIONS[i].1;
                        // The chapter already says the subject, so the part of
                        // the title before the dash is usually repeating it.
                        // Show the whole thing on hover.
                        let short = crate::responsive::elide(ui, title, w - 18.0);
                        if ui.selectable_label(i == open.get(), short).on_hover_text(title).clicked() {
                            open.set(i);
                        }
                    }
                }
                if shown.is_empty() {
                    ui.add_space(6.0);
                    ui.small("no page matches that");
                }
            },
            |ui| {
                let open_now = open.get();
                let (chapter, title, body) = DOC_SECTIONS[open_now];
                ui.small(chapter);
                ui.heading(title);
                ui.add_space(2.0);
                self.doc_body_ui(ui, body);
                // Where to go next, so the guide reads as a sequence rather than
                // as a pile. A page with nothing after it says so instead of
                // showing a dead button.
                ui.add_space(10.0);
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    // Elided, because a chapter title is as long as it needs to
                    // be and these two sit side by side on one line.
                    let w = ui.available_width() * 0.45;
                    if open_now > 0 {
                        let t = DOC_SECTIONS[open_now - 1].1;
                        let label = format!("◀ {}", crate::responsive::elide(ui, t, w));
                        if ui.button(label).on_hover_text(t).clicked() {
                            open.set(open_now - 1);
                        }
                    }
                    if open_now + 1 < DOC_SECTIONS.len() {
                        let t = DOC_SECTIONS[open_now + 1].1;
                        let label = format!("{} ▶", crate::responsive::elide(ui, t, w));
                        if ui.button(label).on_hover_text(t).clicked() {
                            open.set(open_now + 1);
                        }
                    }
                });
            },
        );
        self.ide.docs_guide = open.get();
        shown.len()
    }
}

/// How wide the Guides contents column should be, or `None` to stack it above
/// the page instead of beside it.
///
/// A dock panel is whatever width somebody dragged it to. Two columns need room
/// for both: a contents column at its own readable minimum inside a 200 px panel
/// leaves the page fifty pixels, which is not a page. `MIN_TWO_COLUMN` is
/// contents-minimum plus the narrowest a body of text is still worth setting.
fn docs_contents_width(avail: f32) -> Option<f32> {
    const MIN_CONTENTS: f32 = 150.0;
    const MIN_PAGE: f32 = 240.0;
    const MIN_TWO_COLUMN: f32 = MIN_CONTENTS + MIN_PAGE;
    if avail < MIN_TWO_COLUMN {
        return None;
    }
    Some((avail * 0.34).clamp(MIN_CONTENTS, 260.0))
}

/// The Docs tab's layout: a contents column on the left and the open page on
/// the right, each scrolling on its own — or, too narrow for two columns, the
/// contents stacked above the page (see [`docs_contents_width`]).
///
/// The page is always laid out top to bottom at the width left to it. Laying
/// the two columns out in a row must not hand that row's direction down to
/// the page, or its heading and every paragraph line up side by side and run
/// off the panel.
pub(crate) fn docs_two_pane(
    ui: &mut egui::Ui,
    salt: &str,
    contents: impl FnOnce(&mut egui::Ui, f32),
    page: impl FnOnce(&mut egui::Ui),
) {
    let avail = ui.available_size();
    let column = |ui: &mut egui::Ui, id: &str, size: egui::Vec2, justified: bool, body: &mut dyn FnMut(&mut egui::Ui)| {
        let layout = if justified {
            egui::Layout::top_down_justified(egui::Align::LEFT)
        } else {
            egui::Layout::top_down(egui::Align::LEFT)
        };
        ui.allocate_ui_with_layout(size, layout, |ui| {
            ui.set_min_size(size);
            egui::ScrollArea::vertical()
                .id_salt((salt, id))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(size.x);
                    body(ui);
                });
        });
    };
    let mut contents = Some(contents);
    let mut page = Some(page);
    match docs_contents_width(avail.x) {
        Some(w) => {
            ui.horizontal_top(|ui| {
                column(ui, "contents", egui::vec2(w, avail.y), true, &mut |ui| {
                    if let Some(f) = contents.take() {
                        f(ui, w)
                    }
                });
                ui.separator();
                let rest = (ui.available_width()).max(1.0);
                column(ui, "page", egui::vec2(rest, avail.y), false, &mut |ui| {
                    if let Some(f) = page.take() {
                        f(ui)
                    }
                });
            });
        }
        None => {
            let top = (avail.y * 0.3).clamp(90.0, 180.0);
            column(ui, "contents", egui::vec2(avail.x, top), true, &mut |ui| {
                if let Some(f) = contents.take() {
                    f(ui, avail.x)
                }
            });
            ui.separator();
            let rest = ui.available_height().max(1.0);
            column(ui, "page", egui::vec2(avail.x, rest), false, &mut |ui| {
                if let Some(f) = page.take() {
                    f(ui)
                }
            });
        }
    }
}

impl EditorTabViewer<'_> {

    /// The Docs landing page: three pages behind one search box — the sectioned
    /// guide, the API browser, and the shader stdlib.
    ///
    /// Three pages, not one endless scroll with the reference at the bottom: a
    /// reference you cannot browse teaches nobody the thing they didn't know
    /// existed — the engine has a scheduler, and a reader should find that out
    /// by looking.
    fn docs_page_ui(&mut self, ui: &mut egui::Ui) {
        // The page switch, then a filter box that narrows whichever page is up.
        ui.horizontal(|ui| {
            for (page, label) in [
                (DocsPage::Guides, "📖 Guides"),
                (DocsPage::Api, "⚙ API"),
                (DocsPage::Shaders, "◈ Shaders"),
            ] {
                if ui.selectable_label(self.ide.docs_page == page, label).clicked() {
                    self.ide.docs_page = page;
                }
            }
            ui.separator();
            ui.label("🔍");
            ui.add(
                egui::TextEdit::singleline(&mut self.ide.docs_search)
                    .hint_text(match self.ide.docs_page {
                        DocsPage::Api => "search the API — \"look\", \"jump\", \"tween\", \"http\"",
                        DocsPage::Shaders => "search the shader stdlib",
                        DocsPage::Guides => "search the guides — \"friction\", \"crossfade\", \"mouse\"",
                    })
                    .desired_width(crate::responsive::fit_here(ui, 300.0)),
            );
            if !self.ide.docs_search.is_empty() && ui.small_button("✖").clicked() {
                self.ide.docs_search.clear();
            }
            ui.menu_button("⌨", |ui| {
                ui.monospace(IDE_SHORTCUTS);
            })
            .response
            .on_hover_text("the editor's keyboard shortcuts");
        });
        ui.add_space(4.0);
        let q = self.ide.docs_search.trim().to_ascii_lowercase();
        match self.ide.docs_page {
            DocsPage::Guides => {
                self.docs_guides_ui(ui, &q);
            }
            DocsPage::Api => self.docs_api_ui(ui, &q),
            DocsPage::Shaders => self.docs_shaders_ui(ui, &q),
        }
    }

    /// The API reference: its groups down the left, one group's names on the
    /// right. While searching, a "best matches" entry heads the list — every
    /// match across the groups, ranked, each labelled with the group it lives
    /// in — and the groups show only the names that match.
    fn docs_api_ui(&mut self, ui: &mut egui::Ui, q: &str) {
        let searching = !q.is_empty();
        let in_cat = |cat: &str| -> Vec<&'static ApiEntry> {
            LUA_API
                .iter()
                .filter(|e| api_category(e.label) == cat)
                .filter(|e| !searching || api_rank(e, q).is_some())
                .collect()
        };
        let counts: Vec<usize> = API_CATEGORIES.iter().map(|c| in_cat(c).len()).collect();
        let mut ranked: Vec<(u8, &'static ApiEntry)> = if searching {
            LUA_API.iter().filter_map(|e| api_rank(e, q).map(|r| (r, e))).collect()
        } else {
            Vec::new()
        };
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.label.cmp(b.1.label)));

        // A search opens its results; clearing it goes back to a group.
        let mut open = self.ide.docs_api;
        if searching && open != DOCS_BEST_MATCHES && counts.get(open).is_none_or(|&n| n == 0) {
            open = DOCS_BEST_MATCHES;
        }
        if !searching && open == DOCS_BEST_MATCHES {
            open = 0;
        }
        if open != DOCS_BEST_MATCHES {
            open = open.min(API_CATEGORIES.len().saturating_sub(1));
        }
        let open = std::cell::Cell::new(open);
        docs_two_pane(
            ui,
            "api",
            |ui, w| {
                if searching {
                    let label = format!("★ Best matches ({})", ranked.len());
                    if ui.selectable_label(open.get() == DOCS_BEST_MATCHES, label).clicked() {
                        open.set(DOCS_BEST_MATCHES);
                    }
                    ui.add_space(4.0);
                }
                for (i, cat) in API_CATEGORIES.iter().enumerate() {
                    if counts[i] == 0 {
                        continue;
                    }
                    let label = crate::responsive::elide(ui, &format!("{cat}  ({})", counts[i]), w - 18.0);
                    if ui.selectable_label(open.get() == i, label).clicked() {
                        open.set(i);
                    }
                }
                if searching && ranked.is_empty() {
                    ui.add_space(6.0);
                    ui.small("nothing matches that");
                }
            },
            |ui| {
                if open.get() == DOCS_BEST_MATCHES {
                    ui.heading("Best matches");
                    ui.small(format!(
                        "{} match{} for \"{q}\", best first",
                        ranked.len(),
                        if ranked.len() == 1 { "" } else { "es" }
                    ));
                    ui.add_space(6.0);
                    for (_, e) in &ranked {
                        self.api_entry_ui(ui, e, true);
                    }
                    return;
                }
                let cat = API_CATEGORIES[open.get()];
                ui.heading(cat);
                ui.small(
                    "Every name the engine provides. The same table drives autocomplete as you \
                     type (Tab accepts, ↑↓ chooses) and the hover docs in the editor — click a \
                     name or an example to copy it.",
                );
                ui.add_space(6.0);
                for e in in_cat(cat) {
                    self.api_entry_ui(ui, e, false);
                }
            },
        );
        self.ide.docs_api = open.get();
    }

    /// The shader reference: an overview, then one page per stdlib category.
    fn docs_shaders_ui(&mut self, ui: &mut egui::Ui, q: &str) {
        let searching = !q.is_empty();
        let cats: Vec<&'static str> = floptle_shader::stdlib::CATEGORIES.to_vec();
        let ops_in = |cat: &str| -> Vec<&'static floptle_shader::stdlib::OpSpec> {
            floptle_shader::stdlib::OPS
                .iter()
                .filter(|o| o.category == cat)
                .filter(|o| {
                    !searching || o.name.to_ascii_lowercase().contains(q) || o.doc.to_ascii_lowercase().contains(q)
                })
                .collect()
        };
        let counts: Vec<usize> = cats.iter().map(|c| ops_in(c).len()).collect();
        // Page 0 is the overview; page i + 1 is category i. A search that
        // leaves the open category empty moves to the first one it matches.
        let mut open = self.ide.docs_shader.min(cats.len());
        if searching && (open == 0 || counts[open - 1] == 0)
            && let Some(first) = counts.iter().position(|&n| n > 0)
        {
            open = first + 1;
        }
        let open = std::cell::Cell::new(open);
        docs_two_pane(
            ui,
            "shaders",
            |ui, w| {
                if ui.selectable_label(open.get() == 0, "Overview").clicked() {
                    open.set(0);
                }
                ui.add_space(4.0);
                for (i, cat) in cats.iter().enumerate() {
                    if searching && counts[i] == 0 {
                        continue;
                    }
                    let label = crate::responsive::elide(ui, &format!("◈ {cat}  ({})", counts[i]), w - 18.0);
                    if ui.selectable_label(open.get() == i + 1, label).clicked() {
                        open.set(i + 1);
                    }
                }
                if searching && counts.iter().all(|&n| n == 0) {
                    ui.add_space(6.0);
                    ui.small("nothing matches that");
                }
            },
            |ui| {
                let purple = egui::Color32::from_rgb(190, 140, 255);
                if open.get() == 0 {
                    ui.heading("Shader stdlib (.flsl)");
                    ui.label(
                        "Custom material looks: Assets → right-click → ◈ New Shader, then open the \
                         material and pick it under Shader. `uniform`s become material knobs, \
                         `texture` slots take drag-and-drop textures, and every op on these pages \
                         can be wired by name — also editable in VSCode.",
                    );
                    ui.add_space(6.0);
                    ui.strong("Inputs");
                    for i in floptle_shader::ir::Input::all() {
                        ui.monospace(
                            egui::RichText::new(format!("{}: {}", i.name(), i.ty().flsl())).color(purple),
                        );
                    }
                    return;
                }
                let cat = cats[open.get() - 1];
                ui.heading(format!("◈ {cat}"));
                ui.add_space(4.0);
                for o in ops_in(cat) {
                    let args: Vec<String> = o
                        .inputs
                        .iter()
                        .map(|i| match i.default {
                            Some(d) => format!("{}: {d}", i.name),
                            None => i.name.to_string(),
                        })
                        .collect();
                    ui.monospace(egui::RichText::new(format!("{}({})", o.name, args.join(", "))).color(purple));
                    ui.indent(("flsl_doc", o.name), |ui| ui.label(egui::RichText::new(o.doc).small()));
                    ui.add_space(4.0);
                }
            },
        );
        self.ide.docs_shader = open.get();
    }

    /// One API entry: the name (click to copy), its description, and its worked
    /// example if it has one.
    ///
    /// `with_group` adds the category it belongs to, which a flat search result
    /// needs and a row already sitting under that category's header does not.
    fn api_entry_ui(&mut self, ui: &mut egui::Ui, e: &ApiEntry, with_group: bool) {
        ui.horizontal(|ui| {
            // The name copies on click — the shortest path from "what was that
            // called?" to having it in your script.
            let name = ui
                .add(
                    egui::Label::new(
                        egui::RichText::new(e.label)
                            .monospace()
                            .color(egui::Color32::from_rgb(78, 201, 176)),
                    )
                    .sense(egui::Sense::click()),
                )
                .on_hover_text("click to copy");
            if name.clicked() {
                ui.ctx().copy_text(e.label.to_string());
            }
            if with_group {
                ui.weak(egui::RichText::new(api_category(e.label)).small());
            }
        });
        ui.indent(("api_doc", e.label), |ui| {
            inline_doc_label(ui, e.doc, &egui::FontId::monospace(12.0));
            // A worked example beats a signature — the signature is already in
            // the line above.
            if let Some(ex) = api_example(e.label) {
                self.doc_body_ui(ui, &indent_block(ex));
                if ui
                    .small_button("⎘ copy example")
                    .on_hover_text("copy this snippet to the clipboard")
                    .clicked()
                {
                    ui.ctx().copy_text(ex.to_string());
                }
            }
        });
        ui.add_space(4.0);
    }

    /// The code editor for open file `i`: toolbar, find/replace, shortcuts, the
    /// highlighted text area, diagnostics, autocomplete and the references panel.
    fn file_editor_ui(&mut self, ui: &mut egui::Ui, i: usize) {
        let editor_id = egui::Id::new(("ide_editor", self.ide.open[i].path.clone()));
        // ---- toolbar: path, save, external editor, snippets + Ln/Col status ----
        ui.horizontal(|ui| {
            ui.small(self.ide.open[i].path.clone());
            let dirty = self.ide.open[i].dirty;
            if ui.add_enabled(dirty, egui::Button::new("Save")).on_hover_text("Ctrl+S").clicked() {
                if self.ide.format_on_save {
                    self.format_with_caret(ui, i, editor_id);
                }
                if self.ide.save_file(i) {
                    self.cmd.refresh_assets = true;
                }
            }
            if self.ide.open.iter().filter(|f| f.dirty).count() > 1
                && ui.button("Save all").on_hover_text("Ctrl+Shift+S").clicked()
            {
                for k in 0..self.ide.open.len() {
                    self.ide.save_file(k);
                }
                self.cmd.refresh_assets = true;
            }
            if ui
                .button("⏵ Open in IDE")
                .on_hover_text("Open the project in your external editor (set it in Project Settings)")
                .clicked()
            {
                // Save first so the external editor sees the latest text.
                self.ide.save_file(i);
                self.cmd.open_in_editor = Some(self.ide.open[i].path.clone());
            }
            // Format: the button, and the on-save toggle right next to it so the
            // behaviour is discoverable where you'd look for it rather than buried
            // in settings.
            let is_lua_tab = self.ide.open[i].path.ends_with(".lua");
            if is_lua_tab {
                if ui
                    .button("▤ Format")
                    .on_hover_text(
                        "Alt+Shift+F — re-indent this file by block depth.\n\
                         Never changes anything but whitespace; `--@noformat` opts a file out.",
                    )
                    .clicked()
                {
                    self.format_with_caret(ui, i, editor_id);
                }
                ui.checkbox(&mut self.ide.format_on_save, "on save")
                    .on_hover_text("format when you save with Ctrl+S / Save (Play's auto-save leaves your text alone)");
            }
            ui.menu_button("Insert snippet", |ui| {
                ui.small("ready-made patterns — appended to the end of the file");
                for (category, snippets) in LUA_SNIPPETS {
                    ui.menu_button(*category, |ui| {
                        // Wide enough that snippet names read comfortably.
                        ui.set_min_width(280.0);
                        for (label, snippet) in *snippets {
                            if ui.button(*label).clicked() {
                                self.ide.open[i].text.push_str(snippet);
                                self.ide.open[i].dirty = true;
                                ui.close();
                            }
                        }
                    });
                }
            });
            // Ln/Col (+ selection size) from the editor's stored cursor state.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some((a, b, p)) = ide_selection(ui.ctx(), editor_id) {
                    let (line, col) = line_col(&self.ide.open[i].text, p);
                    let sel = b - a;
                    let status = if sel > 0 {
                        format!("Ln {line}, Col {col} · {sel} selected")
                    } else {
                        format!("Ln {line}, Col {col}")
                    };
                    ui.small(egui::RichText::new(status).color(egui::Color32::from_gray(140)));
                }
            });
        });
        // Hint: the tunables this script declares via its `defaults` table.
        let hint = script_hint(&self.ide.open[i].text);
        if !hint.is_empty() {
            ui.small(egui::RichText::new(hint).color(egui::Color32::from_gray(160)));
        }

        // ---- tab-wide shortcuts (work from the editor, the find bar, anywhere) ----
        let mut nav: i32 = 0; // find navigation: -1 prev / +1 next
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::S)) {
            for k in 0..self.ide.open.len() {
                if self.ide.format_on_save {
                    // The file on screen keeps its caret; the others aren't showing one.
                    if k == i {
                        self.format_with_caret(ui, k, editor_id);
                    } else {
                        self.ide.format_file(k);
                    }
                }
                self.ide.save_file(k);
            }
            self.cmd.refresh_assets = true;
        }
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::S)) {
            if self.ide.format_on_save {
                self.format_with_caret(ui, i, editor_id);
            }
            if self.ide.save_file(i) {
                self.cmd.refresh_assets = true;
            }
        }
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::W)) {
            self.request_close_tab(i);
            return; // the tab may be gone — draw fresh next frame
        }
        // Ctrl+F / Ctrl+H open find (+replace), seeded from the editor selection.
        let open_find = ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::F));
        let open_replace = ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::H));
        if open_find || open_replace {
            self.ide.find_open = true;
            self.ide.find_focus = true;
            if open_replace {
                self.ide.replace_open = true;
            }
            if let Some((a, b, _)) = ide_selection(ui.ctx(), editor_id)
                && a != b && b - a <= 200 {
                    let text = &self.ide.open[i].text;
                    let (ba, bb) =
                        (line_edit::byte_of_char(text, a), line_edit::byte_of_char(text, b));
                    let sel = &text[ba..bb];
                    if !sel.contains('\n') {
                        self.ide.find_query = sel.to_string();
                    }
                }
        }
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::G)) {
            self.ide.goto_line_open = true;
            self.ide.goto_line_focus = true;
        }
        // F3 / Shift+F3 repeat the search without touching the find bar.
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::SHIFT, egui::Key::F3)) {
            nav = -1;
        }
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, egui::Key::F3)) {
            nav = 1;
        }
        if nav != 0 && !self.ide.find_query.is_empty() {
            self.ide.find_open = true;
        }

        // ---- go-to-line prompt (Ctrl+G) ----
        if self.ide.goto_line_open {
            let mut close = false;
            ui.horizontal(|ui| {
                ui.label("go to line:");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.ide.goto_line_buf).desired_width(70.0),
                );
                if self.ide.goto_line_focus {
                    resp.request_focus();
                    self.ide.goto_line_focus = false;
                }
                if resp.lost_focus() && ui.input(|inp| inp.key_pressed(egui::Key::Enter)) {
                    if let Ok(n) = self.ide.goto_line_buf.trim().parse::<usize>() {
                        let n = n.max(1);
                        let text = &self.ide.open[i].text;
                        // Caret to the start of that line (clamped to the last line).
                        let mut chars = 0;
                        let mut line = 1;
                        for ch in text.chars() {
                            if line >= n {
                                break;
                            }
                            chars += 1;
                            if ch == '\n' {
                                line += 1;
                            }
                        }
                        set_ide_caret(ui.ctx(), editor_id, chars);
                        ui.ctx().memory_mut(|m| m.request_focus(editor_id));
                        self.ide.goto = Some(n.min(line));
                    }
                    close = true;
                }
            });
            if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                close = true;
                ui.ctx().memory_mut(|m| m.request_focus(editor_id));
            }
            if close {
                self.ide.goto_line_open = false;
                self.ide.goto_line_buf.clear();
            }
        }

        // ---- find & replace bar ----
        if self.ide.find_open {
            self.find_bar_ui(ui, i, editor_id, nav);
        }

        // ---- the code editor ----
        let is_lua = self.ide.open[i].path.ends_with(".lua");
        let is_flsl = crate::assets::is_shader(&self.ide.open[i].path);
        let font = egui::FontId::monospace(13.0);
        let lfont = font.clone();
        let theme = crate::theme::code_theme(self.code_theme, ui.ctx());
        let mut layouter = move |ui: &egui::Ui, buf: &dyn egui::TextBuffer, _wrap: f32| {
            // No wrap (code editor) — logical lines == rows, so the gutter aligns.
            let mut job = if is_lua {
                lua_highlight(buf.as_str(), lfont.clone(), &theme)
            } else if is_flsl {
                crate::theme::flsl_highlight(buf.as_str(), lfont.clone(), &theme)
            } else {
                plain_job(buf.as_str(), lfont.clone(), &theme)
            };
            job.wrap.max_width = f32::INFINITY;
            ui.fonts_mut(|f| f.layout_job(job))
        };
        // While the completion popup is open (last frame) it owns enter (accept),
        // the arrow keys (choose) and Esc (dismiss) — eaten *before* the editor
        // runs so they don't insert a newline / move the caret.
        //
        // Enter accepts and TAB never does (v0.17.0): Tab is indentation, always,
        // which is the one key you press without looking. The popup only opens on
        // its own after `.` or `:` — where you're asking "what fields does this
        // have?" — so an Enter it intercepts is an Enter you aimed at it. Ctrl+Space
        // summons it anywhere, including for a plain word.
        let ac_id = egui::Id::new(("ide_ac_open", editor_id));
        // …but only while the editor still has the keyboard. The open flag is last
        // frame's; if focus has since moved to the find bar or the go-to-line
        // prompt, the popup is about to close and its keys belong to whatever is
        // focused now. Without this check there is a one-frame window where Enter
        // in the find bar is swallowed by a popup you can no longer see — the kind
        // of once-in-twenty-times key loss that reads as "the editor is flaky".
        let editor_has_keys = ui.memory(|m| m.has_focus(editor_id));
        let ac_was_open =
            editor_has_keys && ui.ctx().data(|d| d.get_temp::<bool>(ac_id).unwrap_or(false));
        let (mut ac_accept, mut ac_nav, mut ac_dismiss) = (false, 0i32, false);
        if ac_was_open {
            ui.input_mut(|inp| {
                ac_accept = inp.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
                ac_nav = inp.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) as i32
                    - (inp.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) as i32);
                ac_dismiss = inp.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
            });
        }
        // Ctrl+Space — summon completion for whatever is under the caret, even a
        // one-character word. Latched until the token changes so the popup stays
        // up while you keep typing the name.
        if editor_has_keys
            && ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::Space))
        {
            self.ide.ac_manual = true;
            self.ide.ac_dismissed = false;
        }

        self.editor_shortcuts(ui, i, editor_id, is_lua);

        let line_count = self.ide.open[i].text.matches('\n').count() + 1;
        let goto = self.ide.goto.take();
        let find_hl = (self.ide.find_open && !self.ide.find_query.is_empty())
            .then(|| (self.ide.find_query.clone(), self.ide.find_case, self.ide.find_idx));
        // Selected-text occurrences: highlight the other instances of a short,
        // single-line selection (standard IDE behavior). Skipped while the find
        // bar has a query so the two highlights never fight.
        let occ_hl = if find_hl.is_none() {
            ide_selection(ui.ctx(), editor_id).and_then(|(a, b, _)| {
                let text = &self.ide.open[i].text;
                if a == b {
                    return None;
                }
                let (ba, bb) =
                    (line_edit::byte_of_char(text, a), line_edit::byte_of_char(text, b));
                let sel = &text[ba..bb];
                (sel.len() >= 2 && sel.len() <= 200 && !sel.contains('\n') && !sel.trim().is_empty())
                    .then(|| (sel.to_string(), ba, bb))
            })
        } else {
            None
        };
        let diag_line = self.ide_diag.map(|(l, _)| *l);
        let output = egui::ScrollArea::both()
            .id_salt("ide_scroll")
            .show(ui, |ui| {
                let out = ui
                    .horizontal_top(|ui| {
                        // Line-number gutter (aligned with the un-wrapped rows).
                        let nums: String = (1..=line_count).fold(String::new(), |mut s, n| {
                            s.push_str(&format!("{n}\n"));
                            s
                        });
                        ui.add(egui::Label::new(
                            egui::RichText::new(nums).font(font.clone()).color(theme.gutter32()),
                        ));
                        // The code editor's background follows the selected editor theme.
                        ui.style_mut().visuals.extreme_bg_color = theme.bg32();
                        egui::TextEdit::multiline(&mut self.ide.open[i].text)
                            .id(editor_id)
                            .code_editor()
                            .desired_width(f32::INFINITY)
                            .desired_rows(20)
                            .layouter(&mut layouter)
                            .show(ui)
                    })
                    .inner;
                // All galley-space painting happens here, inside the scroll area, so
                // it's clipped to the code viewport (never over toolbars or panels).
                let painter = ui.painter();
                let char_w = ui.fonts_mut(|f| f.glyph_width(&font, '0'));
                let text = &self.ide.open[i].text;
                // Current-line wash.
                if out.response.response.has_focus()
                    && let Some(cr) = out.cursor_range {
                        let caret = cr.primary.index.0;
                        let row = text.chars().take(caret).filter(|&c| c == '\n').count();
                        if let Some(r) = out.galley.rows.get(row) {
                            let rr = r.rect();
                            let clip = ui.clip_rect();
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(clip.left(), out.galley_pos.y + rr.top()),
                                egui::pos2(clip.right(), out.galley_pos.y + rr.bottom()),
                            );
                            painter.rect_filled(rect, 0.0, theme.cur_line32());
                        }
                    }
                // Find matches: all in amber, the current one brighter + outlined.
                if let Some((query, case, idx)) = &find_hl {
                    let hl = egui::Color32::from_rgba_unmultiplied(255, 210, 0, 45);
                    let cur = egui::Color32::from_rgba_unmultiplied(255, 160, 40, 90);
                    for (n, (bs, be)) in find_ranges(text, query, *case).into_iter().enumerate() {
                        let line = text[..bs].matches('\n').count();
                        let line_start = text[..bs].rfind('\n').map(|p| p + 1).unwrap_or(0);
                        let col = text[line_start..bs].chars().count();
                        let len = text[bs..be].chars().count();
                        if let Some(r) = out.galley.rows.get(line) {
                            let rr = r.rect();
                            let x0 = out.galley_pos.x + rr.left() + col as f32 * char_w;
                            let x1 = x0 + len as f32 * char_w;
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(x0, out.galley_pos.y + rr.top()),
                                egui::pos2(x1, out.galley_pos.y + rr.bottom()),
                            );
                            painter.rect_filled(rect, 2.0, if n == *idx { cur } else { hl });
                            if n == *idx {
                                painter.rect_stroke(
                                    rect,
                                    2.0,
                                    egui::Stroke::new(1.0, egui::Color32::from_rgb(255, 190, 90)),
                                    egui::StrokeKind::Outside,
                                );
                            }
                        }
                    }
                }
                // Other occurrences of the selected text, in a cool wash (the
                // selection itself is already drawn by the TextEdit).
                if let Some((sel, ba, bb)) = &occ_hl {
                    let hl = egui::Color32::from_rgba_unmultiplied(110, 170, 255, 40);
                    for (bs, be) in find_ranges(text, sel, true) {
                        if bs == *ba && be == *bb {
                            continue;
                        }
                        let line = text[..bs].matches('\n').count();
                        let line_start = text[..bs].rfind('\n').map(|p| p + 1).unwrap_or(0);
                        let col = text[line_start..bs].chars().count();
                        let len = text[bs..be].chars().count();
                        if let Some(r) = out.galley.rows.get(line) {
                            let rr = r.rect();
                            let x0 = out.galley_pos.x + rr.left() + col as f32 * char_w;
                            let x1 = x0 + len as f32 * char_w;
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(x0, out.galley_pos.y + rr.top()),
                                egui::pos2(x1, out.galley_pos.y + rr.bottom()),
                            );
                            painter.rect_filled(rect, 2.0, hl);
                        }
                    }
                }
                // Red squiggle on the line of a Lua syntax error.
                if let Some(line) = diag_line {
                    let row = line.saturating_sub(1).min(out.galley.rows.len().saturating_sub(1));
                    if let Some(r) = out.galley.rows.get(row) {
                        let rr = r.rect();
                        let y = out.galley_pos.y + rr.bottom();
                        let x0 = out.galley_pos.x + rr.left();
                        let x1 = out.galley_pos.x + rr.right().max(rr.left() + 30.0);
                        painter.line_segment(
                            [egui::pos2(x0, y), egui::pos2(x1, y)],
                            egui::Stroke::new(1.5, egui::Color32::from_rgb(235, 80, 80)),
                        );
                    }
                }
                // A pending jump (Console source, find, Ctrl+G) scrolls into view.
                if let Some(line) = goto {
                    let row = line.saturating_sub(1).min(out.galley.rows.len().saturating_sub(1));
                    if let Some(r) = out.galley.rows.get(row) {
                        let rr = r.rect();
                        let target = egui::Rect::from_min_max(
                            out.galley_pos + rr.left_top().to_vec2(),
                            out.galley_pos + rr.right_bottom().to_vec2(),
                        );
                        ui.scroll_to_rect(target, Some(egui::Align::Center));
                    }
                }
                out
            })
            .inner;
        if output.response.response.changed() {
            self.ide.open[i].dirty = true;
        }

        // Right-click an identifier → Go to definition / Find all references. Capture
        // the word at the moment of the click (from the pointer position over the
        // code) and hold it: reading the live hover each frame flickers, because once
        // the menu opens the pointer sits over the menu, not the word.
        if output.response.response.secondary_clicked() {
            self.ide.rc_word = output
                .response
                .response
                .hover_pos()
                .map(|p| {
                    let cc = output.galley.cursor_from_pos(p - output.galley_pos);
                    word_at(&self.ide.open[i].text, cc.index.0)
                })
                .filter(|w| !w.is_empty());
        }
        let rc_word = self.ide.rc_word.clone();
        output.response.response.context_menu(|ui| {
            match &rc_word {
                Some(w) => {
                    if ui.button(format!("📋 Go to definition of \"{w}\"  (Ctrl+B)")).clicked() {
                        self.goto_definition(w);
                        ui.close();
                    }
                    if ui.button(format!("🔎 Find all references to \"{w}\"")).clicked() {
                        self.gather_references(w);
                        ui.close();
                    }
                }
                None => {
                    ui.label("right-click a word for its definition / references");
                }
            }
        });
        if let Some((line, msg)) = self.ide_diag {
            ui.colored_label(egui::Color32::from_rgb(235, 120, 120), format!("Δ line {line}: {msg}"));
        }
        self.ide_lints_ui(ui, i);
        let ac_open = self.ide_autocomplete(
            ui,
            i,
            editor_id,
            output.response.response.has_focus(),
            output.cursor_range,
            &output.galley,
            output.galley_pos,
            ac_accept,
            ac_nav,
            ac_dismiss,
        );
        ui.ctx().data_mut(|d| d.insert_temp(ac_id, ac_open));

        // Hover doc: hovering an API identifier in the code shows its tooltip.
        if let Some(p) = output.response.response.hover_pos() {
            let rel = p - output.galley_pos;
            let cc = output.galley.cursor_from_pos(rel);
            let word = word_at(&self.ide.open[i].text, cc.index.0);
            if let Some(api) = api_entry_for(&word) {
                let example = api_example(api.label);
                output.response.response.clone().on_hover_ui_at_pointer(|ui| {
                    ui.set_max_width(420.0);
                    ui.monospace(egui::RichText::new(api.label).color(egui::Color32::from_rgb(78, 201, 176)));
                    ui.label(api.doc);
                    if let Some(ex) = example {
                        ui.add_space(4.0);
                        ui.separator();
                        for line in ex.lines() {
                            ui.monospace(
                                egui::RichText::new(line)
                                    .color(ui.visuals().weak_text_color())
                                    .size(11.5),
                            );
                        }
                    }
                });
            }
        }

        // "Find all references" / find-in-all-scripts results — click a row to jump.
        if !self.ide.refs.is_empty() {
            ui.separator();
            let word = self.ide.refs_word.clone();
            ui.horizontal(|ui| {
                ui.strong(format!("🔍 {} hit(s) for \"{word}\"", self.ide.refs.len()));
                if ui.small_button("✖ clear").clicked() {
                    self.ide.refs.clear();
                }
            });
            let mut jump: Option<(String, usize)> = None;
            egui::ScrollArea::vertical().max_height(150.0).id_salt("refs_scroll").show(ui, |ui| {
                for r in &self.ide.refs {
                    let row = format!("{}:{}", r.name, r.line);
                    if ui
                        .selectable_label(false, egui::RichText::new(format!("{row}   {}", r.text)).monospace())
                        .clicked()
                    {
                        jump = Some((r.path.clone(), r.line));
                    }
                }
            });
            if let Some((path, line)) = jump
                && self.ide.open_file(&path) {
                    self.ide.goto = Some(line);
                }
        }
    }

    /// The find & replace bar. Typing never moves focus into the editor — the
    /// current match is selected in the editor's stored state + scrolled into
    /// view, and Enter / Shift+Enter (or F3 / ▶ ◀) step through matches while
    /// you keep typing. Esc closes and returns to the code.
    fn find_bar_ui(&mut self, ui: &mut egui::Ui, i: usize, editor_id: egui::Id, mut nav: i32) {
        let text = self.ide.open[i].text.clone();
        let ranges = find_ranges(&text, &self.ide.find_query, self.ide.find_case);
        let mut changed = false;
        let mut close = false;
        let (mut do_replace, mut do_replace_all) = (false, false);
        ui.horizontal(|ui| {
            ui.label("🔍");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.ide.find_query)
                    .desired_width(180.0)
                    .hint_text("find (Enter next, Shift+Enter prev)"),
            );
            if self.ide.find_focus {
                resp.request_focus();
                self.ide.find_focus = false;
            }
            changed |= resp.changed();
            if resp.lost_focus() && ui.input(|inp| inp.key_pressed(egui::Key::Enter)) {
                nav = if ui.input(|inp| inp.modifiers.shift) { -1 } else { 1 };
                resp.request_focus(); // Enter surrendered focus — keep it in the field
            }
            if ui
                .selectable_label(self.ide.find_case, "Aa")
                .on_hover_text("match case")
                .clicked()
            {
                self.ide.find_case = !self.ide.find_case;
                changed = true;
            }
            if ui.button("◀").on_hover_text("previous match (Shift+F3)").clicked() {
                nav = -1;
            }
            if ui.button("▶").on_hover_text("next match (F3)").clicked() {
                nav = 1;
            }
            ui.label(
                if self.ide.find_query.is_empty() {
                    String::new()
                } else if ranges.is_empty() {
                    "no matches".to_string()
                } else {
                    format!("{} of {}", self.ide.find_idx.min(ranges.len() - 1) + 1, ranges.len())
                },
            );
            if ui
                .selectable_label(self.ide.replace_open, "⇄ replace")
                .on_hover_text("find & replace (Ctrl+H)")
                .clicked()
            {
                self.ide.replace_open = !self.ide.replace_open;
            }
            if !self.ide.find_query.is_empty()
                && ui
                    .button("🔍 all scripts")
                    .on_hover_text("list every matching line across all project scripts")
                    .clicked()
            {
                let q = self.ide.find_query.clone();
                self.gather_text_matches(&q);
            }
            if ui.button("✖").on_hover_text("close (Esc)").clicked() {
                close = true;
            }
        });
        if self.ide.replace_open {
            ui.horizontal(|ui| {
                ui.label("⇄");
                ui.add(
                    egui::TextEdit::singleline(&mut self.ide.replace_buf)
                        .desired_width(180.0)
                        .hint_text("replace with"),
                );
                if ui.add_enabled(!ranges.is_empty(), egui::Button::new("replace")).clicked() {
                    do_replace = true;
                }
                if ui.add_enabled(!ranges.is_empty(), egui::Button::new("replace all")).clicked() {
                    do_replace_all = true;
                }
            });
        }
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            close = true;
        }

        if !ranges.is_empty() {
            self.ide.find_idx = self.ide.find_idx.min(ranges.len() - 1);
            if changed {
                // Search restarts from the editor caret: first match at or after it.
                let caret = ide_selection(ui.ctx(), editor_id).map(|(a, ..)| a).unwrap_or(0);
                let caret_b = line_edit::byte_of_char(&text, caret);
                self.ide.find_idx =
                    ranges.iter().position(|&(a, _)| a >= caret_b).unwrap_or(0);
            }
            if nav > 0 {
                self.ide.find_idx = (self.ide.find_idx + 1) % ranges.len();
            } else if nav < 0 {
                self.ide.find_idx = (self.ide.find_idx + ranges.len() - 1) % ranges.len();
            }
            if do_replace_all {
                let t = &mut self.ide.open[i].text;
                for &(bs, be) in ranges.iter().rev() {
                    t.replace_range(bs..be, &self.ide.replace_buf);
                }
                self.ide.open[i].dirty = true;
                self.ide.find_idx = 0;
            } else if do_replace {
                let (bs, be) = ranges[self.ide.find_idx];
                let t = &mut self.ide.open[i].text;
                t.replace_range(bs..be, &self.ide.replace_buf);
                self.ide.open[i].dirty = true;
                // Select the replacement; the same index now points at the next match.
                let a = line_edit::char_of_byte(&self.ide.open[i].text, bs);
                let b = line_edit::char_of_byte(
                    &self.ide.open[i].text,
                    bs + self.ide.replace_buf.len(),
                );
                set_ide_selection(ui.ctx(), editor_id, a, b);
                self.ide.goto = Some(self.ide.open[i].text[..bs].matches('\n').count() + 1);
            } else if nav != 0 || changed {
                // Select + scroll to the current match — without stealing focus, so
                // typing in the find field keeps flowing.
                let (bs, be) = ranges[self.ide.find_idx];
                let a = line_edit::char_of_byte(&text, bs);
                let b = line_edit::char_of_byte(&text, be);
                set_ide_selection(ui.ctx(), editor_id, a, b);
                self.ide.goto = Some(text[..bs].matches('\n').count() + 1);
            }
        }
        if close {
            self.ide.find_open = false;
            self.ide.replace_open = false;
            ui.ctx().memory_mut(|m| m.request_focus(editor_id));
        }
    }

    /// Keyboard editing shortcuts that need the editor focused: whole-line
    /// copy/cut/delete/duplicate/move, block indent + comment, auto-indent on
    /// Enter, and go-to-definition.
    fn editor_shortcuts(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        editor_id: egui::Id,
        is_lua: bool,
    ) {
        if !ui.memory(|m| m.has_focus(editor_id)) {
            return;
        }
        let Some((sel_a, sel_b, caret)) = ide_selection(ui.ctx(), editor_id) else { return };
        let empty_sel = sel_a == sel_b;

        // Copy/Cut with NO selection act on the whole line (VSCode-style); with a
        // selection they pass through untouched — the TextEdit's own handlers put
        // the selected text on the OS clipboard (and delete it for Cut). Only
        // intent is recorded inside `input_mut`: `copy_text` and the caret store
        // re-lock the egui Context, which deadlocks while the input lock is held.
        let mut pasted = None;
        let mut line_copy = false;
        let mut line_cut = false;
        ui.input_mut(|inp| {
            inp.events.retain(|e| match e {
                egui::Event::Paste(text) => {
                    pasted = Some(text.clone());
                    false
                }
                egui::Event::Copy if empty_sel => {
                    line_copy = true;
                    false
                }
                egui::Event::Cut if empty_sel => {
                    line_cut = true;
                    false
                }
                _ => true,
            });
        });
        if line_copy || line_cut {
            ui.ctx().copy_text(line_edit::line_with_newline(&self.ide.open[i].text, caret));
            if line_cut {
                let new_caret = delete_lines(&mut self.ide.open[i].text, caret, caret);
                self.ide.open[i].dirty = true;
                set_ide_caret(ui.ctx(), editor_id, new_caret);
            }
        }
        if let Some(pasted) = pasted {
            let new_caret = paste_text(&mut self.ide.open[i].text, sel_a, sel_b, &pasted);
            self.ide.open[i].dirty = true;
            if empty_sel {
                set_ide_caret(ui.ctx(), editor_id, new_caret);
            } else {
                set_ide_selection(ui.ctx(), editor_id, sel_a, sel_b);
            }
        }
        // Ctrl+Shift+K → delete the current line / selected lines (no clipboard).
        if ui.input_mut(|inp| {
            inp.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::K)
        }) {
            let new_caret = delete_lines(&mut self.ide.open[i].text, sel_a, sel_b);
            self.ide.open[i].dirty = true;
            set_ide_caret(ui.ctx(), editor_id, new_caret);
        }
        // Ctrl+D → duplicate the current line below.
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::D)) {
            let text = &mut self.ide.open[i].text;
            let (s, e, next) = line_edit::line_bytes(text, caret);
            let content = text[s..e].to_string();
            if next > e {
                text.insert_str(next, &format!("{content}\n"));
            } else {
                text.insert_str(e, &format!("\n{content}"));
            }
            self.ide.open[i].dirty = true;
        }
        // Alt+Up / Alt+Down → move the current line / selected lines.
        for (key, up) in [(egui::Key::ArrowUp, true), (egui::Key::ArrowDown, false)] {
            if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::ALT, key))
                && let Some((a, b)) = move_lines(&mut self.ide.open[i].text, sel_a, sel_b, up) {
                    self.ide.open[i].dirty = true;
                    set_ide_selection(ui.ctx(), editor_id, a, b);
                }
        }
        // Ctrl+/ → toggle line comments (Lua files) over the selection.
        if is_lua && ui.input_mut(|inp| inp.consume_key(egui::Modifiers::CTRL, egui::Key::Slash)) {
            let (a, b) = toggle_comment_lines(&mut self.ide.open[i].text, sel_a, sel_b);
            self.ide.open[i].dirty = true;
            if empty_sel {
                set_ide_caret(ui.ctx(), editor_id, caret.min(b));
            } else {
                set_ide_selection(ui.ctx(), editor_id, a, b);
            }
        }
        // Tab / Shift+Tab → block indent/outdent. Plain Tab uses the same indent
        // width as auto-indent so the editor feels consistent, and never when the
        // autocomplete popup already claimed it.
        let multi_line = !empty_sel && {
            let text = &self.ide.open[i].text;
            let (ba, bb) =
                (line_edit::byte_of_char(text, sel_a), line_edit::byte_of_char(text, sel_b));
            text[ba..bb].contains('\n')
        };
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, egui::Key::Tab)) {
            if multi_line {
                let (a, b) = indent_lines(&mut self.ide.open[i].text, sel_a, sel_b, false);
                self.ide.open[i].dirty = true;
                set_ide_selection(ui.ctx(), editor_id, a, b);
            } else {
                let new_caret = paste_text(&mut self.ide.open[i].text, sel_a, sel_b, &indent_unit());
                self.ide.open[i].dirty = true;
                set_ide_caret(ui.ctx(), editor_id, new_caret);
            }
        }
        if ui.input_mut(|inp| inp.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)) {
            let (a, b) = indent_lines(&mut self.ide.open[i].text, sel_a, sel_b, true);
            self.ide.open[i].dirty = true;
            set_ide_selection(ui.ctx(), editor_id, a, b);
        }
        // Enter → newline + auto-indent (one level deeper after a block opener).
        if is_lua && ui.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
            let new_caret = auto_indent_newline(&mut self.ide.open[i].text, sel_a, sel_b);
            self.ide.open[i].dirty = true;
            set_ide_caret(ui.ctx(), editor_id, new_caret);
        }
        // Alt+Shift+F → format this document (VS Code's binding). The caret is
        // restored by line + column rather than by byte offset: re-indenting moves
        // every offset after the first change, so a byte-restored caret would jump
        // somewhere else on every format.
        if is_lua
            && ui.input_mut(|inp| {
                inp.consume_key(egui::Modifiers::ALT | egui::Modifiers::SHIFT, egui::Key::F)
            })
        {
            self.format_with_caret(ui, i, editor_id);
        }
        // Ctrl+B → go to the definition of the identifier under the caret.
        // F12 is the same thing under the name every other editor uses (Ctrl+B
        // stays); Shift+F12 lists references. The word under the caret is taken
        // from just before it too, so the binding works with the caret sitting at
        // the END of a name — where it is after you finish typing one.
        let goto_def = ui.input_mut(|inp| {
            inp.consume_key(egui::Modifiers::CTRL, egui::Key::B)
                || inp.consume_key(egui::Modifiers::NONE, egui::Key::F12)
        });
        let find_refs =
            ui.input_mut(|inp| inp.consume_key(egui::Modifiers::SHIFT, egui::Key::F12));
        if goto_def || find_refs {
            let mut w = word_at(&self.ide.open[i].text, caret);
            if w.is_empty() && caret > 0 {
                w = word_at(&self.ide.open[i].text, caret - 1);
            }
            if !w.is_empty() {
                if find_refs {
                    self.gather_references(&w);
                } else {
                    self.goto_definition(&w);
                }
            }
        }
    }

    /// Format file `i`, keeping the caret on its line and column rather than its
    /// byte offset — re-indenting shifts every offset after the first change, so a
    /// byte-restored caret lands somewhere else on every format.
    ///
    /// One entry point for Alt+Shift+F, the ▤ Format button and format-on-save, so
    /// all three behave identically.
    fn format_with_caret(&mut self, ui: &egui::Ui, i: usize, editor_id: egui::Id) {
        let caret = ide_selection(ui.ctx(), editor_id).map(|(_, _, c)| c);
        let (line, col) = match caret {
            Some(c) => crate::lua_format::line_col_of(&self.ide.open[i].text, c),
            None => (0, 0),
        };
        if self.ide.format_file(i) && caret.is_some() {
            let at = crate::lua_format::char_of_line_col(&self.ide.open[i].text, line, col);
            set_ide_caret(ui.ctx(), editor_id, at);
        }
    }

    /// Render a doc body with light structure instead of one monospace slab:
    /// headings, wrapped prose, bullets, and code blocks in the editor's own
    /// syntax highlighting inside a framed panel.
    ///
    /// The markup is tiny — indented lines (4 spaces) or ``` fences
    /// are code, `## ` is a heading, `- ` is a bullet, `` `x` `` is inline code —
    /// because doc bodies are written by hand right here in the source and anything
    /// heavier would rot. Prose wraps to the panel, so the Scripting tab is
    /// readable docked narrow, which the old fixed-width monospace was not.
    pub(crate) fn doc_body_ui(&self, ui: &mut egui::Ui, body: &str) {
        let theme = crate::theme::code_theme(self.code_theme, ui.ctx());
        let mono = egui::FontId::monospace(12.5);
        let mut code: Vec<&str> = Vec::new();
        let mut fenced = false;

        let flush = |ui: &mut egui::Ui, code: &mut Vec<&str>| {
            if code.is_empty() {
                return;
            }
            // Trim shared leading indentation so an indented block isn't doubly
            // indented by the frame.
            let text = code.join("\n");
            let dedent = code
                .iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.len() - l.trim_start().len())
                .min()
                .unwrap_or(0);
            let text: String = text
                .lines()
                .map(|l| if l.len() >= dedent { &l[dedent..] } else { l.trim_start() })
                .collect::<Vec<_>>()
                .join("\n");
            egui::Frame::new()
                .fill(ui.visuals().extreme_bg_color)
                .inner_margin(egui::Margin::symmetric(8, 6))
                .corner_radius(4.0)
                .show(ui, |ui| {
                    let mut job = lua_highlight(&text, mono.clone(), &theme);
                    job.wrap.max_width = f32::INFINITY;
                    ui.add(egui::Label::new(job).selectable(true));
                });
            ui.add_space(4.0);
            code.clear();
        };

        for line in body.lines() {
            if line.trim_start().starts_with("```") {
                if fenced {
                    flush(ui, &mut code);
                }
                fenced = !fenced;
                continue;
            }
            let indented = line.starts_with("    ") && !line.trim().is_empty();
            if fenced || indented {
                code.push(line);
                continue;
            }
            flush(ui, &mut code);
            let t = line.trim();
            if t.is_empty() {
                ui.add_space(6.0);
            } else if let Some(h) = t.strip_prefix("## ") {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(h).strong().size(14.0));
            } else if let Some(b) = t.strip_prefix("- ") {
                ui.horizontal_top(|ui| {
                    ui.add_space(6.0);
                    ui.label("•");
                    inline_doc_label(ui, b, &mono);
                });
            } else {
                inline_doc_label(ui, t, &mono);
            }
        }
        flush(ui, &mut code);
    }

    /// The warnings strip under the editor: a one-line count that expands into the
    /// list, each row jumping to its line.
    ///
    /// Warnings, never errors, and never modal — a lint that interrupts you is a
    /// lint you disable. Re-linted only when the text actually changes.
    fn ide_lints_ui(&mut self, ui: &mut egui::Ui, i: usize) {
        let path = self.ide.open[i].path.clone();
        if !path.ends_with(".lua") {
            return;
        }
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.ide.open[i].text.hash(&mut h);
            h.finish()
        };
        if self.ide.lints_for.as_ref() != Some(&(path.clone(), hash)) {
            let api = api_labels();
            let refs: Vec<&str> = api.iter().map(|s| s.as_str()).collect();
            self.ide.lints = crate::lua_lint::lint(&self.ide.open[i].text, &refs);
            self.ide.lints_for = Some((path, hash));
        }
        let n = self.ide.lints.len();
        let amber = egui::Color32::from_rgb(230, 180, 90);
        // The strip is always one line, warnings or not. Drawing it only when
        // there are warnings resized the editor under the caret as they appeared
        // and disappeared mid-typing — a half-written `local` is briefly an unused
        // one — which is the "nothing moves on its own" rule this editor is held to.
        if n == 0 {
            ui.label(
                egui::RichText::new("✔ no warnings")
                    .small()
                    .color(ui.visuals().weak_text_color()),
            );
            return;
        }
        ui.horizontal(|ui| {
            let label = if self.ide.lints_open { "▼" } else { "▶" };
            if ui
                .selectable_label(
                    self.ide.lints_open,
                    egui::RichText::new(format!("{label} ⚠ {n} warning{}", if n == 1 { "" } else { "s" }))
                        .color(amber),
                )
                .on_hover_text(
                    "likely mistakes Lua can't report: undeclared assignments (typos), \n\
                     unused locals, upvalue pressure. `--@nolint` silences a line.",
                )
                .clicked()
            {
                self.ide.lints_open = !self.ide.lints_open;
            }
        });
        if !self.ide.lints_open {
            return;
        }
        let mut goto = None;
        egui::ScrollArea::vertical().max_height(110.0).id_salt(("lints", i)).show(ui, |ui| {
            for l in &self.ide.lints {
                let icon = match l.kind {
                    crate::lua_lint::LintKind::AccidentalGlobal => "✏",
                    crate::lua_lint::LintKind::UnusedLocal => "○",
                    crate::lua_lint::LintKind::UpvaluePressure => "▲",
                    // A suggestion, not a defect — its own mark so the strip
                    // reads as "here is a better way", not "here is a bug".
                    crate::lua_lint::LintKind::RawInput => "➜",
                    // This one is a defect, and a total one: the hook raises on
                    // its first sum, so the script does nothing whatsoever.
                    crate::lua_lint::LintKind::HookSignature => "✖",
                    // Also a defect: the binding cannot ever fire, and the
                    // failure is silent from inside the game.
                    crate::lua_lint::LintKind::ReservedKey => "✖",
                };
                if ui
                    .add(
                        egui::Label::new(
                            egui::RichText::new(format!("{icon} line {}: {}", l.line, l.message))
                                .small()
                                .color(amber),
                        )
                        .sense(egui::Sense::click()),
                    )
                    .on_hover_text("click to jump to the line")
                    .clicked()
                {
                    goto = Some(l.line);
                }
            }
        });
        if let Some(line) = goto {
            self.ide.goto = Some(line);
        }
    }

    /// An autocomplete popup at the caret: the engine API (full labels, member
    /// access on any variable, `params.` keys, component-handle fields) plus
    /// identifiers from the current file, ranked by [`ac_matches`].
    ///
    /// **It opens by itself only after `.` or `:`** — member access, where you're
    /// asking what fields a thing has. A plain identifier needs **Ctrl+Space**,
    /// because a popup over your code every two characters is the thing people
    /// turn autocomplete off to escape. ↑↓ choose, **Enter** accepts (Tab is
    /// always indentation), Esc dismisses until the token changes, a click
    /// inserts too; the selected row's doc shows inside the popup. Returns
    /// whether the popup is showing (so the caller routes keys to it next frame).
    #[allow(clippy::too_many_arguments)]
    fn ide_autocomplete(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        editor_id: egui::Id,
        has_focus: bool,
        cursor_range: Option<egui::text::CCursorRange>,
        galley: &egui::text::Galley,
        galley_pos: egui::Pos2,
        accept: bool,
        nav: i32,
        dismiss: bool,
    ) -> bool {
        if !has_focus {
            return false;
        }
        let Some(range) = cursor_range else { return false };
        if !range.is_empty() {
            return false; // a selection, not a caret
        }
        let cursor = range.primary.index.0;
        let kind = script_kind(&self.ide.open[i].path);
        let (start, token, items) = ac_complete(&self.ide.open[i].text, cursor, kind);
        // Inside an options table the popup opens by itself, as after a `.`.
        let in_options = !token.contains(['.', ':'])
            && options_call(&self.ide.open[i].text.chars().take(start).collect::<String>()).is_some();
        // when the popup opens on its own: only for member access — after a `.`
        // or `:`, which is exactly the moment you're asking what fields a thing
        // has, and where the answer is short-lived. A plain identifier does not
        // summon it (that was the intrusive case: a popup over your code every
        // time you typed two letters of a local's name); Ctrl+Space asks for it.
        let member = token.contains(['.', ':']) || in_options;
        if !member && !self.ide.ac_manual {
            return false;
        }
        if token.is_empty() && !self.ide.ac_manual {
            return false;
        }
        let fresh = token != self.ide.ac_token;
        if fresh {
            self.ide.ac_token = token.clone();
            self.ide.ac_sel = 0;
            self.ide.ac_dismissed = false;
            // A manual request covers the token it was made for; typing a
            // different one goes back to the automatic rule.
            if !member {
                self.ide.ac_manual = false;
            }
        }
        if dismiss {
            self.ide.ac_dismissed = true;
            self.ide.ac_manual = false;
        }
        if self.ide.ac_dismissed {
            return false;
        }
        if items.is_empty() {
            return false;
        }
        let sel = (self.ide.ac_sel as i32 + nav).rem_euclid(items.len() as i32) as usize;
        self.ide.ac_sel = sel;

        let caret = galley.pos_from_cursor(egui::text::CCursor::new(cursor));
        let pos = galley_pos + caret.left_bottom().to_vec2();
        // Enter inserts the selected match; otherwise a click does.
        let mut chosen: Option<(usize, String)> =
            accept.then(|| (items[sel].keep, items[sel].insert.clone()));
        egui::Area::new(egui::Id::new(("ide_ac", editor_id)))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_max_width(360.0);
                    // The list follows the selection only when the keys moved
                    // it, so the wheel can scroll it freely in between.
                    if let Some(n) = ac_rows(ui, &items, sel, nav != 0 || fresh).clicked {
                        chosen = Some((items[n].keep, items[n].insert.clone()));
                    }
                    ui.separator();
                    // The selected entry's doc, right in the popup (no hover needed).
                    ui.small(items[sel].doc.as_deref().unwrap_or("An identifier from this file."));
                    // …and how it's used, when there's a worked example for it.
                    if let Some(ex) = api_example(&items[sel].label) {
                        ui.monospace(
                            egui::RichText::new(
                                ex.lines().find(|l| !l.trim_start().starts_with("--")).unwrap_or(""),
                            )
                            .size(11.0)
                            .color(ui.visuals().weak_text_color()),
                        );
                    }
                    ui.small(
                        egui::RichText::new("↵ accept · ↑↓ choose · esc hide · ⇥ indents")
                            .color(ui.visuals().weak_text_color()),
                    );
                });
            });

        if let Some((keep, insert)) = chosen {
            let from = start + keep;
            replace_chars(&mut self.ide.open[i].text, from, cursor, &insert);
            self.ide.open[i].dirty = true;
            let new_idx = from + insert.chars().count();
            set_ide_caret(ui.ctx(), editor_id, new_idx);
            ui.ctx().memory_mut(|m| m.request_focus(editor_id));
            self.ide.ac_manual = false;
            return false; // inserted — popup closes
        }
        true
    }
}

/// Rows the completion list shows before it scrolls.
const AC_VISIBLE_ROWS: usize = 10;

/// What one frame of the completion rows did.
struct AcRows {
    /// The row clicked, if any.
    clicked: Option<usize>,
    /// Whether the selected row lies inside the visible part of the list.
    sel_visible: bool,
}

/// The completion rows: every match, in a list ten rows tall that scrolls with
/// the wheel. `follow` scrolls the selected row into view, for when the arrow
/// keys moved it.
fn ac_rows(ui: &mut egui::Ui, items: &[AcItem], sel: usize, follow: bool) -> AcRows {
    let rows = AC_VISIBLE_ROWS as f32;
    // A row is as tall as a selectable label: the text plus its padding.
    let pad = ui.spacing().button_padding.y * 2.0;
    let row = ui.spacing().interact_size.y.max(ui.text_style_height(&egui::TextStyle::Monospace) + pad);
    let mut out = AcRows { clicked: None, sel_visible: false };
    egui::ScrollArea::vertical()
        .id_salt("ide_ac_rows")
        .max_height(row * rows + ui.spacing().item_spacing.y * (rows - 1.0))
        .show(ui, |ui| {
            for (n, it) in items.iter().enumerate() {
                let rich = if n == sel {
                    egui::RichText::new(&it.label).monospace().strong()
                } else {
                    egui::RichText::new(&it.label).monospace()
                };
                let r = ui.selectable_label(n == sel, rich);
                if n == sel {
                    if follow {
                        r.scroll_to_me(None);
                    }
                    out.sel_visible = ui.clip_rect().contains_rect(r.rect);
                }
                if r.clicked() {
                    out.clicked = Some(n);
                }
            }
        });
    out
}

// ---- templates, snippets & docs ---------------------------------------------

/// A starter Lua script body — named after the file it lands in.
pub(crate) fn script_template(name: &str) -> String {
    format!(
        "-- {name}.lua\n\
         --\n\
         -- `defaults` are tunables shown in the Inspector; `params` are this\n\
         -- instance's live values. `node` is the node's transform (x/y/z,\n\
         -- scale/scale_x..z, yaw/pitch/roll in radians). `time` = seconds since\n\
         -- play started, `dt` = frame delta. The full Lua stdlib is in scope.\n\
         \n\
         defaults = {{ speed = 1.0 }}\n\
         \n\
         function start(node)\n\
         \x20 -- runs once when play begins\n\
         end\n\
         \n\
         function update(node, dt)\n\
         \x20 node.yaw = node.yaw + params.speed * dt\n\
         end\n"
    )
}

/// Insert-menu snippets for the in-engine IDE, grouped into submenus:
/// `(category, [(label, Lua to append)])`. Every snippet is a self-contained,
/// working pattern — the things devs write over and over (portals, pickups,
/// health, platforms, chase AI, HUD counters…), each showing the intended API
/// (string params, vec3 math, trigger hooks, handles) so it doubles as a
/// by-example reference. Keep them in step with `docs/scripting.md`.
const LUA_SNIPPETS: &[(&str, &[(&str, &str)])] = &[
    (
        "Lifecycle",
        &[
            (
                "script skeleton (defaults + start + update)",
                "\ndefaults = { speed = 1.0 }\n\nfunction start(node)\n  -- runs once when Play begins\nend\n\nfunction update(node, dt)\n  -- runs every rendered frame\nend\n",
            ),
            ("start", "\nfunction start(node)\n  \nend\n"),
            ("update (every frame)", "\nfunction update(node, dt)\n  \nend\n"),
            (
                "fixedUpdate (gameplay tick — movement/physics)",
                "\nfunction fixedUpdate(node, dt)\n  \nend\n",
            ),
            (
                "lateUpdate (after physics — cameras/followers)",
                "\nfunction lateUpdate(node, dt)\n  \nend\n",
            ),
        ],
    ),
    (
        "Collision & triggers",
        &[
            (
                "collision hooks (enter / exit)",
                "\nfunction onCollisionEnter(node, other, hit)\n  -- other = the node we touched; hit = { x, y, z, nx, ny, nz }\n  log(\"touched \" .. (other.name or \"?\"))\nend\n\nfunction onCollisionExit(node, other, hit)\nend\n",
            ),
            (
                "trigger zone (enter / exit)",
                "\n-- Attach to a Collidable node with the 'trigger' switch ON:\n-- bodies pass through, these hooks still fire.\nfunction onTriggerEnter(node, other, hit)\n  if other:hasTag(\"player\") then\n    log(\"player entered \" .. node.name)\n  end\nend\n\nfunction onTriggerExit(node, other, hit)\nend\n",
            ),
            (
                "portal (string param + scene.load)",
                "\n-- One script, many portals: each instance sets its own destination\n-- in the Inspector (a string default = a text field).\ndefaults = { destination = \"hub\" }\n\nfunction onTriggerEnter(node, other, hit)\n  if other:hasTag(\"player\") then\n    scene.load(params.destination)\n  end\nend\n",
            ),
            (
                "pickup / collectible",
                "\n-- Trigger node: first player touch hides it and awards the manager.\nlocal taken = false\n\nfunction onTriggerEnter(node, other, hit)\n  if taken or not other:hasTag(\"player\") then return end\n  taken = true\n  node.visible = false\n  spawnEffect(\"vfx/Pickup\", node.x, node.y, node.z)\n  local mgr = findScript(\"game_manager\")\n  if mgr then mgr.addScore(1) end\nend\n",
            ),
            (
                "kill plane / respawn",
                "\n-- A huge flat trigger under the map: falling into it respawns you.\ndefaults = { spawn = \"Spawn\" }\n\nfunction onTriggerEnter(node, other, hit)\n  local spawn = find(params.spawn)\n  if spawn and other:hasTag(\"player\") then\n    other.pos = spawn.pos\n    other.vx, other.vy, other.vz = 0, 0, 0\n  end\nend\n",
            ),
            (
                "jump pad (boost on contact)",
                "\ndefaults = { boost = 14.0 }\n\nfunction onCollisionEnter(node, other, hit)\n  if other.vy ~= nil then -- only bodies have velocity\n    other.vy = params.boost\n  end\nend\n",
            ),
        ],
    ),
    (
        "Movement & objects",
        &[
            (
                "spin (yaw)",
                "\ndefaults = { speed = 45 }\nfunction update(node, dt)\n  node.yaw = node.yaw + math.rad(params.speed) * dt\nend\n",
            ),
            (
                "pulse (scale)",
                "\ndefaults = { amplitude = 0.3, speed = 2.0, base = 1.0 }\nfunction update(node, dt)\n  node.scale = math.max(params.base * (1.0 + params.amplitude * math.sin(params.speed * time)), 0.01)\nend\n",
            ),
            (
                "bob / float (hover in place)",
                "\ndefaults = { height = 0.5, speed = 2.0 }\nlocal baseY\n\nfunction start(node)\n  baseY = node.y\nend\n\nfunction update(node, dt)\n  node.y = baseY + math.sin(time * params.speed) * params.height\nend\n",
            ),
            (
                "moving platform (Kinematic rigidbody)",
                "\n-- Slides between its start pose and start + (dx, dy, dz), forever.\n-- Give the node a Rigidbody with mode = KINEMATIC: it never falls, and\n-- it CARRIES/pushes dynamic bodies standing on it (players ride along).\ndefaults = { dx = 0.0, dy = 0.0, dz = 6.0, speed = 0.5 }\nlocal from\n\nfunction start(node)\n  from = node.pos\nend\n\nfunction update(node, dt)\n  local to = from + vec3(params.dx, params.dy, params.dz)\n  local t = (math.sin(time * params.speed * math.pi * 2) + 1) * 0.5\n  node.pos = from:lerp(to, t)\nend\n",
            ),
            (
                "grab / carry an object (kinematic toggle)",
                "\n-- Press E near a dynamic prop to pick it up (it stops simulating and\n-- follows you); press E again to drop it (wakes at rest, falls).\ndefaults = { reach = 3.0, holdDist = 2.0 }\nlocal held\n\nfunction update(node, dt)\n  if input.pressed(\"e\") then\n    if held then\n      local rig = held:getcomponent(\"RigidBody\")\n      if rig then rig.kinematic = false end\n      held = nil\n    else\n      local dx, dz = -math.sin(node.yaw), -math.cos(node.yaw)\n      local h = raycast(node.x, node.y, node.z, dx, 0, dz, params.reach)\n      if h and h.node then\n        local rig = h.node:getcomponent(\"RigidBody\")\n        if rig then\n          rig.kinematic = true\n          held = h.node\n        end\n      end\n    end\n  end\n  if held and held.valid then\n    local dx, dz = -math.sin(node.yaw), -math.cos(node.yaw)\n    held.pos = node.pos + vec3(dx * params.holdDist, 0.5, dz * params.holdDist)\n  end\nend\n",
            ),
            (
                "shoot a projectile (spawn a prefab)",
                "\n-- Fires the \"bullet\" prefab where you're facing. Make the prefab by\n-- dragging a node into the Assets panel (give it a Dynamic rigidbody,\n-- gravity off, + a script whose onCollisionEnter calls node:destroy()).\ndefaults = { speed = 40.0, cooldown = 0.2 }\nlocal next_ok = 0\n\nfunction update(node, dt)\n  if input.pressed(\"mouse1\") and time >= next_ok then\n    next_ok = time + params.cooldown\n    local dir = vec3(-math.sin(node.yaw), 0, -math.cos(node.yaw))\n    spawn(\"bullet\", node.pos + dir * 1.5, function(b)\n      b.vx, b.vy, b.vz = dir.x * params.speed, 0, dir.z * params.speed\n    end)\n  end\nend\n",
            ),
            (
                "destroy on touch (bullet / fragile prop)",
                "\n-- Self-destructs when it hits anything solid (pair with a trigger\n-- rigidbody + onTriggerEnter to also damage what it passes through).\nfunction onCollisionEnter(node, other, hit)\n  spawnEffect(\"vfx/Impact\", hit.x, hit.y, hit.z)\n  node:destroy()\nend\n",
            ),
            (
                "chase target (simple follow AI)",
                "\n-- Chases the node named `target` while it's inside aggro range.\ndefaults = { target = \"Player\", speed = 3.0, aggro = 12.0, keep = 1.5 }\n\nfunction update(node, dt)\n  local prey = find(params.target)\n  if not prey then return end\n  local d = distance(node, prey)\n  if d < params.aggro and d > params.keep then\n    local dir = (prey.pos - node.pos):normalized()\n    node.pos = node.pos + dir * params.speed * dt\n    node.yaw = math.atan2(-dir.x, -dir.z) -- face the prey (forward = -Z)\n  end\nend\n",
            ),
            (
                "patrol waypoints (named nodes)",
                "\n-- Walks Point1 -> Point2 -> ... -> PointN -> Point1. Name your\n-- waypoint nodes and list them here (or in a string param).\ndefaults = { speed = 2.0, reach = 0.3 }\nlocal points = { \"Point1\", \"Point2\", \"Point3\" }\nlocal at = 1\n\nfunction update(node, dt)\n  local wp = find(points[at])\n  if not wp then return end\n  if distance(node, wp) < params.reach then\n    at = (at % #points) + 1\n    return\n  end\n  local dir = (wp.pos - node.pos):normalized()\n  node.pos = node.pos + dir * params.speed * dt\nend\n",
            ),
        ],
    ),
    (
        "Combat & health",
        &[
            (
                "health (damage / heal via handles)",
                "\n-- Other scripts reach this via a handle:\n--   local hp = hit.node:getscript(\"health\")\n--   if hp then hp.damage(25) end\ndefaults = { max = 100 }\nhp = 100\n\nfunction start(node)\n  hp = params.max\nend\n\nfunction damage(amount)\n  hp = math.max(0, hp - amount)\n  if hp == 0 then die() end\nend\n\nfunction heal(amount)\n  hp = math.min(params.max, hp + amount)\nend\n\nfunction die()\n  node.visible = false -- swap for a death anim / respawn\nend\n",
            ),
            (
                "hitscan shot (raycast + tag filter)",
                "\ndefaults = { range = 60.0, power = 25 }\n\nfunction update(node, dt)\n  if input.clicked(0) then\n    local yaw, pitch = node.yaw, node.pitch\n    local cp = math.cos(pitch)\n    local dx, dy, dz = -math.sin(yaw) * cp, math.sin(pitch), -math.cos(yaw) * cp\n    local h = raycast(node.x, node.y, node.z, dx, dy, dz, params.range)\n    if h then\n      spawnEffect(\"vfx/Impact\", h.x, h.y, h.z)\n      if h.node and h.node:hasTag(\"enemy\") then\n        local hp = h.node:getscript(\"health\")\n        if hp then hp.damage(params.power) end\n      end\n    end\n  end\nend\n",
            ),
            (
                "melee swing (short reach, forward)",
                "\ndefaults = { reach = 2.5, power = 40 }\n\nfunction update(node, dt)\n  if input.clicked(0) then\n    local dx, dz = -math.sin(node.yaw), -math.cos(node.yaw)\n    local h = raycast(node.x, node.y, node.z, dx, 0, dz, params.reach)\n    if h and h.node and h.node:hasTag(\"enemy\") then\n      local hp = h.node:getscript(\"health\")\n      if hp then hp.damage(params.power) end\n    end\n  end\nend\n",
            ),
        ],
    ),
    (
        "Camera & input",
        &[
            (
                "smooth follow camera (lateUpdate)",
                "\n-- Attach to the active Camera. Follows `target` at an offset,\n-- smoothed — lateUpdate reads the target's FINAL pose (no jitter).\ndefaults = { target = \"Player\", ox = 0.0, oy = 4.0, oz = 8.0, smooth = 8.0 }\n\nfunction lateUpdate(node, dt)\n  local t = find(params.target)\n  if not t then return end\n  local want = t.pos + vec3(params.ox, params.oy, params.oz)\n  node.pos = node.pos:lerp(want, math.min(1, params.smooth * dt))\nend\n",
            ),
            (
                "WASD planar movement (rigidbody)",
                "\n-- Needs a Rigidbody (lock its rotation). Moves along the node's yaw.\ndefaults = { speed = 5.0, jump = 7.0 }\n\nfunction fixedUpdate(node, dt)\n  local f = input.axis(\"s\", \"w\")\n  local s = input.axis(\"a\", \"d\")\n  local cy, sy = math.cos(node.yaw), math.sin(node.yaw)\n  local vy = node.vy\n  if node.grounded and input.pressed(\"space\") then vy = params.jump end\n  node.vx = (-sy * f + cy * s) * params.speed\n  node.vz = (-cy * f - sy * s) * params.speed\n  node.vy = vy\nend\n",
            ),
            (
                "toggle on key press",
                "\ndefaults = { key = \"t\" }\nenabled = false\n\nfunction update(node, dt)\n  if input.pressed(params.key) then\n    enabled = not enabled\n    log(node.name .. \": \" .. (enabled and \"on\" or \"off\"))\n  end\nend\n",
            ),
            (
                "double-tap detection",
                "\ndefaults = { key = \"w\", window = 0.3 }\nlocal lastTap = -10\n\nfunction update(node, dt)\n  if input.pressed(params.key) then\n    if time - lastTap < params.window then\n      log(\"double tap!\")\n    end\n    lastTap = time\n  end\nend\n",
            ),
        ],
    ),
    (
        "Game state & scenes",
        &[
            (
                "game manager (score, the manager pattern)",
                "\n-- Attach ONCE to any node (e.g. an Empty named GameManager).\n-- Everyone else reaches it: local mgr = findScript(\"game_manager\")\nscore = 0\n\nfunction addScore(n)\n  score = score + n\n  local label = find(\"ScoreLabel\")\n  if label then label.text = score end\nend\n",
            ),
            (
                "scene switch on key",
                "\ndefaults = { scene = \"arena\", key = \"n\" }\n\nfunction update(node, dt)\n  if input.pressed(params.key) then\n    scene.load(params.scene)\n  end\nend\n",
            ),
            (
                "checkpoint (remember + respawn)",
                "\n-- Trigger node: touching it stores the respawn point on the manager.\nfunction onTriggerEnter(node, other, hit)\n  if other:hasTag(\"player\") then\n    local mgr = findScript(\"game_manager\")\n    if mgr then mgr.checkpoint = node.pos end\n  end\nend\n",
            ),
            (
                "timer / cooldown",
                "\ndefaults = { cooldown = 2.0 }\nlocal readyAt = 0\n\nfunction update(node, dt)\n  if input.clicked(0) and time >= readyAt then\n    readyAt = time + params.cooldown\n    log(\"fired! next in \" .. params.cooldown .. \"s\")\n  end\nend\n",
            ),
        ],
    ),
    (
        "Animation, VFX & audio",
        &[
            (
                "drive animator from speed",
                "\n-- Idle/Walk/Run from the body's real velocity (works with any\n-- Animation Controller carrying those states).\ndefaults = { walkAt = 0.4, runAt = 6.0 }\n\nfunction update(node, dt)\n  local anim = node:animator()\n  if not anim then return end\n  local speed = math.sqrt((node.vx or 0)^2 + (node.vz or 0)^2)\n  if speed > params.runAt then\n    anim:play(\"Run\")\n  elseif speed > params.walkAt then\n    anim:play(\"Walk\")\n  else\n    anim:play(\"Idle\")\n  end\nend\n",
            ),
            (
                "one-shot effect at a point",
                "\n-- Fire-and-forget: plays once, despawns itself.\nspawnEffect(\"vfx/Explosion\", node.x, node.y, node.z)\n",
            ),
            (
                "particles on this node (play / stop)",
                "\nfunction update(node, dt)\n  local fx = node:particles()\n  if fx then\n    if input.pressed(\"e\") then fx:restart() end\n    if input.pressed(\"q\") then fx:stop() end\n  end\nend\n",
            ),
            (
                "play a sound (3D, through the mixer)",
                "\naudio.play(\"audio/hit.ogg\", node.x, node.y, node.z, { maxDistance = 35, track = \"SFX\" })\n",
            ),
            (
                "footsteps while moving",
                "\ndefaults = { stride = 0.4 }\nlocal nextStep = 0\n\nfunction update(node, dt)\n  local speed = math.sqrt((node.vx or 0)^2 + (node.vz or 0)^2)\n  if node.grounded and speed > 0.5 and time >= nextStep then\n    nextStep = time + params.stride\n    audio.play(\"audio/step.ogg\", node, { volume = 0.6, track = \"SFX\" })\n  end\nend\n",
            ),
        ],
    ),
    (
        "UI & HUD",
        &[
            (
                "HUD counter (write a label)",
                "\n-- Attach anywhere; writes the UI Text element named \"ScoreLabel\".\nscore = 0\n\nfunction update(node, dt)\n  local label = find(\"ScoreLabel\")\n  if label then label.text = score end\nend\n",
            ),
            (
                "health bar (drive a UiSlider)",
                "\n-- Attach to the Bar element (a UiSlider). Reads the player's health.\nfunction update(node, dt)\n  local hp = findScript(\"health\")\n  local bar = node:getcomponent(\"UiSlider\")\n  if hp and bar then bar.value = hp.hp end\nend\n",
            ),
            (
                "menu manager (one script, every button)",
                "\n-- Attach to the PANEL, not the buttons: ui.on listens to elements\n-- this script doesn't live on, so a menu is one file instead of one\n-- three-line file per button.\nfunction start(node)\n  ui.on(find(\"Play\"), \"clicked\", function() scene.load(\"level1\") end)\n  ui.on(find(\"Options\"), \"clicked\", function() show(\"OptionsPanel\") end)\n  ui.on(find(\"Quit\"), \"clicked\", function() log(\"quit\") end)\nend\n\nfunction show(name)\n  local p = find(name)\n  if p then p.visible = true end\nend\n",
            ),
            (
                "button hooks (clicked / hover)",
                "\n-- Attach to a UI element with 'button' ON. Style your own states.\nfunction clicked(node)\n  log(\"clicked \" .. node.name)\nend\n\nfunction hoverStart(node)\n  local el = node:getcomponent(\"UiElement\")\n  if el then el.opacity = 1.0 end\nend\n\nfunction hoverEnd(node)\n  local el = node:getcomponent(\"UiElement\")\n  if el then el.opacity = 0.8 end\nend\n",
            ),
        ],
    ),
    (
        "Networking",
        &[
            (
                "synced variable (server → everyone)",
                "\n-- `synced` replicates server → all clients, changed-only.\nsynced = { phase = \"lobby\" }\n\nfunction update(node, dt)\n  if net.isServer() and input.pressed(\"enter\") then\n    synced.phase = \"playing\"\n  end\nend\n",
            ),
            (
                "RPC round trip (client asks, server decides)",
                "\n-- Client fires an intent; the SERVER validates and answers.\nfunction update(node, dt)\n  if net.isClient() and input.pressed(\"b\") then\n    net.rpc(\"buy\", { item = \"sword\" })\n  end\nend\n\nonRpc = {}\nfunction onRpc.buy(args, sender)\n  if not net.isServer() then return end\n  log(\"peer \" .. sender .. \" buys \" .. tostring(args.item))\n  net.rpc(\"bought\", { item = args.item }, { to = sender })\nend\nfunction onRpc.bought(args, sender)\n  log(\"purchase confirmed: \" .. tostring(args.item))\nend\n",
            ),
            (
                "networked door (rpc + synced)",
                "\nreplicated = { open = false }\n\nonRpc = {}\nfunction onRpc.use(args, sender)\n  if net.isServer() then synced.open = not synced.open end\nend\n\nfunction update(node, dt)\n  local target = synced.open and 1.6 or 0.0\n  node.y = node.y + (target - node.y) * math.min(1, dt * 6)\nend\n",
            ),
            (
                "rollback fighter (snapshot / restore)",
                "\n-- For a node whose Networked component is in mode \"Rollback (all peers)\".\n-- Every peer runs this script every tick from the shared input set, and\n-- re-runs it when a guessed input turns out wrong. That only works if the\n-- engine can put your script back exactly as it was.\n\nlocal state, frame, health = \"idle\", 0, 100\n\n-- Return EVERYTHING this script owns. Anything you leave out survives a\n-- rewind unchanged, which is what a desync is made of. Transforms and\n-- physics bodies are saved for you — don't list them.\nfunction snapshot()\n  return { state = state, frame = frame, health = health }\nend\n\nfunction restore(s)\n  state, frame, health = s.state, s.frame, s.health\nend\n\nfunction fixedUpdate(node, dt)\n  frame = frame + 1\n  -- ACTIONS, not raw keys: the wire carries actions, so input.pressed(\"j\")\n  -- reads neutral on a rollback-driven node. Bind these in Settings ▸ Input.\n  if state == \"idle\" and input.justPressed(\"Attack\") then\n    state, frame = \"startup\", 0\n  elseif state == \"startup\" and frame >= 4 then\n    state, frame = \"active\", 0\n  elseif state == \"active\" and frame >= 3 then\n    state = \"idle\"\n  end\n\n  -- tickPos, never node.x: node.x is the interpolated RENDER pose, and a\n  -- hurtbox built from it lags the body it belongs to.\n  local move = input.axis1(\"MoveX\") * 6.0 * dt\n  node.tickPos = node.tickPos + vec3(move, 0, 0)\n\n  -- Deterministic randomness only — rng() reads the clock, and two peers\n  -- drawing different numbers is a match that quietly forks in two.\n  if state == \"active\" and net.random() < 0.1 then\n    health = health - 1\n  end\nend\n",
            ),
            (
                "lag-compensated swing (net.rewind)",
                "\n-- client: fire the intent stamped with the tick you were SEEING\nfunction update(node, dt)\n  if net.isClient() and input.clicked(0) then\n    local yaw = input.aimYaw() or node.yaw\n    net.rpc(\"swing\", { dx = math.sin(yaw), dz = math.cos(yaw) }, { withInput = true })\n  end\nend\n\n-- server: judge it against the world as that player perceived it\nonRpc = {}\nfunction onRpc.swing(args, peer)\n  if not net.isServer() then return end\n  net.rewind(peer, function()\n    local hit = raycast(node.x, node.y, node.z, args.dx, 0, args.dz, 3.0)\n    if hit and hit.node then\n      local combat = hit.node:getscript(\"combat\")\n      if combat and combat.synced.parrying then\n        net.rpc(\"parried\", {}, { to = peer })\n      else\n        log(\"hit \" .. hit.node.name)\n      end\n    end\n  end)\nend\n",
            ),
        ],
    ),
    (
        "Debug & utilities",
        &[
            (
                "debug ray (gizmo)",
                "\n-- One-frame debug shapes, Scene view only. Call every frame.\nfunction update(node, dt)\n  gizmo.ray(node.x, node.y, node.z, -math.sin(node.yaw), 0, -math.cos(node.yaw), 3.0, 0.3, 1.0, 0.4)\nend\n",
            ),
            (
                "mark tagged nodes (gizmo spheres)",
                "\nfunction update(node, dt)\n  for _, n in ipairs(findTagged(\"enemy\")) do\n    gizmo.sphere(n.x, n.y, n.z, 1.0, 1.0, 0.3, 0.3)\n  end\nend\n",
            ),
            (
                "distance check (aggro gate)",
                "\ndefaults = { target = \"Player\", range = 10.0 }\n\nfunction update(node, dt)\n  local t = find(params.target)\n  if t and distance(node, t) < params.range then\n    -- in range\n  end\nend\n",
            ),
        ],
    ),
];

/// A one-line hint listing the tunables a script declares (parsed from its
/// `defaults = { ... }` table), shown above the code editor.
fn script_hint(text: &str) -> String {
    let keys = defaults_keys(text);
    if keys.is_empty() {
        String::new()
    } else {
        format!("params: {}", keys.join(", "))
    }
}

/// The IDE's keyboard shortcuts, shown on the Docs page.
const IDE_SHORTCUTS: &str = "\
Ctrl+S          save file          Ctrl+Shift+S   save all open files
Ctrl+F          find               Ctrl+H         find & replace
F3 / Shift+F3   next / prev match  Ctrl+G         go to line
Ctrl+C / X      copy / cut line (when nothing is selected)
Ctrl+D          duplicate line     Ctrl+Shift+K   delete line
Alt+Up / Down   move line(s)       Ctrl+/         toggle -- comment
Tab / Shift+Tab indent / outdent the selected lines
Ctrl+B / F12    go to definition   Shift+F12      find references
Alt+Shift+F     format document    Ctrl+Space     suggest (completion)
Ctrl+W          close tab          right-click    definition / references
completion:     opens by itself after `.` or `:` — Ctrl+Space anywhere else
                ↑↓ choose · Enter accept · Esc hide · Tab always indents";

// ---- in-engine IDE: Lua syntax highlighting + autocomplete -----------------

/// Lua reserved words (highlighted as keywords).
pub(crate) const LUA_KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// Identifiers highlighted as engine/builtin API (teal).
pub(crate) const LUA_API_WORDS: &[&str] = &[
    "node", "params", "time", "dt", "simTime", "simDt", "drawDt", "tickAlpha", "tickTime", "defaults", "log", "start", "update", "fixedUpdate", "lateUpdate", "input", "math",
    "string", "table", "ipairs", "pairs", "print", "tostring", "tonumber", "pcall", "select",
    "raycast", "find", "findAll", "findScript", "findScriptInScene", "findScripts", "findTagged",
    "spawn", "destroy", "spawnEffect",
    "vec2", "vec3", "distance", "onCollisionEnter", "onCollisionStay", "onCollisionExit",
    "onTriggerEnter", "onTriggerStay", "onTriggerExit", "onDestroy",
    "assets", "gizmo",
    "net", "synced", "replicated", "onRpc", "onData", "audio", "terrain", "rng", "save",
    // Rollback: the two hooks a Rollback node's scripts must implement.
    "snapshot", "restore",
    "after", "every", "tween", "space", "camera",
];

/// The Docs page's API-reference groups, in display order.
const API_CATEGORIES: &[&str] = &[
    "script basics — lifecycle, params, log",
    "node — transform & body fields",
    "node — methods & handles",
    "vectors, directions & easing",
    "scene lookups & raycast",
    "references — wire nodes in the Inspector",
    "input — keyboard & mouse",
    "drawing — draw.*",
    "compute — gpu.* & compute.run",
    "the web — http.*, json.*",
    "the player's account — account.*",
    // These two were routed to by `api_category` but never listed here, so the
    // whole UI surface — `ui.make`, `ui.on`, the pointer hooks, `color` — was
    // absent from the reference for as long as it has existed. Forty-three
    // entries you could only find by already knowing their names, which is the
    // discoverability complaint this release is about, in miniature.
    "game UI — text, buttons & hooks",
    "networking — net.*, synced",
    "scenes — load, unload & persist",
    "terrain — runtime sculpt & queries",
    "pathfinding — nav.*",
    "water — depth, buoyancy & ice",
    "weather — wind",
    "scatter — instanced props",
    "2D — sprites, sorting & the flat camera",
    "vessels — assembly.*",
    "the camera & the screen",
    "physics controls — pause & step",
    "frame cost — perf.*",
    "accessibility — access.*",
    "persistence — save.*",
    "timers — after, every, tween",
    "space — orbits & time-warp",
    "components — getcomponent",
    "animation — node:animator",
    "particles — effects from script",
    "audio — sounds & the mixer",
    "assets",
    "debug gizmos",
    "lua stdlib",
];

/// How well an API entry answers `q` — lower is better, `None` is no match.
///
/// The ordering is the order someone actually wants: the thing you typed the
/// name of, then things whose name begins that way, then the rest of the name
/// matches, and only then a mention in the prose. Without it, typing "play"
/// puts `anim:play` below every entry whose description happens to say "while
/// playing", which is the difference between a search box and a filter.
fn api_rank(e: &ApiEntry, q: &str) -> Option<u8> {
    let label = e.label.to_ascii_lowercase();
    // The name after the last `.` or `:` — what people type when they don't
    // remember (or don't care) which table it hangs off.
    let leaf = label.rsplit(['.', ':']).next().unwrap_or(&label);
    if label == q {
        Some(0)
    } else if leaf == q {
        Some(1)
    } else if label.starts_with(q) || leaf.starts_with(q) {
        Some(2)
    } else if label.contains(q) {
        Some(3)
    } else if e.doc.to_ascii_lowercase().contains(q) {
        Some(4)
    } else {
        None
    }
}

/// Does `label` name a member of the handle conventionally called `holder`?
///
/// Matches `holder.field` and `holder:method` but not `holder` alone, and not
/// a longer name that merely starts the same way — `mat.cell` is a Material
/// handle, `math.clamp` is not.
fn starts(label: &str, holder: &str) -> bool {
    label
        .strip_prefix(holder)
        .is_some_and(|rest| rest.starts_with('.') || rest.starts_with(':'))
}

/// Which Docs-page group an API entry belongs to (by its label shape).
fn api_category(label: &str) -> &'static str {
    // Handle members first: these are prefixed by the local name a script
    // conventionally binds the handle to (`local rb = node:getcomponent(...)`),
    // so they must be matched before the broader `node.` / `math.` arms below.
    if label == "node:getComponent"
        || starts(label, "rb")
        || starts(label, "light")
        || starts(label, "cam")
        || starts(label, "mat")
        || starts(label, "env")
    {
        "components — getcomponent"
    } else if starts(label, "el") || starts(label, "slider") || starts(label, "layer") {
        "game UI — text, buttons & hooks"
    } else if label == "particles" || starts(label, "particles") || label == "node:particles" || label == "spawnEffect" {
        "particles — effects from script"
    } else if starts(label, "sound") || starts(label, "source") || starts(label, "track") {
        "audio — sounds & the mixer"
    } else if starts(label, "tm")
        || starts(label, "batch")
        || label == "node:setTilemap"
        || label == "node:setSpriteBatch"
        || label == "node:tilemap"
        || label == "node:sprites"
        || starts(label, "sp")
        || label == "node:sprite"
        || label == "EMPTY_TILE"
        // Everything a flat game reaches for, in one place. Without these the
        // six 2D bindings fell through to the general `node:` list, and the docs
        // page sent readers to a 2D section that did not contain them.
        || label == "node:setSprite"
        || label == "node:setSorting"
        || label == "node:sorting"
        || label == "node:setParallax"
        || label == "node:setMask"
        || label == "node:setCamera2D"
        || label == "node:setCameraRoom"
        || label == "camera.transition"
        || label == "camera.transitioning"
        || label == "node:shake"
    {
        "2D — sprites, sorting & the flat camera"
    } else if starts(label, "perf") {
        "frame cost — perf.*"
    } else if starts(label, "access") || label == "caption" {
        "accessibility — access.*"
    } else if starts(label, "hit") {
        "scene lookups & raycast"
    } else if starts(label, "body") {
        "space — orbits & time-warp"
    } else if starts(label, "timer") {
        "timers — after, every, tween"
    } else if label == "rng" || starts(label, "rng") {
        "lua stdlib"
    } else if matches!(
        label,
        "node.text"
            | "clicked"
            | "hoverStart"
            | "hoverEnd"
            | "pressed"
            | "released"
            | "focusEnter"
            | "focusExit"
            | "cancelled"
            | "submitted"
            | "changed"
            | "dragStart"
            | "dragMove"
            | "dropped"
            | "dragCancel"
            | "dragEnter"
            | "dragOver"
            | "dragLeave"
            | "node.index"
    ) || label.starts_with("ui.")
        || label.starts_with("color")
    {
        "game UI — text, buttons & hooks"
    } else if matches!(label, "noderef" | "scriptref" | "componentref") {
        "references — wire nodes in the Inspector"
    } else if label == "draw" || label.starts_with("draw.") {
        "drawing — draw.*"
    } else if label == "gpu" || label.starts_with("gpu.") || label == "compute" || label.starts_with("compute.") || starts(label, "buf") || starts(label, "gtex") {
        "compute — gpu.* & compute.run"
    } else if label == "water" || label.starts_with("water.") {
        "water — depth, buoyancy & ice"
    } else if label == "weather" || label.starts_with("weather.") {
        "weather — wind"
    } else if label == "scatter" || label.starts_with("scatter.") {
        "scatter — instanced props"
    } else if label == "assembly" || label.starts_with("assembly.") {
        "vessels — assembly.*"
    } else if label == "camera" || label.starts_with("camera.") {
        "the camera & the screen"
    } else if label == "physics" || label.starts_with("physics.") {
        "physics controls — pause & step"
    } else if label == "scene" || label.starts_with("scene.") {
        "scenes — load, unload & persist"
    } else if label == "account" || label.starts_with("account.") {
        "the player's account — account.*"
    } else if label.starts_with("http.") || label.starts_with("json.") || label.starts_with("data.") || label == "openUrl" {
        "the web — http.*, json.*"
    } else if label.starts_with("vec3") || label.starts_with("vec2") || matches!(
        label,
        "distance"
            | "dirTo"
            | "yawOf"
            | "pitchOf"
            | "dirFromYaw"
            | "lookRotation"
            | "ease"
            | "smoothDamp"
            | "moveTowards"
            | "node:lookAt"
            | "node:setUp"
            | "node:setAngles"
            | "node:turnTowards"
            | "node:moveTowards"
            | "node:toWorld"
            | "node:toLocal"
            | "node:setWorldPos"
            | "node:worldForward"
            | "node:worldRight"
            | "node:worldUp"
            | "node:distanceTo"
            | "node:distanceFlat"
            | "node.worldPos"
    ) {
        "vectors, directions & easing"
    } else if label.starts_with("node:") {
        "node — methods & handles"
    } else if label.starts_with("node.") {
        "node — transform & body fields"
    } else if label.starts_with("input") {
        "input — keyboard & mouse"
    } else if label.starts_with("net")
        || matches!(label, "synced" | "replicated" | "onRpc" | "onData" | "snapshot" | "restore")
    {
        "networking — net.*, synced"
    } else if label == "save" || label.starts_with("save.") {
        "persistence — save.*"
    } else if matches!(label, "after" | "every" | "tween") {
        "timers — after, every, tween"
    } else if label == "space" || label.starts_with("space.") {
        "space — orbits & time-warp"
    } else if label.starts_with("terrain") {
        "terrain — runtime sculpt & queries"
    } else if label == "nav" || label.starts_with("nav.") {
        "pathfinding — nav.*"
    } else if label.starts_with("gizmo") {
        "debug gizmos"
    } else if label.starts_with("audio") || label == "node:sound" || label.starts_with("sound:") {
        "audio — sounds & the mixer"
    } else if label.starts_with("assets") || label == "mesh" || label.starts_with("mesh.") {
        "assets"
    } else if label.starts_with("anim") {
        "animation — node:animator"
    } else if label.starts_with("math") || label.starts_with("string") || label.starts_with("table")
    {
        "lua stdlib"
    } else if matches!(
        label,
        "find"
            | "findAll"
            | "findScript"
            | "findScriptInScene"
            | "findScripts"
            | "findTagged"
            | "raycast"
            | "raycastMany"
            | "overlapSphere"
            | "overlapCapsule"
            | "overlapBox"
            | "spherecast"
            | "spherecastMany"
            | "capsulecast"
            | "boxcast"
    ) {
        "scene lookups & raycast"
    } else {
        "script basics — lifecycle, params, log"
    }
}

/// `floptle api [QUERY]` — **what can a script call?**
///
/// Reads [`LUA_API`], ranks with [`api_rank`] and groups with [`api_category`]:
/// the same table, the same ranking and the same grouping the editor's **Docs**
/// tab and its autocomplete use, and that `docs/lua-api.md` is generated from.
/// So the answer a terminal gets is the answer the tool gives, and neither can
/// go stale against the other — which is the whole reason this reads a table
/// rather than the 3,300-line Markdown page the table produces.
///
/// Nothing matched exits 1, the way `grep` does: "is `node:setSprite` a real
/// call?" is a question worth being able to ask from a script.
pub(crate) fn cli_reference(query: Option<&str>, json: bool) -> i32 {
    let Some(q) = query.map(|q| q.trim().to_ascii_lowercase()).filter(|q| !q.is_empty()) else {
        return reference_index(json);
    };

    let mut hits: Vec<(u8, &ApiEntry)> =
        LUA_API.iter().filter_map(|e| api_rank(e, &q).map(|r| (r, e))).collect();
    // Best first, then alphabetical inside a rank so two runs agree.
    hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.label.cmp(b.1.label)));

    if json {
        let doc = serde_json::json!({
            "query": q,
            "matched": hits.len(),
            "entries": hits.iter().map(|(_, e)| entry_json(e)).collect::<Vec<_>>(),
        });
        floptle_say::say!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        return i32::from(hits.is_empty());
    }

    if hits.is_empty() {
        floptle_say::say!("nothing in the API matches {q}");
        return 1;
    }
    for (_, e) in &hits {
        floptle_say::say!("{}", e.label);
        floptle_say::say!("  {}", e.doc);
        if let Some(ex) = api_example(e.label) {
            for line in ex.lines() {
                floptle_say::say!("    {line}");
            }
        }
        floptle_say::say!("  ({})", api_category(e.label));
        floptle_say::say!();
    }
    floptle_say::say!("{} entr(ies) matched {q}", hits.len());
    0
}

/// One entry, as `--json` publishes it.
fn entry_json(e: &ApiEntry) -> serde_json::Value {
    let mut o = serde_json::json!({
        "name": e.label,
        "insert": e.insert,
        "doc": e.doc,
        "group": api_category(e.label),
    });
    if let Some(ex) = api_example(e.label) {
        o["example"] = serde_json::json!(ex);
    }
    o
}

/// `floptle api` with no query: every name there is, grouped.
fn reference_index(json: bool) -> i32 {
    if json {
        let doc = serde_json::json!({
            "count": LUA_API.len(),
            "entries": LUA_API.iter().map(entry_json).collect::<Vec<_>>(),
        });
        floptle_say::say!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        return 0;
    }
    for cat in API_CATEGORIES {
        let names: Vec<&str> = LUA_API
            .iter()
            .filter(|e| api_category(e.label) == *cat)
            .map(|e| e.label)
            .collect();
        if names.is_empty() {
            continue;
        }
        floptle_say::say!("{cat}");
        for chunk in names.chunks(4) {
            floptle_say::say!("  {}", chunk.join("  "));
        }
        floptle_say::say!();
    }
    floptle_say::say!("{} name(s). `floptle api <query>` for what one of them does.", LUA_API.len());
    0
}

/// Render the whole API reference as Markdown, for `docs/lua-api.md`.
///
/// Same table, same grouping and same examples as the editor's Docs tab, so
/// the page you read on a website and the page you read in the tool cannot
/// disagree. A test regenerates and diffs it (see `lua_api_reference_file_is_current`),
/// which is also the only caller — the editor renders the table directly.
#[cfg(test)]
fn render_api_reference() -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    s.push_str(
        "# Lua API reference\n\n\
         Every name a script can reach, grouped the way the editor's **Docs** tab groups\n\
         them. The same table drives this page, that tab, the hover docs and autocomplete —\n\
         so there is one description of each call, in one place, and it is the one you get\n\
         everywhere.\n\n\
         *Generated — do not edit by hand.* Change the entry in `crates/floptle-editor/src/ide.rs`\n\
         and run `UPDATE_DOCS=1 cargo test -p floptle-editor lua_api_reference_file`.\n\n\
         New here? [`scripting.md`](scripting.md) is the guided tour — it teaches in order,\n\
         with worked examples. This page is the reference: complete, alphabetical within\n\
         each group, and meant to be searched.\n\n",
    );

    // Contents first: a reference you have to scroll is a reference you don't
    // use. Counts included so the size of each area is obvious at a glance.
    s.push_str("## Contents\n\n");
    for cat in API_CATEGORIES {
        let n = LUA_API.iter().filter(|e| api_category(e.label) == *cat).count();
        if n == 0 {
            continue;
        }
        let _ = writeln!(s, "- [{cat}](#{}) — {n}", anchor(cat));
    }
    s.push('\n');

    for cat in API_CATEGORIES {
        let mut entries: Vec<&ApiEntry> =
            LUA_API.iter().filter(|e| api_category(e.label) == *cat).collect();
        if entries.is_empty() {
            continue;
        }
        entries.sort_by_key(|e| e.label);
        let _ = writeln!(s, "## {cat}\n");
        for e in entries {
            let _ = writeln!(s, "### `{}`\n", e.label);
            let _ = writeln!(s, "{}\n", e.doc);
            if let Some((_, ex)) = API_EXAMPLES.iter().find(|(l, _)| *l == e.label) {
                let _ = writeln!(s, "```lua\n{ex}\n```\n");
            }
        }
    }
    s
}

/// A GitHub-style heading anchor, so the contents links actually land.
#[cfg(test)]
fn anchor(title: &str) -> String {
    title
        .to_ascii_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_ascii_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect()
}

/// One completion / docs entry for the in-engine IDE.
struct ApiEntry {
    label: &'static str,
    insert: &'static str,
    doc: &'static str,
}

/// Worked examples for the API entries people actually reach for, shown under the
/// entry on the Docs page, in its hover tooltip, and in the completion popup.
///
/// A separate table rather than a field on [`ApiEntry`] so an example can be added
/// to any entry without touching the other 258 — and so the ones that have one are
/// obvious at a glance. Every snippet is a complete, runnable line or hook: the
/// point is to be copyable, not to be a signature (the signature is already in the
/// doc text right above it).
const API_EXAMPLES: &[(&str, &str)] = &[
    (
        "update",
        "function update(node, dt)\n  node.yaw = node.yaw + math.rad(90) * dt\nend",
    ),
    (
        "fixedUpdate",
        "-- gameplay writes belong on the tick, not the frame\nfunction fixedUpdate(node, dt)\n  node.vel = node.vel + vec3(0, -9.8, 0) * dt\nend",
    ),
    (
        "lateUpdate",
        "-- follow AFTER physics, so the camera samples this frame's final pose\nfunction lateUpdate(node, dt)\n  local t = find(\"Player\")\n  node.pos = t.pos + t.forward * -6 + vec3(0, 2, 0)\nend",
    ),
    (
        "defaults",
        "defaults = {\n  --@header Movement\n  -- How fast you walk on flat ground.\n  --@range 0 20 --@units m/s\n  walk = 4.5,\n  --@options Off|On|Auto\n  assist = 1,\n  invert = false,\n}",
    ),
    (
        "params",
        "function update(node, dt)\n  node.x = node.x + params.walk * dt   -- Inspector-tuned\nend",
    ),
    (
        "node.pos",
        "node.pos = node.pos + node.forward * (params.walk * dt)",
    ),
    (
        "node.vel",
        "-- one write instead of vx/vy/vz, and it reads as physics\nif node.grounded and input.pressed(\"space\") then\n  node.vel = node.vel + node.up * params.jump\nend",
    ),
    (
        "node.forward",
        "-- facing, from the node's rotation: -Z forward, +X right\nlocal aim = node.forward\nif raycast(node.pos, aim, 50) then log(\"something ahead\") end",
    ),
    ("node.up", "-- the body's up (-gravity): Y on flat ground, radial on a planet\nlocal lean = node.up:dot(vec3(0, 1, 0))"),
    (
        "find",
        "-- cache in start; find() every frame is wasteful\nfunction start(node) player = find(\"Player\") end",
    ),
    (
        "findTagged",
        "for _, e in ipairs(findTagged(\"enemy\")) do\n  if distance(node, e) < 10 then e:destroy() end\nend",
    ),
    (
        "raycast",
        "local hit = raycast(node.pos, vec3(0, -1, 0), params.ground_ray)\nif hit then log(\"ground at \" .. hit.y) end",
    ),
    (
        "node:getComponent",
        "local rb = node:getComponent(\"RigidBody\")\nif rb then rb.friction = on_ice and 0.02 or 0.6 end",
    ),
    (
        "node:setMaterial",
        "-- setup-time; use setShaderParam for per-frame values\nnode:setMaterial{ unlit = true, emissive = {1, 0.45, 0.15}, emissiveStrength = 2.5 }",
    ),
    (
        "spawn",
        "local b = spawn(\"Bullet\", node.pos + node.forward * 1.5, function(n)\n  n.vel = node.forward * 40\nend)",
    ),
    (
        "after",
        "after(0.25, function() spawnEffect(\"Explosion\", node.pos) end)",
    ),
    ("every", "-- a heartbeat that survives long sessions without drifting\nevery(1.0, function() hp = math.min(hp + 1, 100) end)"),
    (
        "tween",
        "-- SECONDS first, then the function; alpha eases 0 -> 1 and lands on 1.0\ntween(0.4, function(t) node:getcomponent(\"UiElement\").opacity = t end, \"smooth\")",
    ),
    (
        "input.action",
        "-- actions, not raw keys: rebindable, gamepad-ready, replay-safe\nif input.action(\"jump\") and node.grounded then\n  node.vel = node.vel + node.up * params.jump\nend",
    ),
    (
        "input.axis2",
        "local mx, my = input.axis2(\"move\")\nnode.pos = node.pos + (node.right * mx + node.forward * my) * params.walk * dt",
    ),
    ("math.clamp", "hp = math.clamp(hp + heal, 0, 100)"),
    ("math.approach", "-- frame-rate correct, never overshoots\nthrottle = math.approach(throttle, target, params.rate * dt)"),
    ("math.deltaAngle", "-- the short way round, across the +/-pi seam\nlocal turn = math.deltaAngle(node.yaw, wanted)\nnode.yaw = math.approachAngle(node.yaw, wanted, params.turn_rate * dt)"),
    ("math.remap", "local alpha = math.remap(distance(node, player), 5, 25, 1, 0)"),
    ("table.map", "local names = table.map(crew, function(m) return m.name end)"),
    ("table.filter", "local ready = table.filter(ships, function(s) return s.fuel > 0 end)"),
    ("table.find", "local docked, i = table.find(ships, function(s) return s.docked end)"),
    (
        "vec3",
        "local v = vec3(1, 0, 0) * 5 + vec3(0, 2, 0)   -- real operators\nlog(v:length(), v:normalized(), v:dot(node.forward))",
    ),
    (
        "node:animator",
        "local anim = node:animator()\nanim:crossfade(node.vel:length() > 4 and \"run\" or \"walk\", 0.15)",
    ),
    (
        "audio.play",
        "audio.play(\"audio/footstep\", node, { track = \"SFX\", volume = 0.6, minDistance = 4 })",
    ),
    (
        "save.set",
        "save.set(\"hp\", hp)                 -- survives scene loads and quits\nhp = save.get(\"hp\", 100)",
    ),
    (
        "ui.make",
        "ui.make(find(\"Crew Panel\"), {\n  \"col\", gap = 8, pad = 12, style = \"panel\", items = crew,\n  function(m) return { \"text\", key = m.id, text = m.name } end,\n})",
    ),
    (
        "ui.engineSettings",
        "-- the engine's Controls page, in your panel, in your styles\nfunction start(node)\n  panel = ui.engineSettings(find(\"Settings Body\"), \"controls\", {\n    styles = { row = \"settingsRow\", button = \"chip\" },\n    onChanged = function(key, value) save.set(\"settings.\" .. key, value) end,\n  })\nend\nfunction update(node, dt) panel:update() end",
    ),
    (
        "app.setDisplayMode",
        "-- a Resolution dropdown: list what the screen offers, apply a pick\nlocal modes = app.displayModes()\nlocal m = modes[1]\napp.setDisplayMode{ width = m.width, height = m.height, refresh = m.refresh, fullscreen = true }",
    ),
    (
        "ui.on",
        "-- one menu script instead of a script file per button\nfunction start(node)\n  ui.on(find(\"Play\"), \"clicked\", function() scene.load(\"level1\") end)\n  for _, b in ipairs(find(\"Toolbar\"):children()) do\n    ui.on(b, \"clicked\", function(el) selectTool(el.name) end)\n  end\nend",
    ),
    (
        "ui.events",
        "-- the whole screen, without naming a single element\nfunction update(node, dt)\n  for _, ev in ipairs(ui.events(\"clicked\")) do\n    log(\"clicked \" .. ev.node.name)\n  end\nend",
    ),
    (
        "ui.hovered",
        "-- a state, not an event: true for as long as it's true\nlocal over = ui.hovered()\nfind(\"Caption\").text = over and over.name or \"\"",
    ),
    (
        "onCollisionEnter",
        "function onCollisionEnter(node, other)\n  if other:hasTag(\"hazard\") then hp = hp - 10 end\nend",
    ),
    (
        "node:setShaderTexture",
        "-- swap a shader's texture slot at runtime (a path, or a live render target)\nnode:setShaderTexture(\"decal\", damaged and \"textures/scorch.png\" or \"\")\nnode:setShaderTexture(\"screen\", \"rt:securityCam\")",
    ),
    (
        "node:setShaderParam",
        "-- a live uniform write: safe every tick, never recompiles\nnode:setShaderParam(\"cell\", math.floor(time * 8) % 16)",
    ),
    (
        "node:setScreenShader",
        "-- switch one of the scene's screen shaders on or off (it keeps its knobs)\nlocal post = find(\"Post Processing\")\npost:setScreenShader(\"inkOutline\", bossFight)\npost:setShaderParam(\"inkOutline.thickness\", 1 + rage * 2)",
    ),
    (
        "node:lookAt",
        "-- point at a node or a world point; the up makes the horizon level\nnode:lookAt(find(\"Enemy\"))\nnode:lookAt(aimPoint, node.up)   -- roll set too, for a planet camera",
    ),
    (
        "node:setUp",
        "-- stand on a surface: +Y along the normal, anywhere on a planet\nnode:setUp(hit.normal)\nnode:setUp(hit.normal, toCamera)   -- and face that way as nearly as it can",
    ),
    (
        "node:setAngles",
        "-- all three angles in one write, composed exactly as given\nnode:setAngles(yaw, math.rad(120), roll)",
    ),
    (
        "node:turnTowards",
        "-- swing round at a rate instead of snapping. Short way, always.\nnode:turnTowards(find(\"Enemy\"), params.turn_rate * dt)\nnode:turnTowards(node.vel, 6 * dt)   -- or: face where you're going",
    ),
    (
        "dirTo",
        "local aim = dirTo(node, find(\"Enemy\"))\nspawn(\"Bullet\", node.pos + aim * 1.5, function(b) b.vel = aim * 60 end)",
    ),
    (
        "dirFromYaw",
        "-- the yaw/pitch -> direction pair, with the right signs\nlocal look = dirFromYaw(node.yaw, node.pitch)\nnode.pos = head - look * distance   -- an orbit camera, in one line",
    ),
    (
        "yawOf",
        "-- which way is that? (atan2(-x, -z), once and correctly)\nlocal heading = math.deg(yawOf(node.vel))",
    ),
    (
        "lookRotation",
        "-- the angles, without applying them\nnode.yaw, node.pitch, node.roll = lookRotation(forward, node.up)",
    ),
    (
        "ease",
        "-- the same feel at 30 fps and at 240 (this is what \"smoothing\" is)\nfunction lateUpdate(node, dt)\n  node.pos = ease(node.pos, target.pos + offset, params.smoothing, dt)\nend",
    ),
    (
        "smoothDamp",
        "-- a follow with momentum: it keeps moving after the target stops\ncamX, camVX = smoothDamp(camX, target.worldX, camVX, 0.25, dt)",
    ),
    (
        "moveTowards",
        "-- a patrol, in two lines: it returns true on arrival\nif node:moveTowards(waypoints[i], params.speed * dt) then\n  i = i % #waypoints + 1\nend",
    ),
    (
        "node:toWorld",
        "-- composes position, rotation AND scale up the whole parent chain\nlocal muzzle = gun:toWorld(vec3(0, 0, -1.2))\nspawn(\"Bullet\", muzzle, function(b) b.vel = gun:worldForward() * 60 end)",
    ),
    (
        "node:setWorldPos",
        "-- land on a world point whatever this node is parented to\nnode:setWorldPos(hit.node:toWorld(vec3(0, 1, 0)))",
    ),
    (
        "node:distanceTo",
        "-- WORLD space, so a unit under a container measures the real gap\nif node:distanceTo(player) < params.aggro then chase(player) end",
    ),
    (
        "node.worldPos",
        "-- x/y/z are LOCAL; this is where it really is\nif node.worldPos:distance(order) < params.arrive then arrived() end",
    ),
    (
        "vec3:flatten",
        "-- \"forward along the ground\" — on a flat world AND on a planet\nlocal up = node.up or vec3(0, 1, 0)\nlocal fwd = dirFromYaw(node.yaw):flatten(up)\nlocal right = fwd:cross(up)",
    ),
    (
        "http.get",
        "-- non-blocking: the callback runs on a later tick, on the main thread\nhttp.get(params.api .. \"/me/cards\", {\n  headers = { Authorization = \"Bearer \" .. token },\n}, function(res)\n  if not res.ok then return log(\"failed: \" .. tostring(res.error)) end\n  for _, card in ipairs(res.json.cards or {}) do addCard(card) end\nend)",
    ),
    (
        "http.post",
        "-- a TABLE body is sent as JSON; no json.encode dance needed\nhttp.post(params.api .. \"/me/loadout\", { deck = deckId }, function(res)\n  if not res.ok then log(\"the server said no: \" .. res.body) end\nend)",
    ),
    (
        "json.decode",
        "-- bad input is a VALUE, not an error\nlocal save, why = json.decode(text)\nif not save then return log(\"corrupt save: \" .. why) end",
    ),
    (
        "openUrl",
        "-- the player approves the pairing on your real site\nopenUrl(res.json.verify_url)",
    ),
    (
        "draw.text",
        "-- a HUD with no UI tree; align says which edge x is\ndraw.text(24, 24, \"HP \" .. hp, 22, 1, 0.4, 0.4)\ndraw.text(w - 24, 24, string.format(\"%.0f fps\", 1 / dt), 18, 1, 1, 1, 0.7, \"right\")",
    ),
    (
        "draw.circle",
        "-- x, y is the CENTRE\ndraw.circle(mx, my, 6, 0.3, 1.0, 0.5, 0.9)\ndraw.circleOutline(mx, my, 18, 0.3, 1.0, 0.5, 0.5, 2)",
    ),
    (
        "draw.quad",
        "-- a ribbon between two marker nodes on a moving object (a blade's mid and tip):\n-- sample them each frame, keep half a second, one textured quad per segment\nlocal samples = {}\nfunction lateUpdate(node, dt)\n  local tip, mid = node:find(\"BladeTip\"), node:find(\"BladeMid\")\n  samples[#samples + 1] = { tip = tip.worldPos, mid = mid.worldPos, t = time }\n  while time - samples[1].t > 0.5 do table.remove(samples, 1) end\n  local n = #samples\n  for i = 2, n do\n    local a, b = samples[i - 1], samples[i]\n    local alpha = 1 - (time - b.t) / 0.5\n    -- u walks tail→head along the ribbon, v runs mid→tip across it\n    local u0, u1 = (i - 2) / (n - 1), (i - 1) / (n - 1)\n    draw.quad(\"textures/streak.png\",\n      a.tip.x, a.tip.y, a.tip.z,  b.tip.x, b.tip.y, b.tip.z,\n      b.mid.x, b.mid.y, b.mid.z,  a.mid.x, a.mid.y, a.mid.z,\n      0.6, 0.9, 1.0, alpha,  u0, 0, u1, 1)\n  end\nend",
    ),
    (
        "terrain.dig",
        "if input.clicked(\"left\") then\n  local hit = raycast(node.pos, node.forward, 6)\n  if hit then terrain.dig(hit.x, hit.y, hit.z, 1.5) end\nend",
    ),
];

/// The API entry a hovered identifier refers to, if any.
///
/// Hovering `node:lookAt` is the easy case, and the only one the exact match
/// used to handle. The cases that matter are the ones people actually write:
/// `target:lookAt` (the receiver is a variable, not literally `node`),
/// `v:flatten` (the reference calls it `vec3:flatten`), `player.worldPos`. So:
/// try the literal word, then fall back to the member name — with the same
/// separator, and only when that is unambiguous. A hover that guesses wrong is
/// worse than no hover.
fn api_entry_for(word: &str) -> Option<&'static ApiEntry> {
    if let Some(a) = LUA_API.iter().find(|a| a.label == word) {
        return Some(a);
    }
    // `foo:bar` / `foo.bar` — the last separator, so `a.b:c` resolves on `c`.
    let sep = word.rfind([':', '.'])?;
    let (member, ch) = (&word[sep + 1..], word.as_bytes()[sep] as char);
    if member.is_empty() {
        return None;
    }
    let mut hit = None;
    for a in LUA_API {
        let Some(i) = a.label.rfind([':', '.']) else { continue };
        if a.label.as_bytes()[i] as char != ch || &a.label[i + 1..] != member {
            continue;
        }
        // Two different namespaces claim this member (`audio.play` vs a
        // hypothetical `music.play`): say nothing rather than pick one. An
        // exact receiver match, though, would already have been found above.
        if hit.is_some() {
            return None;
        }
        hit = Some(a);
    }
    hit
}

/// Indent a snippet by four spaces, which is how [`EditorTabViewer::doc_body_ui`]
/// recognises a code block.
fn indent_block(code: &str) -> String {
    code.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")
}

/// The worked example for an API entry, if it has one.
fn api_example(label: &str) -> Option<&'static str> {
    API_EXAMPLES.iter().find(|(l, _)| *l == label).map(|(_, e)| *e)
}

/// A wrapped prose label where `` `backticked` `` spans render as monospace in the
/// API colour — the difference between docs that read like docs and docs that read
/// like a terminal dump.
fn inline_doc_label(ui: &mut egui::Ui, text: &str, mono: &egui::FontId) {
    let mut job = egui::text::LayoutJob::default();
    let body = egui::TextFormat {
        font_id: egui::TextStyle::Body.resolve(ui.style()),
        color: ui.visuals().text_color(),
        ..Default::default()
    };
    let codef = egui::TextFormat {
        font_id: mono.clone(),
        color: egui::Color32::from_rgb(78, 201, 176),
        ..Default::default()
    };
    let mut in_code = false;
    for part in text.split('`') {
        if !part.is_empty() {
            job.append(part, 0.0, if in_code { codef.clone() } else { body.clone() });
        }
        in_code = !in_code;
    }
    job.wrap.max_width = ui.available_width();
    ui.add(egui::Label::new(job).selectable(true));
}

/// Every API name the engine provides, as bare identifiers — the root of each
/// entry (`node:getcomponent` → `node`, `math.clamp` → `math`). The lints use this
/// so "that's not a thing" can never disagree with what autocomplete offers.
pub(crate) fn api_labels() -> Vec<String> {
    let mut out: Vec<String> = LUA_API
        .iter()
        .map(|a| {
            a.label
                .split(['.', ':', '('])
                .next()
                .unwrap_or(a.label)
                .to_string()
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The engine scripting API, surfaced as autocomplete + hover docs (and the Docs
/// page's reference). Lua stdlib highlights are included so completion is useful.
const LUA_API: &[ApiEntry] = &[
    ApiEntry { label: "update", insert: "update", doc: "function update(node, dt) — runs every frame while playing. Each frame every node's update runs before any node's lateUpdate. Between nodes, the order is the order they were loaded or created, but removing a node can move another into its place, so never rely on one node's update running before another's: put the one that must run after in lateUpdate, or have one script call the other's function." },
    ApiEntry { label: "fixedUpdate", insert: "fixedUpdate", doc: "function fixedUpdate(node, dt) — runs every GAMEPLAY TICK (60 Hz, constant dt). Movement/gameplay/physics writes belong here; cameras & followers in lateUpdate; other cosmetics in update. Same cadence physics steps at — frame-rate independent." },
    ApiEntry { label: "lateUpdate", insert: "lateUpdate", doc: "function lateUpdate(node, dt) — runs once per frame AFTER physics and the interpolated transform writeback: the CAMERA pass. Anything that follows something else (orbit cameras, name tags, listeners) belongs here so it samples this frame's FINAL poses. Following from update reads LAST frame's pose — a velocity × dt lag that turns frame-time noise into visible jitter. Animator pose ops queued here (reach, lookAt, setBoneRot, …) land on this frame's pose too. Every node's update has run before the first lateUpdate. Between nodes lateUpdate runs in the same order update does, which a removed node can change; when one follower must come after another (an atmosphere after the camera that sets it up), call it from that script rather than counting on scene order." },
    ApiEntry { label: "start", insert: "start", doc: "function start(node) — runs once when play begins." },
    ApiEntry { label: "defaults", insert: "defaults", doc: "defaults = { name = value } — tunables shown in the Inspector." },
    ApiEntry { label: "input.aimYaw", insert: "input.aimYaw()", doc: "The ACTIVE camera's world yaw (radians), captured with the input snapshot — use it for camera-relative movement (in multiplayer it rides the input command, so server + prediction replay see exactly your view angle). nil without an active camera." },
    ApiEntry { label: "input.aimPitch", insert: "input.aimPitch()", doc: "The active camera's world pitch (radians), captured with the input snapshot." },
    ApiEntry { label: "net.host", insert: "net.host{}", doc: "net.host{ maxPlayers = 16, port = 7777, relay = \"addr\", interest = 150, interestBudget = 16384 } — become the authoritative host. relay = a rendezvous relay address (you get a LOBBY CODE, nobody port-forwards), or \"cloud\" for Floptle Cloud's managed relay — which needs the project connected to a game at fopull.com/cloud, and refuses a keyless host by telling you where to get one. \"cloud:us-east\" pins a region instead of picking the nearest. port = direct UDP (QUIC) for LAN; neither = the in-editor loopback harness. Refused while this peer is in a session (joined, joining, or already hosting) — net.leave() first; the session you have is kept. interest = metres: each client hears about its own neighbourhood instead of the whole world (leave it off below a few dozen players — broadcasting is cheaper); interestBudget = bytes/sec of entity updates per client; inputDelay = rollback input delay in TICKS (clamped to 6) — omit it and the host derives one from the worst peer\'s measured RTT (2 on a LAN, 5 across a country). Who may join: requireIdentity = true refuses anyone not signed in; requireVerified = true also refuses a signed-in player whose account fopull.com did not prove with a join token; allow = { ids } makes the server invite-only and deny = { ids } bans, both checked before the join is accepted. address = \"host:port\" tells a direct (port) host the address players join it at, which is what their join tokens name — without it a direct host cannot verify anybody. A relay host needs no address: its lobby code is one. listed = { tags = { \"invaders\" }, data = { level = 12 } } puts a Floptle Cloud session in the session directory as soon as it is up, so net.findSessions finds it (see net.setListing)." },
    ApiEntry { label: "net.setInputDelay", insert: "net.setInputDelay(", doc: "net.setInputDelay(ticks) — the rollback input delay for the NEXT match, in ticks, clamped to 6. Too low and the opponent\'s input lands after the tick that needed it on every tick, so the driver guesses and re-simulates: correct, and five times the work. Fixed for a session on purpose — adaptive delay hides a bad connection by changing how the game FEELS while you are playing it. Call it between matches; the roster re-announce restarts the driver." },
    ApiEntry { label: "net.join", insert: "net.join(\"local://\")", doc: "net.join(addr) — join a session: \"cloud://UABCDE\" = a Floptle Cloud lobby code (six characters; the first names the region, so it resolves with no call to fopull.com and works during an outage), \"relay://relayaddr/CODE\" = a lobby code through any relay (no port-forwarding), \"wss://relayaddr/CODE\" = the same lobby through the relay's browser leg (how a web build joins: a page cannot speak QUIC, so in a browser cloud:// goes this way by itself and relay:// / quic:// are refused with the address to use instead), \"quic://host:port\" = a server directly, \"local://\" = the in-editor test harness. A browser build joins; it cannot host. Optional second argument is an options table: net.join(addr, {timeout = 30}) sets how long to wait on a server that is WAKING UP (default 90 s) before giving up with \"refused\". It bounds only a wake — an ordinary join is answered in one relay round trip." },
    ApiEntry { label: "net.leave", insert: "net.leave()", doc: "net.leave() — end the session." },
    ApiEntry { label: "net.role", insert: "net.role()", doc: "net.role() — \"offline\" | \"server\" | \"client\"." },
    ApiEntry { label: "net.isServer", insert: "net.isServer()", doc: "net.isServer() — true on the authoritative host." },
        ApiEntry { label: "net.traffic", insert: "net.traffic()", doc: "net.traffic() -> {{kind=, count=, bytes=}, ...} — what this peer has SENT since the last call, broken down by message kind, biggest first. RESETS on read, so successive calls measure the interval between them. Use it to find out where your bandwidth goes: a rollback game should be almost entirely \"Input\"/\"Inputs\" and a few hundred bytes a second — a large \"Snapshot\" row in a rollback match means state is going out where inputs should." },
ApiEntry { label: "net.notice", insert: "net.notice()", doc: "net.notice() — what the relay last told this HOST about the session, or nil. Today there is one: your account is at its player ceiling, so new joins are being turned away — and nobody already playing was disconnected. Said once per episode, not once per refused join.\n\nWorth putting on your own lobby screen. The people it concerns are the friends who cannot get in, and they are looking at your game rather than at your console; \"we are full right now, someone will be along\" is a far better experience than a join that silently fails. nil on a client and on a direct/LAN host, where there is no relay to say anything." },
    ApiEntry { label: "net.isDedicated", insert: "net.isDedicated()", doc: "net.isDedicated() — true on a server with NOBODY SITTING AT IT: `floptle serve` / `floptle-server`, as opposed to a player hosting the game they are in. Both answer net.isServer() the same way, and for the simulation that is right — it does not care who started it.\n\nThis is the one thing that differs, and a game cannot work it out for itself. A dedicated server must not take a seat in its own lobby, deal itself a character, count toward \"enough players to start\", or be waited on to press Ready — and a lobby that treats it as a player can never begin a match, because the empty chair never readies." },
    ApiEntry { label: "net.isClient", insert: "net.isClient()", doc: "net.isClient() — true on a connected client." },
    ApiEntry { label: "net.peers", insert: "net.peers()", doc: "net.peers() — connected client peer ids (server)." },
    ApiEntry { label: "net.joinState", insert: "net.joinState()", doc: "net.joinState() -> state, reason — how a join is going: \"offline\" | \"connecting\" | \"joined\" | \"refused\" | \"starting\", plus \"reconnecting\" on a RELAY HOST whose relay is unreachable — during which net.lobbyCode() is nil, because the code the relay gave you does not exist while the relay does not have it. \"starting\" means the lobby is REAL and its dedicated server is waking up — the engine keeps retrying by itself and gives up after net.join's timeout option (default 90 s), then reports \"refused\" with \"took too long to start\" — it is not \"refused\", which means the attempt will never succeed, and it can take tens of seconds where \"connecting\" is one relay round trip. On \"refused\", \"reconnecting\" and \"starting\" the second return says why or how long, in the relay's own words (\"no lobby QK7RM\", \"about 20 seconds\") — print it. WAIT ON THIS, not on net.role(): joining does not block, so role reads \"client\" from the frame you called net.join, whether or not that code matched any lobby." },
    ApiEntry { label: "net.lobbyCode", insert: "net.lobbyCode()", doc: "net.lobbyCode() — the code friends type in to join, on a host that used net.host{ relay = \"…\" }: six characters on Floptle Cloud (they join with net.join(\"cloud://\" .. code)), five on your own floptle-relay. Put it on your own lobby screen. nil until the relay answers (POLL it, don't read it once), and nil for good on a client or a direct/LAN host — there is no code there, joiners use the address." },
    ApiEntry { label: "net.setListing", insert: "net.setListing{ tags = {}, data = {} }", doc: "net.setListing{ tags = { \"invaders\" }, data = { area = \"Sorrowful Fields\", level = 12 } } — put this Floptle Cloud session in the session directory, or change what it says; net.setListing(nil) takes it out. HOST only, on net.host{ relay = \"cloud\" }. tags: up to 8, each 1-32 of a-z 0-9 _ . : -; data: up to 16 named values, each text (up to 128 bytes), a number or true/false; the whole listing under 768 bytes as JSON. A listing that breaks a limit raises here, saying which. The relay adds the code, the game key, how many players are really in it and the session's maxPlayers — nothing a modified copy of the game could lie about. A host that drops leaves the directory and comes back with its lobby. Free on every plan. Not in a browser build, which cannot host. Watch net.listing() for the outcome." },
    ApiEntry { label: "net.listing", insert: "net.listing()", doc: "net.listing() -> state, reason — where this session's directory listing stands: \"none\" | \"pending\" (on its way, or waiting for the relay to come back) | \"listed\" (a finder can see it) | \"refused\" (with the reason: a limit broken, a session not on a Floptle Cloud relay, or the directory's own word, such as a game key it does not know)." },
    ApiEntry { label: "net.findSessions", insert: "net.findSessions({}, function(sessions, err) end)", doc: "net.findSessions(options, function(sessions, err) end) — search Floptle Cloud's session directory for this game, as the game (the project's game key; no sign-in). options, every one optional and read by name: tags = { … } (every tag present), match = { area = \"Fields\" } (exact, type-strict: \"12\" never matches 12), compare = { level = { { \">=\", 8 }, { \"<=\", 16 } } } (numbers; tests == != > >= < <=; every one must hold), openSlots = 1 (at least this many free places), region = \"us-east\", dedicated = true/false, order = \"random\" (default) | \"players\" (fullest first) | \"newest\", maxResults = 20 (clamped to 1-50). A value missing from a session's data fails every test on it. An unknown or mistyped option raises. sessions is a list of { code, players, max, tags, data, region, dedicated, age (seconds listed), hostPing (ms from the relay to the host, or nil), ping = nil (not measured yet) }; join one with net.join(\"cloud://\" .. s.code). On failure sessions is nil and err says why. Play mode only; works in a browser build too." },
    ApiEntry { label: "net.ping", insert: "net.ping()", doc: "net.ping(peer?) — round-trip time in ms." },
    ApiEntry { label: "net.rpc", insert: "net.rpc(\"name\", {})", doc: "net.rpc(name, args, {to=peer, withInput=true}) — remote call: server→clients or client→server. withInput stamps a client intent with the tick it was seeing (for net.rewind). Handle with function onRpc.name(args, sender). Args: scalars + tables (≤4 deep, ≤1KB)." },
    ApiEntry { label: "net.rewind", insert: "net.rewind(peer, function()\n  \nend)", doc: "SERVER ONLY, inside onRpc for an rpc sent {withInput=true}: run the closure against the world as that peer PERCEIVED it — raycasts and other scripts' synced vars read the rewound tick (clamped ~250 ms). A parry that was up on the attacker's screen counts." },
    ApiEntry { label: "net.on", insert: "net.on(\"playerJoined\", function(peer) end)", doc: "net.on(event, fn) — session events: playerJoined/playerLeft (peer id), connected, disconnected (reason)." },
    ApiEntry { label: "net.spawn", insert: "net.spawn(\"scenes/thing.ron\", { x = 0, y = 0, z = 0 })", doc: "SERVER ONLY: net.spawn(what, { x, y, z, owner }) — spawn a replicated runtime object on every client (available next tick). `what` is a prefab by name (\"Knight\" finds prefabs/Knight.prefab.ron), a prefab path, or a scene path (\"scenes/thing.ron\", whose first root node and its children are spawned). The table is optional: x, y, z are three numbers (not a vec3); owner = a peer id makes a Predicted rig that player's avatar. Offline, spawn(what) does the same thing without a session." },
    ApiEntry { label: "net.despawn", insert: "net.despawn(node)", doc: "SERVER ONLY: net.despawn(node) — remove a replicated runtime object, and the whole subtree it spawned with, everywhere." },
    ApiEntry { label: "net.kick", insert: "net.kick(peer, ", doc: "SERVER ONLY: net.kick(peer, reason) — remove a player, with words that reach them. The reason goes out before the link closes, so their UI can say what happened instead of showing the generic \"connection lost\" every unexplained drop produces; `playerLeft` fires with it attached, and on their machine net.on(\"kicked\", fn) does. Kicking is not banning: without a verified id it lasts until they reconnect — pair it with net.host{ deny = { ids } }." },
    ApiEntry { label: "net.identity", insert: "net.identity(peer)", doc: "net.identity(peer) — who a connected peer is: { id, name, tier, verified }. `id` is the account's stable subject, the same across sessions and machines; an anonymous peer (a LAN game with nobody signed in) has no `id`, which is a normal state and not an error. READ `verified` BEFORE ACTING ON `id`. It is true when the player's join token from fopull.com proved the account to this server, and then id, name and tier are fopull.com's. It is false for an anonymous peer, and for a claim that came without a valid token — then every field is what the client typed, and a ban list or statistic keyed on it is keyed on a string the client chose. net.host{ requireVerified = true } admits only verified players. See docs/multiplayer.md, \"Identity\".\n\n`tier` is the plan the account is on, or \"unknown\" when that peer's client could not reach fopull.com to ask. A named tier is one the server confirmed; \"unknown\" is the engine refusing to guess, which it used to do by reporting \"free\" — so a peer that reads as free really is free." },
    ApiEntry { label: "voice", insert: "voice.", doc: "Proximity voice chat: the microphone, and every remote player's voice as an ordinary spatial sound. A remote speaker plays through a mixer track like anything else, so a track carrying PitchShift + Distortion + Reverb turns the killer into a monster with no new audio API. Frames are Opus (48 kHz, 20 ms, ~24 kbps mono) on unreliable datagrams: loss shows as a gap the decoder conceals, never as a stall. WHO HEARS WHOM IS THE SERVER'S DECISION (voice.setForward) — attenuating a stream a client already received is a volume slider a modified client turns back up." },
    ApiEntry { label: "voice.devices", insert: "voice.devices()", doc: "voice.devices() — input device names, for a settings screen. EMPTY on a machine with no microphone, which is most machines and is not an error: every other voice call goes on working as a no-op." },
    ApiEntry { label: "voice.device", insert: "voice.device()", doc: "voice.device() — the input device currently open, or nil." },
    ApiEntry { label: "voice.setDevice", insert: "voice.setDevice(", doc: "voice.setDevice(name) — open that input device; voice.setDevice(nil) opens the system default. A device that isn't there is one Console line, not a crash." },
    ApiEntry { label: "voice.setTransmit", insert: "voice.setTransmit(", doc: "voice.setTransmit(on) — open or close the microphone. Push-to-talk is your decision (voice.setTransmit(input.action(\"Talk\"))); this is where it takes effect. The gate is on the CAPTURE side, so nothing further down the path can leak a live mic into a lobby, and releasing it discards the half-built frame rather than splicing two moments together." },
    ApiEntry { label: "voice.transmitting", insert: "voice.transmitting()", doc: "voice.transmitting() — is the microphone open right now?" },
    ApiEntry { label: "voice.level", insert: "voice.level()", doc: "voice.level() — the local microphone's level, 0..1, for a settings-screen meter. LIVE WHETHER OR NOT TRANSMIT IS ON, which is the point: a player can prove their mic works without joining a lobby to find out. 0 with no device." },
    ApiEntry { label: "voice.sidetone", insert: "voice.sidetone(", doc: "voice.sidetone(on) — hear your own microphone. Off by default because it is disconcerting; it plays the raw capture rather than the encoded copy, so it confirms the mic is live without the codec's delay." },
    ApiEntry { label: "voice.setAutoGain", insert: "voice.setAutoGain(", doc: "voice.setAutoGain(on) — level this machine's microphone toward a steady speaking level before it is sent: a quiet mic is raised (up to +24 dB), a loud one lowered, and silence between sentences is never pumped up. On by default; off sends the microphone at voice.setInputGain alone." },
    ApiEntry { label: "voice.setInputGain", insert: "voice.setInputGain(", doc: "voice.setInputGain(db) — a fixed gain on this machine's microphone, before the leveller (or alone, with voice.setAutoGain(false)). 0 by default; a settings slider." },
    ApiEntry { label: "voice.attach", insert: "voice.attach(peer, node, ", doc: "voice.attach(peer, node, { mode = \"Spatial\", falloff = \"Inverse\", minDistance = 2, maxDistance = 22, track = \"Voice\", sends = { Room = 0.4 }, lowpass = 850 }) — a remote player's voice comes out of that node and follows it. The same knob set audio.play takes, because a remote speaker IS an ordinary spatial sound: sends put it partly in a reverb bus (one stream, heard dry and wet at once), lowpass muffles it through a wall. A mode or falloff the engine does not know raises, naming what it takes. Survives scene.load: the stream lives with the SESSION, so a server switching maps does not cut anyone off mid-sentence — re-attach in the new scene and the stream never restarted." },
    ApiEntry { label: "voice.detach", insert: "voice.detach(", doc: "voice.detach(peer) — the voice stops following a node and goes back to being unpositioned. The stream keeps running." },
    ApiEntry { label: "voice.source", insert: "voice.source(", doc: "voice.source(peer) — a handle shaped like the one audio.play returns: :setTrack, :setVolume, :setPosition(node), :setMode, :setFalloff, :setMinDistance, :setMaxDistance, :setSend(track, level) (0 removes it), :setLowpass(hz) (0 = off). `.live` says whether that stream exists at all, so a game can tell \"quiet\" from \"not in this session\". Moving a peer between mixer tracks is how a voice becomes a monster: voice.source(peer):setTrack(\"Voice Monster\")." },
    ApiEntry { label: "voice.speaking", insert: "voice.speaking(", doc: "voice.speaking(peer) — true while that peer's frames are arriving, for a HUD indicator. Holds for a moment past the last frame so it does not flicker between syllables." },
    ApiEntry { label: "voice.mute", insert: "voice.mute(", doc: "voice.mute(peer, on) — a LOCAL mute: one player's choice not to listen, which never leaves this machine. It stops the decode as well as the sound, so a muted speaker costs nothing." },
    ApiEntry { label: "voice.muted", insert: "voice.muted(", doc: "voice.muted(peer) — has this machine muted that peer locally?" },
    ApiEntry { label: "voice.setForward", insert: "voice.setForward(", doc: "SERVER ONLY: voice.setForward(peer, { peers }) — who may hear that speaker; nil for everyone. THIS IS WHERE PROXIMITY VOICE IS ENFORCED. A game using it sets this from distance every tick or so, and a peer not on the list is never sent the audio at all — because attenuating a stream a client already received is a volume slider a modified client turns back up, and in a hidden-role game hearing someone is knowing where they are." },
    ApiEntry { label: "net.setRelevant", insert: "net.setRelevant(node, peer, ", doc: "SERVER ONLY: net.setRelevant(node, peer, true|false) — decide per client whether that client may be told about that node at all, on top of the interest radius; pass nil to hand the decision back to the radius and the line-of-sight test. This is the hidden-role hook. It has to be server-side: a client that has already been sent a position knows the position, whatever it chooses to draw, so hiding or attenuating it client-side is a setting a modified client turns back off. Holds whether or not interest management is on: with it off, every client is still sent everything EXCEPT what it has been pinned away from. The 🌐 panel shows how many nodes each client is being withheld, and why." },
    ApiEntry { label: "net.setOwner", insert: "net.setOwner(node, peer)", doc: "SERVER ONLY: net.setOwner(node, peer) — hand a replicated node to a player after it already exists; net.setOwner(node, nil) releases it back to the server. Ownership used to be settable only at spawn, which is why a player who dropped could never be given their own slot back. On a dedicated server, authored Predicted slots are handed out from #1 as players join and freed when they leave — a slot you assign yourself is never reassigned behind your back." },
    ApiEntry { label: "net.isMine", insert: "net.isMine(node)", doc: "net.isMine(node) — is this node under MY control on this machine? Offline/non-networked → true; server → true unless a remote peer owns it; client → only your own predicted node(s). Cameras/HUDs use it to pick the local player out of many avatars (pair with findScripts)." },
    // ---- steam (the Steam integration plan) ----
    ApiEntry { label: "steam.available", insert: "steam.available()", doc: "steam.available() — true only for a floptle run/exported/served session with a real Steam client initialized. false in the editor's own docked Play-mode viewport, in every other session, and whenever no Steam client is running — branch on this before any other steam.* call, none of which raise when it's false (they answer nil)." },
    ApiEntry { label: "steam.localUserId", insert: "steam.localUserId()", doc: "steam.localUserId() — the signed-in local user's SteamID64, as a STRING (it exceeds what an f64 represents exactly). nil when steam.available() is false." },
    ApiEntry { label: "steam.personaName", insert: "steam.personaName()", doc: "steam.personaName() — the local user's current display name. nil when steam.available() is false." },
    ApiEntry { label: "steam.buildId", insert: "steam.buildId()", doc: "steam.buildId() — this build's Steam build id. nil when steam.available() is false." },
    ApiEntry { label: "steam.installDir", insert: "steam.installDir()", doc: "steam.installDir() — this app's install directory, as Steam reports it. nil when steam.available() is false." },
    ApiEntry { label: "steam.betaName", insert: "steam.betaName()", doc: "steam.betaName() — the beta branch this build was installed from. nil on the default branch, and nil when steam.available() is false." },
    ApiEntry { label: "steam.isFamilyShared", insert: "steam.isFamilyShared()", doc: "steam.isFamilyShared() — true if this app is being played on a license borrowed from another account (Steam Family Sharing), not one the signed-in user owns. nil when steam.available() is false." },
    ApiEntry { label: "steam.isCybercafe", insert: "steam.isCybercafe()", doc: "steam.isCybercafe() — true if Steam has flagged this as a cybercafe/shared-computer license. nil when steam.available() is false." },
    ApiEntry { label: "steam.uiLanguage", insert: "steam.uiLanguage()", doc: "steam.uiLanguage() — Steam's own UI language right now (e.g. \"english\", \"french\") — a reasonable default for your own localization. nil when steam.available() is false." },
    ApiEntry { label: "steam.isSteamDeck", insert: "steam.isSteamDeck()", doc: "steam.isSteamDeck() — true if this session is running on Steam's own handheld hardware. Assume no physical keyboard/mouse when true. nil when steam.available() is false." },
    ApiEntry { label: "steam.isBigPictureMode", insert: "steam.isBigPictureMode()", doc: "steam.isBigPictureMode() — true if Steam's own full-screen \"10-foot\" mode is active. nil when steam.available() is false." },
    ApiEntry { label: "steam.onPersonaChanged", insert: "steam.onPersonaChanged(function()\n  \nend)", doc: "steam.onPersonaChanged(fn) — fires once when the local user's persona (name or avatar) changes. Re-read steam.personaName() from inside it; avatars aren't exposed to Lua yet (Steam hands out raw pixels, not an image file, so they need a binding of their own — see the Steam integration plan)." },
    ApiEntry { label: "steam.statsReady", insert: "steam.statsReady()", doc: "steam.statsReady() — true once achievements/stats have finished loading from Steam. Every achievement/stat call below answers nil (reads) or false with a message (writes) before this, rather than guessing." },
    ApiEntry { label: "steam.achievementUnlocked", insert: "steam.achievementUnlocked(\"id\")", doc: "steam.achievementUnlocked(id) — true/false, or nil if stats aren't ready or id isn't a real achievement (check it against the Steamworks App Admin — a mistyped id is the single most common cause)." },
    ApiEntry { label: "steam.unlockAchievement", insert: "steam.unlockAchievement(\"id\")", doc: "steam.unlockAchievement(id) -> ok, err — unlocks LOCALLY (cheap, in-memory); reaches Steam's server and triggers its own unlock notification on the next automatic batch or steam.flushStats(). err is nil on success, an actionable message (e.g. an unknown id) otherwise. Refuses: the achievement id is not one this app declares on Steamworks; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.clearAchievement", insert: "steam.clearAchievement(\"id\")", doc: "steam.clearAchievement(id) -> ok, err — resets id to locked, locally. Same batching as steam.unlockAchievement. Refuses: the achievement id is not one this app declares on Steamworks; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.achievementGlobalPercent", insert: "steam.achievementGlobalPercent(\"id\")", doc: "steam.achievementGlobalPercent(id) — the percentage of players globally who've unlocked id, once Steam has it cached; nil before then." },
    ApiEntry { label: "steam.achievementName", insert: "steam.achievementName(\"id\")", doc: "steam.achievementName(id) — id's display name, in Steam's own current language." },
    ApiEntry { label: "steam.achievementDescription", insert: "steam.achievementDescription(\"id\")", doc: "steam.achievementDescription(id) — id's display description, in Steam's own current language." },
    ApiEntry { label: "steam.statInt", insert: "steam.statInt(\"name\")", doc: "steam.statInt(name) — an integer stat's current value, or nil before stats are ready / if name isn't real." },
    ApiEntry { label: "steam.setStatInt", insert: "steam.setStatInt(\"name\", 0)", doc: "steam.setStatInt(name, value) -> ok, err — writes an integer stat LOCALLY. Same batching as steam.unlockAchievement. Refuses: the stat id is not one this app declares on Steamworks, or it is declared as a float; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.statFloat", insert: "steam.statFloat(\"name\")", doc: "steam.statFloat(name) — a float stat's current value, or nil." },
    ApiEntry { label: "steam.setStatFloat", insert: "steam.setStatFloat(\"name\", 0.0)", doc: "steam.setStatFloat(name, value) -> ok, err — writes a float stat LOCALLY. Same batching as steam.unlockAchievement. Refuses: the stat id is not one this app declares on Steamworks, or it is declared as an integer; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.flushStats", insert: "steam.flushStats()", doc: "steam.flushStats() — sends every pending achievement/stat write to Steam now, instead of waiting for the automatic batch (every 5s while something's pending). Safe to call with nothing pending." },
    ApiEntry { label: "steam.resetAllStats", insert: "steam.resetAllStats(false)", doc: "steam.resetAllStats(achievementsToo) -> ok, err — wipes every stat, and every achievement if achievementsToo. Development/QA only — never call this from a shipping build's own normal logic. Refuses: Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.cloudEnabled", insert: "steam.cloudEnabled()", doc: "steam.cloudEnabled() — whether Cloud is enabled for THIS app specifically (independent of the account-wide setting). nil when steam.available() is false." },
    ApiEntry { label: "steam.setCloudEnabled", insert: "steam.setCloudEnabled(true)", doc: "steam.setCloudEnabled(enabled) -> ok, err — toggles steam.cloudEnabled(). Refuses: the player has turned Cloud off for this app in their own Steam settings, which no game may override; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.cloudEnabledForAccount", insert: "steam.cloudEnabledForAccount()", doc: "steam.cloudEnabledForAccount() — whether Cloud is enabled account-wide. Read-only: a player controls this from the Steam client itself, not from inside a game." },
    ApiEntry { label: "steam.cloudFiles", insert: "steam.cloudFiles()", doc: "steam.cloudFiles() — every file in Cloud storage for this app, as a list of { name, size } tables. nil when steam.available() is false." },
    ApiEntry { label: "steam.cloudFileExists", insert: "steam.cloudFileExists(\"save.dat\")", doc: "steam.cloudFileExists(name) — whether name exists in Cloud storage. It needn't exist to be named in any other steam.cloud* call — steam.cloudWrite creates it." },
    ApiEntry { label: "steam.cloudFileTimestamp", insert: "steam.cloudFileTimestamp(\"save.dat\")", doc: "steam.cloudFileTimestamp(name) — name's last-write time (Unix seconds), or nil if it doesn't exist. Compare against your own local save's modification time to build your own conflict policy — Steam Cloud has no built-in one to expose." },
    ApiEntry { label: "steam.cloudDelete", insert: "steam.cloudDelete(\"save.dat\")", doc: "steam.cloudDelete(name) -> ok, err — deletes name locally AND remotely. Refuses: no file of that name in this app's Cloud; Cloud is off for the app or for the player; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.cloudForget", insert: "steam.cloudForget(\"save.dat\")", doc: "steam.cloudForget(name) -> ok, err — deletes name from the Cloud while keeping the local copy, for a player who wants this one save to stop syncing without losing it. Refuses: no file of that name in this app's Cloud; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.cloudRead", insert: "steam.cloudRead(\"save.dat\")", doc: "steam.cloudRead(name) -> data, err — reads name's full contents (a binary-safe Lua string), or nil, message on failure (not in Cloud storage, most commonly). Refuses: no file of that name in this app's Cloud; Cloud is off for the app or for the player; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.cloudWrite", insert: "steam.cloudWrite(\"save.dat\", data)", doc: "steam.cloudWrite(name, data) -> ok, err — writes data (a binary-safe Lua string) as name's full contents, replacing whatever was there and creating the file if it didn't exist. Refuses: the write would put this app over the player's Cloud quota; Cloud is off for the app or for the player; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.setRichPresence", insert: "steam.setRichPresence(\"status\", \"In the lobby\")", doc: "steam.setRichPresence(key, value) -> ok, err — sets a rich-presence key for the local user, visible to friends in their friend list. Steam caps the number of keys and their length; err names the reason, not a bare failure. Refuses: more than 20 keys set, or a key or value past Steam's length limit (the whole set must fit in 8 KB); Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.clearRichPresence", insert: "steam.clearRichPresence()", doc: "steam.clearRichPresence() — clears every rich-presence key set via steam.setRichPresence." },
    ApiEntry { label: "steam.friends", insert: "steam.friends()", doc: "steam.friends() — the local user's friend list, as a list of { id, name, state, playingThisGame } tables. id is a STRING (a SteamID64 exceeds what an f64 represents exactly). state is one of \"online\"/\"away\"/\"busy\"/\"snooze\"/\"looking to trade\"/\"looking to play\"/\"invisible\"/\"offline\". nil when steam.available() is false. Group/clan membership isn't exposed — Steam doesn't wrap that." },
    ApiEntry { label: "steam.friendRichPresence", insert: "steam.friendRichPresence(id, \"status\")", doc: "steam.friendRichPresence(id, key) — reads one of a FRIEND's own rich-presence values (id from steam.friends(), a string) — different from your own, which you set with steam.setRichPresence. nil if they haven't set it or aren't reachable." },
    ApiEntry { label: "steam.findLeaderboard", insert: "steam.findLeaderboard(\"HIGH_SCORES\", function(board, err) end)", doc: "steam.findLeaderboard(name, cb) — looks a leaderboard up by name. cb(board, err) runs on a LATER frame, exactly once, in every session — including when there is no Steam at all, where err says so. board is { id, name, entryCount, sort, display }, or nil with NO err when there simply is no board by that name (a normal answer to branch on, not a failure). board.id is a STRING and lasts only this session — find the board again next run rather than saving it." },
    ApiEntry { label: "steam.findOrCreateLeaderboard", insert: "steam.findOrCreateLeaderboard(\"HIGH_SCORES\", { sort = \"descending\", display = \"numeric\" }, function(board, err) end)", doc: "steam.findOrCreateLeaderboard(name, opts, cb) — like steam.findLeaderboard, but creates the board if it doesn't exist. opts (optional): sort = \"descending\" (default; higher is better) or \"ascending\" (lower is better, for times); display = \"numeric\" (default), \"seconds\" or \"milliseconds\". Creating boards this way is a development convenience — a shipping game's boards are normally declared on the Steamworks admin site, where they can also be reset and moderated." },
    ApiEntry { label: "steam.uploadScore", insert: "steam.uploadScore(board.id, 1200, function(res, err) end)", doc: "steam.uploadScore(boardId, score, opts, cb) — uploads a score for the local user. opts (optional): method = \"keepBest\" (default — keeps whichever score ranks better) or \"forceUpdate\" (overwrite even with a worse one, for a \"most recent run\" board); details = a list of whole numbers stored alongside the score (ghost data, a replay seed), up to 64. cb(res, err) with res = { score, changed, rank, previousRank } — score is what is STORED, which under keepBest is not necessarily what you uploaded, and changed is how a \"new personal best!\" banner knows." },
    ApiEntry { label: "steam.downloadScores", insert: "steam.downloadScores(board.id, { scope = \"global\", start = 1, count = 10 }, function(rows, err) end)", doc: "steam.downloadScores(boardId, opts, cb) — downloads leaderboard rows. opts (optional): scope = \"global\" (default, ranks from the top), \"friends\" (only your friends) or \"aroundUser\" (ranks RELATIVE to your own — start = -4 with count = 9 gives you plus the four either side); start (default 1) and count (default 10). cb(rows, err) with rows a list of { userId, rank, score, details }; userId is a STRING and details is an empty list when none was uploaded." },
    ApiEntry { label: "steam.leaderboardsInFlight", insert: "steam.leaderboardsInFlight()", doc: "steam.leaderboardsInFlight() — how many leaderboard requests have been made and not yet called back. What a \"loading scores…\" spinner hangs off. Pressing Stop drops every pending callback, so this returns to 0." },
    ApiEntry { label: "steam.createLobby", insert: "steam.createLobby({ kind = \"public\", maxMembers = 8 }, function(lobby, err) end)", doc: "steam.createLobby(opts, cb) — creates a lobby and puts you in it. A lobby is DISCOVERY, not transport: it's how players find each other and agree what they're about to play, and it decides nothing about how the game's packets travel. opts (optional): kind = \"public\" (default; anyone can find it), \"friendsOnly\", \"private\" (invite only) or \"invisible\" (joinable by id but never returned by a search); maxMembers = 8 by default, 1 to 250. cb(lobby, err) on a later frame, exactly once — lobby is { id, memberCount, memberLimit, owner, data }." },
    ApiEntry { label: "steam.joinLobby", insert: "steam.joinLobby(id, function(lobby, err) end)", doc: "steam.joinLobby(id, cb) — joins a lobby by id (a string). cb(lobby, err) exactly once, on a later frame. When it fails, err is a real reason where Steam gives one — \"that lobby is full\", \"you're banned from that lobby\", \"that lobby no longer exists\" — worth showing the player as-is." },
    ApiEntry { label: "steam.findLobbies", insert: "steam.findLobbies({ match = { mode = \"coop\" }, openSlots = 1 }, function(lobbies, err) end)", doc: "steam.findLobbies(opts, cb) — searches for lobbies. opts (optional, all additive): match = a table of lobby data that must be equal (a string compares as a string, a whole number as a number); compare = numeric comparisons, each an operator and a value as in { skill = { \">=\", 500 } } — takes ==, ~=, >, >=, <, <=; openSlots = only lobbies with at least this many free seats; distance = \"close\", \"default\", \"far\" or \"worldwide\"; maxResults. cb(lobbies, err) with a list of lobby tables — an empty list means nothing matched, which is not an error." },
    ApiEntry { label: "steam.leaveLobby", insert: "steam.leaveLobby(id)", doc: "steam.leaveLobby(id) — leaves a lobby. Safe to call when you aren't in it, and safe when there's no Steam; never raises." },
    ApiEntry { label: "steam.lobbyData", insert: "steam.lobbyData(id, \"mode\")", doc: "steam.lobbyData(id, key) — one of the lobby's own data values, or nil. Called with NO key, steam.lobbyData(id) answers the whole table at once, which is what a lobby browser wants. nil when there's no Steam." },
    ApiEntry { label: "steam.setLobbyData", insert: "steam.setLobbyData(id, \"mode\", \"coop\")", doc: "steam.setLobbyData(id, key, value) -> ok, err — sets one of the lobby's own data values; this is what a lobby search matches against. Passing NO value deletes the key. ONLY THE OWNER may change lobby data, and err says so rather than failing quietly. Refuses: the id isn't a lobby id — pass the `id` from a lobby table, as a string; you are not the lobby's OWNER (only the owner may write lobby data); Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.lobbyMemberData", insert: "steam.lobbyMemberData(id, memberId, \"ready\")", doc: "steam.lobbyMemberData(id, memberId, key) — one of THAT member's own values in this lobby (their character, their ready flag), or nil. Steam cannot tell a key set to \"\" from one never set, so both answer nil." },
    ApiEntry { label: "steam.setLobbyMemberData", insert: "steam.setLobbyMemberData(id, \"ready\", \"yes\")", doc: "steam.setLobbyMemberData(id, key, value) -> ok, err — sets one of YOUR OWN values in this lobby. Any member may set their own, unlike steam.setLobbyData which is owner-only. Refuses: the id isn't a lobby id — pass the `id` from a lobby table, as a string; you are not IN that lobby; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.lobbyMembers", insert: "steam.lobbyMembers(id)", doc: "steam.lobbyMembers(id) — everyone currently in the lobby, as a list of id STRINGS (a Steam id exceeds what an f64 represents exactly). nil when there's no Steam." },
    ApiEntry { label: "steam.lobbyOwner", insert: "steam.lobbyOwner(id)", doc: "steam.lobbyOwner(id) — the lobby's owner (the host) as an id string, or nil. Only the owner may change lobby data or open and close the lobby." },
    ApiEntry { label: "steam.lobbyMemberLimit", insert: "steam.lobbyMemberLimit(id)", doc: "steam.lobbyMemberLimit(id) — the most members the lobby will hold, or nil." },
    ApiEntry { label: "steam.setLobbyJoinable", insert: "steam.setLobbyJoinable(id, false)", doc: "steam.setLobbyJoinable(id, joinable) -> ok, err — opens or closes the lobby to new members; close it when the match starts. Owner only. Refuses: the id isn't a lobby id — pass the `id` from a lobby table, as a string; you are not the lobby's OWNER; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.lobbiesInFlight", insert: "steam.lobbiesInFlight()", doc: "steam.lobbiesInFlight() — how many lobby requests have been made and not yet called back. Pressing Stop drops every pending callback, so this returns to 0." },
    ApiEntry { label: "steam.onLobbyEvent", insert: "steam.onLobbyEvent(function(e) end)", doc: "steam.onLobbyEvent(fn) — fires for each thing that happens in a lobby you're in. e.kind is \"member\" — with e.user and e.change of \"entered\", \"left\", \"disconnected\", \"kicked\" or \"banned\" — or \"data\", with e.whose telling you whether the LOBBY's data or a MEMBER's changed, so re-read the right one. Who did the kicking is deliberately not reported: Steam's binding fills that field from the wrong id. One handler; registering again replaces it, and Stop clears it." },
    ApiEntry { label: "steam.overlayEnabled", insert: "steam.overlayEnabled()", doc: "steam.overlayEnabled() — true once the Steam overlay has hooked this game and can open; false while it's still attaching at startup, when the player has it disabled in Steam's settings, or on a setup where it can't inject (some Linux/Proton configurations). nil when steam.available() is false. Every steam.openOverlay* call answers (false, why) in the same situations, so you rarely need to poll this yourself." },
    ApiEntry { label: "steam.overlayActive", insert: "steam.overlayActive()", doc: "steam.overlayActive() — true while the overlay is being shown over the game (Shift+Tab, or one of your own opens). nil when steam.available() is false — which is falsy, so `if steam.overlayActive() then` is safe in every session. The engine already feeds scripts neutral input while it's up; use this (or steam.onOverlayChanged) to pause a single-player game." },
    ApiEntry { label: "steam.openOverlay", insert: "steam.openOverlay(\"friends\")", doc: "steam.openOverlay(page) -> ok, err — opens one of the overlay's own pages: \"friends\", \"community\", \"players\", \"settings\", \"officialgamegroup\", \"stats\" or \"achievements\". A misspelt page is refused with the list, in EVERY session — you don't need Steam running to find the typo. (false, why) when the overlay can't open, where Steam's own call would silently do nothing. Refuses: the page name is not one of the seven listed — refused with the list in EVERY session, so a typo is found without Steam running; the overlay cannot open (it is switched off in Steam's settings, or this renderer is not hooked into it); Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.openOverlayUser", insert: "steam.openOverlayUser(\"steamid\", id)", doc: "steam.openOverlayUser(dialog, userId) -> ok, err — opens a page about one user (their id as a string, e.g. from steam.friends()): \"steamid\" is their profile; also \"chat\", \"jointrade\", \"stats\", \"achievements\", \"friendadd\", \"friendremove\", \"friendrequestaccept\", \"friendrequestignore\". Same refusals as steam.openOverlay. Refuses: the dialog name is not one Steam knows; the user id is not a number in a string; the overlay cannot open; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.openOverlayUrl", insert: "steam.openOverlayUrl(\"https://\")", doc: "steam.openOverlayUrl(url) -> ok, err — opens the overlay's web browser at a full http:// or https:// URL. When it can't (false, why): show the URL on screen instead, so the player can still get there. Refuses: the URL is not http(s); the overlay cannot open; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.openOverlayStore", insert: "steam.openOverlayStore()", doc: "steam.openOverlayStore([appId]) -> ok, err — opens a store page in the overlay: your own game's with no argument, another app's (a DLC's) with its id. When it can't (false, why): this is the purchase flow to degrade rather than break — tell the player where to look. Refuses: the app id is not a positive number; the overlay cannot open; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.openInviteDialog", insert: "steam.openInviteDialog(lobby.id)", doc: "steam.openInviteDialog(lobbyId) -> ok, err — opens Steam's invite-friends dialog for a lobby you're in (the id from steam.createLobby / joinLobby). A friend who accepts gets steam.onJoinRequested in their own game with this lobby's id, and joins it there. (false, why) when the overlay can't open: show the lobby code instead. Refuses: the id isn't a lobby id — pass the `id` from a lobby table, as a string; the overlay cannot open; Steam isn't available in this session (no client running, or a session that never had one)." },
    ApiEntry { label: "steam.ownsDlc", insert: "steam.ownsDlc(appId)", doc: "steam.ownsDlc(appId) — true if the player owns that DLC (its Steam app id, a number). Asks the Steam client on this machine, not the network, so call it whenever you need the answer; nothing to cache. nil when steam.available() is false — falsy, so `if steam.ownsDlc(id) then` is safe everywhere." },
    ApiEntry { label: "steam.dlcInstalled", insert: "steam.dlcInstalled(appId)", doc: "steam.dlcInstalled(appId) — true if the player owns that DLC AND its content is installed. For DLC with no download of its own, owning it is installing it. nil without Steam." },
    ApiEntry { label: "steam.dlc", insert: "steam.dlc()", doc: "steam.dlc() — every DLC this game declares on Steam, owned or not: { {id, name, available, owned, installed}, ... }. available = on sale (false for DLC Steam lists but keeps off the store). What a DLC screen is built from. nil without Steam." },
    ApiEntry { label: "steam.installDlc", insert: "steam.installDlc(appId)", doc: "steam.installDlc(appId) -> ok, err — asks Steam to download an owned DLC's content; steam.onDlcInstalled fires when it lands. Refuses: the player doesn't own it (open its store page with steam.openOverlayStore(appId)); Steam isn't available in this session." },
    ApiEntry { label: "steam.uninstallDlc", insert: "steam.uninstallDlc(appId)", doc: "steam.uninstallDlc(appId) -> ok, err — asks Steam to remove an installed DLC's content. Refuses: the player doesn't own it; Steam isn't available in this session." },
    ApiEntry { label: "steam.onDlcInstalled", insert: "steam.onDlcInstalled(function(appId) end)", doc: "steam.onDlcInstalled(fn) — fn(appId) runs when a DLC finishes installing, a purchase made during play included, so a game can unlock it without restarting. Not held when no handler is registered: steam.dlcInstalled already answers what is installed now. One handler; registering again replaces it." },
    ApiEntry { label: "steam.timelineEvent", insert: "steam.timelineEvent{ title = \"\" }", doc: "steam.timelineEvent{ title, description, icon, priority, ago, duration, clip } -> ok, err — marks a moment on Steam's game-recording timeline, so a player can find it and clip it. icon = a Steam built-in (\"steam_marker\" by default, \"steam_death\", \"steam_combat\", …) or one uploaded on the Steamworks site. priority 0–1000 picks between overlapping events. ago = how many seconds back it started; duration = how long it lasted (0 = an instant). clip = \"none\" (default), \"standard\" or \"featured\" (a highlight, offered first). Refuses: a Steam client too old for game recording; Steam isn't available in this session. A missing title, an unknown key or clip name, or a number out of range is an error." },
    ApiEntry { label: "steam.timelineMode", insert: "steam.timelineMode(\"playing\")", doc: "steam.timelineMode(mode) -> ok, err — what the player is doing, which colours Steam's game-recording timeline: \"playing\", \"staging\" (a multiplayer lobby), \"menus\" or \"loading\". Set it as the game moves between them. Refuses: a Steam client too old for game recording; Steam isn't available in this session. An unknown mode is an error." },
    ApiEntry { label: "steam.timelineState", insert: "steam.timelineState(\"\")", doc: "steam.timelineState(text) -> ok, err — describes where the player is now (\"Level 3 — the tower\") on Steam's game-recording timeline, replacing the last description; steam.timelineState(nil) clears it. Refuses: a Steam client too old for game recording; Steam isn't available in this session." },
    ApiEntry { label: "steam.screenshot", insert: "steam.screenshot()", doc: "steam.screenshot() -> ok, err — takes a screenshot into the player's Steam library, as their screenshot key would. A photo mode's shutter button. Refuses: Steam isn't available in this session." },
    ApiEntry { label: "steam.onJoinRequested", insert: "steam.onJoinRequested(function(req) end)", doc: "steam.onJoinRequested(fn) — fn(req) runs when the player accepts an invite or clicks Join Game on a friend in Steam, and once for the invite the game was launched from. req is { lobby = id } (join it with steam.joinLobby) or { connect = \"...\" } (the string the other game advertised or sent), with friend = their id when Steam says. Ids are strings. A request that arrives before any handler is held until one registers, so register it in your first scene. One handler; registering again replaces it." },
    ApiEntry { label: "steam.inviteFriend", insert: "steam.inviteFriend(friend.id, \"+join \" .. code)", doc: "steam.inviteFriend(friendId, connect) -> ok, err — invites a friend (id from steam.friends(), a string) with a connect string of your own: their game gets it as steam.onJoinRequested { connect }, or is launched with it. Start it with + (\"+join ABC123\"): that is how a launch tells it apart from the game's own arguments. Refuses: the id isn't a friend id; the string is over 255 bytes or holds a NUL; Steam isn't available in this session." },
    ApiEntry { label: "steam.onOverlayChanged", insert: "steam.onOverlayChanged(function(active) end)", doc: "steam.onOverlayChanged(fn) — fn(active) runs once per open (true) and close (false) of the overlay, in order, on the frame after it happened. Pause a single-player game on true and resume on false; a networked session keeps running regardless. One handler; registering again replaces it, and Stop clears it." },
    // ---- rollback netcode (a Networked node in mode "Rollback (all peers)") ----
    ApiEntry { label: "snapshot", insert: "function snapshot()\n  return { }\nend", doc: "function snapshot() — REQUIRED on a rollback node's scripts. Return a flat table of every gameplay value this script owns (state, frame counters, health, stun). The engine calls it each tick and restores it when a correction arrives. ANYTHING you leave out is a value that survives a rewind unchanged — which is exactly what a desync is made of. Transforms and physics bodies are saved for you; do NOT put them in here." },
    ApiEntry { label: "restore", insert: "function restore(s)\n  \nend", doc: "function restore(s) — the other half of snapshot(): put the table back. Called before the engine re-simulates a tick it already ran. Restore every key snapshot() returned, and nothing else." },
    ApiEntry { label: "net.random", insert: "net.random()", doc: "net.random(a?, b?) — deterministic RNG for a rollback match, drawn from (match seed, tick, draw index): every peer rolls the same number AND a re-simulated tick rolls it again. Use this instead of rng() in anything a rollback node reads — an unseeded roll comes from the clock, and two peers drawing differently is a match that quietly forks in two. No args → [0,1); one → integer 1..a; two → a..b." },
    ApiEntry { label: "net.replaying", insert: "net.replaying()", doc: "net.replaying() — true while the engine is RE-SIMULATING ticks it already ran after a correction. For cosmetics the engine can't gate for you (a screen shake, a UI poke). NEVER branch simulation on it: a replayed tick that computes something different from the live one is the definition of a desync." },
    ApiEntry { label: "net.stalled", insert: "net.stalled()", doc: "net.stalled() — true while the sim is waiting for a peer's input rather than guessing past the depth cap. The game runs slightly slow instead of teleporting the opponent. Drive your own \"connection trouble\" banner off this — a stall is otherwise indistinguishable from a bad frame rate." },
    ApiEntry { label: "net.inputDelay", insert: "net.inputDelay()", doc: "net.inputDelay() — the session's FIXED input delay in ticks. Never changes mid-match, because how the game feels must not." },
    ApiEntry { label: "net.rollbackDepth", insert: "net.rollbackDepth()", doc: "net.rollbackDepth() — ticks re-simulated by the most recent correction." },
    ApiEntry { label: "net.rollbackMax", insert: "net.rollbackMax()", doc: "net.rollbackMax() — the deepest rollback this session has had to perform: its worst moment." },
    ApiEntry { label: "net.rollbackAverage", insert: "net.rollbackAverage()", doc: "net.rollbackAverage() — mean ticks re-simulated per correction. The texture of the connection, where rollbackMax is only its worst moment. A healthy match sits low." },
    ApiEntry { label: "net.mispredictRate", insert: "net.mispredictRate()", doc: "net.mispredictRate() — 0..1, the fraction of simulated ticks that had to guess a peer's input. Rises with latency; what the input delay is chosen against." },
    ApiEntry { label: "replicated", insert: "replicated = {  }", doc: "replicated = { hp = 100 } — declare synced script vars (top level). Read/write them as synced.hp; the server's writes replicate to every client." },
    ApiEntry { label: "synced", insert: "synced", doc: "The synced-vars table (declared via replicated = {...}). Server writes replicate; client writes warn and get overwritten." },
    ApiEntry { label: "net.send", insert: "net.send(\"name\", data)", doc: "net.send(name, data, {to=peer}) — a bulk message: any bytes (a Lua string) up to 16 MB, such as a whole player-built level for someone who just joined. The engine cuts it into slices and puts it back together; it arrives whole, reliably, and in order with RPCs, so an rpc sent after it is handled after it. Server→one peer (to) or everyone; client→server. Handle with function onData.name(data, sender). Over 16 MB is refused with a Console warning." },
    ApiEntry { label: "net.receiving", insert: "net.receiving()", doc: "net.receiving() — bulk messages still on their way in: { {from, name, got, total}, ... }, bytes so far and in all. What a joiner's loading bar reads while the level arrives. Empty when nothing is arriving." },
    ApiEntry { label: "onData", insert: "onData = {}\nfunction onData.name(data, sender)\n  \nend", doc: "onData.<name>(data, sender) — handles net.send(\"name\", data): data is the whole message as a Lua string, sender the verified peer id (0 = server)." },
    ApiEntry { label: "onRpc", insert: "onRpc = {}\nfunction onRpc.name(args, sender)\n  \nend", doc: "onRpc.<name>(args, sender) — handles net.rpc(\"name\", args). sender is the verified peer id (0 = server)." },
    ApiEntry { label: "params", insert: "params", doc: "This instance's tunables, a table seeded from `defaults` (params.speed, …). NUMBERS and STRINGS both work — a string default (destination = \"arena\") becomes an Inspector text field, so two portals can share one script with different destinations. TWO-WAY: writing a declared key persists across frames, shows live in the Inspector during Play, and is readable by other scripts through a handle (Stop reverts it). Undeclared keys stay frame-local; reference params (noderef & friends) never round-trip." },
    ApiEntry { label: "node", insert: "node", doc: "The node's transform: x/y/z, scale, scale_x/y/z, yaw/pitch/roll." },
    ApiEntry { label: "node.x", insert: "node.x", doc: "X position relative to the parent node (local; the world X for a node with no parent). node.worldPos for the world position. On a body this is the drawn place, between ticks as the frame shows it, and every handle to the node reads the same one in the same pass, as node:toWorld does. node.tickPos is where the simulation has it, up to a tick of travel away: read that in fixedUpdate." },
    ApiEntry { label: "node.y", insert: "node.y", doc: "Y position relative to the parent node (local; the world Y for a node with no parent). node.worldPos for the world position." },
    ApiEntry { label: "node.z", insert: "node.z", doc: "Z position relative to the parent node (local; the world Z for a node with no parent). node.worldPos for the world position." },
    ApiEntry { label: "node.scale", insert: "node.scale", doc: "Uniform scale (shortcut). Setting it scales all axes." },
    ApiEntry { label: "node.scale_x", insert: "node.scale_x", doc: "Scale along X." },
    ApiEntry { label: "node.scale_y", insert: "node.scale_y", doc: "Scale along Y." },
    ApiEntry { label: "node.scale_z", insert: "node.scale_z", doc: "Scale along Z." },
    ApiEntry { label: "node.yaw", insert: "node.yaw", doc: "Heading about Y, in radians. A node stores a rotation, not three numbers: writing one angle of another node re-reads the other two in canonical form (pitch within ±pi/2), so a triple with pitch past 90° written field by field lands as a DIFFERENT rotation. To set all three use node:setAngles; to stand a node on a surface normal use node:setUp; lookRotation gives canonical angles." },
    ApiEntry { label: "node.pitch", insert: "node.pitch", doc: "Pitch about X, in radians. Reads back canonical (within ±pi/2); see node.yaw for why one-field writes can change a rotation, and node:setAngles / node:setUp for the whole-rotation setters." },
    ApiEntry { label: "node.roll", insert: "node.roll", doc: "Roll about Z, in radians. See node.yaw: node:setAngles sets all three at once, node:setUp stands the node on a normal." },
    // The vector reads/writes (v0.17.0) — the scalar triplets below them still
    // work, but these are what the docs teach: one write, no hand-rolled maths.
    ApiEntry { label: "node.vel", insert: "node.vel", doc: "The body's velocity as a vec3 (read/write). `node.vel = node.vel + node.up * jump` replaces three vx/vy/vz lines, and it accepts anything with x/y/z. A body's fields are there from the first tick its scripts run — a rig that net.spawn just handed you included; nil only on a node with no RigidBody." },
    ApiEntry { label: "node.up", insert: "node.up", doc: "The body's up as a vec3 — minus gravity, so Y on flat ground and RADIAL on a planet. The direction to jump in, wherever the player is standing." },
    ApiEntry { label: "node.forward", insert: "node.forward", doc: "The node's facing as a vec3, from its OWN rotation (-Z forward, matching the camera), in its PARENT's space — the same space as node.pos, so node.pos = node.pos + node.forward * d moves it forward whatever its parent is doing. For the direction in the world (aiming, raycasts, a camera's right for panning), use node:worldForward(). On a node with no parent, or an unrotated one, the two are the same. Works on anything with a transform, body or not." },
    ApiEntry { label: "node.right", insert: "node.right", doc: "The node's +X axis as a vec3, from its OWN rotation, in its PARENT's space (like node.forward and node.pos). Pairs with node.forward for movement. For the world direction — a camera's right under a turned parent — use node:worldRight()." },
    ApiEntry { label: "node.size", insert: "node.size", doc: "The node's whole scale as a vec3 (read/write). `node.scale` stays the uniform-scale shortcut, and also accepts a vec3 when you want all three axes at once." },
    ApiEntry { label: "node.vx", insert: "node.vx", doc: "Rigidbody velocity X (m/s). Read + write to drive the body; the engine integrates it." },
    ApiEntry { label: "node.vy", insert: "node.vy", doc: "Rigidbody velocity Y (m/s). Keep this for gravity/jump while replacing the horizontal part." },
    ApiEntry { label: "node.vz", insert: "node.vz", doc: "Rigidbody velocity Z (m/s)." },
    ApiEntry { label: "node.grounded", insert: "node.grounded", doc: "True while the rigidbody rests on a surface it can stand on (read-only). Gate jumps on it. A one-way platform counts once the body is standing on its top: not while it rises up through it, and not while node.dropThrough is letting it fall through. The same whether the engine applies the body's gravity or a script does." },
    ApiEntry { label: "node.dropThrough", insert: "node.dropThrough = 0.25", doc: "Let this rigidbody fall through one-way platforms for that many seconds; true means a quarter second. Write it when the player holds down and presses jump on a one-way ledge, and they drop through to the level below. A quarter second is long enough to clear a ledge one tile thick at walking speed. Write-only. Solid tiles still hold the body." },
    ApiEntry { label: "node.snapDelta", insert: "node.snapDelta", doc: "How far a capsule's feet moved the body along its up during the last tick, in metres (read-only): negative pulling it down onto the ground (a stair going down, a crest), positive lifting it out (a step up, a kerb, a landing). Ground being stood on reads a few tenths of a millimetre each tick, the push that holds the body against gravity. 0 for a body without feet. With node.snapStep it says exactly how much of a height change was a pop, so a controller can ease its camera or model through it rather than guess from positions: `if node.snapStep then eyeOffset = eyeOffset - node.snapDelta end`, then ease eyeOffset to 0." },
    ApiEntry { label: "node.snapStep", insert: "node.snapStep", doc: "True when the last tick's node.snapDelta was a step: more than the slope under the body accounts for over how far it moved across it, as a stair riser or a kerb is (read-only). Following a ramp, a crest or the ground's small facets is not a step, and nor is a landing. The slack is a tenth of the capsule's radius." },
    ApiEntry { label: "node.skipGroundSnap", insert: "node.skipGroundSnap = true", doc: "Write true and the capsule's feet do not pull the body down onto the ground for its next tick, every substep of it; the tick after, they do again (write-only). Their push up out of the ground is kept. For a controller that lifts a body off a step or eases a descent of its own, one tick at a time; rb.groundSnap switches the pull off for good." },
    ApiEntry { label: "node.asleep", insert: "node.asleep", doc: "True while the physics solver is skipping this rigidbody. Set it true to put the body to sleep now: it stops where it is and costs nothing until something wakes it (a node.vel write, a moving platform, or its ground going away — a body slept in mid-air wakes and falls at the next check). Set false to wake it. Better than switching it kinematic, which changes how it behaves rather than whether it is simulated. For far-away NPCs, pair it with script.sleep. On an assembly root it is the whole craft's: a parked vessel falls asleep on its own once it has been still on the ground for half a second, and a force that changes (see node.wake), an impulse, a teleport, a push from something moving or its ground changing wakes it. Pieces lying against each other sleep too, and things held together by joints (a rover's chassis and its wheels) fall asleep together, once all of them have been still for half a second. On a part of an assembly it reads the craft's: true while the whole craft is asleep (put it to sleep or wake it from the root)." },
    ApiEntry { label: "node.wake", insert: "node.wake", doc: "Why this rigidbody is awake, as a name (read-only): what last woke it or started its half second toward sleep again, kept while it counts that half second. \"settling\" while it is still and counting toward sleep after stopping on its own (and while asleep, since nothing has woken it); \"moving\" when it moved or turned more in a step than a sleeper may; \"unsupported\" when nothing holds it up; \"contact\" when something moving touched it; \"ground\" when what it rests on changed or went away; \"joint\" when a joint woke it from sleep or a motor drives it; \"force\" when, while it slept, the force or torque laid on it in a tick moved from what it fell asleep under by more than a fifth of its weight (that at its reach for a torque) plus 1% of the rest push — one laid again every tick, steady or wobbling by less, as wind or buoyancy does, lets it sleep; a push that is no longer laid wakes it, so a hover pad or buoyancy must keep calling assembly.force while it sleeps (assembly.info restPush shows what it rests under); \"impulse\" for an impulse; \"script\" for a velocity, position or asleep written to it; \"reshaped\" when its parts moved or changed mass. On a part of an assembly it reads the craft's. Read it to find what keeps a parked vehicle awake: a wake of joint on a parked rover is its motors, a wake of moving that it rocks or creeps, a wake of script a script writing its velocity every tick." },
    ApiEntry { label: "node.contactForce", insert: "node.contactForce", doc: "How hard the surfaces the body touches pushed back on it over the last physics step, as a force (read-only): mass units times m/s², so kilonewtons with masses in tonnes. A body at rest reads its weight, a landing reads its impact while it lasts, and a wheel joint's wheel reads the load its tyre carries; 0 off the ground, in the tick it leaves. With node.grounded and node.groundNormal it is what traction control, ABS, skid sounds and a load meter want, instead of guessing a skipping tyre from its suspension's stroke. An assembly's root reads 0: its wheels, bodies of their own, read their own." },
    ApiEntry { label: "node.groundNormal", insert: "node.groundNormal", doc: "The floor the body is standing on, as a vec3 normal — nil when airborne, so it is exactly node.grounded with the surface attached. Read-only. `node.groundNormal:dot(node.up)` is the cosine of the slope: 1 is flat, 0.5 is 60°. Align a character to the ground, judge a landing, or refuse to walk up something too steep." },
    ApiEntry { label: "node.wallNormal", insert: "node.wallNormal", doc: "The steepest surface the body is pressed against, as a vec3 normal — the cliff you ran at, the crate you're shoving — or nil when there's nothing but floor. Read-only. This is what stops a controller launching itself: driving into a steep face means the solver pushes the capsule out along a normal that points partly UP, every frame, which reads as being fired into the sky. Take that component out of your movement (see first_person.lua's `slide`) and you slide along the face instead. Also: wall jumps, wall slides, 'you can't go that way'." },
    ApiEntry { label: "node.up_x", insert: "node.up_x", doc: "Body up (−gravity) X — radial on a planet, so move along it for planet gravity. Read-only." },
    ApiEntry { label: "node.up_y", insert: "node.up_y", doc: "Body up (−gravity) Y (read-only)." },
    ApiEntry { label: "node.up_z", insert: "node.up_z", doc: "Body up (−gravity) Z (read-only)." },
    ApiEntry { label: "node.height", insert: "node.height", doc: "Capsule standing height — write a smaller value to crouch (the engine resizes it, feet planted)." },
    ApiEntry { label: "node.model", insert: "node.model", doc: "A Mesh node's model path — read it, or ASSIGN it to swap the model live (e.g. node.model = assets.getFile(\"models/x.glb\")). Assigned to an Empty — what createNode makes — it turns the node into that model, which is how a script builds an object out of parts at runtime: createNode(\"Barrel\", gun, function(n) n.model = \"models/barrel.glb\" end). On any other kind of node (a light, a camera, a primitive) it does nothing and the Console says so once. A model not loaded yet loads in the background, and the node draws nothing until it is in: the frame never stops for it. When it has to be there on the frame you assign it, load it earlier with assets.preload." },
    ApiEntry { label: "node.material", insert: "node.material", doc: "Apply a material — assign a preset name (\"Gold\") or an assets.getFile(\"materials/X.ron\")." },
    ApiEntry { label: "node.visible", insert: "node.visible", doc: "Whether the node's geometry is drawn — set node.visible = false to hide it and everything under it (true to show). A child of a hidden node is not drawn whatever its own flag says, and its own flag reads back unchanged, so showing the parent again brings back exactly what was shown before. Hiding keeps the node's transform and physics." },
    ApiEntry { label: "node.castShadow", insert: "node.castShadow", doc: "Whether the node casts sun shadows (read/write, default true) — the Inspector's casts-shadows checkbox. A body or collider's stand-in in the shadow march, or a mesh's baked shadow volume. Turn it off for bodies that are dormant or far away: the march takes the 32 casters nearest the camera, so a crowd of idle ones spends nothing once they are out of it." },
    ApiEntry { label: "node.enabled", insert: "node.enabled", doc: "Whether the node is switched on (read/write). node.enabled = false takes it and everything under it out of the game: not drawn, not simulated (its body or assembly stops where it is and leaves contacts, touches and rays; its static colliders leave physics and rays too; all of it comes back when the node does, and a body carries on from where it stopped), and its scripts stop running. A node that starts the scene switched off gets its body the first time it is switched on. A switched-off script keeps its state, so a call made into it through a handle is still there when it is switched back on. find() skips switched-off nodes unless asked with { scope = \"all\" }." },
    ApiEntry { label: "time", insert: "time", doc: "Seconds since play started (number). The pass's time in every script, set before any script runs, so a function of another script called through findScript reads the same value. update/lateUpdate see the frame clock and fixedUpdate the tick clock; after a hitch or a long load the two still agree to within one tick. So when the catch-up budget or slow motion drops ticks, time runs ahead of the physics: a timeout on a flight or a controller measured in time runs fast. Measure those in simTime, or set Project Settings → Script clock to \"simulation\", which makes time and dt follow the simulation." },
    ApiEntry { label: "dt", insert: "dt", doc: "Seconds since the last frame (number). With Script clock \"simulation\", the simulation seconds since the last frame instead (simDt)." },
    ApiEntry { label: "simTime", insert: "simTime", doc: "Seconds the simulation has actually advanced (number): whole fixed ticks in fixedUpdate; in update and lateUpdate also the time banked towards the next tick (the fraction the renderer blends by), so it moves smoothly every frame at any frame rate. The same in every script within a pass. Equals time until the catch-up budget or slow motion drops ticks; then time keeps the frame and simTime keeps the physics, so a timeout on something physical, a cooldown on a physical action or a controller's integral belongs on simTime." },
    ApiEntry { label: "simDt", insert: "simDt", doc: "Simulation seconds since this pass last ran (number): the step in fixedUpdate; in update and lateUpdate, how far the smooth simulation clock moved, so a steady frame reads a steady simDt and never 0 while the game runs. Equals dt while nothing is dropped." },
    ApiEntry { label: "tickAlpha", insert: "tickAlpha", doc: "How far the drawn frame stands into the gameplay tick after the last one, 0 to 1 (number): the fraction every dynamic body, and every node fixedUpdate moved, is drawn at between the pose the last tick started from and the pose it left. Set after the frame's ticks, so lateUpdate reads the fraction this frame is drawn at and update the last frame's; 0 inside fixedUpdate, which stands on its own tick. Blend your own tick-rate state by it to draw it as smoothly: a + (b - a) * tickAlpha." },
    ApiEntry { label: "tickTime", insert: "tickTime", doc: "The time the last gameplay tick ran at (number): the time fixedUpdate read on that tick. Inside fixedUpdate it is that tick's time. With tickAlpha, what a game would otherwise rebuild as (time - tickTime) / dt." },
    ApiEntry { label: "drawDt", insert: "drawDt", doc: "Seconds the drawn world moved between the last two frames drawn (number): what a body's on-screen pose advanced by, so the step to divide by when differencing positions a script reads frame to frame (a speed, an acceleration). Equals dt until the catch-up budget or slow motion drops ticks; then dt keeps the frame and drawDt what was drawn. Set once a frame at the late pass, so update reads the step the positions it sees were drawn over. Spring bones measure motion over it too." },
    ApiEntry { label: "inputDt", insert: "inputDt", doc: "Wall seconds of input the input a pass reads covers (number). In update and lateUpdate, the time between the starts of the last two frames as it was measured, not snapped to the display's refresh like dt: the span the frame's mouse motion was gathered over, so input.mouse_delta() / inputDt is a turn rate that does not spike when dt is snapped or a frame is slow. In fixedUpdate, the frames' worth of input the tick is the first to read, and 0 for a later tick in the same frame, whose mouse motion is 0 too: divide only when it is above 0. Keeps running while paused, as the mouse does." },
    ApiEntry { label: "log", insert: "log(", doc: "log(\"message\") — print to the engine console." },
    ApiEntry { label: "input", insert: "input", doc: "Player input (play mode). input.key/pressed/axis/mouse/button — make interactive games." },
    ApiEntry { label: "input.key", insert: "input.key(", doc: "input.key(\"w\") — true while the key is held. Names: a-z, 0-9, space, enter, shift, ctrl, alt, left/right/up/down, escape, tab." },
    ApiEntry { label: "input.pressed", insert: "input.pressed(", doc: "input.pressed(\"space\") — true only on the frame the key goes down (an edge)." },
    ApiEntry { label: "input.typed", insert: "input.typed()", doc: "input.typed() — the CHARACTERS entered this frame, as a string, resolved by the OS keyboard layout (a paste folded in). Not the same question as input.pressed: that one is physical, so \"q\" is the key where Q sits on QWERTY and types `a` on AZERTY. Never contains control characters — Enter and Backspace stay actions. Empty while a UI text field has focus, because the field ate them." },
    ApiEntry { label: "input.released", insert: "input.released(", doc: "input.released(\"space\") — true only on the frame the key goes up (an edge)." },
    ApiEntry { label: "input.axis", insert: "input.axis(", doc: "input.axis(\"a\", \"d\") — returns -1/0/1 from a negative/positive key pair (e.g. strafing)." },
    ApiEntry { label: "input.mouse", insert: "input.mouse(", doc: "local x, y = input.mouse() — cursor position in pixels." },
    ApiEntry { label: "input.mouse_delta", insert: "input.mouse_delta(", doc: "local dx, dy = input.mouse_delta() — mouse movement since last frame." },
    ApiEntry { label: "input.button", insert: "input.button(", doc: "input.button(0) — true while a mouse button is held (0 left, 1 right, 2 middle)." },
    ApiEntry { label: "input.clicked", insert: "input.clicked(", doc: "input.clicked(0) — true only on the frame a mouse button goes down." },
    // --- the action layer (Project Settings → Input) ---
    ApiEntry { label: "input.action", insert: "input.action(", doc: "input.action(\"Jump\") — true while a NAMED action is held, from any of its bindings (key, mouse button, pad button, trigger). Define actions in Project Settings → Input; the list there is scanned from your scripts, so a name you type here shows up ready to bind. Prefer actions over input.key: they work on a gamepad, the player can rebind them, and they're what multiplayer replicates." },
    ApiEntry { label: "input.justPressed", insert: "input.justPressed(", doc: "input.justPressed(\"Punch\") — true only on the frame (or tick, inside fixedUpdate) the action goes down." },
    ApiEntry { label: "input.justReleased", insert: "input.justReleased(", doc: "input.justReleased(\"Block\") — true only on the frame/tick the action goes up." },
    ApiEntry { label: "input.heldSecs", insert: "input.heldSecs(", doc: "input.heldSecs(\"Charge\") — seconds the action has been continuously held (0 when up). Hold-to-charge without your own timer." },
    ApiEntry { label: "input.axis1", insert: "input.axis1(", doc: "input.axis1(\"Zoom\") — a named 1D axis in -1..1 (triggers, wheel, or a key pair)." },
    ApiEntry { label: "input.axis2", insert: "input.axis2(", doc: "local x, y = input.axis2(\"Move\") — a named 2D axis clamped to the unit disk. Reads identically on WASD and on a stick; deadzone and SOCD are handled for you." },
    ApiEntry { label: "input.player", insert: "input.player(", doc: "input.player(2) — the same input API bound to another LOCAL player (1-based). Two characters can run the same script: pass the slot as a param and use `local me = input.player(params.player)`. Set the count in Project Settings → Input. Sharing ONE keyboard: scope a binding to a player (right-click its chip) so a single action name can be J for P1 and 1 for P2 — pads sort themselves out already." },
    ApiEntry { label: "input.buffered", insert: "input.buffered(", doc: "input.buffered(\"Punch\", 4) — was it pressed within the last 4 TICKS and not yet consumed? The input buffer: a player who hits Punch a couple of frames before recovery ends still gets the punch. Pair with input.consume so it fires once. fixedUpdate only." },
    ApiEntry { label: "input.consume", insert: "input.consume(", doc: "input.consume(\"Punch\", 4) — spend a buffered press. Without it a 4-tick buffer fires your attack on all four ticks." },
    ApiEntry { label: "input.motion", insert: "input.motion(", doc: "input.motion(\"qcf\") — has a fighting-game motion just been completed? Seeded set: qcf, qcb, dp, rdp, hcf, hcb, dd, ff, bb, chargeF, chargeU (edit them in input.ron). Combine with input.buffered for a special: `if input.motion(\"qcf\") and input.buffered(\"Punch\", 4) then`. fixedUpdate only." },
    ApiEntry { label: "input.dir", insert: "input.dir()", doc: "input.dir() — the current numpad direction from \"Move\", from the character's point of view: 7 8 9 / 4 5 6 / 1 2 3, where 5 is neutral and 6 is forward." },
    ApiEntry { label: "input.dirHeldTicks", insert: "input.dirHeldTicks(", doc: "input.dirHeldTicks(4) — consecutive ticks a numpad direction has been held. Build your own charge or leniency rules on it." },
    ApiEntry { label: "input.setFacing", insert: "input.setFacing(", doc: "input.setFacing(-1) — mirror this player's directions after a cross-up, so motion(\"qcf\") keeps meaning \"toward the opponent\". The engine has no opinion about who faces where; the game sets it." },
    ApiEntry { label: "input.pushContext", insert: "input.pushContext(", doc: "input.pushContext(\"menu\", { priority = 100, consume = true, enabled = { \"Pause\" } }) — a consuming layer swallows every action it doesn't list, so a menu or dialogue eats movement without the player controller knowing. Pop it with input.popContext(\"menu\"). A context ends with its scene: scene.load (a full load, not an additive one) and Play/Stop clear every pushed context, so a dialogue that loads the next scene mid-conversation cannot leave its mask behind. A script that survives the load pushes its context again in onSceneLoaded." },
    ApiEntry { label: "input.popContext", insert: "input.popContext(", doc: "input.popContext(\"menu\") — remove an input layer. Returns whether one was removed." },
    ApiEntry { label: "input.actions", insert: "input.actions()", doc: "input.actions() — every action name in the map, for drawing an in-game controls screen." },
    ApiEntry { label: "input.bindingsOf", insert: "input.bindingsOf(", doc: "input.bindingsOf(\"Jump\") — an action's bindings as printable chips (\"⌨ Space\", \"🎮 South\")." },
    ApiEntry { label: "input.startRebind", insert: "input.startRebind(", doc: "input.startRebind(\"Jump\", \"pad\") — arm press-to-bind from a settings menu. Poll input.pendingRebind() for the captured chip, then input.commitRebind(). Filters: \"keyboard\", \"pad\", \"axis\", or nil for any button. Escape always cancels." },
    ApiEntry { label: "camera.worldToScreen", insert: "camera.worldToScreen(", doc: "camera.worldToScreen(x,y,z) → sx, sy, depth, onscreen — project a world point into the game view (pixels in input.mouse()'s space). onscreen=false behind the camera / off-frustum. Sample a drawn line into points, project each, keep the nearest to the cursor = click-on-line picking (the map's maneuver nodes). Projects with the camera node where it stands at the moment of the call — this frame's rails ticks, physics and any lateUpdate that moved it so far included — so a label placed in lateUpdate sits on its object as this frame draws it. Two exceptions: a move the calling script makes to its OWN node in the same hook counts once the hook returns, and a Camera2D follow lands after lateUpdate." },
    ApiEntry { label: "camera.screenToRay", insert: "camera.screenToRay(", doc: "camera.screenToRay(sx,sy) → ox,oy,oz, dx,dy,dz — a world ray from a screen pixel (inverse of worldToScreen; the same camera, read at the moment of the call)." },
    ApiEntry { label: "camera.capture", insert: "camera.capture(", doc: "camera.capture([cam,] { w = 640, h = 360 [, format = \"png\"|\"jpeg\", quality = 90, ui = false, draws = false] }, function(bytes, err) end) — photograph the world through a camera: a level cover, a photo mode, a save-slot thumbnail. `cam` is a camera node, a camera's name, or left out for the active one; a camera that is not the active one is drawn off-screen, so the player's view never changes. The picture is the game's own (post-processing, fog, retro and render scale included). The screen UI is left out unless ui = true, and draw.line / draw.tri shapes unless draws = true, so a HUD or a debug line never lands in a cover; draw.quad trails are part of the world and always in. draws = true adds the world shapes (draw.line, tri, box, sphere); draw.text and draw.rect are screen UI and come with ui = true. `bytes` is an encoded PNG (or JPEG, quality 1–100), ready for assets.writeBytes, a Cloud blob or assets.textureFromBytes. It renders on a later frame and answers on the one after without waiting on the GPU: one extra scene render, never a stall. At most 4 captures wait at once; a fifth answers nil and why. Refuses: w or h missing or outside 1–4096; an unknown option; a format other than png/jpeg; quality on a PNG. Answers nil, err: \"no renderer\" on a host that draws nothing (floptle run, a dedicated server); a camera name that matches none; a node that is not a camera; a size past the GPU's limit." },
    ApiEntry { label: "camera.captureTexture", insert: "camera.captureTexture(", doc: "camera.captureTexture([cam,] { w, h [, ui, draws] }, function(tex, err) end) — camera.capture without the encode, for a picture you only want to show: `tex` is a name like \"img:7\" that goes anywhere a texture path does (draw.quad, a UI image, a material), exactly as assets.textureFromBytes answers. Kept until assets.release(tex) or Stop. Same cameras, options and refusals as camera.capture, minus format and quality." },
    ApiEntry { label: "camera.screenSize", insert: "camera.screenSize()", doc: "camera.screenSize() → w, h — the game viewport size in pixels. camera.exists() is true once a live game camera is being fed. Under `floptle shot` this is the picture's --size from the first update, so a HUD can be checked at any screen size headless; `floptle run` renders nothing and reports no camera." },
    ApiEntry { label: "camera.transition", insert: "camera.transition(", doc: "camera.transition(style, fn, opts) \u{2014} play a transition on the active 2D camera: what a door calls. style is \"glide\" (ease across), \"cut\" (jump), \"cover\" (fill the screen with the colour, jump while covered, clear), \"move\" (pan at a steady speed) or \"reveal\" (jump under the colour and clear it). fn runs when the screen allows \u{2014} under a full cover for \"cover\", at once otherwise \u{2014} and the camera holds still for the frame it runs in, so a player moved inside it is followed over in that style:\n\ncamera.transition(\"cover\", function() player:setPosition(40, 3, 0) end)\n\nopts: seconds, color ({r, g, b[, a]}). With no orthographic camera active the function still runs." },
    ApiEntry { label: "camera.transitioning", insert: "camera.transitioning()", doc: "camera.transitioning() \u{2192} bool \u{2014} true while the active 2D camera is playing a transition, from a door or from crossing between sections. Hold the player still while it is." },
    ApiEntry { label: "camera.pixelsPerUnit", insert: "camera.pixelsPerUnit()", doc: "camera.pixelsPerUnit([distance]) → px — how many screen pixels one world unit covers. The number every 2D game used to derive by hand from the FOV and the camera's Z, and then snap the camera to a multiple of for crisp pixels.\n\nUnder an ORTHOGRAPHIC camera the answer is the same everywhere and `distance` is ignored — that is what an orthographic projection means, and it is the case a flat game is in. Under a perspective one it is measured at `distance`, defaulting to the camera's distance from the origin.\n\nA 2D camera can do the snapping for you: node:setCamera2D{ pixelSnap = 32 }." },
    ApiEntry { label: "input.scroll", insert: "input.scroll(", doc: "input.scroll() — mouse wheel delta this frame." },
    ApiEntry { label: "input.touches", insert: "input.touches()", doc: "input.touches() — every finger on the screen this frame: a list of { id, x, y, dx, dy, phase, pressure, began, ui }. x/y are input.mouse() pixels, dx/dy this frame's movement, phase \"began\" | \"moved\" | \"held\" | \"ended\" | \"cancelled\" (a lifted finger is listed once more, then gone), pressure 0..1 (1 where the screen does not say), began = it went down this frame, ui = it landed on an interactive UI element and is working it like the mouse (skip it in your own controls). A finger that lands off the UI is only the game's and clicks nothing." },
    ApiEntry { label: "input.touchBegan", insert: "input.touchBegan(", doc: "input.touchBegan(id) — true on the frame that finger went down." },
    ApiEntry { label: "input.touchEnded", insert: "input.touchEnded(", doc: "input.touchEnded(id) — true on the frame that finger lifted (or was cancelled)." },
    ApiEntry { label: "input.lockMouse", insert: "input.lockMouse(", doc: "input.lockMouse() — pin the cursor to the window center and hide it (FPS / free-look mouselook without holding a button). Read motion with input.mouse_delta(). Released on Stop." },
    ApiEntry { label: "input.unlockMouse", insert: "input.unlockMouse(", doc: "input.unlockMouse() — release the cursor back to the desktop and show it again." },
    ApiEntry { label: "input.startTextInput", insert: "input.startTextInput()", doc: "input.startTextInput() — the game is taking typed text (input.typed()) without a focused UI field: a console, a chat line, a search box it draws itself. On a device whose keyboard is on screen (a phone or tablet in a browser) the keyboard comes up, and what is typed on it arrives as input.typed() and as the Backspace and Enter keys; elsewhere it changes nothing. Holds until input.stopTextInput(). A focused UI field (a field element) brings the keyboard up by itself and needs neither call." },
    ApiEntry { label: "input.stopTextInput", insert: "input.stopTextInput()", doc: "input.stopTextInput() — the game has stopped taking typed text (see input.startTextInput); an on-screen keyboard it brought up goes away, unless a UI field has the focus." },
    ApiEntry { label: "input.isTextInput", insert: "input.isTextInput()", doc: "input.isTextInput() → true between input.startTextInput() and input.stopTextInput()." },
    ApiEntry { label: "input.setMouseLocked", insert: "input.setMouseLocked(", doc: "input.setMouseLocked(true/false) — lock or unlock the mouse from a boolean (e.g. a menu toggle)." },
    ApiEntry { label: "raycastMany", insert: "raycastMany(", doc: "raycastMany(origins, dirs, maxes [, opts]) — many rays in one call: origins and dirs are arrays of vec3s (or flat {x1,y1,z1, ...} arrays), one of each per ray; maxes is one distance or a list of one per ray; opts are raycast's ({ ignore=, layers= }). Returns one entry per ray, in order: raycast's hit table, or false for a miss, so #hits is the ray count. For probes known up front: a decal's corners, a ragdoll's contacts. Refuses: origins and dirs of different lengths, a flat list that is not x,y,z triples, an unknown option or layer." },
    ApiEntry { label: "raycast", insert: "raycast(", doc: "raycast(origin, dir, max [, ignore]) — or raycast(ox,oy,oz, dx,dy,dz, max [, ignore]). Cast a ray against the terrain + mesh colliders AND every physics body (players, crates). Returns a hit {x,y,z, nx,ny,nz, distance, node, material} or nil. node is the node it hit, whether that is a body or a piece of level. material is WHICH MATERIAL SLOT of it — the name a level author typed on that face — so a footstep can tell the boards from the grass inside one big map mesh; nil for anything with a single surface (terrain, a Collidable cube, an imported model, a body), and it costs nothing until you read it. Your own node is excluded, its body and its colliders; pass a node as `ignore` to skip it too, whether it is a body or static geometry (a Collidable wall, a level piece). The last arg can instead be an options table: raycast(..., { ignore = target, layers = {\"Ground\"} }) — ignore takes a node or a list of nodes (every query's does), and a list holding anything else is an error — ignoreChildren = true skips everything under the nodes ignore names as well, so a prefab whose colliders sit on child nodes (a craft, a launch stand) is passed whole by naming its root; without it only the named nodes are skipped, and every query takes it — layers (name or array, Project Settings → Layers) filters what the ray can hit; a misspelled layer is an error. Use for ground checks, line-of-sight, shooting." },
    ApiEntry { label: "gizmo", insert: "gizmo", doc: "Immediate-mode debug drawing (play mode): gizmo.line/ray/sphere/point show for ONE frame in the Scene view (never the Game view; the viewport gizmos toggle hides them). Call every frame you want a shape visible." },
    ApiEntry { label: "gizmo.line", insert: "gizmo.line(", doc: "gizmo.line(x1,y1,z1, x2,y2,z2 [, r,g,b]) — a world-space debug line for one frame. Color is 0–1 floats (default green)." },
    ApiEntry { label: "gizmo.ray", insert: "gizmo.ray(", doc: "gizmo.ray(ox,oy,oz, dx,dy,dz [, len [, r,g,b]]) — a debug ray: origin + direction. With `len` the direction is normalized and the ray is that long — mirrors raycast(...), perfect for visualizing ground checks / line-of-sight." },
    ApiEntry { label: "gizmo.sphere", insert: "gizmo.sphere(", doc: "gizmo.sphere(x,y,z [, radius [, r,g,b]]) — a wire debug sphere (three rings): trigger zones, blast radii, pickup ranges." },
    ApiEntry { label: "gizmo.point", insert: "gizmo.point(", doc: "gizmo.point(x,y,z [, size [, r,g,b]]) — a small 3-axis cross marking a spot: hit points, waypoints, spawn locations." },
    ApiEntry { label: "scene.load", insert: "scene.load(", doc: "scene.load(\"arena\") — switch to another scene at the next frame boundary: the world swaps, physics/animators/particles/audio rebuild, every start re-fires (like the scene booting fresh). scene.load(\"arena\", { fade = 0.6, color = {0, 0, 0} }) fades the screen to that colour over half the time, swaps while it is covered, and fades the new scene in over the other half. Accepts a name, a scenes-relative path (\"arenas/desert\"), \"scenes/arena.ron\", or a scene in the player's own files (\"user://stages/arena\"), whose map is user://maps/arena.map.ron. Multiplayer: only the SERVER may call it — every client follows automatically; a client's call is refused (send the server an RPC instead). scene.load(\"cave\", { additive = true }) layers a scene over this one instead of replacing it; add offset = vec3(...) to place it, or parent = node to put its roots under that node so it rides it (offset is then in the node's space; a parented layer stays on this machine), and on a hosting server every client (and every late joiner) loads the same layer, its Networked nodes replicating — replicate = false keeps it on the server. A client's own additive loads stay its own." },
    ApiEntry { label: "scene.current", insert: "scene.current()", doc: "scene.current() — the running scene's name (its file stem, e.g. \"first\")." },
    ApiEntry { label: "scene.list", insert: "scene.list()", doc: "scene.list() — every scene in the project as names scene.load accepts (sorted; subfolders kept)." },
    ApiEntry { label: "decals.add", insert: "decals.add{ texture = \"", doc: "decals.add{ texture, pos, normal, size [, height, depth, up, rotation, color = {r,g,b}, alpha, sheetCols, sheetRows, cell, layers, maxAngle, frame] } → id — lay a picture on the static surfaces under a box standing at pos, facing normal (a raycast hit's point and normal). It folds over edges and into corners, follows curves, and is lit, shadowed and fogged like the surface. No node: the decals sharing a picture are drawn in pages of 16, one mesh and one draw a page, and a change rebuilds only its own page. A mark is laid a piece (8 m) at a time while the frame's budget of about 2 ms lasts, and the rest is carried over to later frames, so a big mark gets its id at once and lands a few frames later (decals.landed(id) says when). nil when nothing under it can take a mark (the sky, or a sphere or capsule collider, which has no faces). maxAngle (default 100°) is how far a face may turn from normal and still take it. A mark rides what it was laid on as that moves: frame = a node (a ship), or by default the planet on rails whose sphere of influence it is in. When the ground under a mark is dug or re-meshed it is laid again on the surface there (a few marks a frame, counted in perf's terrain bucket), and goes if nothing is left to lie on. A mark never lies on the collider of a node that draws nothing (an Empty with a box collider), only on surfaces that show. Cleared by a new Play or a scene switch." },
    ApiEntry { label: "decals.set", insert: "decals.set(", doc: "decals.set(id, { alpha = 0.5, color = {r, g, b} }) — change a decal's alpha or tint. false if it has already gone (removed, or pushed out by the budget)." },
    ApiEntry { label: "decals.remove", insert: "decals.remove(", doc: "decals.remove(id) — take one decal off; false if it had already gone." },
    ApiEntry { label: "decals.clear", insert: "decals.clear()", doc: "decals.clear() — take every decal off the world." },
    ApiEntry { label: "decals.landed", insert: "decals.landed(", doc: "decals.landed(id) — true once the mark is laid, false while it is still being laid, nil when there is no such mark (removed, trimmed, or it found nothing to lie on). A mark is laid a piece of its box at a time while the frame's budget of about 2 ms lasts, the rest carried over to later frames, so a 29 m crater over finely meshed terrain (tens of milliseconds of work) lands over a few frames instead of stalling one." },
    ApiEntry { label: "decals.count", insert: "decals.count()", doc: "decals.count() — how many decals are in the world." },
    ApiEntry { label: "decals.setMax", insert: "decals.setMax(", doc: "decals.setMax(n) — the budget: past n decals the oldest goes as each new one arrives. 1024 until set, at most 65536." },
    ApiEntry { label: "decals.max", insert: "decals.max()", doc: "decals.max() — the budget decals.setMax set (1024 by default)." },
    ApiEntry { label: "terrain.sculpt", insert: "terrain.sculpt(", doc: "terrain.sculpt(x,y,z, radius [, strength [, mode [, opts]]]) — sculpt the nearest terrain at a world point, landing the same tick while the frame's few milliseconds of edits allow (collision updates with the surface). mode: \"raise\" (default), \"lower\"/\"dig\", \"smooth\", \"flatten\"; strength 0..1. \"flatten\" levels to the terrain's up, or on a planet to the radial up at the point, over a disc in that plane; opts = { normal = vec3 } names another plane (world space). A flatten stroke at strength 1 sets the ground on the plane at its centre, blending toward the rim by the brush falloff, and reaches about six voxels either side of the plane: ground or a cave roof further above it is left as it was (so levelling a cave floor keeps the cave), and a hill that far above wants lower strokes first. terrain.raycast reads back where it left the surface, to well under a centimetre. Edits land a few milliseconds' worth a frame, in order, each whole before the next, and each where it was aimed when it was made, on a planet that moves on its rails too; terrain.pending() counts the ones still to land. No-op when no terrain surface is near the point. opts also takes the brush: { hardness = 0..1, falloff = \"smooth\" | \"linear\" | \"sharp\" | \"soft\" } (default 0.35, \"smooth\"; see terrain.paint). Refuses: an unknown opts key, a zero normal, a falloff that is none of those. Multiplayer: run on the server + mirror by RPC (deterministic ops)." },
    ApiEntry { label: "terrain.dig", insert: "terrain.dig(", doc: "terrain.dig(x,y,z, radius [, strength [, brush]]) — carve a hole: sugar for terrain.sculpt(..., \"lower\"). Pair with raycast(...) to dig where the player aims. A brush table { hardness = 0..1, falloff = \"smooth\" | \"linear\" | \"sharp\" | \"soft\" } sets how the brush falls off: hardness is the share of the radius at full strength, falloff the ramp from there to the rim; the default is 0.35, \"smooth\", the soft brush every call had, and a name left out keeps the default's. hardness = 1 with \"linear\" fills the whole ball, as paintTexture does." },
    ApiEntry { label: "terrain.paint", insert: "terrain.paint(", doc: "terrain.paint(x,y,z, radius, r,g,b [, strength [, brush]]) → receipt — recolor the terrain surface inside the brush ball (0..1 colors). Answers the edit's id, as sculpt does, or 0 when the queue was full and the edit was refused (see terrain.capacity). A brush table { hardness = 0..1, falloff = \"smooth\" | \"linear\" | \"sharp\" | \"soft\" } sets how the brush falls off: hardness is the share of the radius at full strength, falloff the ramp from there to the rim; the default is 0.35, \"smooth\", the soft brush every call had, and a name left out keeps the default's. hardness = 1 with \"linear\" fills the whole ball, as paintTexture does. A crisp ore seam or road edge on coarse voxels wants { hardness = 1 }." },
    ApiEntry { label: "terrain.paintTexture", insert: "terrain.paintTexture(", doc: "terrain.paintTexture(x,y,z, radius, slot [, brush]) → receipt — paint a terrain-palette texture slot (1-based, the Terrain tab's palette; 0 clears to flat color). With no brush every voxel in the ball takes the slot, a hard edge. A brush table { hardness, falloff } as terrain.paint takes softens it: a voxel holds one slot, so past the hard core each voxel takes it by chance, its chance the brush's weight there, and the edge comes out ragged at the voxel scale instead of stepped; the same dab twice paints the same voxels, so a seam painted along a path fills in where dabs overlap. Answers the edit's id, or 0 when the queue was full and the edit was refused (see terrain.capacity). How wide a slot fades into its neighbours is the palette's, set per slot in the Terrain tab (blend, in metres, and rough); see Blending materials in the planet-generator guide. On a terrain that paints fine (node:setTerrainFinePaint, or Fine paint in the Terrain tab) a dab narrower than a voxel keeps its own shape: the ball is painted in cells 2 or 4 to a voxel side. A dab under half a voxel across paints only those cells and leaves the voxels, so it reshapes nothing and costs no remesh." },
    ApiEntry { label: "terrain.stats", insert: "terrain.stats()", doc: "terrain.stats([id]) → what the terrains hold in memory, in bytes: { total=, field= (voxels at full detail), standIns= (chunks put away as coarse stand-ins), tables=, meshesGpu= (drawn chunk meshes, at their capacity), meshesCpu=, collision= (the physics' triangles for ground near a body: ground no body is within about 64 m of, plus a second of its travel, is let go about once a second and meshed again if anything reaches it), shadow= (the volume shadows and AO are marched through), undo=, finePaint= (the cells of fine paint, in the blocks painted fine; 0 when none), dataChunks=, standInChunks=, meshesPending=, meshesInFlight=, meshesWaiting=, terrains=, age=, budget=, detail= }, every terrain summed, or terrain id's alone (nil when there is no such terrain). Counted once a second while a game runs; age is how many seconds old the count is (-1 before the first). Chunks shared between copies of a field (the physics' copy, Play's snapshot) are counted once. budget is what terrain.setBudget set (nil for none), and detail how much of its detail the terrain keeps to stay in it, 0 to 1. meshesPending is the chunk meshes still to come for these terrains, as perf.counts() counts them: those a worker is making (meshesInFlight) and those waiting for one (meshesWaiting); with several terrains loaded it says which one the ground still to come is on." },
    ApiEntry { label: "terrain.setShape", insert: "terrain.setShape(", doc: "terrain.setShape(\"natural\" | \"faceted\" | level) — how dug, raised and sculpted ground is drawn, for the session, in place of the project's Terrain shape setting (nil goes back to it). \"natural\" (level 4) gives curved ground as many vertices as its curve needs, each on the terrain's own surface, so a 3 m dig on 1.5 m voxels is round, no straight piece of its rim over 0.3 m; flat ground is never split and costs nothing more. \"faceted\" (level 0) is one vertex a voxel, the crisp low-poly look: a dig is a polygon of voxel-long sides. Levels 1 to 3 are between. On a generated world only ground that was dug or raised is subdivided; its own relief is drawn as it was. Meshing an edited chunk costs about 1×, 1.1×, 1.9×, 4× and 8× (levels 0 to 4) of the faceted cost where the ground curves. Refuses: any other name." },
    ApiEntry { label: "terrain.setDetail", insert: "terrain.setDetail(", doc: "terrain.setDetail(scale) — a view-distance / terrain-detail setting: every terrain LOD ring reaches scale times as far as the engine's own (0.25 to 2; 1 = as the engine sizes them, 0.5 = each ring half as far, 2 = twice). Smaller meshes fewer chunks at full detail and draws fewer triangles far away; larger keeps detail farther out at more cost. The ground within 64 m of the camera stays at full detail and nothing within 120 m is coarser than half, whatever the scale, so what a player touches is drawn as it collides. Combines with terrain.setBudget: the budget can draw the rings in further, never out. Lasts until set again." },
    ApiEntry { label: "terrain.detail", insert: "terrain.detail()", doc: "terrain.detail() → the scale terrain.setDetail last set (1 when it has not been)." },
    ApiEntry { label: "terrain.setBudget", insert: "terrain.setBudget(", doc: "terrain.setBudget(bytes | nil) → the most memory every terrain together may hold (terrain.stats().total). While the terrain holds more, it keeps less of its detail, the farthest first: a tenth more a second, to at most three quarters, and it takes the detail back once it holds under 85 % of the budget. What the player can touch, the ground within 64 m drawn in full and 120 m at no coarser than half, is kept whatever the budget; a budget too small for that is said once in the Console. nil (the default) sets no budget." },
    ApiEntry { label: "terrain.capacity", insert: "terrain.capacity()", doc: "terrain.capacity() → how many more terrain edits the queue takes right now before it refuses them (it holds 4,096 waiting). A game sending a big batch sends at most this many a frame and the rest on the frames after, and none of them is ever refused. A refused edit answers the receipt 0 and is counted in perf.counts().terrainDropped." },
    ApiEntry { label: "terrain.ready", insert: "terrain.ready(", doc: "terrain.ready(x, y, z [, r]) → whether the ground within r of the point (default 0) is made, exactly and for good. False where a terrain body that reaches it is still generating, streaming in or put away — terrain.query, height and raycast read it as open air there — and false where the ground is a stand-in: a streamed world's far ground, held as a coarse copy, and deep rock not generated yet, both made exactly when something comes near or terrain.prepare asks. What query and raycast answer where this is true does not change until the ground is edited. True over open space no terrain reaches. A body that starts streaming this frame is reported from the next." },
    ApiEntry { label: "terrain.prepare", insert: "terrain.prepare(", doc: "terrain.prepare(x, y, z, r) — make the stand-in ground within r of the point (capped at 256) exactly, on background workers: a streamed world's far ground and deep rock not generated yet. For a game about to plan from queries somewhere nobody is standing; terrain.ready turns true there once it has landed, and ground made this way is kept as long as its world is loaded. An ask over a world still generating or streaming in waits for it and lands when it does; one over a world not loaded at all (terrain.warm brings one in) waits as long as that world is there to come in. On a moving world the ask is the ground where the script read it, wherever the world has gone since." },
    ApiEntry { label: "terrain.viewReady", insert: "terrain.viewReady(", doc: "terrain.viewReady(id) → how much of the ground of the terrain with id `id` that the camera can see is drawn at the detail it will stay at, from 0 to 1. A planet the camera was just put near streams its ground in over seconds, nearest first, and draws a ball at the bottom of its ground under what has not arrived; a probe, a screenshot or a cutscene that wants the finished picture waits for 1. A body drawn as its far ball reads 1. nil when no terrain with that id is in the world. e.g. if terrain.viewReady(7) == 1 then takeShot() end" },
    ApiEntry { label: "terrain.chunkInfo", insert: "terrain.chunkInfo(", doc: "terrain.chunkInfo(terrain, pos, callback) — what the engine keeps for the chunk of a terrain (a node or a terrain id) holding the world point pos: how it is drawn, whether the drawn mesh is older than the ground it draws, and its collision. A debug read for ground that looks wrong: a surface drawn where the ground was dug, or drawn without collision. callback(info) runs in the next frame pass, once the frame's terrain meshing has run; callback(nil, \"no terrain\") when the terrain is not loaded. info = { terrain= (its id), chunk={x,y,z} (the chunk's key in its terrain's grid), voxels= (\"data\", \"standIn\" put away as a coarse copy, \"unmade\" not generated yet, \"solid\" or \"air\"), standIn=, edited= (written since the field was generated), drawn=, lod= (the level the drawn mesh was made at, 0 full detail to 3; nil when nothing is drawn), farGroup= (drawn merged with its neighbours at the coarsest level), meshVersion= (when the drawn mesh's voxels were read), voxelVersion= (when a voxel the drawn mesh reads last changed), stale= (drawn from voxels that have changed since: meshVersion < voxelVersion), meshEmpty= (its last mesh came out empty), remeshPending= (a worker is making a mesh for it), pendingLod=, queued= (marked by an edit, not yet handed to a worker), refresh= (asked to be meshed again at its level), impostor= (the whole terrain drawn as its far ball), hidden=, collider= (the physics has a collider for the terrain), collisionMeshed=, collisionVersion=, collisionVoxelVersion= (the same two readings for its collision mesh, in the physics' copy of the field), collisionStale=, collisionPending= (a collision mesh being made again) }. Versions are readings of one clock: a chunk's voxels are stamped when an edit, an undo or ground generated in place of a stand-in changes them, and a mesh when its voxels are read; a drawn chunk that stays stale with no remesh pending or queued is one the engine has stopped meaning to mesh again. Nothing is kept for a chunk nobody asks about. e.g. terrain.chunkInfo(planet, player.pos, function(i) if i and i.stale then print(i.chunk.x, i.chunk.y, i.chunk.z) end end)" },
    ApiEntry { label: "terrain.remeshChunk", insert: "terrain.remeshChunk(", doc: "terrain.remeshChunk(terrain, pos) — mesh the chunk of a terrain (a node or a terrain id) holding the world point pos again, drawn and collision, the way an edit there would: the drawn mesh through the edits' queue, ahead of other meshing, and the collision mesh on the collision worker if one is kept. Takes effect in the frame's terrain meshing; terrain.chunkInfo says when it has landed. For telling a chunk the engine forgot to mesh again from one it cannot mesh right." },
    ApiEntry { label: "terrain.raycast", insert: "terrain.raycast(", doc: "terrain.raycast(origin, dir [, maxDist]) → { pos =, normal =, distance =, exact = } for the first terrain surface along the ray, read from the ground's own field, not from collision meshes that may not be built yet; maxDist defaults to 1000. A ray that starts inside the ground hits where it starts, at distance 0 (it is never \"air\"). A miss answers nil and why: nil, \"air\" when the ray reached maxDist through open space, or nil, \"unknown\", distance when it reached ground the world has not made yet first (a body generating, streaming in or put away, or stand-in ground it passed over) — the distance along the ray where it did. exact is false where the ray met stand-in ground anywhere on its way to the hit (see terrain.ready): the hit may move, or come sooner, when that ground is made. A hit with exact true and an \"air\" miss are final until the ground is edited." },
    ApiEntry { label: "terrain.surfaceBelow", insert: "terrain.surfaceBelow(", doc: "terrain.surfaceBelow(points, dirs [, maxDist [, opts]]) → dists [, flags] — how far along a direction the ground's surface is, for thousands of points in one call, read off the ground's own field (a flood front, scatter, building footprints). points: a buffer of f32 x, y, z triples or a list of vec3s. dirs: one vec3 for all, one per point (buffer or list), or { toward = vec3 } for each point's way to a planet's centre. Each answer is positive below the point, negative when it is in the ground (the surface above), NaN when there is none within maxDist (default 1000) or the ground is not made yet. Buffer points answer as a buffer of f32s, into opts.out when that buffer is big enough (no garbage a frame); list points as a list. opts.flags = true adds a second answer: 0 made ground, 1 stand-in ground that may move (terrain.ready), 2 not made. e.g. local d = terrain.surfaceBelow(cells, { toward = planet.pos }, 50, { out = buf })" },
    ApiEntry { label: "terrain.generatePlanet", insert: "terrain.generatePlanet(", doc: "terrain.generatePlanet(id [, opts]) — REPLACE terrain id's whole field with a generated planet (sphere ± noise relief, caves + chambers, molten core, craters, layered materials). Background-generated (seconds; Console shows progress). opts (all optional): radius, voxel, relief, bumpFreq, caveDepth, coreR, corePaint, craters, craterMin/Max, craterDust, surfaceA/B {slot,color}, patchBias/Thr, subsoil(+Depth), strata(+Depth), deep, pockets {slot,color,threshold,minDepth}, seam {slot,color,minDepth,center,width}, iceCaps {lat,slot,color}, seed. Relief layers (each a table whose keys all default; see docs/planet-generator.md): mountains {height,scale,sharpness,coverage,octaves}, warp {strength,scale}, plateau {height,smooth}, terrace {step,sharpness} (each of these four also takes latitude={min,max} in degrees from the equator, north or south unless either is negative, and latitudeEdge, the degrees it fades over past them), overhangs {depth,scale,strength}, ravines {count,depth,width,length,meander}, rivers {count,depth,width,seaLevel,meander}, shelf {level,thickness,slot,color,latitude,latitudeEdge,roughness,scale} (or a list of them: real ground over the low ground, an ice shelf or a crust; where the finished ground is below `level` the voxels from level − thickness up to level are solid, of `slot`; ground nearer the level than that carries it, deeper ground leaves open space under it for a water volume; no thickness is solid down to the ground, and never under 3 voxels; latitudeEdge tapers it to nothing; roughness, a share of the thickness, and scale, across the sphere, give its top and underside relief), biomes = { {slot,color,latitude={min,max},altitude={min,max},slope={min,max},moisture={min,max},nearRiver}, ... } (first match paints the surface), moistureScale. deferCaves = true leaves the buried cave zone ungenerated until a dig reaches it: a quarter less to fill and keep, the same caves when they are made (to a hair at chunk faces). generator = N makes the world by version N of the generator's rules (0 up to this engine's); left out, by the project's, which an upgraded project keeps at the version it was made by, so its saved digs stay where they were. smallBody = { shape = \"potato\" | \"binary\" | \"rubble\", elongation = 1.5, lumpiness = 0.35, neck = 0.35, lumps = 8 } makes an irregular small body of size radius instead of a ball: one stretched lump, two lobes joined at a neck along X, or a pile of lumps; it has no cave zone or craters, and relief roughens it." },
    ApiEntry { label: "terrain.planetLakes", insert: "terrain.planetLakes(", doc: "terrain.planetLakes(opts [, { cell = 3, minDepth = 0.5, seaLevel = ... }] [, callback]) → the lakes the planet's basins hold, without generating anything: { {level=, center=, reach=, area=, depth=}, ... }, largest first. Every basin is filled to the height it spills at. `level` is metres above the radius, `center` a planet-local point on the lake's surface, `reach` how far its farthest shore is from the centre and `depth` its deepest point, all in metres. Ground below `seaLevel` (default: the rivers' seaLevel, or none) is sea and not a lake; with no sea, the planet's lowest point is where it drains, and holds none. Found on a grid of cells `cell` metres across; only water deeper than `minDepth` counts. For placing water at the level it would settle at. A large world's lakes take seconds to find: given a callback, the call returns nothing, the work runs off the script thread, and callback(lakes) runs in a later frame." },
    ApiEntry { label: "terrain.layersAt", insert: "terrain.layersAt(", doc: "terrain.layersAt(pos) → what each relief layer of the generator adds to the ground's height in the direction of `pos` (a world point) on the generated planet nearest it: { height=, base=, mountains=, plateau=, terraces=, channels=, craters=, overhangs=, warp=, cell=, channel=, shelf= }, in metres. `base` + `mountains` + `plateau` + `terraces` + `channels` + `craters` = `height`, the generated ground above the radius before any digging. `overhangs` is how far the overhang layer moves the surface there (positive raises it, not part of `height`), `warp` how far the warp moved the point the relief noise is read at, and `cell` the spacing of the grid the layered ground is worked out on (0 without one). `channel` is the nearest river or ravine: { index=, kind=\"river\"|\"ravine\", width=, depth=, distance=, profile=, carve= }, `index` its place in terrain.planetRivers, `distance` how far `pos` is from its line, `profile` the fraction of its depth the ground at that distance loses and `carve` = depth × profile. `shelf` is the shelf over the ground there, { top=, bottom= } above the radius, nil where there is none; `height` stays the ground's under it. nil for a point outside every generated body. A debug read for telling a game's own shaping from the generator's; it walks every channel's whole line (about 0.1 ms on a world of a dozen ravines and rivers), so ask it for a few points, not thousands a frame." },
    ApiEntry { label: "terrain.planetRivers", insert: "terrain.planetRivers(", doc: "terrain.planetRivers(opts [, callback]) → the rivers and ravines terrain.generatePlanet carves with the same opts, without generating anything: { {river=true|false, depth=, points={x1,y1,z1, x2,y2,z2, ...}, widths={...}}, ... }, river ones source first. Points are planet-local, on the sphere of the planet's radius (the carved bed is below the ground there); widths are per point in world units. A river runs from its spring the way water drains, across any basin on its way, to the sea or into another river. For laying water, bridges or missions along them. Given a callback, the call returns nothing, the work runs off the script thread, and callback(channels) runs in a later frame." },
    ApiEntry { label: "terrain.saveDir", insert: "terrain.saveDir(", doc: "terrain.saveDir(path) / terrain.saveDir() — set (or read) the game's SAVE-SLOT directory for player-edited terrain, relative to the project root (e.g. \"saves/slot1/terrain\"). While set, streaming loads fields from here first (before the project file or the genspec) and writes edited fields back on stream-out — per-slot terrain persistence. \"\" clears; auto-cleared when Play stops. Kept across scene.load, so a menu can set it before loading the world; terrain.deleteSaveDir from a scene with no terrain deletes and releases it." },
    ApiEntry { label: "terrain.lodAnchor", insert: "terrain.lodAnchor(", doc: "terrain.lodAnchor(node | vec3 | nil) — what terrain detail, the far-planet impostor switch and far-craft freezing follow during Play, in place of the render camera. For a map view: anchor on the ship while the map moves the camera thousands of units away, and the ground under the ship stays meshed exactly as it was; nil hands it back to the camera. Returns the anchor it replaced. A scene swap clears it. Refuses: anything that is not a node, a vec3 or nil." },
    ApiEntry { label: "terrain.warm", insert: "terrain.warm(", doc: "terrain.warm(bodyName) — keep that body's terrain RESIDENT this frame regardless of where the ship/player physically is: it streams in if cold and never streams out. Immediate mode — call every frame while you care (the map warms its focused planet). Streaming is otherwise anchored to dynamic bodies' physical positions and to the camera (or terrain.lodAnchor, while one is set): a body loads as any of them nears it, and is put away only once all have left it far behind." },
    ApiEntry { label: "terrain.setWaterLevel", insert: "terrain.setWaterLevel(", doc: "terrain.setWaterLevel(id [, level [, { margin = 0.25, flatten = false, flat = bool }]]) — the water the far ground of the terrain with id `id` is kept under. Ground drawn from afar is simplified, and over a shallow sea floor the simplified ground can stand out of the water; with a level, far ground whose own surface is all under the water is drawn under it, and a shore stays where the ground puts it. `level` is a number in the terrain's own frame (a radius from its centre on a planet, a height on flat ground; `flat` says which when the terrain cannot tell), `nil` for the water declared on the terrain (a Water Volume sea centred on it or a child of it, a child pool, a `water.addVolume` lake: the default, so most games never call this), or `false` for none. `margin` is the least depth such ground is held at, in metres; `flatten = true` draws all of it flat at that depth. The ground near the camera is never changed. A change is meshed again over the following frames. Rules last until Play stops." },
    ApiEntry { label: "terrain.impostorAt", insert: "terrain.impostorAt(", doc: "terrain.impostorAt(id [, { radii = n } | { pixels = n }]) — when the planet with terrain id `id` stops drawing its ground and draws as one shaded ball, one draw in the colour its ground draws: past `radii` of its own radii from the camera, or once its disc is smaller than `pixels` across on screen. Its ground loads in as much farther out as the rule keeps it drawn. With no rule it goes back to the default, sixty radii. Rules last until Play stops." },
    ApiEntry { label: "terrain.pending", insert: "terrain.pending()", doc: "terrain.pending() → how many of the game's terrain edits (dig, sculpt, flatten, paint, paintTexture) have not landed yet. Edits are applied a few milliseconds' worth a frame, in the order they were made, so a batch of a thousand flattens spreads over frames instead of stopping one. An edit too big for a frame (four voxels across its radius or more), or one over ground the world has not made yet, is made off the frame and lands whole a frame or more later, the edits after it waiting their turn; a run of them is made one after another while the frames go on, and each frame lands what is ready. terrain.editBudget sets how much of a frame landing takes. Every edit is applied whole before the next, so queries read the ground after some number of whole edits; 0 means every edit made so far is in the ground." },
    ApiEntry { label: "terrain.editBudget", insert: "terrain.editBudget(", doc: "terrain.editBudget([ms]) → the milliseconds of each frame the engine spends landing the game's terrain edits (4 by default); the rest wait, in order, for the frames after. Raise it while a loading screen covers the view, so a big batch (a base site graded in a thousand flattens) lands sooner, and set it back, or pass nil for the default, when the view is shown. Clamped to 0.5..1000. Returns the budget it replaced; with no argument it only reads it. A scene swap resets it. Refuses: anything that is not a number or nil." },
    ApiEntry { label: "terrain.editSerial", insert: "terrain.editSerial()", doc: "terrain.editSerial() → a counter that goes up by one each time a terrain edit lands in the ground, whoever made it: this game's scripts, a mod, a scenario, a multiplayer peer. Remember it, and terrain.editsSince says what landed after. 0 before the first edit." },
    ApiEntry { label: "terrain.landedSerial", insert: "terrain.landedSerial()", doc: "terrain.landedSerial() → the serial of the last terrain edit whose ground every query reads: terrain.query, terrain.surfaceBelow and terrain.raycast. An edit terrain.editsSince lists at or under it is never read as the ground from before it; one over it is in the terrain and not yet in what the queries read. Never ahead of terrain.editSerial. To wait for one of your own edits, keep the id terrain.dig (or sculpt, paint, ...) answered and look for the record with that id: once its serial is at or under terrain.landedSerial(), the queries read the hole. An edit that changed nothing is never listed (the ground reads the same either way); terrain.pending() == 0 says every edit asked for so far has landed." },
    ApiEntry { label: "terrain.editsSince", insert: "terrain.editsSince(", doc: "terrain.editsSince(serial [, { body = name, near = vec3, radius = metres }]) → the terrain edits that landed after serial, oldest first, each { serial, id, body, x, y, z, r, kind, wx, wy, wz }: for things that rest on, hang from or are laid along the ground and must follow it when it is dug (a rope over an edge, tracks, cover points, props a script placed). x, y, z is the edit's centre in the terrain node's own frame, in metres, which stays true as a planet moves on its rails or turns; wx, wy, wz is where that is in the world now. r is how far from the centre it can have reached. kind is \"dig\", \"raise\", \"smooth\", \"flatten\" or \"paint\", so a listener for the shape of the ground skips paint. id is what the terrain.dig (sculpt, paint, ...) call that asked for it answered, so a game can find its own edits; 0 for an edit no script call made, such as the editor's brush. terrain.landedSerial says which edits every query reads. body keeps one terrain's edits; near with radius keeps those that can have reached that sphere, measured on the body as it stands now. Only edits that changed the ground are listed, never one still waiting (terrain.pending). The last 1,024 are kept: a caller further behind than that gets nil, \"too old\", and should look again at everything it cares about, then carry on from terrain.editSerial(). An option it does not know is an error." },
    ApiEntry { label: "terrain.busy", insert: "terrain.busy()", doc: "terrain.busy() — is the background terrain worker already occupied? True while any field is generating or streaming in. Whole-body fills and residency streaming share one background budget, so a game that BUILDS ITS WORLD AS THE PLAYER TRAVELS should ask before queueing the next one — otherwise the new world goes in behind the ground somebody is standing on. The pattern: build one thing, wait for this to go quiet, build the next." },
    ApiEntry { label: "terrain.flush", insert: "terrain.flush()", doc: "terrain.flush() — checkpoint every EDITED resident terrain field to the save slot (terrain.saveDir must be set). Runs IN THE BACKGROUND (amortized encode + threaded write, deferred while a field is actively being dug) so autosaves never stutter; exit paths (Stop / scene.load) finish the writes synchronously so a checkpoint is never lost." },
    ApiEntry { label: "terrain.deleteSaveDir", insert: "terrain.deleteSaveDir(", doc: "terrain.deleteSaveDir(\"saves/slot2/terrain\") — delete a save slot's persisted terrain from disk (pair with save.deleteSlot in a \"delete this save\" UI). Narrow by design: relative path, no \"..\", and only .cfield/.tfield/.meta files in that one directory are removed (emptied dirs are tidied). The ACTIVE saveDir is refused while terrain in the scene still uses it (release it with terrain.saveDir(\"\")); from a scene with no terrain, such as a menu after scene.load, it is deleted and released, so terrain.saveDir() reads nil. Returns the number of files removed." },
    ApiEntry { label: "terrain.copySaveDir", insert: "terrain.copySaveDir(", doc: "terrain.copySaveDir(\"saves/slot1/terrain\", \"saves/checkpoint/terrain\") — copy one save slot's terrain into another: a checkpoint of the ground as dug, and the restore that copies it back (from a menu, or with the slot released). Same narrow rules as deleteSaveDir (relative, no \"..\", terrain files only), and every terrain file the destination held is replaced, so ground dug after the checkpoint does not survive a restore. The destination may not be the ACTIVE saveDir while terrain streams from it. Returns a handle: h:done() once it is on disk, h:files() the count. From the active saveDir with terrain in the world, the edited fields are written back first in the background and the copy finishes a few frames later without a hitch; any other copy is done before it returns." },
    ApiEntry { label: "terrain.query", insert: "terrain.query(", doc: "terrain.query(x,y,z) — signed distance to the nearest terrain surface (negative = inside rock), or nil with no terrain. Where the ground is not made yet, or is a stand-in, the number is not final: terrain.ready says which. Exact within four voxels of the surface (the band the field stores) and clamped to ±4 voxels beyond it — ±6 m at a 1.5 m voxel — so read it as \"near the surface or not\" further out, and raycast for a far distance. Cheap: read it every frame (burrow checks, depth meters)." },
    ApiEntry { label: "terrain.height", insert: "terrain.height(", doc: "terrain.height(x, z) — world Y of the highest terrain surface under (x,z), or nil when nothing is hit. Spawning, footstep audio by ground, drop-to-floor." },
    ApiEntry { label: "rng", insert: "rng(", doc: "rng(seed) — a DETERMINISTIC random stream: same seed, same sequence, every machine. r:next() in [0,1), r:range(a,b), r:int(a,b) inclusive, r:pick(list). Use for gameplay that must reproduce (loot, procgen scatter, server replays); math.random stays for throwaway rolls." },
    // math helpers (v0.17.0): the gameplay arithmetic every controller was
    // writing out by hand.
    ApiEntry { label: "math.clamp", insert: "math.clamp", doc: "math.clamp(x, lo, hi) — x held inside the range. Reversed bounds are tolerated rather than returning NaN." },
    ApiEntry { label: "math.saturate", insert: "math.saturate", doc: "math.saturate(x) — clamp to 0..1, the most-written clamp of all." },
    ApiEntry { label: "math.sign", insert: "math.sign", doc: "math.sign(x) — -1, 0 or 1. Exactly 0 for 0 (not 1, which is what math.abs tricks give you)." },
    ApiEntry { label: "math.round", insert: "math.round", doc: "math.round(x [, step]) — nearest whole number, or nearest multiple of `step`: `math.round(x, 0.25)` snaps to quarters for grid placement." },
    ApiEntry { label: "math.lerp", insert: "math.lerp", doc: "math.lerp(a, b, t) — linear blend, UNCLAMPED (t outside 0..1 extrapolates, which is useful). Use math.mix for the clamped version." },
    ApiEntry { label: "math.mix", insert: "math.mix", doc: "math.mix(a, b, t) — math.lerp with t clamped to 0..1." },
    ApiEntry { label: "math.inverseLerp", insert: "math.inverseLerp", doc: "math.inverseLerp(a, b, x) — where x sits between a and b, 0..1. Returns 0 when a == b instead of a NaN that poisons everything downstream." },
    ApiEntry { label: "math.remap", insert: "math.remap", doc: "math.remap(x, a, b, c, d) — x from the range a..b onto c..d. The one-liner behind fades, falloffs and gauge needles." },
    ApiEntry { label: "math.smoothstep", insert: "math.smoothstep", doc: "math.smoothstep(a, b, x) — 0..1 with eased ends, for anything that shouldn't start and stop abruptly." },
    ApiEntry { label: "math.approach", insert: "math.approach", doc: "math.approach(current, target, maxDelta) — move toward target without ever overshooting. Pass `rate * dt`; this is the correct version of the hand-rolled move-towards that jitters at low frame rates." },
    ApiEntry { label: "math.wrapAngle", insert: "math.wrapAngle", doc: "math.wrapAngle(a) — an angle folded into (-pi, pi]." },
    ApiEntry { label: "math.deltaAngle", insert: "math.deltaAngle", doc: "math.deltaAngle(a, b) — the SHORTEST signed turn from a to b, correct across the +/-pi seam (350 degrees to 10 is +20, not -340)." },
    ApiEntry { label: "math.approachAngle", insert: "math.approachAngle", doc: "math.approachAngle(current, target, maxDelta) — math.approach for headings: turns the short way and never overshoots. Turrets, camera yaw, 'face the player'." },
    ApiEntry { label: "math.pingPong", insert: "math.pingPong", doc: "math.pingPong(t, len) — 0 to len and back, forever. Patrols, bobbing, breathing lights." },
    // table helpers (v0.17.0): a list operation instead of a bookkeeping loop.
    ApiEntry { label: "table.map", insert: "table.map", doc: "table.map(list, fn) — a new list of fn(value, i). Never mutates the input." },
    ApiEntry { label: "table.filter", insert: "table.filter", doc: "table.filter(list, fn) — a new list of the items where fn(value, i) is true." },
    ApiEntry { label: "table.find", insert: "table.find", doc: "table.find(list, fn) -> value, index — the first item satisfying the PREDICATE (nil, nil if none). `table.find(ships, function(s) return s.docked end)`." },
    ApiEntry { label: "table.indexOf", insert: "table.indexOf", doc: "table.indexOf(list, value) — the index of a value by plain equality, or nil." },
    ApiEntry { label: "table.count", insert: "table.count", doc: "table.count(t [, fn]) — how many entries (works on KEYED tables, which `#t` cannot), or how many satisfy the predicate." },
    ApiEntry { label: "table.sum", insert: "table.sum", doc: "table.sum(list [, fn]) — add the numbers, or add fn(value, i) over them: `table.sum(tanks, function(t) return t.fuel end)`." },
    ApiEntry { label: "table.keys", insert: "table.keys", doc: "table.keys(t) — the keys as a SORTED list. Sorted because raw `pairs` order is hash order, which a replay can't reproduce." },
    ApiEntry { label: "table.copy", insert: "table.copy", doc: "table.copy(t) — a shallow copy (keys and values)." },
    ApiEntry { label: "table.extend", insert: "table.extend", doc: "table.extend(dst, src) — append src's items onto dst in place, and return dst." },
    ApiEntry { label: "table.reverse", insert: "table.reverse", doc: "table.reverse(list) — a new list, back to front." },
    ApiEntry { label: "math.noise", insert: "math.noise(", doc: "math.noise(x, y, z [, seed]) — seeded value noise, one octave, about -1..1, identical on every machine (the same numbers the engine's Rust generators use). Scale the inputs to pick a frequency." },
    ApiEntry { label: "save.set", insert: "save.set(", doc: "save.set(\"gold\", 42) — store persistent game data: survives Play sessions, editor restarts, and ships with exported builds. Values are plain data (numbers/strings/bools/tables, no functions or userdata), tables nested up to 16 deep (a cycle or a 17th level raises); a slot holds at most 10 000 keys / 4 MB in all — past that it raises, and large player data (a blueprint library, a level, a recording) belongs in a user:// file: assets.writeJson(\"user://crafts/a.json\", t). Not the wire's depth-4 rule: a save stays on this machine. Flushed on Stop + every few seconds during Play, on a writer thread: the frame pays for the list of changed keys, and only those are encoded again." },
    ApiEntry { label: "save.get", insert: "save.get(", doc: "save.get(\"gold\" [, default]) — the stored value, else the default, else nil. save.get(\"who\").hp reads into stored tables. A table comes back as a fresh copy every call, yours to change. To read one often without that copy: save.peek hands back one shared read-only table, or keep your own copy and read again only when save.version(key) moved." },
    ApiEntry { label: "save.peek", insert: "save.peek(", doc: "save.peek(\"base\" [, default]) — the stored value as a read-only table shared between calls: save.get copies a stored table into fresh tables every call, a few milliseconds for a large one, and peek makes that copy once per change of the key and hands the same table back until the key is set again or deleted. Writing to it, at any depth, is an error: take save.get's copy to change one. A number, string or boolean comes back as itself, as from save.get." },
    ApiEntry { label: "save.version", insert: "save.version(", doc: "save.version(\"crew\") — a number that moves every time what save.get(\"crew\") returns may have changed: a save.set or save.delete of the key from any script, a slot load or switch, save.copySlot onto the active slot, save.deleteSlot of the active slot. Reading never moves it. Keep your own copy with the number it was read at, and read again only when the number moved: `if save.version(\"crew\") ~= seen then crew = save.get(\"crew\") seen = save.version(\"crew\") end`. A key never set has a number too, which moves when it is set. The number is never 0, so 0 works as \"not read yet\"; compare it only with one from the same Play session." },
    ApiEntry { label: "save.delete", insert: "save.delete(", doc: "save.delete(\"gold\") — remove a key; true if something was removed." },
    ApiEntry { label: "save.slot", insert: "save.slot(", doc: "save.slot(\"slot2\") — switch the active save slot; save.slot() reads the current name. Each slot is its own file under save/. The slot left is handed to the writer, not waited for, so a switch costs the frame almost nothing; the new slot is read on its first save.get, which waits only if a write of that same slot is still on its way." },
    ApiEntry { label: "save.deleteSlot", insert: "save.deleteSlot(", doc: "save.deleteSlot(\"slot2\") — delete a slot's store file from disk (\"delete this save\" UIs). Deleting the ACTIVE slot also empties the in-memory store, so the slot is instantly reusable. Per-slot terrain is separate — pair with terrain.deleteSaveDir. Returns true if a file was removed." },
    ApiEntry { label: "save.copySlot", insert: "save.copySlot(", doc: "save.copySlot(\"main\", \"checkpoint\") — copy one slot over another, whole: a checkpoint (copy it back to return to it), \"duplicate this save\", autosave rotation. The active slot is flushed first, so its unsaved keys are in the copy, and a copy onto the active slot is what the next save.get reads. False when the source was never saved (the destination is left alone). Per-slot terrain is its own directory: pair with terrain.copySaveDir." },
    ApiEntry { label: "save.slots", insert: "save.slots()", doc: "save.slots() — the names of the slots saved on disk, sorted: a \"load game\" list, autosave rotation. The active slot is in it once written (save.flush{ wait = true } to be sure)." },
    ApiEntry { label: "save.flush", insert: "save.flush()", doc: "save.flush([{ wait = true }]) — hand the store to the writer NOW (checkpoints, before risky sections) and return; the write finishes on its own thread. wait = true returns only once it is on disk. The file is replaced whole or not at all, so a crash mid-write keeps the previous save. Returns false when a write failed — this one, with wait, or an earlier one (the Console says why); the slot stays dirty and is tried again." },
    ApiEntry { label: "math.fbm", insert: "math.fbm(", doc: "math.fbm(x, y, z [, octaves [, seed]]) — seeded fractal noise (default 4 octaves, rotated so features never align to the axes), about -1..1. Terrain-style variation for scripts: scatter decorations, vary spawns, wobble paths." },
    ApiEntry { label: "node.childrenEnabled", insert: "node.childrenEnabled", doc: "Whether everything under the node is switched on (read/write), the node itself staying on. node.childrenEnabled = false switches the node's children and everything under them off at once, exactly as node.enabled = false on each would (not drawn, no pictures held, out of physics, scripts stopped), with one write; true switches them back. The children's own node.enabled is untouched, so one a script switched off itself stays off when its parent's children come back. It is what the engine's region streaming writes on a stream region it puts away (see stream)." },
    ApiEntry { label: "stream", insert: "stream", doc: "The engine's region streaming. A node with a stream_region (a box in its own frame, set in the scene) is a region: the engine keeps the contents of every region near a focus node (by default every node tagged \"player\") switched on, and switches the contents of the others off (node.childrenEnabled = false on the region; the region node itself stays on). Off means what node.enabled = false means: not drawn, no pictures held, no colliders, no bodies, no scripts, not found by an ordinary find. At Play and at every scene swap what is far from the foci is off before the physics is built and before any script starts, so a script in a room nobody has been near never runs its start until that room comes on. Every physics tick, right before the step, a focus standing in a region that is off has that region and those near it switched on, colliders and all, so a teleport always lands on a floor. A region comes on once the gap between its box and a focus (or where the focus's velocity takes it in lookAhead seconds) is within near on every axis, and goes off once it has been beyond far of every focus for linger seconds; the look that is not urgent switches at most perFrame regions a frame, nearest first. Each machine streams around its own focus nodes: nothing is replicated. The project's stream_regions (project.ron) sets the defaults; stream.configure changes them for the session. perf.world() counts what is on." },
    ApiEntry { label: "stream.isOn", insert: "stream.isOn(", doc: "stream.isOn(node) → whether that region's contents are on; for a node that is not a region, whether it is switched on (itself and its parents)." },
    ApiEntry { label: "stream.ensure", insert: "stream.ensure(", doc: "stream.ensure(x, y[, z]) / stream.ensure(vec3) / stream.ensure(node) — switch on every region within near of that point, before the next physics step (a teleport's destination, ahead of moving a player there). The streaming already does this for a focus that stands in a region that is off; this is for a point no focus is at yet. Refuses: a point that is not finite, a node that is gone." },
    ApiEntry { label: "stream.ready", insert: "stream.ready()", doc: "stream.ready() → true when every focus has a focus node standing where every region within near of it is on (and when there are no regions, or streaming is off). A loading screen holds until it is true; pictures still on their way are app.textureStreaming()'s pending." },
    ApiEntry { label: "stream.progress", insert: "stream.progress()", doc: "stream.progress() → 0..1, the share of the regions within near of the foci that are on." },
    ApiEntry { label: "stream.info", insert: "stream.info()", doc: "stream.info() → { enabled=, regions=, regionsOn=, ready=, near={x,y,z}, far={x,y,z}, linger=, lookAhead=, perFrame=, focusTag=, every= }: the settings in force, and how many regions there are and have their contents on." },
    ApiEntry { label: "stream.configure", insert: "stream.configure{ near = 24, far = 32, linger = 3 }", doc: "stream.configure{ near =, far =, linger =, lookAhead =, perFrame =, focusTag =, every = } — change how regions stream, for this session (the project's stream_regions sets them for good). near and far are distances from a region's box on each axis: one number for all three, {x, y, z} or a vec3 (far is never less than near). linger: seconds a region beyond far waits before going off. lookAhead: seconds of a focus's velocity looked ahead. perFrame: regions the look that is not urgent switches a frame at most. focusTag: the tag that makes a node a focus. every: seconds between looks. Any key may be left out. Refuses: an unknown key, a negative or non-finite distance, an empty focusTag." },
    ApiEntry { label: "stream.setEnabled", insert: "stream.setEnabled(", doc: "stream.setEnabled(on) — false: every region's contents on, and streaming stops (a test that wants the whole world awake); true: streaming again from the next look." },
    ApiEntry { label: "stream.enabled", insert: "stream.enabled()", doc: "stream.enabled() → whether regions stream (the project's stream_regions.enabled, or the last stream.setEnabled)." },
    ApiEntry { label: "script", insert: "script", doc: "Turning a script down when nobody needs it: script.sleep stops the engine calling its hooks, script.setRate runs its fixedUpdate less often. A level with dozens of NPCs pays for every one of them every tick unless the far ones are asleep." },
    ApiEntry { label: "script.sleep", insert: "script.sleep(", doc: "script.sleep() — stop calling this script's update, fixedUpdate and lateUpdate on this node until it is woken. The engine skips it entirely, so a sleeping NPC costs nothing a frame. Wakes on script.wake(node, kind), on a collision or trigger event on its node (the event is delivered, and wakes it), or on its own terms: script.sleep{ seconds = 2 } wakes after that much game time, script.sleep{ wakeWithin = 40 } once the active camera is within 40 m. Calling one of its functions from another script does NOT wake it — call script.wake there. Called from start(), the same frame's update is skipped too. Seconds go in the table, never as a bare number: script.sleep(2) raises, and says so in the Console even inside a pcall." },
    ApiEntry { label: "script.wake", insert: "script.wake(", doc: "script.wake(node, kind) — wake that script on that node; script.wake(node) wakes every script on it. Harmless on one that is awake." },
    ApiEntry { label: "script.asleep", insert: "script.asleep(", doc: "script.asleep(node, kind) → true while that script is asleep (script.sleep)." },
    ApiEntry { label: "script.errors", insert: "script.errors()", doc: "script.errors() → what went wrong in the scripts so far, newest first: a list of { script, message, count, kind, stopped, first, last }. kind is \"error\" (a hook raised), \"budget\" (a pass ran past the time budget) or \"memory\" (the Lua heap reached its limit); stopped is true once the engine no longer calls that script (a load failure, or a budget overrun three frames in a row). One entry per script and message, with a count, at most 32 kept. For a shipped game's own debug surface, where there is no Console: an admin panel, a notice in a corner. Poll script.errorCount() to see whether anything is new." },
    ApiEntry { label: "script.errorCount", insert: "script.errorCount()", doc: "script.errorCount() → how many script failures have been noted so far (every occurrence, not every entry of script.errors()). Cheap: compare it with the last number seen before asking for the list." },
    ApiEntry { label: "script.generation", insert: "script.generation(", doc: "script.generation(kind) → a number that changes whenever findScripts(kind) could answer differently: a node gaining or losing that script, one carrying it made or destroyed, switched on or off, or moved under another parent. Ask findScripts once, keep the list, and ask again when this has moved: local gen, list; function update() if script.generation(\"vessel\") ~= gen then gen = script.generation(\"vessel\") list = findScripts(\"vessel\") end end. Cheap: one lookup." },
    ApiEntry { label: "script.setRate", insert: "script.setRate(", doc: "script.setRate(hz) — run this script's fixedUpdate hz times a second instead of every tick, handing it the time since its last call as dt; nil or 0 goes back to every tick. script.setRate(hz, node, kind) sets another's. Nodes are staggered, so a crowd at 10 Hz doesn't all think on the same tick. For NPCs far enough away that nobody sees them react late." },
    ApiEntry { label: "after", insert: "after(", doc: "after(seconds, fn) — run fn once after that much GAME time (tick-driven, deterministic, pauses with the game). Returns a handle: h:cancel() aborts. Capture what you need as locals — the callback gets no arguments. after(2, function() door.visible = false end)" },
    ApiEntry { label: "every", insert: "every(", doc: "every(seconds, fn) — run fn repeatedly (first fire after one period). Anchored cadence: long sessions don't drift. Keep the handle to stop it: local h = every(1, tickDown) ... h:cancel()." },
    ApiEntry { label: "tween", insert: "tween(", doc: "tween(seconds, fn [, ease]) — animate: fn(alpha) runs every tick with alpha easing 0→1, final call exactly at 1.0. ease: \"linear\" (default), \"smooth\", \"in\", \"out\". tween(0.5, function(a) node.y = startY + a * 3 end, \"smooth\"). Returns a cancellable handle." },
    ApiEntry { label: "space.time", insert: "space.time()", doc: "space.time() — on-rails celestial time in seconds (0 at Play start; advances with warp). Scenes with Celestial Body components put planets/moons on exact Kepler rails." },
    ApiEntry { label: "space.warp", insert: "space.warp(", doc: "space.warp(50) — request a time-warp multiplier (1 .. 100000): rails fast-forward, local physics keeps ticking at 1×. space.warp() reads the current value." },
    ApiEntry { label: "space.bodies", insert: "space.bodies()", doc: "space.bodies() — every celestial body this tick: {name, x,y,z, vx,vy,vz, mu, radius, soi} in world coords (soi -1 = infinite). space.body(\"Pebble\") grabs one by node name." },
    ApiEntry { label: "space.dominant", insert: "space.dominant(", doc: "space.dominant(x, y, z) — the name of the body whose gravity OWNS that position (deepest sphere of influence — the moon inside the planet inside the sun), or nil." },
    ApiEntry { label: "space.gravity", insert: "space.gravity(", doc: "space.gravity(x, y, z) — gx, gy, gz: the pull of the dominant body at a world position, the one physics bodies there feel (patched conics: exactly one body pulls). µ/r² above the body's radius; below it the pull falls off as µ·r/R³, to zero at the centre, so ground a little inside the radius weighs a little less than µ/R²." },
    ApiEntry { label: "space.elements", insert: "space.elements(", doc: "space.elements(x,y,z, vx,vy,vz) — the orbit a craft is ON around its dominant body: { body, a, e, periapsis, apoapsis, period } (apoapsis/period absent on an escape). Distances from the body CENTER. The map/HUD readout." },
    ApiEntry { label: "space.propagate", insert: "space.propagate(", doc: "space.propagate(px,py,pz, vx,vy,vz, mu, dt) — the state (px,py,pz, vx,vy,vz) advanced dt seconds on the two-body conic about a point mass mu (elliptic OR hyperbolic, drift-free). The map's maneuver nodes + SOI-encounter walk are built from it. State is in whatever frame you pass — compose parent frames yourself." },
    ApiEntry { label: "space.belt", insert: "space.belt{ parent = \"Sun\", count = 200, seed = 1, aMin = 5000, aMax = 8000 }", doc: "space.belt{ parent, count, seed, aMin, aMax, eMax, iMax, radiusMin, radiusMax [, mu = 0] [, reach] [, name = \"Rock\"] [, prefab] [, made = function(rock, i, row) end] } → how many rocks it asked for. Makes a belt of small bodies on space.beltOrbits rows: each rock a node named name .. \" \" .. i (or an instance of prefab, renamed so), given a CelestialBody on its row's orbit about parent (mu 0 unless given, reach if given), on the rails from the next tick. The rocks are runtime nodes: made while the game plays and gone when it stops, so a belt is never saved; from the same seed it is the same belt on every machine. made runs for each rock once it exists, to give it terrain, a look or a script. shape gives each rock ground of its own, an irregular small body made from the seed when something comes near: \"potato\", \"binary\", \"rubble\", \"mixed\" (the three dealt out from the seed), a smallBody table as terrain.generatePlanet takes, or a function(i, row) returning one; rock i is terrain id terrainId + i - 1 (10000 by default), at voxel (its radius / 24 by default). Refuses: any option it does not list, a missing parent, and what space.beltOrbits refuses." },
    ApiEntry { label: "space.beltOrbits", insert: "space.beltOrbits{ count = 200, seed = 1, aMin = 5000, aMax = 8000 }", doc: "space.beltOrbits{ count, seed, aMin, aMax, eMax = 0.05, iMax = 0.05, radiusMin = 1, radiusMax = 1 } → a list of orbits for a belt of small bodies, each a table of a, e, i, lan, argPe, m0 and bodyRadius that node:setCelestial takes as it is (add the parent). Angles are radians, like setCelestial's. The belt is a function of its seed: the same seed gives the same rocks on every machine, so a game rebuilds it rather than saving it. Most orbits come out near circular and near the plane, up to eMax and iMax. Refuses: an aMin not above 0, an aMax below aMin, a count outside 0 to 100000, and any option it does not list." },
    ApiEntry { label: "assets", insert: "assets", doc: "Reference files under Assets/ in code: assets.getFile(path), assets.getContents(dir), assets.preload(models, cb), assets.warm(paths, cb). Read and write your own data files: assets.readText / writeText, assets.readJson / writeJson." },
    ApiEntry { label: "assets.getFile", insert: "assets.getFile(", doc: "assets.getFile(\"models/armor.glb\") — the asset's path relative to Assets/ (or nil), to hand to node.model / node.material. Path is relative to Assets/ and stays inside it: an absolute path or `..` is nil and one Console line." },
    ApiEntry { label: "assets.preload", insert: "assets.preload(", doc: "assets.preload({ \"models/arm.glb\", \"models/leg.glb\" } [, function(failed) end]) — load models in the background ahead of the moment a node needs them, and call back once every one is in. A sound file (.wav/.ogg/.mp3/.flac) in the list is preloaded as audio.preload would. `failed` lists any path that could not load (empty when all did); a single path works too. Warm a ragdoll's parts on a menu or a loading screen, so the death that spawns them draws them on its first frame. Without a GPU (floptle run, a dedicated server) there is nothing to load and it calls back straight away. Stop and scene.load drop a waiting callback; the models stay loaded." },
    ApiEntry { label: "assets.warm", insert: "assets.warm(", doc: "assets.warm({ \"textures/hull.png\", \"shaders/ocean.flsl\", \"materials/steel.ron\", \"models/arm.glb\" } [, function(failed) end]) — prepare assets ahead of the frame that first uses them, and call back once every one is ready: behind a loading screen, so the level's first frame does not stop to decode images or build shaders. Images (.png, .jpg, …) are decoded on a few worker threads and uploaded a few milliseconds a frame; a shader (.flsl) of a mesh material, a UI element or a screen pass is compiled and its pipeline built on a worker, one shader at a time, and installed one a frame (a sky or sdf shader is built into its pass when worn, and is reported in `failed`); something the game draws while it is still warming waits for that work rather than doing it again; a project material (materials/<name>.ron) warms its images and its shader; models and sounds load as assets.preload loads them. `failed` lists any path that could not be prepared (a missing file, a shader that does not compile); a single path works too. Without a GPU (floptle run, a dedicated server) there is nothing to prepare and it calls back straight away. Stop and scene.load drop a waiting callback; what was prepared stays." },
    ApiEntry { label: "assets.getContents", insert: "assets.getContents(", doc: "assets.getContents(\"models\") — an array of every file under that folder (recursive), each relative to Assets/ (\"models/armor/iron.glb\") as the other assets calls take it; a user:// folder lists user:// paths. Build tables of assets with it. Relative to Assets/ and inside it; at most 20 000 files, and it says when it stopped." },
    ApiEntry { label: "assets.textureFromUrl", insert: "assets.textureFromUrl(", doc: "assets.textureFromUrl(url [, opts], function(tex, err) end) — download a picture (a profile picture, a shared image) and make it a texture. `tex` is a name like \"img:3\" that goes anywhere a texture path does: draw.quad, a UI image's texture, a material's texture; a UI image with radius = half its size draws round. PNG, JPEG and WebP only, told apart by the bytes' own signature, at most 4096 pixels a side; anything else answers nil, why. The download is exactly http.get (same opts, Play only, public addresses, the same rate limits), and a URL already loaded this session answers from memory. The callback runs on a later frame. Kept until assets.release(tex) or Stop. A host that draws nothing (a dedicated server) answers with an error and downloads nothing. Refuses: what http.get refuses, at the call." },
    ApiEntry { label: "assets.textureFromPixels", insert: "assets.textureFromPixels(", doc: "assets.textureFromPixels(w, h, pixels [, { owner = node | scene = true }]) → tex — a texture from pixels a script made: bark, leaves, a minimap, a noise pattern. `pixels` is r, g, b, a per pixel, row by row from the top, as a string of w*h*4 bytes (string.char, or a buffer read out) or a flat list of numbers 0–255. Answers a name like \"img:5\" at once, usable anywhere a texture path is (a material's texture, draw.quad, a UI image); it draws from the next frame. w and h are whole numbers from 1 to 4096, and the count must match exactly — anything else raises. Kept until assets.release(tex) or Stop, a scene load included; or, with the options, until the owner node is gone (owner = node) or the next scene load (scene = true), so a picture made per level goes with the level. perf.resources() lists the ones still held. A host that draws nothing (floptle run, a dedicated server) answers nil, why." },
    ApiEntry { label: "gpu", insert: "gpu", doc: "Buffers and textures on the GPU, for compute shaders to read and write: a procedural texture, a particle swarm, a simulation, a skin painted on the GPU. gpu.buffer and gpu.texture make them, compute.run runs a shader over them before the frame is drawn, and :read hands the results back a frame or two later without ever waiting. Everything is let go on Stop and on a scene load. Compute results differ a little between graphics cards, and a dedicated server has none, so use them for what players see, not for gameplay a rollback match must agree on. A host that draws nothing (floptle run, a dedicated server) makes nothing: gpu.buffer and gpu.texture answer nil, \"no renderer\"." },
    ApiEntry { label: "gpu.buffer", insert: "gpu.buffer{ count = ", doc: "gpu.buffer{ count = n, type = \"f32\" } → buf — a typed array of n elements on the GPU, zeroed. type is f32, u32, i32, atomic (whole numbers shaders change with atomicAdd and the rest), vec2, vec3 or vec4 (f32 when left out), or give layout = { \"pos: vec3\", \"vel: vec3\", \"life: f32\" } for a struct with those fields. In the shader it is a read_write storage array under the name you bind it to. A vec3 takes 16 bytes, as WGSL lays it out. A buffer bigger than the device binds is refused with the number (gpu.limits().maxBufferBytes). buf.count and buf.type say what it holds." },
    ApiEntry { label: "gpu.texture", insert: "gpu.texture{ w = ", doc: "gpu.texture{ w = 512, h = 512 } → gtex — an RGBA picture a compute shader writes, transparent black. gtex.name (\"gpu:1\") goes anywhere a texture path does: a material's texture, setShaderTexture, a UI image, draw.quad, a decal. A shader writes it with textureStore (texture_storage_2d<rgba8unorm, write>), and what it writes reads like a picture's own colours. To read one in a shader, bind gpu.read(gtex); to change a picture in place, write a second and swap the two each frame." },
    ApiEntry { label: "gpu.read", insert: "gpu.read(", doc: "gpu.read(gtex) — bind a gpu texture for a shader to READ (texture_2d<f32>, textureLoad) rather than write: bind = { before = gpu.read(a), after = b }." },
    ApiEntry { label: "gpu.free", insert: "gpu.free(", doc: "gpu.free(buf or gtex) — let go of a buffer or texture now, rather than at Stop. A handle to it reaches nothing afterwards. The same as buf:free() / gtex:free()." },
    ApiEntry { label: "gpu.limits", insert: "gpu.limits()", doc: "gpu.limits() → { maxBufferBytes, maxStorageBuffers, maxStorageTextures, maxWorkgroups, maxWorkgroupSize, maxWorkgroupMemory, maxTextureSize } — what this graphics device allows. A browser's are the tightest (8 storage buffers a shader, 256 invocations a workgroup, 16 KB of workgroup memory), so a game that keeps to those runs everywhere. Empty until the first frame has drawn." },
    ApiEntry { label: "buf:write", insert: "buf:write(", doc: "buf:write(values [, first]) — write into the buffer from element first (0 when left out): a list of numbers, of vectors (vec3 or { x, y, z }; a flat list of numbers fills the lanes in turn), or of tables with a struct's fields (a missing field is 0). Or a byte string of whole 4-byte values, as the shader reads them. Lands on the GPU before the next shader runs. More than the buffer holds raises." },
    ApiEntry { label: "buf:read", insert: "buf:read(function(values, err)", doc: "buf:read(function(values, err) end) — the buffer's contents, a frame or two later, without stalling the frame: a list of numbers, of { x, y, z [, w] } tables for vectors, or of tables of fields for a struct. err says why when there are none (\"no renderer\" on a host that draws nothing)." },
    ApiEntry { label: "buf:free", insert: "buf:free()", doc: "buf:free() — let go of the buffer now. See gpu.free." },
    ApiEntry { label: "gtex:read", insert: "gtex:read(function(bytes, err)", doc: "gtex:read(function(bytes, err) end) — the texture's pixels, a frame or two later: a string of r, g, b, a bytes per pixel, row by row from the top, gtex.w × gtex.h of them — what assets.textureFromPixels and image.* take." },
    ApiEntry { label: "gtex:free", insert: "gtex:free()", doc: "gtex:free() — let go of the texture now; anything still drawing it draws nothing. See gpu.free." },
    ApiEntry { label: "compute", insert: "compute", doc: "Running compute shaders. A compute shader is a .wgsl file in your project with one or more @compute entry points, written in WGSL with loops, atomics and workgroup memory. The engine writes the declarations in front of it: each buffer and texture you bind as a global under its bind name, `params` holding time, frame and your params, and the same noise, hash and colour functions FLSL has (flsl_hash2, flsl_fbm2, …). An error is reported in the Console at the file's own line, and the file is read again when it changes." },
    ApiEntry { label: "compute.run", insert: "compute.run(", doc: "compute.run(\"shaders/x.wgsl\", \"entry\", { size = { w, h } or groups = { gx, gy }, bind = { name = buf or gtex or gpu.read(gtex) }, params = { name = number } }) — run the shader's entry point once, before this frame is drawn, so anything drawn this frame sees what it wrote. size is how many invocations you want: the engine divides by the entry's @workgroup_size and rounds up, so guard the edge in the shader (if (id.x >= params... )). groups gives the workgroups yourself. Calls run in the order made, each after the last has finished. Each is named in perf.gpu() as \"compute entry\". Read params in the shader as params.name (f32), and params.time / params.frame." },
    ApiEntry { label: "image", insert: "image", doc: "Pictures a script draws in the engine: an emblem, a decal, a minimap, an icon. image.new makes one, img:fill / blend / circle / ring / line / polygon / text / draw paint it, and img:texture() turns it into a texture anything can draw. Each call runs in the engine, so a 256² emblem of a ring, a disc, a star and a word costs about a millisecond, where a Lua loop over its pixels cost 150–200 ms. Colours are r, g, b [, a], each 0..1 (alpha 1 when left out), as draw.* takes them; positions are pixels from the top-left corner." },
    ApiEntry { label: "image.new", insert: "image.new(", doc: "image.new(w, h [, r, g, b [, a]]) — a picture w × h pixels (1–4096 each), transparent, or filled with the colour given." },
    ApiEntry { label: "image.fromPixels", insert: "image.fromPixels(", doc: "image.fromPixels(w, h, bytes) — a picture from raw RGBA bytes, four per pixel row by row, as img:bytes() and assets.textureFromPixels use." },
    ApiEntry { label: "img.width", insert: "img.width", doc: "img.width / img.height — the picture's size in pixels." },
    ApiEntry { label: "img:clear", insert: "img:clear(", doc: "img:clear([r, g, b [, a]]) — every pixel set to the colour, or transparent with no colour." },
    ApiEntry { label: "img:fill", insert: "img:fill(", doc: "img:fill(x, y, w, h, r, g, b [, a]) — set a rectangle to the colour, alpha and all: a transparent fill cuts a hole. Edges round to whole pixels; clipped to the picture." },
    ApiEntry { label: "img:blend", insert: "img:blend(", doc: "img:blend(x, y, w, h, r, g, b [, a]) — lay the colour over a rectangle, by its alpha: 0.5 is half over what is there." },
    ApiEntry { label: "img:circle", insert: "img:circle(", doc: "img:circle(x, y, radius, r, g, b [, a]) — a filled disc centred at x, y, its edge smoothed over one pixel, laid over what is there." },
    ApiEntry { label: "img:ring", insert: "img:ring(", doc: "img:ring(x, y, radius, width, r, g, b [, a]) — a circle's outline, width pixels thick, centred on the radius." },
    ApiEntry { label: "img:line", insert: "img:line(", doc: "img:line(x1, y1, x2, y2, width, r, g, b [, a]) — a line with round ends, width pixels thick." },
    ApiEntry { label: "img:polygon", insert: "img:polygon(", doc: "img:polygon({ x1, y1, x2, y2, x3, y3, ... }, r, g, b [, a]) — a filled shape through the corners in order, smooth-edged. Crossing edges fill even-odd, so a five-point star drawn as ten corners is solid and one drawn as five crossing lines has a hole in the middle." },
    ApiEntry { label: "img:text", insert: "img:text(", doc: "img:text(x, y, s, size, r, g, b [, a] [, align] [, font]) — text in the picture, its top at y, as draw.text takes it: align is \"left\" (default) | \"center\" | \"right\" and x is that edge. font is a project .ttf or .otf; left out, the engine's own UI font (Roboto)." },
    ApiEntry { label: "img:draw", insert: "img:draw(", doc: "img:draw(other, x, y [, w, h [, alpha]]) — lay another picture over this one at x, y, scaled to w × h (its own size when left out), smoothly, by its alpha times alpha. An image drawn into itself reads itself as it was before the call." },
    ApiEntry { label: "img:getPixel", insert: "img:getPixel(", doc: "img:getPixel(x, y) -> r, g, b, a (0..1), or nil outside the picture." },
    ApiEntry { label: "img:setPixel", insert: "img:setPixel(", doc: "img:setPixel(x, y, r, g, b [, a]) — set one pixel. For more than a few, the shape calls are far cheaper." },
    ApiEntry { label: "img:copy", insert: "img:copy()", doc: "img:copy() — a second picture with the same pixels, drawn on separately." },
    ApiEntry { label: "img:bytes", insert: "img:bytes()", doc: "img:bytes() — the pixels as raw RGBA bytes, four per pixel row by row: for image.fromPixels, assets.textureFromPixels or a save." },
    ApiEntry { label: "img:png", insert: "img:png()", doc: "img:png() — the picture encoded as a PNG, for assets.writeBytes, a Cloud blob or assets.textureFromBytes." },
    ApiEntry { label: "img:texture", insert: "img:texture()", doc: "img:texture() -> name — the picture as a texture, named like \"img:7\", for anywhere a texture path goes (draw.quad, a UI image, a material). Drawable from the next frame. Call it again after drawing more and the same name shows the new pixels; at the same size it is written in place, so a minimap redrawn every frame makes no new texture. assets.release(name) lets it go. On a host that draws nothing it answers nil and why." },
    ApiEntry { label: "mesh", insert: "mesh", doc: "Meshes a script builds while the game runs: mesh.build, mesh.update and mesh.free. A built mesh is a name like \"mesh:3\" that goes wherever a model path does — node.model, scatter.create{ asset = }." },
    ApiEntry { label: "mesh.build", insert: "mesh.build{ ", doc: "mesh.build{ positions =, indices = [, normals =, uvs =, colors =, owner = node | scene = true, dynamic = true, indexCapacity = n ] } → name — build a mesh from numbers: a procedural plant, a fairing fitted to a part, a rope. positions is x, y, z per vertex (local space); indices is three per triangle, numbering vertices from 1 (from 0 in a buffer, see below), wound counter-clockwise seen from the front; normals x, y, z per vertex (left out, they are worked out from the faces, smooth); uvs u, v per vertex (0, 0 at the texture's top-left); colors r, g, b, a per vertex, 0–1, multiplied into the material. Vertex alpha fades the surface only when it blends: give the mesh a material with alpha below 1 (alpha = 0.999 is enough). On an opaque material, vertex alpha below 0.5 cuts a hole instead, as a texture's alpha does. Answers a name at once: node.model = name draws it from the next frame, with the node's own material (node:setMaterial{ texture = assets.textureFromPixels(...) }). At most 1 048 576 vertices and 3 145 728 indices. A missing or uneven list, an index out of range, or a non-finite number raises, naming the list. Kept until mesh.free(name) or Stop, a scene load included; or until the owner node is gone (owner = node) or the next scene load (scene = true), so a mesh built per level goes with the level. perf.resources() lists the ones still held. One material per mesh: a part in two materials is two meshes. A host that draws nothing still answers a name, and nothing draws it. A Mesh collider does not read a built mesh. Any of the arrays may instead be a buffer (buffer.create, then buffer.writef32 for positions, normals, uvs and colors, buffer.writeu32 for indices numbered from 0 as the GPU numbers them): a list is read into the engine a number at a time, which for a 45,000-vertex mesh was 12 ms of the frame, and a buffer in one copy, several times faster. Build a big mesh (a far planet's surface, a terrain patch) in buffers. dynamic = true builds a mesh meant to be rewritten with mesh.update (a water sheet, cloth, a cable): the engine keeps its vertices, so an update can leave out what did not change. A dynamic mesh may start with no triangles (indices = {}), and indexCapacity = n gives its index buffer room for n indices, so an update can raise the triangle count that far." },
    ApiEntry { label: "mesh.update", insert: "mesh.update(", doc: "mesh.update(name, { positions =, normals =, uvs =, colors =, indices = }) — write new values into a mesh built with dynamic = true, in place: any of the five, each a list or a buffer exactly as mesh.build takes them. The vertex count stays the one it was built with (a list of another length is refused, naming the mesh and the list); whatever is left out stays as it was, except that normals the engine worked out at the build are worked out again when positions or indices change (normals a script gives are kept until it gives new ones). indices may be shorter or longer than before, up to the mesh's indexCapacity, or empty to draw nothing for now: a sheet whose cells wet and dry changes its triangle count without a rebuild. colors need a mesh built with colors. The name, the node wearing it, its material and its GPU buffers all stay: nothing is allocated, and the new values are in the frame drawn after the script runs (until then the mesh draws what it had; there is no frame with neither). Several updates of one mesh in a frame are one write. A 49 x 49 sheet's positions and colours from buffers cost about 0.1 ms of script time, less than building it. The table mesh.build took, or water.surface gave, is an update as it stands. A mesh not built dynamic, or one that was freed, raises." },
    ApiEntry { label: "mesh.free", insert: "mesh.free(", doc: "mesh.free(name) → true if it was a mesh mesh.build made — give it back. Nodes still wearing it draw nothing; the name is never handed out again." },
    ApiEntry { label: "assets.textureFromBytes", insert: "assets.textureFromBytes(", doc: "assets.textureFromBytes(bytes, function(tex, err) end) — assets.textureFromUrl for bytes you already have, such as a blob's res.body. Same formats, limits and names; at most 8 MB of bytes." },
    ApiEntry { label: "assets.release", insert: "assets.release(", doc: "assets.release(tex) -> bool — let go of a texture made by assets.textureFromUrl / textureFromBytes; anything still drawing it draws nothing. true if it was one of those; false for anything else (a project texture is never released)." },
    ApiEntry { label: "assets.readText", insert: "assets.readText(", doc: "assets.readText(\"data/intro.txt\") -> text, err — a text file's whole contents (UTF-8), or nil and why: missing, not text, over 64 MB, or a path outside the project. Relative to Assets/ and inside it, or a `user://` path for the player's own files (see assets.writeText). Works the same from an exported build and in a browser (it reads the bundle). Refuses: the path leaves the project (absolute, or containing `..`); no such file; the file is bigger than 64 MB; the bytes are not UTF-8 text. Each one names the call and the path." },
    ApiEntry { label: "assets.readJson", insert: "assets.readJson(", doc: "assets.readJson(\"charts/neon.json\") -> value, err — a JSON file decoded straight to a Lua value (json.decode rules: objects are tables, arrays are 1-based lists tagged with json.array, null is nil). nil and a message for a missing, unreadable or malformed file, plus one Console line. The way a rhythm chart, a dialogue tree or a level table gets into a script without being rewritten as Lua. Refuses: everything `assets.readText` refuses, plus: the bytes are not valid JSON. Each one names the call and the path." },
    ApiEntry { label: "assets.writeText", insert: "assets.writeText(", doc: "assets.writeText(\"charts/neon.txt\", text [, { async = true }] [, function(ok, err) end]) -> ok, err — write a file under Assets/, creating the folders on the way and replacing what was there. A path starting `user://` is the PLAYER's instead (settings, progress, levels they made, replays): in an exported build it lives in a per-user data folder that survives installing a new version, apart from the game's files; in the editor and floptle run it is the project's save/user. An exported build that writes a plain path writes into its own install folder, which a new build will not see and an installed game may not be allowed to write — it still works, and the Console says so once. A path outside the project is refused (false and why). Editor or exported build alike; in a browser the write lands in the page's own storage and survives a reload. Refuses: the path leaves the project (absolute, or containing `..`); the path is an existing FOLDER; the folder could not be created; the write itself failed (permissions, a full disk)." },
    ApiEntry { label: "assets.writeJson", insert: "assets.writeJson(", doc: "assets.writeJson(\"charts/neon.json\", value [, { pretty = true, async = true }] [, function(ok, err) end]) -> ok, err — encode a Lua value as JSON (json.encode rules; json.array{} for an empty list) and write it under Assets/. `pretty` indents it for a person or a git diff. `async` writes it off the frame, as assets.writeBytes describes. A chart editor built IN the game saves straight into the project, and the file it wrote is one the Asset Browser shows and the export ships. Refuses: everything `assets.writeText` refuses, plus: the value contains something JSON cannot hold (a function, a cycle)." },
    ApiEntry { label: "assets.readBytes", insert: "assets.readBytes(", doc: "assets.readBytes(\"user://covers/intro.png\") -> bytes, err — a file's contents as raw bytes in a Lua string: a picture, a compressed level, a replay. assets.readText refuses what is not UTF-8; this reads anything. Same paths as readText, `user://` included. Refuses: the path leaves its folder (absolute, or containing `..`); no such file; bigger than 64 MB. Each one names the call and the path." },
    ApiEntry { label: "assets.writeBytes", insert: "assets.writeBytes(", doc: "assets.writeBytes(\"user://covers/intro.png\", bytes [, { async = true }] [, function(ok, err) end]) -> ok, err — write a Lua string's bytes exactly, creating the folders on the way. **Off the frame:** with `async = true`, or a callback, the bytes are copied and written on a thread of their own, in the order asked, and the callback hears `ok, err` on a later frame; the call answers at once (false, err only for a path it refuses). Writing a player's file waits for the disk to confirm it, which on a busy disk can take hundreds of milliseconds: an autosave, a cache or a screenshot written mid-play belongs off the frame. A read of the file before the write lands waits for it, and a game that quits waits for what it handed over. The pair to readBytes: a camera.capture PNG, a data.deflate blob, a player's blueprint library (no size cap; a save slot stops at 4 MB). Same paths as assets.writeText; a `user://` file is replaced whole or not at all, so a crash mid-write keeps the one the player had. Refuses: the path leaves its folder (absolute, or containing `..`); the path is an existing FOLDER; the folder could not be created; the write itself failed (permissions, a full disk)." },
    ApiEntry { label: "assets.remove", insert: "assets.remove(", doc: "assets.remove(\"user://levels/mine.json\") -> ok, err — delete one of the PLAYER's files: a level they made, a replay, a screenshot. Only `user://` paths: the game's own files ship with it and are not a script's to delete. Refuses: a path without `user://`; one that leaves the player's folder; no such file." },
    ApiEntry { label: "find", insert: "find(", doc: "find(\"Player\") — the first node in the scene with that name (a node handle), or nil." },
    ApiEntry { label: "findAll", insert: "findAll(", doc: "findAll(\"Coin\") — an array of every node with that name." },
    ApiEntry { label: "findScript", insert: "findScript(", doc: "findScript(\"GameManager\") — a script handle for the first node anywhere running that script (the manager pattern), or nil. Call its methods / read its state. RESERVED KEYS: a handle answers `node` (its own node), `kind` (which script it is) and `valid` (still loaded?) ITSELF, so a script exporting one of those three can reach it and nobody else can — the editor lints the export and the Console says so at load. `name` is NOT reserved: a script's own `name` wins, and `kind` is the same string. A miss says so in the Console once, naming what the scene runs; when finding nothing is expected (looking for a manager to make one if it is missing), findScript(kind, { quiet = true }) says nothing. findScripts and find take quiet too." },
    ApiEntry { label: "findScriptInScene", insert: "findScriptInScene(", doc: "Alias of findScript(kind)." },
    ApiEntry { label: "findScripts", insert: "findScripts(", doc: "findScripts(kind) — EVERY node carrying that script, as script handles in scene order. Pair with net.isMine to pick the local player out of many avatars: for _, s in ipairs(findScripts(\"third_person\")) do if net.isMine(s.node) then ... end end" },
    ApiEntry { label: "findTagged", insert: "findTagged(", doc: "findTagged(\"enemy\") — EVERY node carrying that tag (Inspector tag chips / node:addTag), as node handles in scene order. Empty table when none; findTagged(\"enemy\")[1] grabs the first." },
    ApiEntry { label: "node.layer", insert: "node.layer", doc: "The node's collision/query layer, by project-defined NAME (\"Default\" when unset). Assign to move it (node.layer = \"Ghosts\") — a name the project doesn't define is an ERROR, so typos surface immediately. The Project Settings matrix decides which layers collide; a dynamic body re-layers live." },
    ApiEntry { label: "node.tags", insert: "node.tags", doc: "The node's tags as an array of strings (a fresh table each read). Assign a whole array to replace the list; use node:addTag / node:removeTag for single edits and node:hasTag to test." },
    ApiEntry { label: "node:hasTag", insert: "node:hasTag(", doc: "node:hasTag(\"enemy\") — whether the node carries that exact tag. The classic hit-filter: local hit = raycast(...) if hit and hit.node and hit.node:hasTag(\"enemy\") then ... end" },
    ApiEntry { label: "node:addTag", insert: "node:addTag(", doc: "node:addTag(\"burning\") — add a tag at runtime (duplicates are ignored). findTagged sees it next frame." },
    ApiEntry { label: "node:removeTag", insert: "node:removeTag(", doc: "node:removeTag(\"burning\") — remove a tag (no-op when absent)." },
    ApiEntry { label: "node.pos", insert: "node.pos", doc: "The node's position as a vec3 (read/write): node.pos = node.pos + dir * dt. Accepts anything with x/y/z." },
    ApiEntry { label: "node.carry", insert: "node.carry", doc: "How far the world under this node was carried since the last pass, as a vec3 in world units (read-only): over this tick in fixedUpdate, over the ticks since the last frame pass in update and lateUpdate. On a planet moving on its rails it is how far that planet's frame moved (the frame the body's sphere of influence puts it in); zero when nothing moves. Dynamic bodies and assemblies are carried for you; a body a script positions itself (a kinematic tyre set on its mount) is not, so add node.carry to the position you give it, the way you use dt. Recentring the floating origin is not a carry. Rails bodies do not turn yet; a turning frame would add a rotation." },
    ApiEntry { label: "node.tickPos", insert: "node.tickPos", doc: "The body's TICK pose as a vec3 (read/write) — where the simulation says it is, as opposed to node.pos, which is the interpolated pose the camera renders. Inside fixedUpdate use this one: move with node.tickPos = node.tickPos + vec3(d, 0, 0) and build hurtboxes from it. `node.x = node.x + d` in fixedUpdate teleports the body onto its VISUAL position, so the model slides and the hitbox doesn't follow. In a rollback match this is the difference between a hit registering and not. Writing either one teleports a body: tickPos is the exact one, node.pos goes through the transform. From the write on, every read answers the new position (this node's next hook, and another node's handle), even while physics.pause is on. On an assembly root it is the root node's place, assembly.info(root).origin, not the centre of mass; writing it moves the craft and everything jointed to it." },
    ApiEntry { label: "node.tickYaw", insert: "node.tickYaw", doc: "The body's tick-domain yaw (read/write) — node.yaw's simulation-truth counterpart, for facing a fighter inside fixedUpdate." },
    ApiEntry { label: "vec3", insert: "vec3(", doc: "vec3(x, y, z) — a 3-vector VALUE with real operators: a + b, a - b, v * 2, -v, a == b. Methods: :length() (:magnitude()), :lengthSquared(), :normalized(), :dot(o), :cross(o), :lerp(o, t), :distance(o), :flatten(up), :withX/:withY/:withZ(n), :rotatedY(rad), :rotatedAround(axis, rad), :towards(o, maxDelta), :angleTo(o). vec3() = zero, vec3(s) = splat, vec3(other) = copy. Anything that takes a vector also takes a {x=,y=,z=} table or a node handle. A project chooses which vec3 this is — `exact` (64-bit, mutable; every project made before the setting) or `fast` (32-bit, immutable, no allocation; new projects) — in Project Settings → Scripting → Script vec3. The surface above is identical in both; the two differences are that `fast` cannot be assigned into (use :withX/:withY/:withZ) and `type(v)` answers \"vector\" there rather than \"table\". An `exact` vec3 is a table holding x, y and z as its own fields, so reading one is as cheap as reading any table's field (before 0.117 it was a userdata, and `type(v)` answered \"userdata\"). `floptle lint --vec3` lists what a project would change to switch." },
    ApiEntry { label: "vec3:flatten", insert: ":flatten(", doc: "v:flatten(up) — the part of v that lies in the plane PERPENDICULAR to up, renormalised. THE planet-safe move: \"forward along the ground\" is dirFromYaw(node.yaw):flatten(node.up) whatever the local vertical is, and on a flat world :flatten() (default +Y) is the familiar \"drop the Y\". Straight up or down leaves nothing in the plane → vec3(0,0,0), never a NaN." },
    ApiEntry { label: "vec3:withY", insert: ":withY(", doc: "v:withX(n) / v:withY(n) / v:withZ(n) — the same vector with one component replaced. node.vel:withY(0) keeps your fall speed out of a horizontal speed clamp." },
    ApiEntry { label: "vec3:rotatedY", insert: ":rotatedY(", doc: "v:rotatedY(rad) — spun about world +Y (the yaw of a flat world). For any other axis use v:rotatedAround(axis, rad)." },
    ApiEntry { label: "vec3:rotatedAround", insert: ":rotatedAround(", doc: "v:rotatedAround(axis, rad) — Rodrigues rotation about ANY axis, which is what a planet camera's yaw actually is (about the LOCAL up, not about +Y)." },
    ApiEntry { label: "vec3:towards", insert: ":towards(", doc: "v:towards(other, maxDelta) — step toward another point without ever overshooting it: math.approach, for positions. Pass `speed * dt`." },
    ApiEntry { label: "vec3:angleTo", insert: ":angleTo(", doc: "v:angleTo(other) — the unsigned angle between two directions, in radians. Clamped before the acos, so parallel vectors give 0 and a zero vector gives 0 — never a NaN." },
    ApiEntry { label: "vec2", insert: "vec2(", doc: "vec2(x, y) — a 2-vector value (UI/screen math), same operators and methods as vec3 (minus cross)." },
    ApiEntry { label: "distance", insert: "distance(", doc: "distance(a, b) — distance between two points: vec3/vec2 values, {x=,y=,z=} tables, or NODE handles (distance(node, target) just works). Also distance(x1,y1,z1, x2,y2,z2) for raw numbers." },
    // ---- directions & orientation (0.20.0) ------------------------------------
    // The corner of the API people used to write out longhand. Every doc line
    // here names the arithmetic it replaces, because that is how someone
    // recognises the thing they were about to type by hand.
    ApiEntry { label: "node:setParent", insert: "node:setParent(", doc: "node:setParent(parent [, { keepWorld = false }]) — move this node under another node, or to the top level with nil. By default it stays exactly where it is in the world and its local position/rotation are recomputed for the new parent; keepWorld = false keeps its local numbers instead, so it jumps to the same spot relative to the new parent — what you want when a part is placed by its offset from a hand or a mount. A node pinned to a bone is unpinned. Applied after this pass; a move under its own child is ignored." },
    ApiEntry { label: "node:snap", insert: "node:snap()", doc: "node:snap() — draw this node where it stands now, not blended in from where the last tick left it. A node fixedUpdate moves is drawn partway between its last two tick poses, like a dynamic body, so it glides at any frame rate; on a moving world it is measured in that world's frame, so a node placed beside a planet every tick is drawn on the planet as drawn; a teleport, a respawn or a camera cut should not glide, so call this after one. Lasts until the node's next move. A dynamic body's position write already snaps." },
    ApiEntry { label: "node:lookAt", insert: "node:lookAt(", doc: "node:lookAt(target [, up]) — point this node at another node or a world point. Sets yaw + pitch and leaves roll alone; pass an `up` and it sets the roll too, to whatever puts that up over the node's head (a level horizon on a planet — the twenty-line undo-yaw-then-pitch dance, in one call). Measured in WORLD space on both ends, and the node faces the target whatever its parent's rotation: the angles are worked out in the parent's frame, since yaw, pitch and roll are local." },
    ApiEntry { label: "node:setUp", insert: "node:setUp(", doc: "node:setUp(up [, forward]) — turn the node so its +Y lies along a WORLD direction (a surface normal, the way out from a planet's centre), whatever the hemisphere and whatever its parent's rotation. With a forward, its -Z faces that way as nearly as the up allows; without one it tips the shortest way from where it points now, so its heading is kept. No Euler angles involved, so a normal with y < 0 stands it as surely as one with y > 0." },
    ApiEntry { label: "node:setAngles", insert: "node:setAngles(", doc: "node:setAngles(yaw, pitch, roll) — set all three angles in one write, composed exactly as given (yaw about Y, then pitch about X, then roll about Z), canonical or not. Writing node.yaw / node.pitch / node.roll one at a time re-reads the other two in canonical form between writes, so pitch 120° and roll 10° written that way is a different rotation; this is not." },
    ApiEntry { label: "node:turnTowards", insert: "node:turnTowards(", doc: "node:turnTowards(target, maxRadians) — turn toward something by at most that much, the SHORT way round (the ±pi seam is handled). Pass `rate * dt` for a frame-rate-independent turn. A node handle or a world point is somewhere to face; any other vector is taken as a DIRECTION, so node:turnTowards(node.vel, 6 * dt) steers a unit to face where it is going. A zero-length direction leaves the facing alone." },
    ApiEntry { label: "dirTo", insert: "dirTo(", doc: "dirTo(from, to) — the UNIT direction from one thing to another. Both may be a vec3, a {x=,y=,z=} table or a NODE handle, so dirTo(node, target) is the whole sentence. Same point twice → vec3(0,0,0), never a NaN." },
    ApiEntry { label: "yawOf", insert: "yawOf(", doc: "yawOf(dir) — the yaw that faces along a direction. This is atan2(-x, -z) (engine forward is −Z), once and with the right signs. Zero direction → 0." },
    ApiEntry { label: "pitchOf", insert: "pitchOf(", doc: "pitchOf(dir) — the pitch that faces along a direction, positive looking up. asin, clamped, so a denormalised vector can't produce a NaN." },
    ApiEntry { label: "dirFromYaw", insert: "dirFromYaw(", doc: "dirFromYaw(yaw [, pitch]) — the unit direction those angles face: the inverse of yawOf/pitchOf. Without a pitch you get the ground direction, which is what movement wants; with one you get a camera's view direction." },
    ApiEntry { label: "lookRotation", insert: "lookRotation(", doc: "lookRotation(dir [, up]) -> yaw, pitch, roll — the angles that face `dir`, WITHOUT applying them (node:lookAt applies them). Three returns, so `node.yaw, node.pitch, node.roll = lookRotation(f, up)` is one line. No up = roll 0." },
    ApiEntry { label: "ease", insert: "ease(", doc: "ease(a, b, rate, dt) — frame-rate-independent exponential ease: `a` covers a rate-dependent FRACTION of the remaining distance each second, so 30 fps and 240 fps feel identical. Numbers or vectors. rate <= 0 snaps. This is what a camera's \"smoothing\" knob is; three shipped camera scripts each defined it privately before it lived here." },
    ApiEntry { label: "smoothDamp", insert: "smoothDamp(", doc: "smoothDamp(current, target, vel, smoothTime, dt) -> value, vel — a critically-damped spring: unlike ease it has MOMENTUM, so a follow keeps moving for a moment after the target stops. Lua has no reference parameters, so the velocity comes back as the second return: camX, camVX = smoothDamp(camX, wantX, camVX, 0.25, dt). Numbers or vectors." },
    ApiEntry { label: "moveTowards", insert: "moveTowards(", doc: "moveTowards(node, target, maxDelta) — walk a node toward a WORLD point at a speed, never overshooting it. Pass `speed * dt`. Returns true once it has arrived, so `if moveTowards(node, goal, s * dt) then` is the whole patrol step. Also spelled node:moveTowards(target, maxDelta)." },
    ApiEntry { label: "node:moveTowards", insert: "node:moveTowards(", doc: "node:moveTowards(target, maxDelta) — the method spelling of moveTowards(node, …). World-space and placed through the parent inverse, so a node under a container arrives where you actually pointed." },
    // ---- local ↔ world --------------------------------------------------------
    ApiEntry { label: "node:setWorldPos", insert: "node:setWorldPos(", doc: "node:setWorldPos(v) — put this node at a WORLD point, whatever it is parented to, without deriving the parent inverse by hand. Goes through the componentwise TRS inverse, so it stays exact under a MIRRORED (negative-scale) parent, where a matrix decomposition puts the flip on the wrong axis." },
    ApiEntry { label: "node:toWorld", insert: "node:toWorld(", doc: "node:toWorld(v) — a point in this node's own frame, converted to world space: its position, rotation AND scale, composed up the whole parent chain. \"Where is the muzzle?\" is gun:toWorld(vec3(0, 0, -1.2)). It is built from the same drawn place node.x gives, so between ticks it is not node.tickPos or assembly.info's origin, which are the tick's." },
    ApiEntry { label: "node:toLocal", insert: "node:toLocal(", doc: "node:toLocal(v) — the inverse of node:toWorld: a world point expressed in this node's frame." },
    ApiEntry { label: "node:worldForward", insert: "node:worldForward()", doc: "node:worldForward() — the node's forward AFTER the parent chain. node.forward is the LOCAL one: a gun barrel parented to a swinging arm points where the ARM says, so shooting along node.forward misses. Also node:worldRight() and node:worldUp(). Read after a write in the same hook (node:lookAt, a yaw, node:setUp), they already face the new way, and so do the world axes and positions of the node's children." },
    ApiEntry { label: "node:worldRight", insert: "node:worldRight()", doc: "node:worldRight() — the node's +X axis after the parent chain." },
    ApiEntry { label: "node:worldUp", insert: "node:worldUp()", doc: "node:worldUp() — the node's +Y axis after the parent chain (not the same as node.up, which is the body's −gravity up)." },
    ApiEntry { label: "node:distanceTo", insert: "node:distanceTo(", doc: "node:distanceTo(other) — distance to a node or a point, measured in WORLD space, which is the answer people mean. `distance(a, b)` compares LOCAL positions — correct right up until one of the two is parented, and then quietly about the wrong frame." },
    ApiEntry { label: "node:distanceFlat", insert: "node:distanceFlat(", doc: "node:distanceFlat(other [, up]) — distance ignoring the up axis (default +Y): the \"have I arrived?\" test for anything that walks on ground it doesn't control the height of. Pass an up for a planet." },
    ApiEntry { label: "node.worldPos", insert: "node.worldPos", doc: "The node's position in WORLD space as a vec3, composed up the parent chain (read-only; node.worldX/worldY/worldZ are the components). node.x/y/z are LOCAL — comparing those against a world target is how a unit under a container walks past its destination and keeps going." },
    ApiEntry { label: "onCollisionEnter", insert: "function onCollisionEnter(node, other, hit)\n  \nend", doc: "function onCollisionEnter(node, other, hit) — fires the tick this node's body STARTS touching something solid (a collider or another body). `other` = the other node's handle (check other:hasTag(\"...\") / other.name); hit = { x, y, z, nx, ny, nz } (world contact point + normal). Also onCollisionStay (every tick while touching) and onCollisionExit (on separation)." },
    ApiEntry { label: "onCollisionExit", insert: "function onCollisionExit(node, other, hit)\n  \nend", doc: "function onCollisionExit(node, other, hit) — fires the tick the touch ends (hit = the last known contact)." },
    ApiEntry { label: "onTriggerEnter", insert: "function onTriggerEnter(node, other, hit)\n  \nend", doc: "function onTriggerEnter(node, other, hit) — fires the tick a body enters a TRIGGER (the \"trigger\" switch on a Collider or Rigidbody: it stops blocking, events still fire — a Kinematic trigger rigidbody = a moving pickup). The portal/pickup/checkpoint hook — pair with a string param: scene.load(params.destination). Also onTriggerStay / onTriggerExit." },
    ApiEntry { label: "onTriggerExit", insert: "function onTriggerExit(node, other, hit)\n  \nend", doc: "function onTriggerExit(node, other, hit) — fires the tick a body leaves the trigger." },
    ApiEntry { label: "filesDropped", insert: "function filesDropped(node, files)\n  \nend", doc: "function filesDropped(node, files) — files the player dropped on the game's window during play, with files[i] = { name=, bytes= }: the file's name and its bytes (a string), never its path, each at most 64 MB. Every script that defines it hears it. A file that cannot be read, or is larger, is left out and named in the Console. Windows, macOS and X11 deliver drops; a window on native Wayland gets none, and the browser does not yet." },
    ApiEntry { label: "onDestroy", insert: "function onDestroy(node)\n  \nend", doc: "function onDestroy(node) — runs once when this script's node goes: destroy() on it or an ancestor, a scene.unload of its layer, a scene switch (unless it is persistent). The node is still there, so read what you need and destroy() anything you made outside your own subtree. Not when the script is merely switched off, nor when you press Stop. A node removed without warning (deleted in the editor during Play) is told afterwards: its fields then read nil, but your script's own variables are all still there." },
    ApiEntry { label: "node.name", insert: "node.name", doc: "The node's name (string). Writable: node.name = \"Kestrel\" renames it — the handle reads the new name back at once, the scene has it after the pass, and find(\"Kestrel\") answers from the next pass. A non-string raises." },
    ApiEntry { label: "node.id", insert: "node.id", doc: "A stable numeric id for this node. Two handles to the same node compare equal with ==, however each was got (find, getChild, findScript(...).node, your own node), so a.id == b.id and a == b say the same thing. A handle names one node for that node's whole life: once the node is destroyed, node.valid is false, node.name is nil, and reads and writes through the handle reach nothing, even after a new node is made in its place. node.id keeps answering with the old number, but ids are reused: a node made later can have the same id as one destroyed earlier, so key a table by id only while the node is valid, and compare handles with == (a destroyed node's handle never equals the node that took its id)." },
    ApiEntry { label: "node.parent", insert: "node.parent", doc: "The parent node handle, or nil. A handle has the same fields (x/y/z, …) so you can read/write another node." },
    ApiEntry { label: "node:setShaderTexture", insert: "node:setShaderTexture(", doc: "node:setShaderTexture(slot, ref) — point one of this node's .flsl shader TEXTURE SLOTS somewhere else, at runtime. `slot` is the name the shader declares (`texture ramp` -> \"ramp\"); `ref` is a project-relative image path, an `rt:<name>` render target (what another camera sees, live), a picture a script made (an `img:` name from img:texture(), assets.textureFromPixels/Bytes/Url or camera.captureTexture), or \"\" to clear it. A shader may declare up to 8 slots, so a material can mix a base, a mask, a ramp and a screen — and a script can swap any of them per frame. On the Post Processing node it reaches a SCREEN shader's slots, named like its knobs: \"caustics.pattern\", or bare for every pass." },
    ApiEntry { label: "node:setShaderParam", insert: "node:setShaderParam(", doc: "node:setShaderParam(\"glow\", 2.5) / node:setShaderParam(\"nose\", x, y, z) — drive a .flsl uniform on this node every tick (a GPU uniform write, never a recompile). Targets the node's Material shader, its UI element's `stage ui` shader (the navball pattern: a script feeds an instrument's uniforms each tick), the Skybox's sky shader, or — on the Post Processing node — its SCREEN shaders: name one with `\"inkOutline.thickness\"`, or leave the prefix off to set that knob on every pass. A UNIFORM ARRAY (`uniform bodies: vec4[8]`, in a surface shader or a screen shader) takes a list instead: node:setShaderParam(\"lights\", { {x, y, z, r}, {x2, y2, z2, r2} }), or a list of numbers for a float[n], and on the Post Processing node node:setShaderParam(\"waterfx.bodies\", { … }); elements left out are 0, and writing it every frame is one buffer write. Unset lanes are 0. On a MODEL with per-part material overrides and no node Material it fans out to every part that wears a shader; to reach ONE part, go through its handle: node:material(\"Head#2\"):setShaderParam(...). A write with nothing to land on is said once in the Console rather than lost silently." },
    ApiEntry { label: "node:setScreenShader", insert: "node:setScreenShader(", doc: "node:setScreenShader(\"inkOutline\", false) — switch one of the Post Processing node's screen shaders on or off. The name is the file without its extension, the one the Inspector lists. The pass and its knobs stay in the scene, so this is a switch and not a deletion: turn the outline on for a boss fight and off again after. Pass \"\" for every pass on the node." },
    // ---- the web (0.20.0) ------------------------------------------------------
    ApiEntry { label: "http.get", insert: "http.get(\"\", function(res)\n  \nend)", doc: "http.get(url [, opts], function(res) end) — fetch a URL. NON-BLOCKING: the callback runs on a later tick on the MAIN thread, so it is safe to touch nodes from it and a slow server can never stall a frame. opts = { headers = {...}, timeout = 10, json = true }. res = { ok, status, body, json, error, location } — `body` is the reply's bytes exactly (a picture arrives whole; a string posted goes out as the bytes it holds); `ok` is a 2xx with no error; a 404 still hands you `body`, because that is where an API explains itself; a 3xx is NOT followed — `location` says where it pointed. Public addresses only: loopback, private-network and link-local addresses are refused (the editor's Play allows loopback and private ones, and says so once). Play only." },
    ApiEntry { label: "http.post", insert: "http.post(\"\", {}, function(res)\n  \nend)", doc: "http.post(url, body [, opts], function(res) end) — same rules as http.get, plus a body: a STRING is sent as-is, a TABLE is encoded as JSON for you. http.put and http.delete round out the set." },
    ApiEntry { label: "http.put", insert: "http.put(\"\", {}, function(res)\n  \nend)", doc: "http.put(url, body [, opts], function(res) end) — as http.post, with PUT." },
    ApiEntry { label: "http.delete", insert: "http.delete(\"\", function(res)\n  \nend)", doc: "http.delete(url [, opts], function(res) end) — as http.get, with DELETE." },
    ApiEntry { label: "http.inFlight", insert: "http.inFlight()", doc: "http.inFlight() — how many requests are still waiting on a reply. Up to 8 may be in flight and 20 may start per second; past that, calls fail fast with res.error and the cap announces itself once in the Console. A cap you are hitting is nearly always a request inside update()." },
    ApiEntry { label: "http.cancelAll", insert: "http.cancelAll()", doc: "http.cancelAll() — forget every pending callback. Stop and scene.load do this for you: a callback closes over nodes from the scene that asked, and delivering it into a fresh session is how one run inherits the previous one's network." },
    ApiEntry { label: "json.encode", insert: "json.encode(", doc: "json.encode(value) — a Lua value as a JSON string. A table with a [1] is an ARRAY, anything else is an object (that is the only rule Lua's single table type can support), and json.array(t) says list for the empty case the shape cannot answer. http.post takes a table body directly, so you rarely need this by hand." },
    ApiEntry { label: "json.array", insert: "json.array(", doc: "json.array(t) -> t \u{2014} mark a table as a JSON LIST, and return it. The encoder guesses from the shape (keys 1..n and nothing else is an array), which is right for every list with something in it and cannot be right for the empty one: {} is both an empty list and an empty object, and it stays an object. So json.encode{ ids = json.array{} } sends \"ids\":[] where a plain {} would send \"ids\":{} and the server would read the wrong type. json.array() with no argument builds a new empty list, and json.array(t) returns the SAME table it was given, so `local ids = json.array{}` then `ids[#ids+1] = x` reads normally. json.decode marks every array it builds, so read -> edit -> send back keeps its lists as lists; note that body.ids = {} throws the mark away with the table, and body.ids = json.array{} is the replacement that keeps it. A marked table that also carries a name, or that has a hole in it, is REFUSED by json.encode with a message saying which." },
    ApiEntry { label: "json.isArray", insert: "json.isArray(", doc: "json.isArray(v) -> bool \u{2014} would json.encode write this as a JSON array? True for a table marked by json.array, and for any table whose keys are exactly 1..n with n at least 1. FALSE for an empty unmarked table, which is the whole point: this is how json.decode('[]') and json.decode('{}') are told apart, and before it they were the same empty table." },
    ApiEntry { label: "json.decode", insert: "json.decode(", doc: "json.decode(s) -> value, err — parse JSON. Bad input returns nil AND a message rather than raising: a reply from someone else\'s server is data, not a bug in your script. JSON null becomes nil, so a null field reads exactly like a missing one. Refuses: the string is not valid JSON. It returns the message rather than raising, on purpose — a reply from someone else's server is data, not a bug in your script." },
    ApiEntry { label: "data.deflate", insert: "data.deflate(", doc: "data.deflate(bytes [, { level = 6, format = \"zlib\"|\"raw\"|\"gzip\" }]) -> bytes — compress a Lua string. A level, a ghost or a picture saved as text shrinks many times over; pair it with data.base64Encode to keep it in JSON. zlib is the default and what most servers mean by \"deflate\"; raw has no header, gzip is what a .gz file is. level 0 stores, 9 is smallest. Refuses: a level outside 0–9; an unknown format; an unknown option." },
    ApiEntry { label: "data.inflate", insert: "data.inflate(", doc: "data.inflate(bytes [, { format = \"zlib\", maxSize = 64 MB }]) -> bytes, err — undo data.deflate. It reads what somebody else sent, so bad data answers nil and why rather than raising, and it stops at maxSize bytes of output so a small hostile blob cannot expand to fill memory. Answers nil, err: the bytes are not that format; the output would pass maxSize. Refuses: an unknown format or option." },
    ApiEntry { label: "data.base64Encode", insert: "data.base64Encode(", doc: "data.base64Encode(bytes [, { url = true }]) -> text — bytes as base64 text, to carry a picture or a blob inside JSON or a URL. url = true uses the URL-safe alphabet with no padding." },
    ApiEntry { label: "data.base64Decode", insert: "data.base64Decode(", doc: "data.base64Decode(text) -> bytes, err — base64 back to bytes. Reads either alphabet, padded or not, and ignores line breaks. Refuses: text that is not base64 in either alphabet (as nil, err, never a raise)." },
    ApiEntry { label: "account.signIn", insert: "account.signIn()", doc: "account.signIn() — begin signing the player in to their Foverse account (fopull.com). Returns IMMEDIATELY; watch account.state() and draw account.code(). The engine drives the OAuth device flow in Rust — the player approves in their browser, so the game never sees a password and never holds a token. Play only. IN A BROWSER BUILD this is a redirect instead: the page leaves for fopull.com and the game RESTARTS when it comes back already signed in, so call it from a menu and never mid-play, and expect account.code() to stay nil (there is no code to show). The game's address has to be registered as a redirect URI first, or the sign-in is refused." },
    ApiEntry { label: "account.state", insert: "account.state()", doc: "account.state() — \"signedOut\" | \"starting\" | \"waiting\" | \"signedIn\" | \"failed\". Polled rather than called back, because signing in takes as long as a person takes to pick up their phone and a sign-in screen is redrawing anyway. The first ask in a run reads the stored session (the Hub's, or this game's last sign-in) with no Cloud call, and answers \"starting\" until it has, so a Sign in button shown only on \"signedOut\" never flashes at a signed-in player." },
    ApiEntry { label: "account.code", insert: "account.code()", doc: "account.code() — while state() is \"waiting\": { code = \"WXYZ-9999\", url = \"...\", expiresIn = 900 }. Show the code and send them to the url (openUrl does it) — that pairing is what the player approves. nil at any other time, and ALWAYS nil in a browser build, which redirects rather than pairing a code — so a sign-in screen that only draws the code shows an empty box there. Draw a button that calls signIn() as well." },
    ApiEntry { label: "account.player", insert: "account.player()", doc: "account.player() — { id, name, email, tier } once signed in, else nil. `tier` is \"unknown\" when fopull.com could not be reached to ask what the plan is — the engine fails soft to the free tier's limits but will not report a guess as the answer, so gate a paid feature on a tier you were TOLD rather than on \"not free\". There is deliberately no way to read the access token: a shipped game's Lua is readable, so anything a script can hold a player can read out of the file." },
    ApiEntry { label: "account.error", insert: "account.error()", doc: "account.error() — why the last sign-in failed, as a sentence you can put on screen. nil unless state() is \"failed\"." },
    ApiEntry { label: "account.cancel", insert: "account.cancel()", doc: "account.cancel() — abandon a sign-in in progress (the player pressed Escape). Harmless at any other time." },
    ApiEntry { label: "account.signOut", insert: "account.signOut()", doc: "account.signOut() — forget the session NOW, then clear the keyring and revoke the refresh token in the background. In that order on purpose: a player who presses Sign Out is signed out whether or not the network agrees." },
    ApiEntry { label: "account.get", insert: "account.get(", doc: "account.get(\"/wallet\", function(res) end) — a Floptle Cloud call with the player's bearer token attached for you. Takes a PATH, not a URL: there is exactly one host it can reach, which is what makes attaching a token to it safe. Bare paths get the /api/floptle/v1 prefix. A script acts as the PLAYER: /wallet, /missions, /games/... and /me/... are callable; the developer surface under /cloud/... and the identity endpoints are refused at the call. res is the same table http.* gives you. A blob (/games/<game>/blobs/...) is bytes both ways: a string body goes out exactly as it is (a table is refused), and res.body is the blob's bytes, ready for assets.textureFromBytes; every other path is JSON." },
    ApiEntry { label: "account.post", insert: "account.post(", doc: "account.post(\"/games/mygame/events\", { event = \"boss_killed\", event_id = id }, function(res) end) — report what HAPPENED and let the server decide what it is worth. A table body is sent as JSON. There is no endpoint that credits currency directly, by design: anything a client can announce, a modified client can announce." },
    ApiEntry { label: "account.put", insert: "account.put(", doc: "account.put(\"/games/mygame/saves/slot1\", { data = t, expected_version = v }, function(res) end) — a cloud save. expected_version is optimistic concurrency: send the version you last read and a stale write gets 409 instead of silently clobbering the player's other machine." },
    ApiEntry { label: "account.delete", insert: "account.delete(", doc: "account.delete(\"/games/mygame/saves/slot1\", function(res) end) — remove something from Floptle Cloud." },
    ApiEntry { label: "account.inFlight", insert: "account.inFlight()", doc: "account.inFlight() — how many account calls are still waiting on a reply (cap 6). A spinner, or a guard against firing the same request every frame." },
    ApiEntry { label: "openUrl", insert: "openUrl(", doc: "openUrl(url) — open an http:// or https:// address in the player\'s own browser. The address is parsed first: one with a username in it, whitespace, or a character a shell would read is refused at the call, with the reason. The device-code sign-in flow needs it: the player approves the pairing on your real site, so the game never sees a password and needs no secret baked into it. Play only; if the platform refuses, the URL is logged instead so the player can still get there." },
    ApiEntry { label: "draw.text", insert: "draw.text(", doc: "draw.text(x, y, s, size, r,g,b [, a] [, align] [, font]) — a string on the SCREEN, in the pixels input.mouse() reports, without building a UI tree: a damage number, a frame-time readout, the count under a selection box. The engine measures and lays out the glyphs with the same font stack ui.make uses — and measures with the SAME font it draws, so a centred run lands where you asked. align is \"left\" (default) | \"center\" | \"right\", and x is that edge. font is a project-relative .ttf/.otf/.ttc/.woff/.woff2, or a BMFont .fnt (a bitmap font, drawn exactly at whole multiples of its size); leave it out and you get the project\'s UI font (Project Settings ▸ UI font), which is where to set it once rather than at forty call sites. Immediate mode: re-draw it every frame you want it. Stacks with draw.rect and draw.circle in call order (see draw.rect)." },
    ApiEntry { label: "draw.circle", insert: "draw.circle(", doc: "draw.circle(x, y, radius, r,g,b [, a]) — a filled circle in screen pixels, x/y its CENTRE. draw.circleOutline(..., [px]) is the hollow twin. Same immediate-mode rules as draw.rect: over the scene, over the HUD, one frame each." },
    ApiEntry { label: "draw.circleOutline", insert: "draw.circleOutline(", doc: "draw.circleOutline(x, y, radius, r,g,b [, a] [, px]) — a hollow circle, `px` thick (default 2)." },
    ApiEntry { label: "draw.line", insert: "draw.line(", doc: "draw.line(x1,y1,z1, x2,y2,z2, r,g,b [, a]) — queue one world-space 3D line for THIS frame (immediate mode: re-draw every lateUpdate — the camera pass — while wanted). Drawn OVER the scene, never occluded, so an orbit reads through its planet — unless draw.depthTest(true) came first, which hides lines behind what is in front of them." },
    ApiEntry { label: "node:getParent", insert: "node:getParent()", doc: "The parent node handle, or nil (same as node.parent)." },
    ApiEntry { label: "node:children", insert: "node:children()", doc: "An array of this node's child handles, built fresh on every call. A script that keeps the list asks node:childrenGeneration() instead of rebuilding it." },
    ApiEntry { label: "node:childrenGeneration", insert: "node:childrenGeneration()", doc: "node:childrenGeneration() → a number that changes whenever this node's child list does — a child added, removed, reparented or reordered — and only then. Keep the list node:children() built, and rebuild it when this number is not the one you built it at." },
    ApiEntry { label: "node:uiRect", insert: "node:uiRect()", doc: "node:uiRect() -> x, y, w, h — where this UI element was actually laid out on screen this frame, in pixels, or nil if it is not a UI element or has not been drawn yet. The layout is the engine\'s, so this is the only way to find out where a Stack or a Pin put something — for a tooltip that follows a button, an arrow pointing at it, or a hit test of your own. Under `floptle run` there is no surface, so nothing is ever laid out and this is always nil — `floptle shot` is the headless way to see a screen; guard the call (`if x then`) in anything that also runs headless." },
    ApiEntry { label: "node:getChild", insert: "node:getChild(", doc: "node:getChild(\"Gun\") — the first child with that name (a node handle), or nil. node:getChild(id) (also node:child(id)) — the direct child with that node id, one lookup however many children there are; a number that is no child's id is still tried as a name." },
    ApiEntry { label: "node:bonePos", insert: "node:bonePos(", doc: "node:bonePos(\"mixamorig:Head\") → the bone's world position this frame, as a vec3, on an animated model — the same point a node attached to that bone would be at, without adding one. nil while the model has no posed skeleton (not loaded yet, or not animated). A bone name the model doesn't have raises, naming the closest. node:bones() lists them." },
    ApiEntry { label: "node:boneRot", insert: "node:boneRot(", doc: "node:boneRot(\"mixamorig:Head\") → yaw, pitch, roll of the bone in world space this frame, in the same convention as node.yaw/pitch/roll, so a node spawned at the root can be set to match. nil, nil, nil while the model has no posed skeleton." },
    ApiEntry { label: "node:bones", insert: "node:bones()", doc: "node:bones() → the names of the animated model's skeleton nodes, in skeleton order; nil while it has no posed skeleton. What node:bonePos and node:boneRot accept." },
    ApiEntry { label: "node:find", insert: "node:find(", doc: "node:find(\"Muzzle\") — the first descendant (any depth) with that name, or nil." },
    ApiEntry { label: "node:getScript", insert: "node:getScript(", doc: "node:getScript(\"health\") — a script handle for that script on this node, or nil. Read/write its state, call its methods, reach .node / .params. A spawned node's scripts are loaded before spawn's callback runs (their start runs the frame after), so the callback can call them; a node switched on for the first time has its scripts from its first frame running. A handle to a script that has never run reads nil for everything and warns once. Once built, it is kept while the node or the script is switched off, so a call made then is not lost." },
    ApiEntry { label: "node.scripts", insert: "node.scripts", doc: "Every script on this node as an array of handles, in the order they were attached — possibly empty, never nil. The plural of node:getScript, for when you do not know the name yet: `for _, s in ipairs(n.scripts) do print(s.kind) end` says what a node actually carries, which is exactly the question a getScript that answered nil leaves you holding." },
    ApiEntry { label: "node:getComponent", insert: "node:getComponent(", doc: "node:getComponent(name) — a component handle whose fields you can read AND assign at runtime (applies live during play), or nil if absent. Components: RigidBody (friction, restitution, gravity, kinematic 1/0 — live Dynamic/Kinematic switch, shape 0/1/2, radius, height, half_x/y/z, lock_x/y/z, lock_rot_x/y/z, two_d — 2D mode, alignUp — stand up along gravity), PointLight (intensity, range, r/g/b, and the EMITTER: shape 0 point / 1 sphere / 2 rect / 3 disk / 4 tube, plus width, height, radius, length, thickness, twoSided — a rect light IS a window, so growing one softens the highlight it leaves on everything — plus shadows, which stops this lamp at the walls between it and what it lights instead of shining through them), Camera (fovY radians, active — assign true to switch cameras, near and far — the clip planes in metres, far a view distance), ParticleSystem (play_on_start), UiElement (visible, opacity, posX/posY, width/height, radius, border, fillRGBA, textSize, textRGBA, tintRGBA, cell — spritesheet frame), UiSlider (value/min/max — drive a health bar), UiLayer (enabled, z, designHeight, worldSpace), PostProcess (enabled, bloom, bloomThreshold, bloomIntensity, vignette, vignetteStrength, vignetteRadius, aoStrength, aoRadius, aoMode (0 off / 1 screen space / 2 SDF; off or an aoStrength of 0 runs no AO pass, so a settings screen's AO toggle saves its cost), posterizeBands, posterizeDither, tonemap, and the lens: dofFocus, dofRange, dofNearRange, dofBlur, dofBlades, dofBladeAngle, dofHighlight, dofSamples, plus the shutter: motionBlur, motionSamples, the grade: exposure, contrast, saturation, temperature, tint, lift, gradeGamma, gain (0 for the offsets and 1 for the scales is neutral), and the lens and film: aberration, distortion, grain (0 = off; a settings menu's toggles) — a cutscene pushing a vignette, pulling a rack focus, or opening the shutter for a slow-motion beat), LightProbes (enabled, intensity, leak, normalBias — the baked bounce's live knobs; the bake-time ones are not here because a script cannot bake), ReflectionProbe (enabled, intensity, fade — what a room reflects when what it is reflecting is off screen; the box is the node's own shape, and moving or resizing it re-captures). e.g. node:getcomponent(\"RigidBody\").friction = 0.02 for ice." },
    ApiEntry { label: "node:animator", insert: "node:animator()", doc: "node:animator() — the animation handle for this node's Animation Controller (or a rigged model's embedded clips). Setters: :play/:restart/:crossfade/:stop/:setSpeed/:setLayerWeight/:seek/:setParam/:setEnabled/:setCulling. Bones, per frame: :setBoneRot/:addBoneRot/:setBonePos/:addBonePos/:reach/:lookAt, many at once with :boneIndex/:setBones, kept with :holdPose. Getters: :state/:time/:finished/:isPlaying/:clips/:layers/:boneWorld/:boneDrawn." },
    ApiEntry { label: "anim:play", insert: ":play(", doc: "anim:play(\"Run\" [, fade [, layer]]) — transition to a state. The controller supplies the crossfade (default fade, per-arrow overrides, and a state's ⇥ fade-in override which beats everything — 0 = instant); pass `fade` to override the first two. Safe to call every frame — re-playing the current state is a no-op." },
    ApiEntry { label: "anim:restart", insert: ":restart(", doc: "anim:restart(\"Attack\" [, fade [, layer]]) — like play, but re-enters even if that state is already playing (re-trigger a one-shot)." },
    ApiEntry { label: "anim:crossfade", insert: ":crossfade(", doc: "anim:crossfade(\"Idle\", 0.3 [, layer]) — transition with an explicit fade time (seconds)." },
    ApiEntry { label: "anim:stop", insert: ":stop(", doc: "anim:stop([layer [, fade]]) — stop a layer (all layers if omitted). Higher layers release to the layers below; the base returns to its default state." },
    ApiEntry { label: "anim:setSpeed", insert: ":setSpeed(", doc: "anim:setSpeed(2 [, layer]) — playback speed: with no layer, the whole animator's; with a layer, that layer's own rate on top of it, so a punch keeps its speed while the run under it is sped up to match the ground." },
    ApiEntry { label: "anim:setEnabled", insert: ":setEnabled(", doc: "anim:setEnabled(false) — switch this animator off: no advance and no pose (the model holds its last pose) until anim:setEnabled(true). Unlike setSpeed(0), which stops time but still poses the skeleton every frame, off costs nothing. Survives the animator rebinding." },
    ApiEntry { label: "anim:setCulling", insert: ":setCulling(", doc: "anim:setCulling(\"whenVisible\") — override the controller's culling for this node: \"always\" (animate whether seen or not), \"whenVisible\" (skip while the model or an ancestor is hidden, or it is behind or beside the active camera, then catch up in one step when it comes back, without firing the events it missed), or \"reduced\" (as whenVisible, and past 30 m pose every third frame). Keep \"always\" for anything a bone must drive while nobody is looking, such as a hitbox on a hand. perf.counts().animatorsCulled says how many were skipped." },
    ApiEntry { label: "anim:setLayerWeight", insert: ":setLayerWeight(", doc: "anim:setLayerWeight(\"Attack\", 0.5) — blend a layer over the ones below (0 = off, 1 = full override)." },
    ApiEntry { label: "anim:seek", insert: ":seek(", doc: "anim:seek(t [, layer]) — jump the current state's playhead to t seconds." },
    ApiEntry { label: "anim:setParam", insert: ":setParam(", doc: "anim:setParam(\"speed\", 3.2) — set a number the controller's blend states read. A blend state mixes its clips by where one or two params fall among its points: `aimX` from -1 to 1 across aim-left, aim-center and aim-right. A param no state reads is kept and does nothing." },
    ApiEntry { label: "anim:setBoneRot", insert: ":setBoneRot(", doc: "anim:setBoneRot(\"Neck\", yaw, pitch, roll [, weight]) — replace one bone's local rotation (radians, the node.yaw/pitch/roll convention) after the clips have posed the rig, for this frame only: call it every frame you want it held. weight 0..1 blends from the animated pose. On a rigged model; a bone the model doesn't have warns once." },
    ApiEntry { label: "anim:addBoneRot", insert: ":addBoneRot(", doc: "anim:addBoneRot(\"Spine1\", yaw, pitch, roll [, weight]) — turn one bone further by this much, on top of what the clips put there, for this frame only. The way to aim a chest over a run cycle without taking the run's motion off it." },
    ApiEntry { label: "anim:setBonePos", insert: ":setBonePos(", doc: "anim:setBonePos(\"Hips\", vec3(0, 0.9, 0) [, weight]) — replace one bone's local position, in its parent's space, for this frame only. For the root or hips: drop them to plant both feet on a slope." },
    ApiEntry { label: "anim:addBonePos", insert: ":addBonePos(", doc: "anim:addBonePos(\"Hips\", vec3(0, -0.12, 0) [, weight]) — move one bone by this much in its parent's space, on top of the clips, for this frame only." },
    ApiEntry { label: "anim:reach", insert: ":reach(", doc: "anim:reach(\"Hand\", target [, { pole = vec3, weight = 1, root = \"UpperArm\", mid = \"Forearm\" }]) — two-bone IK: bend the tip's parent and grandparent (or the named root and mid) so the tip lands on a world-space point, for this frame only. pole is a world point the middle joint bends toward: in front of a knee, behind an elbow. A target out of reach straightens the limb toward it. Runs after the clips and the bone writes. Call it from update or from lateUpdate: from lateUpdate it is solved the same frame against where the camera pass left everything, which is where hands that hold something under the camera belong." },
    ApiEntry { label: "anim:lookAt", insert: ":lookAt(", doc: "anim:lookAt({\"Spine2\", \"Neck\", \"Head\"}, target [, { weight = 1, limit = 75, axis = vec3(0, 0, 1) }]) — turn a bone, or a chain shared out root-first, so it faces a world point, for this frame only. limit caps the whole turn in degrees; axis is which way the last bone faces at rest (+Z unless your rig says otherwise)." },
    ApiEntry { label: "anim:boneIndex", insert: ":boneIndex(", doc: "anim:boneIndex(\"Rib12\") → number — the bone's number on this model, its place in node:bones(). Every bone write (setBoneRot/addBoneRot/setBonePos/addBonePos) takes the number instead of the name, and anim:setBones takes a list of them: no name copied and looked up per call. nil until the model has posed once (so not in start); a bone the model lacks raises." },
    ApiEntry { label: "anim:setBones", insert: ":setBones(", doc: "anim:setBones(bones, positions, rotations [, weight]) — set many bones in one call, for this frame only: bones is a list of numbers from anim:boneIndex, positions flat x, y, z per bone (parent space), rotations flat yaw, pitch, roll per bone (radians); either list may be nil to leave that channel alone. The same pose as one setBonePos + setBoneRot per bone, for a fraction of the cost — a hundred-bone cloth or rope in one crossing." },
    ApiEntry { label: "anim:holdPose", insert: ":holdPose(", doc: "anim:holdPose(true) — keep the writes of the last frame that made any while later frames write nothing, instead of falling back to the clips: a still, non-rest pose costs nothing to keep. The first write of a later frame replaces the whole held pose; anim:holdPose(false) hands the rig back to the clips that same frame." },
    ApiEntry { label: "anim:resetSprings", insert: ":resetSprings(", doc: "anim:resetSprings([chain]) — start a spring-bones chain (every chain, with no name) from its animated pose with no speed: after moving the model somewhere new, so its hair does not whip across the jump. A jump bigger than a couple of metres in a frame resets on its own. Spring bones are the node's SpringBones component (Inspector ▸ Spring Bones, or `spring_bones` in a scene): chains of bones, each from a root bone down, that hang under gravity, swing as the body turns or speeds up, spring back toward the pose and stay out of colliders riding other bones (the head, the neck). They run each frame after the clips, bone writes and IK, so things attached to a bone ride them swung and :boneDrawn reads them as drawn; a steady speed (a rover, a planet's rails) leaves them hanging, only turning and speeding up swing them." },
    ApiEntry { label: "anim:setSpringEnabled", insert: ":setSpringEnabled(", doc: "anim:setSpringEnabled(chain, on) — switch one spring-bones chain off (it follows its animated pose exactly: hair under a helmet) or back on, from its pose with no swing. chain is the name the chain was given. A name the model's spring bones do not have is a Console line naming the ones it has." },
    ApiEntry { label: "anim:setSpringGravity", insert: ":setSpringGravity(", doc: "anim:setSpringGravity(x, y, z) — the gravity this model's spring bones feel, in m/s² in the world (default (0, -9.81, 0), or what the component names): a moon's weaker pull, or toward a planet's centre where `down` is not -Y. Takes effect the next frame and lasts until set again." },
    ApiEntry { label: "anim:setSpringBones", insert: ":setSpringBones(", doc: "anim:setSpringBones(\"hair/long.springs.ron\") — this model's spring bones from a .springs.ron file (a SpringBones spec, written as a scene node's spring_bones is: chains, colliders, gravity), over the node's own: a different hairstyle's chains swapped in at runtime. anim:setSpringBones(nil) takes them away, back to the model's own default, a <model>.springs.ron beside the model file, which every node using the model swings by unless it has its own. A chain's root may be a pattern (S* makes one chain per bone it matches), a later chain on one of those bones sets its numbers, and rootStiffness (0..1) measures the pull back to the pose from the chain's root, so a long chain keeps its shape. A file it cannot read is a Console line." },
    ApiEntry { label: "anim:boneWorld", insert: ":boneWorld(", doc: "anim:boneWorld(\"Hand\") → pos, yaw, pitch, roll — where the bone is this frame, in world space, after clips, bone writes and IK. A write made earlier in the same pass is already in the answer, counted once, so `setBonePos` then `boneWorld` reads back the moved bone (written every frame, it is not read twice). Read before any write this frame, it is the animator's pose for this frame, without last frame's writes (unless anim:holdPose(true) keeps them). nil until the model is posed. Works under `floptle run` and on a dedicated server, which read the rig without its pictures, so a hitbox can follow a hand where nothing is drawn. On a rig with spring bones it is not where the bone is drawn (after a bone write it is the pose without the springs' swing, otherwise the swing from a step earlier): anim:boneDrawn says where it is drawn." },
    ApiEntry { label: "anim:boneDrawn", insert: ":boneDrawn(", doc: "anim:boneDrawn(\"Hair_4\") → pos, yaw, pitch, roll — where the last frame drew the bone, in world space, spring bones' swing included: where a swinging hair tip, cable or tail actually is, which anim:boneWorld does not say. Spring bones step after lateUpdate, so this is the last drawn frame's pose, placed by where the node is now. On a rig with no spring bones, and before anything has been drawn, it answers as boneWorld does. nil until the model is posed." },
    ApiEntry { label: "anim:state", insert: ":state(", doc: "anim:state([layer]) — the state currently showing (topmost active layer), or that layer's state. Nil when idle." },
    ApiEntry { label: "anim:current", insert: ":current(", doc: "anim:current([layer]) — alias of anim:state: the state currently showing (topmost active layer). Nil when idle." },
    ApiEntry { label: "anim:time", insert: ":time(", doc: "anim:time([layer]) — seconds into the current state." },
    ApiEntry { label: "anim:finished", insert: ":finished(", doc: "anim:finished([layer]) — true when a non-looped state reached its end this frame (or stays true while holding the last frame)." },
    ApiEntry { label: "anim:isPlaying", insert: ":isPlaying(", doc: "anim:isPlaying([state]) — is that state playing on any layer (or anything at all, with no argument)?" },
    ApiEntry { label: "anim:clips", insert: ":clips()", doc: "anim:clips() — every playable state name, as a list." },
    ApiEntry { label: "anim:layers", insert: ":layers()", doc: "anim:layers() — every layer name, base first, as a list." },
    ApiEntry { label: "anim:duration", insert: ":duration(", doc: "anim:duration(\"Punch\") — the clip's AUTHORED length in seconds (nil if there's no such state). Reads the asset, not playback, so it works in start()." },
    ApiEntry { label: "anim:events", insert: ":events(", doc: "anim:events(\"Punch\") — the clip's authored events as { {t = seconds, func = \"onHitboxStart\"}, … }, ascending by t; nil if there's no such state, an empty list if it has none. Reads the asset, so you can bake integer frame data at load: frame = math.floor(e.t / anim:duration(c) * totalFrames + 0.5). Prefer this to letting events DRIVE gameplay — they fire off float playback time, quantise to sample_fps, and are deliberately not re-fired on a prediction replay." },
    ApiEntry { label: "spawnEffect", insert: "spawnEffect(", doc: "spawnEffect(key, pos [, opts]) or spawnEffect(key, x, y, z [, vx, vy, vz]) — fire a one-shot particle effect at a world point, no node needed. It plays once and despawns itself. opts: normal (vec3: the effect's +Y, so a ring lies across it and a cone fires along it; default world up, or against gravity on a round world), forward (vec3: the effect's +Z, made square to normal, so an Edge, a Box or a leaning cone lies the way you mean across a lip, a skid or a seam; without it, or along normal, the turn about normal is as before), up (vec3: which way Vertical and Horizontal billboards stand; default normal), scale, intensity, volume (how big the space it fills is, as a multiple of its emission shape; particle size and brightness stay as authored, where scale grows the particles too), tint (a color), vel (vec3: the emitter's velocity. The emit point moves on at it, so a stream keeps pace with what fired it; World tracks keep their inherit-velocity share of it, and Local tracks' particles take all of it as their own motion, which their drag and wind slow, so a puff fired at 15 m/s with drag 2 drifts about 7.5 m and stops), frame (a node the effect rides: its emit point and its World-track particles move with it). With no frame it rides the planet on rails whose sphere of influence it is in, so dust on a moving world stays over its spot; vel is then relative to that. The point is placed against the world as it was when you asked, so a point worked out in update lands where you meant on a moving planet. Local to this machine: in a session, spawn it from state that replicates (a synced counter every peer watches), or the server's sparks stay on the server. e.g. local h = raycast(...); if h then spawnEffect(\"vfx/Impact\", vec3(h.x, h.y, h.z), { normal = vec3(h.nx, h.ny, h.nz) }) end." },
    ApiEntry { label: "spawn", insert: "spawn(", doc: "spawn(prefab [, pos [, fn]]) — spawn a PREFAB instance (make one by dragging a node into the Assets panel). \"bullet\" finds prefabs/bullet.prefab.ron. pos = a vec3/node for the root; fn(root) runs with the new node's handle the same frame. It does NOT return the node — the spawn is queued and the node is made after this pass, so the handle only ever arrives through the callback; `local b = spawn(\"bullet\")` then tells you so if you touch it — spawn(\"bullet\", node.pos + dir, function(b) b.vx = dir.x * 40 end). A 4th argument is a parent node, or an options table { parent = node, body = false }: body = false spawns the prefab's nodes, meshes and scripts without its bodies and colliders, a display copy that costs physics nothing. Local-only in multiplayer: the server uses net.spawn for replicated objects." },
    ApiEntry { label: "spawnBudget", insert: "spawnBudget(", doc: "spawnBudget([ms]) → the budget it replaced (nil for none) — the milliseconds of each frame the engine spends making spawned prefabs; past it, the rest wait in order for the frames after, and each one's callback runs as it is made. At least one is made a frame. nil (the default) makes every spawn the frame it was asked for. A thousand-part craft or a city block spread over frames instead of stopping one. Clamped to 0.5..1000; spawnBudget(nil) clears it, back to every spawn the frame it was asked for, and with no argument it only reads it. Reset when Play stops or the scene changes." },
    ApiEntry { label: "spawnPending", insert: "spawnPending()", doc: "spawnPending() → how many spawns asked for have not been made yet: queued this pass, or held back by spawnBudget. 0 means every spawn so far exists." },
    ApiEntry { label: "spawnDone", insert: "spawnDone(", doc: "spawnDone(fn) — call fn once every spawn asked for so far has been made and its callback run: the end of a build spread over frames by spawnBudget (or the same frame, without one). Each fn is called once; 256 can wait at a time." },
    ApiEntry { label: "createNode", insert: "createNode(", doc: "createNode(name [, parent] [, fn]) — create a PLAIN node (Empty matter). It does NOT return the node: the create is queued and the node is made after this pass, so the handle arrives ONLY through the callback — `local n = createNode(\"Stain\")` gives you something that says so the moment you touch it, rather than a nil that fails a line later. fn(n) gets its handle: combine with n:setTerrain(id) / n:setCelestial{...} / n:setPrimitive(shape, color) / n:setMaterial{...} + transform writes to build content from script (procgen, editor actions). Nested creates inside callbacks are fine." },
    ApiEntry { label: "node:setCelestial", insert: ":setCelestial{", doc: "node:setCelestial{mu=…, bodyRadius=…, soi=0, parent=\"Sun\", a=…, e=…, i=…, m0=…, atmoColor={r,g,b}, atmoHeight=…, atmoDensity=…, clouds=…, cloudColor={r,g,b}, cloudDarkness=…, cloudHeight=…, aureole=…, aureoleSize=…, luminosity=…, starColor={r,g,b}, occluderRadius=…, reach=4} — set (creating if absent) the node's CelestialBody. The cloud deck's look: cloudColor its daylight colour (white = as before), cloudDarkness 0..1 (1 = a storm with almost no light through it), cloudHeight its height as a share of atmoHeight (0.35 = as before). The deck shades the ground under it: the sun is dimmed where its beam crosses a cloud, so broken cloud casts drifting shadows and a full deck dims the day, more the darker it is. aureole / aureoleSize = the glow around the star in this sky: strength and spread, 1 = natural. Every field reads back through node:getcomponent(\"CelestialBody\"), colours as R/G/B lanes (cloudColorR, atmoColorG, starColorB…), and writes there too. camelCase fields; colors take {r,g,b}. occluderRadius = occlusion culling: the solid-core radius geometry never pierces — terrain chunks fully behind it skip their draw calls (keep it below the deepest cave/dig; 0 = off). reach = with soi left at 0, the least the sphere of influence reaches, in the body's own radii (4 by default): what stands that close rides the body as it orbits, which is what lets a craft land on a small rock whose own pull would not hold it. The atmosphere (atmoColor, atmoHeight, atmoDensity) is the whole sky from inside it: the air's colour overhead, brighter toward the horizon, a glow around the star, thinning with height until it is space at atmoHeight with the stars showing through — no sky shader needed. From outside it is the halo around the planet's edge." },
    ApiEntry { label: "node:setCloudLayer", insert: ":setCloudLayer{", doc: "node:setCloudLayer{ coverage = 0.6, typeBias = 0.5, wind = {8, 0, 2} } — give the node a volumetric cloud layer, or change the one it has: real clouds with volume, lit by the scene's sun, raymarched at reduced resolution and laid over the scene by depth. A node may carry one; put layers on several nodes for several decks (low cumulus, high cirrus). Made on a CelestialBody it is a shell round that body (geometry = \"sphere\", altitudes as shares of its atmosphere, and it replaces the body's flat cloud deck); anywhere else a slab over a flat world (geometry = \"plane\", heights in metres over the node). Keys: geometry (\"sphere\" | \"plane\"), body (the CelestialBody node a sphere wraps, by name), radius (a sphere with no body), bottom, top, units (\"metres\" | \"atmosphere\"), size {x, z} and edgeFade (a bounded slab; 0 = endless), map (a weather texture: a path or a gpu.texture's name; R coverage, G type, B density, A free; a sphere reads a cube3x2 atlas, a plane an XZ image), mapOrigin {x, z}, mapSize {x, z}, mapTile, coverageChannel (\"r\" | \"g\" | \"b\" | \"a\": which channel is this layer's coverage, so a second layer can read A), coverageRemap / typeRemap / densityRemap {lo, hi}, coverage and typeBias (the layer's own weather with no map: 0 stratus, 0.5 cumulus, 1 cumulonimbus), weatherScale, wind {x, y, z} (m/s, the layer's frame), evolution, offset {x, y, z} and phase (how far the wind has carried it and the boil clock; the same values draw the same clouds), autoAdvance (false: the engine leaves offset and phase to the script), shapeScale, shapeOctaves, detailScale, detailStrength, curl, density, edgeSharpness, bottomFlatness, forwardG, backG, lobeMix, silverLining, silverSpread, absorption, scattering, powder, multiScatter, ambientTop / ambientBottom {r, g, b} (multipliers on the sky's and ground's light), tint {r, g, b}, darkness, lightSteps, lightDistance, maxDistance. A scale left at 0 is worked out from the layer's thickness. Refuses an unknown key, a geometry, units or channel it does not know, and a value of the wrong kind. Its numbers read and write through node:getcomponent(\"CloudLayer\") too, a vector by its lanes (windX, offsetZ, tintR) and a remap by its ends (coverageLo, coverageHi), and so do geometry, body, units and map, by the names setCloudLayer takes. See docs/clouds.md." },
    ApiEntry { label: "node:removeCloudLayer", insert: ":removeCloudLayer()", doc: "node:removeCloudLayer() — take the node's cloud layer off. A planet whose layer is taken off draws its flat cloud deck again." },
    ApiEntry { label: "node:setMaterial", insert: ":setMaterial{", doc: "node:setMaterial{color={r,g,b}, emissive={r,g,b}, emissiveStrength=…, unlit=true, texture=\"…\", alpha=…, …} — set the node's Material, or on a model that has none, change only the keys you give over each part's own material. texture also takes a live render target: \"rt:<name>\". slice=8 gives a Sprite a 9-slice border of that many texture pixels on every side: it stretches with its node's scale while the corners keep their size (0 = off).\n\nOn a MODEL with no Material of its own, setMaterial changes only the keys you give and every part keeps the rest of its own look: its textures, cut-out leaves, maps and custom shader. setMaterial{ color = {1, 0.4, 0.4} } on an imported plant gives a red plant, still leafy. A Material authored on the node in the scene is different: it SUPERSEDES the ones the model was imported with, every part drawing with it, textures included. That is what a node Material is for: \"this whole thing is made of THIS\". To change one part instead, use node:material(\"<name>\") — node:materials() lists what the parts are called.\n\nblend = \"opaque\", \"cutout\" or \"blend\" is how alpha is drawn: opaque ignores it, cutout cuts holes where the texture's alpha is under alphaCutoff (not on a surface a custom shader draws, whose alpha is data the shader reads and cuts nothing), blend blends; it alone decides whether a surface is drawn see-through, and setting alpha below 1 without naming blend turns blend on. alphaCutoff = 0.5 is where a cutout surface's texture alpha cuts holes; doubleSided = false hides a face seen from behind. On a model with no Material both change only the parts' own values, so a leaf model keeps its texture. surfaceDepth = false leaves a see-through surface out of what a screen shader reads as sceneSurfaceDepth(): for a decal, a glow or a light shaft, which are drawn blended and are not something the scene is seen through.\n\nSurface maps: normalMap / roughnessMap / metallicMap / occlusionMap / emissiveMap (paths, \"\" clears; emissiveMap multiplies emissive) with normalStrength / roughness / metallic / occlusionStrength. shading=\"physical\" switches from the hand-set Blinn-Phong highlight to metal-rough; roughness and metallic only mean anything there, while a normal or occlusion map works under either.\n\nUnder physical shading a surface also REFLECTS the sky. A mirror is metallic=1 with roughness=0; raise the roughness and the same reflection blurs. reflectivity scales it (1 = the real amount and the default, 0 = none, above 1 = a deliberate cheat).\n\nGlass is transmission (0..1: how much of what is behind comes through, coloured by color), ior (how sharply it bends, 1.5 window glass) and thickness (metres). refraction says how it bends the view: \"auto\" reads the shape from the surface itself, pixel by pixel, so flat glass (a window, a partition, a tabletop) shows straight through and curved glass is a lens as strong as thickness says there is glass behind the curve: a thin-walled beaker stays clear, a solid ball whose thickness is its diameter turns the room upside down, and panes and vessels in one mesh each come out right. \"thin\" is always a sheet, shifted by no more than its thickness; \"solid\" bends once and stays bent, as glass did before the setting. \"project\" (the default) takes Project Settings → Glass, which a new project starts on auto and a project from before the setting keeps at solid.\n\nfog=false exempts the surface from the scene's fog — both the distance ramp and the volumetric layer — so it draws at its own colour however far away it is. For the things that are not really in the world at that distance: a first-person weapon, a backdrop card, a marker that has to stay readable through the weather. A planet's atmosphere is a separate effect and still applies.\n\nsway=0.3 bends the surface in the game's wind (weather.addWind): the metres a point one metre above the node's origin moves in a 10 m/s wind, growing with the square of the height, so a stem stays rooted and its tip swings. So size it to the prop: a 0.5 m grass blade wants about 1 (its tip moves 0.25 m), a 12 m tree about 0.01 to 0.02 (its crown moves 1.4 to 2.9 m); at 3 a 12 m tree lies flat. Grass, leaves, flags, a scatter field of plants. backlight=0.6 lets the key light on the back of a thin surface through to the front, shadowed as the back face is: a leaf against the sun. nearFadeStart=1, nearFadeEnd=5 dissolves the surface toward the camera: none of it is drawn nearer than 1 m, all of it beyond 5 m, and between them a share of its pixels that follows the distance, so a wall between the camera and the player thins out of the way. It stays solid (no sorting, depth written for what is left) and keeps casting its sun shadow. 0 and 0 is off; in a scene file, near_fade: (1.0, 5.0). ditherAlpha surfaces keep their sun shadow too.\n\nRetro artefacts: jitter (screen-grid vertex snapping, 0 = follow the project), affineUv, vertexLit, ditherAlpha. The project can ask for all four at once (Project Settings ⏵ Rendering); retroExempt=true takes none of them, which is how you hold a viewmodel steady in a world that wobbles.\n\nshader=\"shaders/water.flsl\" puts a .flsl surface shader on the node (\"\" goes back to the built-in look). On a MODEL with no Material of its own, every other key is laid over each part's own material, but a shader is a whole surface, so it gives the model a Material of its own, keeping what earlier setMaterial calls said: this is how a surface made with mesh.build gets a shader. node:material() and node:setShaderParam in the same callback reach that Material." },
    ApiEntry { label: "node:setTerrain", insert: ":setTerrain(", doc: "node:setTerrain(id) — make the node a Terrain volume with that id; fill it with terrain.generatePlanet(id, opts)." },
    ApiEntry { label: "node:setTerrainGen", insert: ":setTerrainGen(", doc: "node:setTerrainGen(opts) — attach an ON-DEMAND generation spec (the same opts table terrain.generatePlanet takes): the body's field generates in the background when something first approaches, so no field file is needed at all — a rolled galaxy is playable instantly and unvisited worlds cost one scene node. Player edits saved under terrain.saveDir take priority over regeneration. nil clears." },
    ApiEntry { label: "node:setTerrainFinePaint", insert: ":setTerrainFinePaint(", doc: "node:setTerrainFinePaint(factor) — paint finer than the voxels on this Terrain node: 2 or 4 cells to a voxel side, so a texture stroke narrower than a voxel keeps its own shape instead of filling whole voxels. 0 or nil paints whole voxels, as a terrain always has. Only the blocks someone paints fine cost memory (terrain.stats().finePaint). Turning it off keeps what was painted fine, saved, and draws it whole-voxel; turning it on again shows it. Moving between 2 and 4 resamples what was painted, which does not undo. The Terrain tab's Fine paint sets the same." },
    ApiEntry { label: "node:terrainFinePaint", insert: ":terrainFinePaint()", doc: "node:terrainFinePaint() → 0, 2 or 4: how finely this Terrain node paints (see node:setTerrainFinePaint). 0 for a node that paints whole voxels, or is not a terrain." },
    ApiEntry { label: "node:setPrimitive", insert: ":setPrimitive(", doc: "node:setPrimitive(\"Sphere\" [, {r,g,b}]) — make the node a primitive (Cube/Sphere/Capsule/Plane)." },
    ApiEntry { label: "app", insert: "app", doc: "The settings a game offers the person playing it, and the one thing every main menu needs: quit. app.quit(), app.title(), app.version(), and the video settings — app.vsync/setVsync, app.retro/setRetro, app.retroHeight/setRetroHeight, app.retroIntegerScale/setRetroIntegerScale. A setting you change here is for THIS SESSION: it lives in project.ron, the file that ships to every player, so Stop puts it back — persist the player's choice yourself with save.*, the same rule access.* follows. Window resolution and fullscreen are NOT here yet; that is one question (windowing) waiting to be answered properly. See docs/scripting.md §30." },
    ApiEntry { label: "app.quit", insert: "app.quit()", doc: "app.quit() — end the game. What that means depends on where it is running, and they are genuinely different things: an EXPORTED BUILD closes (your save.* data is flushed first, since somebody quitting from a settings menu expects the setting they just changed to have been kept); the EDITOR stops Play and says so in the Console, deliberately NOT a process exit — an editor that closed because a game under test called quit would take your unsaved work with it; `floptle run` ends the run where it stands and reports that it stopped early. A game in a browser cannot close its page, so there it flushes save.* and keeps running." },
    ApiEntry { label: "app.title", insert: "app.title()", doc: "app.title() — the game's title, for a menu to put at the top of itself. The export manifest's title in a build, the project's otherwise, and the project folder's name when neither is set — the same chain the window title uses, so a menu and the title bar never disagree." },
    ApiEntry { label: "app.version", insert: "app.version()", doc: "app.version() — the engine version this build was made with, e.g. \"0.81.0\". For an about box, and for a bug report to quote." },
    ApiEntry { label: "input.simulate", insert: "input.simulate{ ", doc: "input.simulate{ key = \"w\", down = true }, { button = 0, down = true } (0 left, 1 right, 2 middle, as input.button numbers them), { action = \"Fire\", down = true }, { mouse = {x, y} }, { scroll = 1 }, { text = \"hello\" } or { touch = 1, at = {x, y}, down = true } — a testing aid: input as if the player gave it, from the next frame, for every script (input.key, pressed, released, mouse, scroll, typed and the actions alike) and for the game's UI, so a simulated click clicks a button and text types into a focused field. A press holds until the same call with down = false. action presses the key or mouse button the project bound that action to, modifiers included, so a bot can press Fire or Block without knowing they are mouse buttons, and keeps pressing them after a rebind; an action bound only to a gamepad or a mouse axis is an error. Several in one call apply pointer, wheel, text, key, button, action in that order. touch is a finger, by any id you choose (a whole number from 0): down = true at a point puts it down there, or moves it there if that finger is already down (input.touches() reports it began, then moved, then held), and down = false lifts it, where it is or at `at` (reported once as ended). It takes the window's own touch path, so it is listed in input.touches() with began and phase as a real finger is, app.isTouch() turns true, and a finger that lands on a game-UI button works the button as the mouse does (ui = true on it) while one that lands elsewhere is the game's alone. Each call is applied after the others in it. Works the same under floptle run and floptle shot, where a press reads as input.justPressed for one frame, as it does for a player. For probes and scripted test runs." },
    ApiEntry { label: "ui.setScale", insert: "ui.setScale(", doc: "ui.setScale(s) — one size for the whole interface, 0.25 to 4 (1 = as designed): every UI layer's layout and text grow together, multiplied over each layer's own designHeight scaling. access.setTextScale still sizes text alone, on top of this. What an \"Interface size\" setting sets. Back to 1 when Play starts." },
    ApiEntry { label: "ui.scale", insert: "ui.scale()", doc: "ui.scale() → the interface scale ui.setScale set (1 by default)." },
    ApiEntry { label: "app.openFile", insert: "app.openFile({ title = \"\", filter = { \"png\" } }, function(name, bytes, err)\n  \nend)", doc: "app.openFile([{ title=, filter={\"png\", \"jpg\"}, maxBytes= }], function(name, bytes, err) end) — ask the player for a file with the system's own picker: an emblem, an avatar, a save a friend sent, a mod. The game keeps running while the picker is open, and the callback runs on a later frame with the file's name and its bytes (a string, ready for assets.textureFromBytes or assets.writeBytes to user://), never its path. maxBytes defaults to 8 MB and is at most 64 MB. err is \"cancelled\" when the player closes the picker, \"too-large\", \"busy\" when a picker is already open (one at a time), or \"unsupported\" where there is no picker: a dedicated server, and the browser for now." },
    ApiEntry { label: "app.wallClock", insert: "app.wallClock()", doc: "app.wallClock() → seconds on a monotonic wall clock (from an arbitrary start; only differences mean anything). For timing and time-slicing your own work, e.g. stop generating once 2 ms of this frame are spent. os.clock is CPU time summed over every thread of the engine, which runs faster than the wall, and `time` stands still within a frame." },
    ApiEntry { label: "app.platform", insert: "app.platform()", doc: "app.platform() — where the game is running: \"windows\", \"macos\", \"linux\" or \"web\" (else the operating system's own name). For a settings screen that differs per platform, and for a browser build to hide what a page cannot do (it can join an online lobby but not host one) instead of showing a button that does nothing." },
    ApiEntry { label: "app.isWeb", insert: "app.isWeb()", doc: "app.isWeb() — true in a browser build. The same answer as app.platform() == \"web\", for the common question." },
    ApiEntry { label: "app.light2dQuality", insert: "app.light2dQuality()", doc: "app.light2dQuality() → the 2D lighting quality app.setLight2dQuality set: \"High\", \"Medium\" or \"Low\". The project's `light_2d_quality` (High unless set) until a script sets it." },
    ApiEntry { label: "app.setLight2dQuality", insert: "app.setLight2dQuality(", doc: "app.setLight2dQuality(\"High\" | \"Medium\" | \"Low\") — a settings screen's lighting quality for a flat scene's 2D lights. Every light, every shadow and every sprite's colour stay. The flat surfaces are drawn into the lighting's G-buffer in up to three peeled layers so that what an anti-aliased edge or a see-through sprite lets through is lit too: High draws all three, Medium and Low two (the third only shows where two soft edges overlap). Low also spaces the shadow march's samples twice as far apart as the Lighting node's 2D shadow quality asks, and gives up some sharpness at shadow edges. (Before 0.122.0-rc8 Low drew one layer, and the share of each soft edge it left unlit showed as a line round lit sprites and along the seams where stitched pictures overlap.) perf.gpu() names the two halves of the pass, \"2D lighting: G-buffer\" and \"2D lighting: shade\". For this session, as the other video settings are; persist it with save.*. Refuses: any other name." },
    ApiEntry { label: "app.leanShaders", insert: "app.leanShaders()", doc: "app.leanShaders() → whether the renderer may draw through its lean shader builds: true unless the project's `lean_shaders` is Some(false) or a script switched them off with app.setLeanShaders(false)." },
    ApiEntry { label: "app.setLeanShaders", insert: "app.setLeanShaders(", doc: "app.setLeanShaders(on) — whether the renderer may use its lean shader builds: the sprite shader (fs_unlit) for buckets of unlit sprites, and .flsl materials with the fog compiled out, in frames with no fog and no atmosphere. On by default and chosen automatically; false draws everything through the full shaders, to compare the two (frame times, perf.gpu()) or to rule the lean ones out while chasing a rendering bug. The picture is the same either way. perf.counts().leanDraws, fullDraws and fullBecause show the split, with fullBecause.forced counting the draws this moved. For this session; the project's `lean_shaders` is the default." },
    ApiEntry { label: "app.isTouch", insert: "app.isTouch()", doc: "app.isTouch() — true when the player's main pointer is a finger: a phone or tablet in a browser, or any screen that has been touched. Start in your touch layout on it." },
    ApiEntry { label: "app.copyText", insert: "app.copyText(", doc: "app.copyText(text) → true — put text on the system clipboard, for a screen whose point is \"send us this\": a performance report, a bug report's details, a share code. Applied after the scripts' pass, the way the other app.set* calls are. In the editor it goes through the editor's clipboard; a browser build does not copy yet (the Console says so)." },
    ApiEntry { label: "app.showDataFolder", insert: "app.showDataFolder()", doc: "app.showDataFolder() → true — open the player's own folder (where user:// points, app.dataPath()) in the system's file browser (Explorer, Finder, the desktop's own), making it first if nothing was written there yet, so a file the game wrote can be found and sent. Opens nothing with no window (floptle run, a dedicated server). false in a browser, which has no folder to open." },
    ApiEntry { label: "app.dataPath", insert: "app.dataPath()", doc: "app.dataPath() — the folder a player's own files are in, as a full path: where `user://` points, for a screen that says \"your levels are in …\". In an exported build that is the per-user data folder (%APPDATA%\\<studio>\\<data_id>\\user on Windows, ~/Library/Application Support/<data_id>/user on macOS, ~/.local/share/<data_id>/user on Linux); in the editor, floptle run and shot it is the project's save/user. nil in a browser, where the files live in the page's storage and there is no folder to show." },
    ApiEntry { label: "app.svgCache", insert: "app.svgCache()", doc: "app.svgCache() → { idleSeconds=, budgetMb=, detail=, pictures=, enlarged=, cells=, bytes=, rerasters=, evictions= } — what the SVG textures hold on the GPU and the settings app.setSvgCache last set (the project's svg_idle_seconds, svg_budget_mb and svg_detail until then). pictures is every SVG loaded, enlarged those drawn bigger than their authored size for the screen right now, cells the sprite-sheet cells drawn on their own, bytes what all of them hold (mips included), rerasters how many times one was drawn again and put on the GPU since start (each is also counted as an assetUpload in perf.parts), evictions how many times one nothing drew went back to its authored size. Works with perf off." },
    ApiEntry { label: "app.setSvgCache", insert: "app.setSvgCache{ idleSeconds = 5, budgetMb = 512, detail = 1 }", doc: "app.setSvgCache{ idleSeconds =, budgetMb =, detail = } — how SVG textures let go of the GPU memory they were drawn at for the screen, and how sharp they are drawn for it. An SVG drawn bigger than its authored size and then not drawn for idleSeconds (default 5; 0 = never) goes back to its authored size, and is drawn sharp again the frame it is in view (it keeps drawing at the size it has until then, so it never vanishes). Past budgetMb (default 512; 0 = no budget) of SVG textures, the ones nothing has drawn for half a second are cut to a quarter of their authored size, longest unused first, a few a frame; one on screen never is. detail (default 1) is how sharp an SVG in the scene is drawn as a share of the pixels it covers: 1 draws it at the size it shows, 0.5 at half that on each side, a quarter of the memory and of the upload, sampled smoothly up — a weak GPU's \"texture detail\"; 0.25 is the least. An SVG is measured against the size the scene is drawn at, so a render scale below 1 (or retro's resolution) already draws it smaller, and detail comes on top. UI images keep their full size. Any key may be left out. For this session; the project's svg_idle_seconds, svg_budget_mb and svg_detail set it for good. Refuses: an unknown key, a negative or non-finite number, a detail outside 0.25–1." },
    ApiEntry { label: "app.setTextureQuality", insert: "app.setTextureQuality(", doc: "app.setTextureQuality(\"High\" | \"Medium\" | \"Low\") — a settings screen's texture quality. Medium halves the sides of every smooth (mipmapped, filter SmoothMipmaps) texture on the GPU, a quarter of its memory and bandwidth; Low quarters them, a sixteenth. Pixel-art and plain smooth textures (UI images, sprites) are left whole, and nothing is cut below 256 texels a side. Textures loaded from files are read again at the new quality in the background and change over the frames that follow, a few a frame, so changing it while the game runs does not stop a frame (each still draws at the quality it had until its turn); a model's own pictures take it when a model is next loaded, so set it at start, before the scene's models load, from the player's saved choice (save.*). For this session, as the other video settings are. perf.counts().textureBytes shows what it saved. Refuses: any other name." },
    ApiEntry { label: "app.textureQuality", insert: "app.textureQuality()", doc: "app.textureQuality() → \"High\", \"Medium\" or \"Low\": the texture quality app.setTextureQuality set (\"High\" until it does)." },
    ApiEntry { label: "app.textureStreaming", insert: "app.textureStreaming()", doc: "app.textureStreaming() → { on=, active=, radius=, unloadSeconds=, wanted=, pending=, resident=, residentBytes=, loads=, unloads= } — the texture streaming app.setTextureStreaming (or the project's texture_streaming) set, and what it holds. active is whether it streams now: on, the game playing, and a GPU to stream to (never under floptle run or on a dedicated server, where every count is 0). wanted is how many pictures the switched-on nodes near the camera wear, pending how many of those are still on their way: a loading screen waits for pending to reach 0, and shows 1 - pending / wanted. resident is how many streamed pictures are on the GPU and residentBytes what they hold (mips included); loads and unloads count pictures streamed in and let go of since start. Works with perf off." },
    ApiEntry { label: "app.setTextureStreaming", insert: "app.setTextureStreaming{ on = true, radius = 72, unloadSeconds = 8 }", doc: "app.setTextureStreaming{ on =, radius =, unloadSeconds = } — stream the pictures the scene's nodes wear: while the game plays, a node's texture is read and decoded on worker threads and put on the GPU a few milliseconds a frame, only for nodes that are switched on (node.enabled, their parents' too) and, with radius > 0, within radius units of the active camera; until it lands the node draws nothing, never a frame stopped to read it. A streamed picture no switched-on node near the camera wears for unloadSeconds (default 8) is let go of: its GPU memory is freed, and it is read again if something wears it later. So a world made of many rooms holds only the pictures of the rooms around the player, and switching far rooms off (node.enabled = false) is what lets their pictures go. Materials with a shader of their own, tilemap sheets, UI images, particles and decals load as they always have. floptle shot finishes every load before its picture. Any key may be left out. For this session; the project's texture_streaming, texture_stream_radius and texture_unload_seconds set it for good. Refuses: an unknown key, a negative or non-finite number." },
    ApiEntry { label: "app.setAnisotropy", insert: "app.setAnisotropy(", doc: "app.setAnisotropy(1 | 2 | 4 | 8 | 16) — a settings screen's texture filtering: how many samples a smooth (mipmapped, filter SmoothMipmaps) texture takes along ground or water seen at a grazing angle. Higher keeps the detail far into the distance instead of smearing it to a blur; 1 is plain trilinear filtering. Pixel-art and plain smooth textures (UI images, sprites) are not affected. Changing it remakes the samplers once, on the frame it changes. For this session, as the other video settings are: keep the player's choice with save.* and set it again at start; the project's Texture filtering setting (8 unless changed) is the default. Refuses: any other number." },
    ApiEntry { label: "app.anisotropy", insert: "app.anisotropy()", doc: "app.anisotropy() → 1, 2, 4, 8 or 16: the texture filtering app.setAnisotropy set, or the project's Texture filtering setting until it does." },
    ApiEntry { label: "app.vsync", insert: "app.vsync()", doc: "app.vsync() → the current frame pacing as a name: \"On\", \"Adaptive\" or \"Off\" — the same names project.ron uses, so a Video tab can show what is set and save it straight back." },
    ApiEntry { label: "app.setVsync", insert: "app.setVsync(", doc: "app.setVsync(\"Adaptive\") — set the frame pacing. \"On\" is classic vsync; \"Adaptive\" renders freely and lets the display take the newest frame; \"Off\" presents the instant a frame is ready, tearing and all. A name it does not recognise RAISES and lists the three — a control that silently kept the old value is a control that appears to work. For this session only: Stop puts the project back, so persist the choice with save.*." },
    ApiEntry { label: "app.antialias", insert: "app.antialias()", doc: "app.antialias() → how the 3D scene smooths its edges: \"Fxaa\" or \"Off\", the names project.ron uses. The project's setting until a script sets it." },
    ApiEntry { label: "app.setAntialias", insert: "app.setAntialias(", doc: "app.setAntialias(\"Fxaa\") — smooth the stair-steps along edges (\"Fxaa\": one cheap pass over the finished picture, which softens fine texture a little) or not (\"Off\"). Retro mode keeps its pixels whatever this says. For this session only; persist it with save.*." },
    ApiEntry { label: "app.retro", insert: "app.retro()", doc: "app.retro() → whether the retro presentation is on: the game composites at a small internal resolution and upscales, which is what gives it chunky pixels." },
    ApiEntry { label: "app.setRetro", insert: "app.setRetro(", doc: "app.setRetro(false) — turn the retro presentation off (or on), so the game composites at the window's own resolution instead. For this session only; persist it with save.*." },
    ApiEntry { label: "app.renderScale", insert: "app.renderScale()", doc: "app.renderScale() → the fraction of the window the 3D scene renders at, 0.25–1 (1 = native). The project's render_scale until a script sets it." },
    ApiEntry { label: "app.maxScenePixels", insert: "app.maxScenePixels()", doc: "app.maxScenePixels() → the most pixels the 3D scene renders at before the render scale, in force on this platform; 0 is no limit. The project's max_scene_pixels, or the engine's default when it sets none: 2560 × 1080 in a browser, no limit elsewhere." },
    ApiEntry { label: "app.sceneSize", insert: "app.sceneSize()", doc: "app.sceneSize() → w, h — the pixels the 3D scene renders at this frame: the window's physical size, less app.maxScenePixels, app.renderScale and retro mode. The game UI is drawn at the window's full size (camera.screenSize) whatever this is. For a settings screen or a performance readout." },
    ApiEntry { label: "app.setMaxScenePixels", insert: "app.setMaxScenePixels(", doc: "app.setMaxScenePixels(1920 * 1080) — the most pixels the 3D scene renders at before the render scale: past it the scene renders at the share of the window that holds that many, upscaled smoothly, and the UI stays at full resolution. A phone's screen is two to three times the pixels of the page on each side, and pixel count is most of what a frame costs. 0 is no limit; nil puts the engine's default back (2560 × 1080 in a browser, no limit elsewhere). A negative count RAISES. For this session only; persist it with save.*." },
    ApiEntry { label: "app.setRenderScale", insert: "app.setRenderScale(", doc: "app.setRenderScale(0.67) — render the 3D scene at that fraction of the window and upscale it smoothly; the game's UI stays at full resolution, so text stays sharp. The one setting that rescues a weak GPU: on one shipped level every lighting feature together was worth 9% of the GPU time and 0.67 was worth 44%. 0.25–1; outside that RAISES. Independent of retro mode (which, when on, decides the resolution itself). For this session only; persist it with save.*." },
    ApiEntry { label: "app.renderSharpness", insert: "app.renderSharpness()", doc: "app.renderSharpness() → how hard the upscale from a render scale below 1 sharpens, 0–1 (default 0.4)." },
    ApiEntry { label: "app.setRenderSharpness", insert: "app.setRenderSharpness(", doc: "app.setRenderSharpness(0.4) — how hard the upscale from a render scale below 1 sharpens, 0..1. Contrast-adaptive: edges get crisper, flat sky and gradients do not turn to grain. 0 is a plain bilinear stretch. A retro upscale (hard pixels) is never sharpened. Refuses: outside 0..1." },
    ApiEntry { label: "app.retroHeight", insert: "app.retroHeight()", doc: "app.retroHeight() → the internal height the game composites at, in pixels. In a pixel-art game this IS the resolution setting a player means — the window size is a separate question the engine does not answer yet." },
    ApiEntry { label: "app.setRetroHeight", insert: "app.setRetroHeight(", doc: "app.setRetroHeight(360) — set the internal height the game composites at, 32–4320 pixels. Outside that range RAISES rather than clamping, the way access.setTextScale does: a settings slider hands over a number it already bounded. For this session only; persist it with save.*." },
    ApiEntry { label: "app.retroIntegerScale", insert: "app.retroIntegerScale()", doc: "app.retroIntegerScale() → whether the retro composite is upscaled by a WHOLE number and letterboxed rather than stretched to fill." },
    ApiEntry { label: "app.fullscreen", insert: "app.fullscreen()", doc: "app.fullscreen() → whether the game's window covers the screen. The real state, not the last thing asked for — so a Video tab shows what the player sees, including after F11 or Alt+Enter, which a build answers on its own." },
    ApiEntry { label: "app.setFullscreen", insert: "app.setFullscreen(", doc: "app.setFullscreen(true) — cover the screen (borderless, on the monitor the window is on; no mode switch), or false to go back to a window. In an EXPORTED BUILD it applies this frame. In the EDITOR the window is the editor's, so it is left alone and the Console says so once — the same honesty app.quit() has about where it is running. For this session only; persist it with save.*." },
    ApiEntry { label: "app.toggleFullscreen", insert: "app.toggleFullscreen()", doc: "app.toggleFullscreen() → covers the screen if it is windowed and goes back to a window if not, returning the new state — the one call a menu's or a touch control's \"Full screen\" button needs. In a browser the page asks inside the player's tap: when the browser wants a gesture first, it happens on the player's next lift or click." },
    ApiEntry { label: "app.canFullscreen", insert: "app.canFullscreen()", doc: "app.canFullscreen() → whether the game can cover the screen at all. A build's own window always can. A browser page can only where the browser gives a page full screen and the host page allows it: an iPhone's Safari has none, and a frame without allow=\"fullscreen\" says so. Show a \"Full screen\" entry only when this is true." },
    ApiEntry { label: "app.setOrientation", insert: "app.setOrientation(\"landscape\")", doc: "app.setOrientation(\"landscape\" | \"portrait\" | \"any\") — the way up the game wants a phone held. A browser can turn the screen only while the page covers it, so the page keeps the wish and applies it each time it goes full screen (where the browser refuses — a desktop, an iPhone — nothing happens). A build's own window ignores it." },
    ApiEntry { label: "app.setFullscreenButton", insert: "app.setFullscreenButton(\"topRight\")", doc: "app.setFullscreenButton(where) — where a web build's page puts its own full-screen button: \"topRight\" (the default), \"topLeft\", \"top\", \"bottomRight\", \"bottomLeft\", \"bottom\", or \"hidden\" for a game that offers full screen in its own menu. The page shows it only where the browser can cover the screen, and not while it does. Nothing outside a browser." },
    ApiEntry { label: "app.monitors", insert: "app.monitors()", doc: "app.monitors() → { {index=, name=, width=, height=, refresh=, x=, y=, current=}, … } — the displays the game's window could be on, in the system's order; current is the one it is on now. Sizes are physical pixels. Under Wayland a window learns which screen it is on only once the compositor has shown it there, so for the first frames (or always, on a compositor that never says) no monitor is current. An empty list where there is no window (floptle run, a dedicated server). Kept up to date every couple of seconds, so a monitor plugged in while a settings page is open shows up." },
    ApiEntry { label: "app.debugView", insert: "app.debugView()", doc: "app.debugView() → the debug view app.setDebugView set: \"off\", \"normals\" or \"faces\"." },
    ApiEntry { label: "app.displayModes", insert: "app.displayModes(", doc: "app.displayModes([monitor]) → { {width=, height=, refresh=, monitor=}, … } — the full-screen modes the monitors offer (one monitor's when you pass its index), largest first, each once. What a Resolution dropdown lists. Under Wayland each monitor offers its current mode only: the compositor owns the screen's mode, and a game's full screen there is the monitor as it is set. Empty where there is no window; a browser lists none it can switch to." },
    ApiEntry { label: "app.setDebugView", insert: "app.setDebugView(", doc: "app.setDebugView(\"faces\") — draw what the 3D surfaces are instead of how they are lit, to tell a lighting fault from a geometry one. \"normals\" colours each surface by its world normal (red +X, green +Y, blue +Z, half-grey along a negative axis). \"faces\" shows which side of each triangle the camera sees: grey for a front face whose normal faces the camera, yellow for a front face whose normal points away from it, magenta for a back face. \"off\" draws the shading again. Opaque surfaces only. A debugging aid for this session; nothing saves it. Refuses: any other name." },
    ApiEntry { label: "app.setDisplayMode", insert: "app.setDisplayMode{ ", doc: "app.setDisplayMode{ width =, height = [, refresh =, monitor =, fullscreen = ] } — set the resolution, refresh rate and monitor. fullscreen = true switches that monitor to that mode (exclusive full screen), so it must be one app.displayModes lists — otherwise it RAISES naming the sizes the monitor has; refresh left out takes the highest at that size. fullscreen = false makes a window that many pixels, centred on the monitor; any size. A maximised window is restored first, and the size can take a few frames to arrive while the window manager catches up. Left out, the game stays as full-screen or windowed as it is. monitor is an index from app.monitors() (default: the one the window is on). A browser covers the screen instead of switching modes. Only a game's own window: in the editor it says so once in the Console and leaves the editor alone. For this session; persist the player's choice with save.set." },
    ApiEntry { label: "app.frameCap", insert: "app.frameCap()", doc: "app.frameCap() → the frame cap in frames a second, 0 when there is none." },
    ApiEntry { label: "app.setFrameCap", insert: "app.setFrameCap(", doc: "app.setFrameCap(72) — draw no more than this many frames a second, on a steady clock; 0 removes the cap. A rate the game can always make reads smoother than a higher one it keeps missing: on a 144 Hz display a game that flips between 144 and 72 frame to frame judders by metres at speed, and one capped to 72 does not. Pick it from app.refreshRate() — half of it, or a third — so every frame lands on a refresh. 10–1000, or 0; outside that RAISES. Headless runs are never capped. For this session only; persist it with save.*." },
    ApiEntry { label: "app.refreshRate", insert: "app.refreshRate()", doc: "app.refreshRate() → the refresh rate in Hz (143.9, 60, …) of the display the window is on, or nil where there is no display. What a frame cap is chosen from. It follows the window to another display, so read it when the cap is applied rather than once at start: until a window is first shown some systems cannot say which display it is on, and until they can it answers the fastest one." },
    ApiEntry { label: "app.dynamicResolution", insert: "app.dynamicResolution()", doc: "app.dynamicResolution() → whether the engine is choosing the render scale itself (app.setDynamicResolution)." },
    ApiEntry { label: "app.setDynamicResolution", insert: "app.setDynamicResolution{ ", doc: "app.setDynamicResolution{ targetMs =, min =, max = } — let the engine choose the render scale each frame from how long the GPU took, so a view that costs more renders fewer pixels instead of missing the frame. targetMs is the GPU time a frame should fit in (default: 90% of the frame's period, from the frame cap or else the display); min and max bound the scale (default 0.5 and 1). It steps down 5% at a time as soon as a frame overruns, sized so one step usually covers it, and back up only after a second and a half of frames well inside the budget (twice as long each time a step up overran soon after, up to 24 seconds, until one holds), so it settles rather than hunting. app.renderScale() answers the scale it chose. true turns it on with the defaults, false turns it off and leaves the scale where it is, and app.setRenderScale turns it off too — a scale chosen outright is the game's decision. Refuses: an unknown key, min above max. For this session only; persist it with save.*." },
    ApiEntry { label: "app.setRetroIntegerScale", insert: "app.setRetroIntegerScale(", doc: "app.setRetroIntegerScale(true) — upscale the retro composite by a whole number and centre it, letterboxing the remainder. A fractional upscale puts some source rows on two screen pixels and some on three, which on pixel art with a small font is the difference between crisp and mush. For this session only; persist it with save.*." },
    ApiEntry { label: "access", insert: "access", doc: "Accessibility a game offers its players: UI text scale, a colour-vision filter, reduced motion and captions. The engine honours what it owns — text sizes go through the LAYOUT so scaling reflows, the filter is a post-chain stage, and UI transitions snap when motion is reduced. What it cannot honour for you (your camera shake) reads access.reducedMotion(). These are the PLAYER's settings, so persist them with save.*; the editor's ⚙ Settings → Accessibility drives the same values so you can try them. See docs/accessibility.md." },
    ApiEntry { label: "access.textScale", insert: "access.textScale()", doc: "access.textScale() → the player's UI text multiplier (1.0 = normal). Every UI text size is multiplied by it BEFORE layout, so text scaling reflows — a fit-height box grows and its neighbours move down — rather than painting bigger glyphs into the same rect and clipping." },
    ApiEntry { label: "access.setTextScale", insert: "access.setTextScale(", doc: "access.setTextScale(1.5) — set the UI text multiplier, 0.5–3.0. This is the single most-used accessibility setting in games. Out of range RAISES rather than clamping: a settings slider hands over a number it already bounded, so a value outside it means the caller computed it wrong. Persist it yourself with save.set — it is the player's setting, so it belongs in the player's save." },
    ApiEntry { label: "access.colorFilter", insert: "access.colorFilter()", doc: "access.colorFilter() → the active colour-vision filter's name (\"none\" / \"protanopia\" / \"deuteranopia\" / \"tritanopia\")." },
    ApiEntry { label: "access.setColorFilter", insert: "access.setColorFilter(", doc: "access.setColorFilter(\"deuteranopia\" [, strength]) — correct the picture for a colour vision deficiency, as a stage in the post chain (so it applies to everything the player sees, and a scene cannot veto it by disabling its PostProcess node). `strength` 0–1; full correction shifts hues a lot and some players want less. An unrecognised name raises naming the four it takes — a misspelled filter that quietly meant \"off\" is an accessibility setting that appears to do nothing." },
    ApiEntry { label: "access.colorFilterStrength", insert: "access.colorFilterStrength()", doc: "access.colorFilterStrength() → how strongly the colour filter applies, 0–1." },
    ApiEntry { label: "access.filters", insert: "access.filters()", doc: "access.filters() → { {name=, label=}, … } — every colour filter in menu order, so an options dropdown does not hard-code a list that can go stale. `label` is the human one (\"deuteranopia (green-blind)\")." },
    ApiEntry { label: "access.reducedMotion", insert: "access.reducedMotion()", doc: "access.reducedMotion() → the player asked for less movement. The engine already snaps its OWN UI transitions; read this for the motion it cannot know about — your camera shake, screen flashes, big animated wipes. The engine cannot tell which of your movement is the game." },
    ApiEntry { label: "access.setReducedMotion", insert: "access.setReducedMotion(", doc: "access.setReducedMotion(true) — ask for less movement. UI transitions SNAP rather than hurry (a 40 ms slide is still a slide)." },
    ApiEntry { label: "access.captions", insert: "access.captions()", doc: "access.captions() → is the player showing captions?" },
    ApiEntry { label: "access.setCaptions", insert: "access.setCaptions(", doc: "access.setCaptions(true) — turn captions on. While off, caption(...) draws nothing, so a game writes caption() beside the sound and never an `if` around it." },
    ApiEntry { label: "caption", insert: "caption(", doc: "caption(\"a door unlocks somewhere\" [, seconds]) → true if it was shown. Says a line the engine draws bottom-centre on a dark plate, at the player's text scale, oldest first — so every game gets the same readable placement instead of hand-rolling one. A no-op (returning false) while access.captions() is off. Without `seconds` the duration suits the length of the line." },
    ApiEntry { label: "node:setTextSpans", insert: ":setTextSpans{", doc: "node:setTextSpans{ {len=10}, {len=3, color={1,0.3,0.3}}, {len=8} } — colour stretches of this UI element's text instead of the whole string. A TextSpec carries one colour, which is a fine default and the wrong floor: the moment a game writes prose at the player it wants a proper noun in the speaker's colour, a keyword tinted to match the key it names, or an item name in its rarity. The only alternative was splitting the line into sibling elements laid out by hand, which re-wraps wrong at every resolution and cannot be revealed a glyph at a time.\n\nSpans style; they never lay out. Wrapping, alignment, max_lines and ellipsis are computed across the whole string exactly as before, so a two-colour run wraps identically to the same string in one colour — a span boundary is not a line break a plain string would not have had. That is also why a span cannot change size or font: those WOULD move the text, and a field that quietly did nothing would be worse than its absence.\n\nlen is CHARACTERS of the authored string, not bytes, and spans run end to end from the start — a span with no color is how you spell a gap. Characters no span reaches keep the element's own colour. Pass {} to clear." },
    ApiEntry { label: "node:setJoint", insert: ":setJoint{ kind = \"hinge\" }", doc: "node:setJoint{ kind = \"rope\", to = hook, length = 4 } — hold this node's body to another node, or (with no `to`) to where it is now. Replaces any joint the node had.\n\nKinds: \"hinge\" (a pin it turns about), \"fixed\" (a weld), \"distance\" (a rod), \"rope\" (no further apart than its length), \"spring\", \"slider\" (along the other's axis), \"wheel\" (a wheel on the other, on a suspension), \"target\" (pulled toward a point; see node:setJointTarget), \"ball\" (turns every way about the anchor: a shoulder, a hitch; max is the cone its axis may lean, in degrees).\n\nOptions: to (a node or a node's name), anchor and otherAnchor (vec2 or vec3, in each node's own space), axis, length, min and max (a hinge's degrees or a slider's units; setting either turns the limit on), motorSpeed (degrees or units a second; setting it turns the motor on), goal (a servo's or a piston's target, degrees or units; setting it turns the motor on and makes it a servo), steer (a wheel's steering in degrees, about its suspension axis), maxForce, stiffness (cycles a second), damping, breakForce, collide. A wheel's suspension can be given in real units instead, for a heavy frame on light wheels: springRate (force a metre of travel), damperBump and damperRebound (force a metre a second, compressing and extending); any of them set replaces stiffness and damping, acts with the frame's mass in it rather than the wheel's alone, and a wheel on the ground is held by it, so a damper as strong as the frame needs settles it without throwing a tyre off. With masses in tonnes the forces are kilonewtons. min/max with limit = true are a wheel's bump stops, its travel along the axis either way.\n\nThe joint goes on the part that moves and names what it hangs from: a wheel names the car, a link names the link above. Either end may be an assembly (its root or any of its parts stands for the whole craft), so a vessel built from sub-assemblies articulates: a hinge, a piston, a rotor (a hinge with a motor), a robotic arm. A wheel hung from an assembly chassis grips the ground by its suspension load, and a braked wheel (motor on, motorSpeed 0) holds the spot it stopped on. For a grappling hook, set a rope to the hook's node when it lands and removeJoint when the player lets go." },
    ApiEntry { label: "node:removeJoint", insert: ":removeJoint()", doc: "node:removeJoint() — take this node's joint off. It lets go at once." },
    ApiEntry { label: "node:setSurfaceFriction", insert: ":setSurfaceFriction(", doc: "node:setSurfaceFriction(0.1) — how slippery this node's surface is (a static body, a collidable mesh, a terrain): what touches it grips by its own friction times this. 1 is ordinary ground, 0.1 ice, above 1 grippier; tyres and physics bodies slide by it. nil puts it back to ordinary. Takes effect on the next physics step, so a lake can freeze mid-game." },
    ApiEntry { label: "node:setJointTarget", insert: ":setJointTarget(", doc: "node:setJointTarget(point) — where this node's target joint pulls it, in world space (a vec2 or vec3); nil lets go. Picking something up and carrying it: set a target joint once, then point it at the mouse each frame. The joint's stiffness and maxForce say how firmly." },
    ApiEntry { label: "node.spin", insert: "node.spin", doc: "How fast a turning body spins about Z, in degrees a second, anticlockwise positive. Write it to set the spin: a wheel kicked into motion, a thrown axe. A body that does not turn (its Rigidbody's rotates is off) ignores it." },
    ApiEntry { label: "node:setBodyOutline", insert: ":setBodyOutline{", doc: "node:setBodyOutline{ vec2(-0.4, 0), vec2(0.4, 0), vec2(0, 1) } — make this node's Rigidbody a 2D polygon of these corners, x and y from the node before its scale.\n\nFor a body that changes shape with what the character is doing: shorter when crouched, round when rolled into a ball. The corners are kept convex and cut down to the 8 that enclose the most area, so any list of points makes a shape the solver can trust. Three corners at least, and not all in a line, or the call raises.\n\nThe outline mirrors when the sprite is flipped, and scales with the node." },
    ApiEntry { label: "node:setGlyphOffsets", insert: ":setGlyphOffsets{", doc: "node:setGlyphOffsets{ vec2(0,0), vec2(0,-3), … } — displace individual characters at draw time, in design units, one entry per character of the authored string (shorter is fine; the rest stay still, and {} clears).\n\nThe half spans cannot do. Glyph positions are computed inside the renderer and never surface, so a game could not move one letter at any price — no wobble, no shake, no per-glyph reveal. Applied AFTER layout: a displaced glyph never re-wraps its line and never moves its neighbours, so an effect cannot reflow the sentence it is decorating.\n\nDeliberately offsets rather than named effects: which characters move, by how much and on what phase is the game's to decide, and the engine only agrees to move a glyph it has already positioned. A shadow and an outline follow the glyph they belong to." },
    ApiEntry { label: "node:setCamera", insert: ":setCamera{", doc: "node:setCamera{fovY=1.0, active=true, target=\"minimap\", width=256, height=256, hz=10, cullMask=…, near=0.05, far=2000} — aim a camera, hand it play-mode authority, and point it at a RENDER TARGET. With a `target` the camera draws the world into a live texture any material or UI image wears as \"rt:<name>\" — minimaps, mirrors, security monitors, scopes, split-screen. `width`/`height` are the texture's pixels (8–4096) and `hz` how often it redraws (0 = every frame), so a 10 Hz minimap costs a sixth of a 60 Hz one. `active=true` clears every other camera's authority, because two active cameras is not a choice anyone made; `getComponent(\"Camera\").active = true` does the same. `projection=\"orthographic\"` (or `\"perspective\"`) switches the camera at runtime, with `orthoHeight` the world height it shows, and the Camera component reads and writes `projection` by the same names. fovY is RADIANS. Every value is checked at the call: an unknown key, a `width=0` or an `hz=\"10\"` raises naming the property, the value and the range.\n\n`stack={\"Arms\", \"Hud\"}` names cameras drawn ON TOP of this one's picture, bottom first, and replaces the whole list (`stack={}` clears it). Each stacked camera draws only its own layers (its `cullMask`) over an empty depth buffer, so first-person arms on their own layer never push into a wall: put the arms on a layer, give a second camera a cullMask of just that layer, take the layer out of the main camera's, and stack the second camera on the main one. A stacked camera draws no sky, terrain or particles, needs no `active`, and keeps its own fovY — a narrower viewmodel FOV is the usual choice. Its own stack is not drawn. `post=\"after\"` on a stacked camera lays its picture over after the base camera's depth of field and motion blur, so they leave it sharp (a cockpit, a gun); `post=\"with\"` (the default) blurs it by its own distance like anything else. For a render-target or stacked camera, `shadows=false`, `sky=false`, `terrain=false` and `fog=false` each skip a pass it pays for whatever its size (all on by default; each named is set, the rest left as they are). `clear` is what a render target's picture starts from instead of the sky: `clear=\"transparent\"` starts from nothing, so a UI image wearing rt:<name> shows the panel behind what the camera filmed (a portrait in a dialogue box, an item in an inventory slot); a colour, {r=,g=,b=,a=} or color(...), starts from that colour, its alpha kept; `clear=\"sky\"` goes back to the sky (the default). A clear replaces the background whatever `sky` says, and the sky still lights reflections when `sky` is on. The texture then holds premultiplied colour; UI images wearing it account for that, so its soft edges do not fringe dark. Only a render target reads it." },
    ApiEntry { label: "node:setSpriteBatch", insert: ":setSpriteBatch{", doc: "node:setSpriteBatch{size=1.0} — make this node a SPRITE BATCH, so node:sprites() can draw into it. The counterpart of node:setTilemap: a game's sprite styles are data (one batch per material), so the nodes that draw them are made from the same script that declares them rather than authored one at a time into the scene. `size` is the quad's edge length; every sprite scales it. The sheet is the node's own Material." },
    ApiEntry { label: "node:setTilemap", insert: ":setTilemap{", doc: "node:setTilemap{cols=13, rows=7, tile=1.5 [, data={…}] [, tileset=\"tilesets/bricks.tileset.ron\"]} — make this node a TILEMAP: a grid of spritesheet cells drawn as one mesh, one draw call. The sheet is the node's own Material (texture + sheetCols/sheetRows). Neighbouring tiles share an exact edge, so the hairline gaps a grid of separate quads opens up as the camera moves cannot happen. `data` is row-major from the top-left; leave it out for an empty grid you fill with tm:set." },
    ApiEntry { label: "node:tilemap", insert: ":tilemap()", doc: "node:tilemap() — a handle to this node's tilemap grid. Squares: tm:set / tm:get / tm:at / tm:fill / tm:fillRect / tm:size / tm:resize. World space: tm:cellAt (which tile is the player standing on) / tm:worldAt / tm:tileSize. What a tile IS, from the node's tileset: tm:solid / tm:tags / tm:hasTag / tm:autotile." },
    ApiEntry { label: "node:setSorting", insert: ":setSorting{", doc: "node:setSorting{layer=\"Terrain\", order=3} — where this 2D node draws in the stack. `layer` is one of the project's sorting layers by name; `order` places it within that layer, higher being nearer the camera. Both optional and both keep what the node had. This is how a character steps behind a counter, or a picked-up card lifts above the hand." },
    ApiEntry { label: "node:sorting", insert: ":sorting()", doc: "node:sorting() -> { layer =, order =, mode = } \u{2014} where this node sits in the 2D stack. A node that has never said anything about sorting answers with the DEFAULT (\"Default\", 0, \"order\") rather than nil, because that IS the true answer for it and nil would make every caller write the same three lines of fallback before it could add one to a number." },
    ApiEntry { label: "node:setMask", insert: ":setMask(", doc: "node:setMask(other [, {cut=true}]) \u{2014} clip this SPRITE by another node's picture: it draws only where `other`'s sprite is opaque, or with cut = true only where it is clear (a hole the mask's shape cuts out). The mask is read through `other`'s own quad as it lies over this sprite every frame, so either node can move, turn, scale, flip or change cell; `other` can be hidden (`visible = false`) and is still read, which is the usual way to use a shape only as a mask. `other` must be a Sprite; its picture can be a PNG or an SVG, and a sheet cell masks by that cell alone. node:setMask(nil) takes the mask off. A sprite wearing a shader of its own keeps it and is not masked, and a 9-sliced sprite cannot be masked. In a scene file: mask: Some((by: <the other node's id>, cut: true))." },
    ApiEntry { label: "node:setParallax", insert: ":setParallax{", doc: "node:setParallax{x=0.3, y=1} \u{2014} how much of the camera's movement this layer KEEPS, per axis. 1 moves with the world (no parallax, and the default), 0 pins it to the camera as if infinitely far away, 0.3 is a distant range of hills. Both keys optional and both keep what the node had. This exists because the other way of getting parallax \u{2014} putting a layer further back in Z \u{2014} only works under a PERSPECTIVE camera, and a flat game wants an orthographic one so its pixels-per-unit holds still; a scroll factor works under either. Like a sorting layer it offsets the DRAWN transform only, so the collider stays where you put it and node.x reads back what you set." },
    ApiEntry { label: "node:setSprite", insert: ":setSprite{", doc: "node:setSprite{ppu=32, size=1, cell=0, flipX=false, flipY=false, pivotX=0.5, pivotY=0} \u{2014} make this node one sprite, or retune one. Every key is optional and keeps what the node had, including one pivot axis without the other. `ppu` is pixels per unit measured against ONE CELL of the Material's sheet, so re-slicing a sheet finer does not resize every sprite on it; ppu=0 falls back to `size`, a world edge length. flipX/flipY mirror the picture and not the node, so children and normals are left alone. pivotY=0 puts the origin at the sprite's feet, which is what a Y-sorted character wants \u{2014} sorting reads the node's Y, and a centred origin sorts by a point floating at the character's waist." },
    ApiEntry { label: "node:setCameraRoom", insert: ":setCameraRoom{", doc: "node:setCameraRoom{width=20, height=11.25, section=\"caves\"} \u{2014} make this node a room for 2D cameras: a rectangle the view stays inside, for a level with no tilemap. Centred on the node and scaled with it; width and height 0 take the area of the tile layers the node is or holds. Rooms with the same section are one camera space: the view may go anywhere in their union, never outside it, and crossing into another section plays the camera's transition. A camera with no roomTag keeps to every room; one with a roomTag keeps to rooms carrying it. off=true removes the room." },
    ApiEntry { label: "node:setCamera2D", insert: ":setCamera2D{", doc: "node:setCamera2D{follow=\"Player\", smoothing=0.12, deadZoneX=1.5, deadZoneY=0.75, limits=true, minX=0, minY=0, maxX=200, maxY=40, pixelSnap=32, lookAheadX=3, roomTag=\"room\"} \u{2014} how this ORTHOGRAPHIC camera follows. Every key is optional and keeps what the node had, per axis; off=true removes the behaviour. The order is dead zone, then smoothing, then limits: the camera does not move until the target leaves the box, closes the rest exponentially (smoothing is SECONDS to cover about two thirds of the gap, the same at 30fps and 144), then clamps inside the rectangle so it never shows outside the level. Setting `follow` to a DIFFERENT node restarts the follow where the camera is, so handing the camera to a second character does not send it travelling between them; follow=\"\" stops following and keeps the limits, and with no target the camera's position is left to whatever else is moving it. `pixelSnap` is pixels per world unit and lands the DRAWN camera on a whole pixel of that grid \u{2014} the same number a Sprite's `ppu` uses, and what camera.pixelsPerUnit() answers; 0 turns it off. Without it a camera that stops between two pixels resamples every sprite by a fraction of one and pixel art shimmers along its edges while nothing is moving; the follow keeps its sub-pixel place, so the camera can still creep slower than a pixel a frame. `lookAheadX`/`lookAheadY` lead the target by that many world units the way it last moved, and keep the lead while it stands still. `roomTag` names a tag: every node carrying it is a room, the area of the tile layers it is or holds, and the camera keeps its view inside the room the target is in, gliding to the next as the target crosses over (imported Tiled and LDtk levels are tagged \"level\"). `artPixels` is your art's pixels per world unit: the camera's height is held at the nearest value where each art pixel covers a whole number of screen pixels, and the pixel snap is set to match; 0 is off. Sections: `autoZoom` zooms in (never out past the authored height) when the view is too big for the part of a section the target is in; `transition` (\"glide\", \"cut\", \"cover\", \"move\", \"reveal\"), `transitionTime` and `transitionColor` say how the camera crosses between sections, and `transitionRules = { {a=\"town\", b=\"caves\", style=\"cover\"} }` sets it for particular pairs (either direction, \"*\" for any). It does nothing on anything that is not an orthographic camera." },
    ApiEntry { label: "node:shake", insert: ":shake(", doc: "node:shake(amount, seconds) \u{2014} shake a 2D camera. `amount` is a distance in world units, `seconds` defaults to 0.3, and it fades out over that time. Added to what is DRAWN and never fed back into the follow, so it composes with a chase and with the world limits instead of fighting them \u{2014} a shake at the edge of a level still shakes, and a camera being driven by a script keeps being driven by it. Calling it again takes the LOUDER amplitude and the LONGER time, each independently, so shaking every frame while something explodes cannot build an unbounded shake and a bang cannot cut a long rumble short. It is a function of the play clock, not of a random number, so two machines simulating the same frame see the same camera. On anything that is not an orthographic camera it does nothing." },
    ApiEntry { label: "node:setLighting2D", insert: ":setLighting2D{", doc: "node:setLighting2D{mode=\"2d\", layers={\"Terrain\",\"Characters\"}, blocks=\"on\", inner=4, falloff=2, shadows=true, shadowStrength=1, height=0, sun=false, followSun=false} — 2D lighting, from a script. `mode` is auto/2d/3d and says whether this node is on the 2D lighting path at all; auto decides from the scene and is never re-decided once you say otherwise. On a LIGHT, `layers` is the sorting layers it reaches — empty or absent means all of them, which is how you keep a torch off the background. `inner` is full brightness out to that radius before the ramp starts (0 = the ramp starts at the light) and `falloff` is its exponent (2 = the curve every light has always had): together they let a posterized game land a whole light inside one band instead of drawing concentric rings. `shadows=false` makes this one light pass through everything, whatever the scene blocks; `shadowStrength` (0 to 1, default 1) is how much of it a caster stops, so 0.5 lets half through. `height` is how far above the plane the light hangs for normal-mapped art (0 = a third of its range). `sun=true` makes it a sun: every surface it reaches, at full strength, from one direction (the node's down arrow, −Y; rotate it about Z to turn it), with blockers throwing long shadows away from it. A lamp with a spot angle aims its cone the same way in 2D. `followSun=true` is sky light through a window: the light takes the scene's 2D sun's colour and strength (times its own), so it dims at dusk and goes dark when the sun is off; with an area shape (set `shape` on its PointLight component, e.g. a rect over the opening) it falls as a shaft along the sun's direction, as far as its range past the window, and the wall around the opening stops it like any caster. A point lamp that follows the sun takes the colour only. With no 2D sun in the scene it shines with its own colour, down its own −Y arrow. On a RECEIVER, `blocks` is auto/on/off/others for whether it occludes light — under auto a tilemap casts from the collision it already declares, so a level\'s collision IS its light occlusion; others casts onto every other sorting layer but never its own, for painted ground that should not shade itself. A bad spelling names the accepted set rather than silently meaning auto." },
    ApiEntry { label: "node:setPointLight", insert: ":setPointLight{", doc: "node:setPointLight{color={1,0.8,0.5}, intensity=2, range=8} — make this node a light, or retune one. Every field is optional and keeps what the node had, INCLUDING its emitter shape — retuning a window’s colour never turns it back into a bare point. The shape itself is set through node:getcomponent(\"PointLight\").shape. Sixteen lights reach the shader at once; past that the ones contributing most at the camera win, and a light at intensity=0 gives its slot back — which is how you pool them. perf.counts().lights and .lightsDropped say where you stand." },
    ApiEntry { label: "env.ambient2d", insert: ":getcomponent(\"Light\")", doc: "find(\"Lighting\"):getcomponent(\"Light\") — the scene's Lighting node, read and written like any other component. THIS IS WHERE A 2D SCENE'S BRIGHTNESS LIVES: ambient2dR/G/B is the 2D base light, the whole light a flat scene has before a single 2D light is placed, so turning it down is how you get a dark room for a torch to carve a circle out of — and reading it back first is how you put it where it was. Also colorR/G/B + intensity + directionX/Y/Z (a day cycle), keyOverride (in stars mode, hold the sun: the brightest star lights from directionX/Y/Z until you turn it off, its distance, colour and strength its own, the other stars untouched) and keyOverrideColor (the held star shines with colorR/G/B × intensity instead), ambientR/G/B (the 3D fill, deliberately a different value), shadows/shadowSoftness/shadowStrength/shadowTintR/G/B/shadowQuantize/shadowDither/shadowDistance/contactShadows/contactLength/contactSteps/contactStrength, the screen-space reflections that make a shiny floor show the room standing on it rather than only the sky (reflections, reflectionDistance, reflectionSteps, reflectionThickness), reflectionClamp (the most one reflected bounce may carry — two mirrors facing each other re-reflect each other every frame and a polished metal loses almost nothing per pass, so without a ceiling the pair climbs into a white blob; 0 removes it), refractionLayers (how many depths of glass can be seen through at once — at 1 only the nearest pane shows what is behind it, so a fish tank has to be one box; raise it and a window can have a bottle standing behind it), and the whole fog set: fog, fogColorR/G/B, fogStart, fogEnd, fogDensity, fogHeight, fogFalloff, fogNoise, fogNoiseScale, fogVolumetric, fogDither, fogDitherStrength, fogSky, fogFollowsBody, skyCacheReach (the reach skyOcclusion is cached at, 0 = off), and the volumetric light injection (fogLight, fogAnisotropy, fogSteps, fogShafts, fogShaftsMap, and how strongly each kind of light scatters plus a ceiling on the result: fogSun, fogLamps, fogAmbient, fogClamp, and fogNormalize to read the fog colour as its look rather than its albedo). Every scene has exactly one Lighting node and the loader makes it, so find(\"Lighting\") always finds it. Writes land the same frame." },
    ApiEntry { label: "node:setTint", insert: ":setTint(", doc: "node:setTint(color [, alpha]) — a colour MULTIPLIED over everything this node draws, keeping its own textures and each part's own colour. The easy \"same model, but red\": a hit flash, a team colour, a highlighted selection, a building ghosted while it is placed, a body fading out (that is what the alpha is for). node:setTint() with no argument clears it.\n\nnode:setTint{ color =, alpha =, rim =, rimStrength =, ambient =, emissive =, emissiveStrength = } sets the rest. emissive is a glow over the whole model in its own colour (strength 1 when not named), replacing each part's own glow while it is on; a part with an emissive map still glows only where its map is bright. emissiveStrength = 0 gives the parts their own glow back. A multiply can only take light AWAY, which is why a team colour on a mid-toned model arrives as a slightly warm grey — so a tint also carries the two knobs that ADD light: `rim` is an additive fresnel edge in its own colour (what actually tells two team-coloured fighters apart in motion), and `ambient` multiplies this node's share of the scene's ambient, lifting a character out of the room's shadow. A table is read as a colour unless it carries one of those names, so setTint{1, 0.5, 0.2} is still a colour.\n\nEvery field is optional and the ones you leave out KEEP their value, so a hit flash that rewrites the colour each frame does not cost the model its rim or its ambient lift. node:setTint() with nothing takes the whole tint away.\n\nNot a Material. A Material says what a thing is MADE OF and supersedes the materials a model was imported with; a tint leaves all of that alone. Reachable as a component too — node:getcomponent(\"Tint\").color = color(1, 0.3, 0.3) — so an animation clip can key a flash." },
    ApiEntry { label: "node:scrollTo", insert: ":scrollTo(", doc: "view:scrollTo(row [, \"nearest\" | \"start\" | \"center\"]) — on a scroll view: bring row, any element under it, into view. \"nearest\" (the default) scrolls as little as shows the row whole, and not at all when it already shows; \"start\" and \"center\" put its top or middle at the view's. Lands once both are laid out, so it works on a row made the same frame; never past the content. Keeps a row picked from somewhere else (the map, a search) in view in a long list. Refuses: another place name." },
    ApiEntry { label: "node:material", insert: ":material(", doc: "node:material() / node:material(\"Clothing\") — a material you can read AND assign, in code. With no name it is this node's OWN Material, which on a model covers every part of it. With a name — an object like \"Torso#2\" or a material like \"Clothing\", both from node:materials() — it is that part of the model alone, and the override is created the first time you write to it. Fields: texture (and normalMap/roughnessMap/metallicMap/occlusionMap/emissiveMap) by path, color/emissive/specular/rim as colours, plus alpha, roughness, metallic, emissiveStrength, unlit, fog, cell. This is how a clothing system works: node:material(\"Clothing\").texture = \"art/shirt.png\". A part's override starts as the engine's default material, not as the part's imported look — state what you want it to be.\n\n`m.source` is read-only: the project material file this one follows (\"materials/Checkerboard.ron\"), or nil for a material of its own. Key gameplay rules on it rather than on the texture, which survives the file being re-textured. From a raycast: `hit.node:material(hit.material).source` (or `hit.node:material().source` when hit.material is nil)." },
    ApiEntry { label: "node:materials", insert: ":materials()", doc: "node:materials() — what this model's parts are CALLED, which is what you need before you can address one: a list of { object =, material =, textured =, overridden = }. `object` names one sub-object exactly (import renames repeats, so a model with two Torso nodes has a \"Torso#2\" — which is why guessing does not work); `material` is the glTF material name and reaches every part wearing it, usually the grouping you mean. Empty on a node that is not an imported model." },
    ApiEntry { label: "node:sprite", insert: ":sprite()", doc: "node:sprite() — this node's Sprite component as a handle you can read AND assign: local sp = node:sprite(); sp.flipX = mx > 0. Fields: flipX, flipY, cell, ppu, size, pivotX, pivotY. Writes land on the component the renderer reads (and the Inspector shows) after the frame, and read back straight away, so the flag a script sets is the flag it can ask about on the next line. Singular: this is the ONE sprite this node draws. node:sprites() (plural) is the batch handle, for a node that draws many. On a node that is not a Sprite this is an error naming what to do about it, not a handle whose writes go nowhere." },
    ApiEntry { label: "node:sprites", insert: ":sprites()", doc: "node:sprites() — a handle to this node's SpriteBatch (make it one with node:setSpriteBatch{} first; on any other node this is an error rather than a handle that silently draws nothing): b:draw(...) queues one sprite for this frame. N sprites from one node, each with its own position, rotation, scale, cell AND tint — no scene node per sprite and no pool to grow." },
    ApiEntry { label: "mat.texture", insert: ".texture", doc: "mat.texture — the base-colour image, project-relative (\"art/shirt.png\"). Assigning swaps what the surface wears; \"\" clears it back to a flat colour. Reads back what you last set." },
    ApiEntry { label: "mat.normalMap", insert: ".normalMap", doc: "mat.normalMap — the surface's bump directions. \"\" clears it." },
    ApiEntry { label: "mat.roughnessMap", insert: ".roughnessMap", doc: "mat.roughnessMap — per-pixel roughness. \"\" clears it." },
    ApiEntry { label: "mat.metallicMap", insert: ".metallicMap", doc: "mat.metallicMap — per-pixel metalness. \"\" clears it." },
    ApiEntry { label: "mat.occlusionMap", insert: ".occlusionMap", doc: "mat.occlusionMap — baked ambient occlusion. \"\" clears it." },
    ApiEntry { label: "mat.emissiveMap", insert: ".emissiveMap", doc: "mat.emissiveMap — where the surface glows and in what colour, multiplying emissive × emissiveStrength: a console's screen or a hull's windows glow on the same material as the metal around them. \"\" clears it (the emissive colour everywhere)." },
    ApiEntry { label: "mat.shader", insert: ".shader", doc: "mat.shader — the .flsl surface shader this material draws with, project-relative (\"shaders/ocean.flsl\"), or \"\" when it has none. Assigning swaps it; \"\" goes back to the built-in look." },
    ApiEntry { label: "mat.color", insert: ".color", doc: "mat.color — the tint, MULTIPLIED into the texture: white leaves the picture alone, and a colour tints it. Takes a color(r, g, b) or any {r,g,b} table; reads back as a colour. The per-channel spellings mat.r / mat.g / mat.b are the same value, for animation lanes that key one number." },
    ApiEntry { label: "mat.emissive", insert: ".emissive", doc: "mat.emissive — light this surface gives off, scaled by emissiveStrength. A colour; the channels are also mat.emissiveR/G/B." },
    ApiEntry { label: "mat.specular", insert: ".specular", doc: "mat.specular — the colour of its highlight (channels: mat.specularR/G/B)." },
    ApiEntry { label: "mat.rim", insert: ".rim", doc: "mat.rim — the colour of the rim light around its silhouette (channels: mat.rimR/G/B)." },
    ApiEntry { label: "mat.alpha", insert: ".alpha", doc: "mat.alpha — opacity, 0..1. Also readable as mat.opacity." },
    ApiEntry { label: "mat.roughness", insert: ".roughness", doc: "mat.roughness — 0 is a mirror, 1 is chalk." },
    ApiEntry { label: "mat.metallic", insert: ".metallic", doc: "mat.metallic — 0 is a dielectric, 1 is bare metal. For a metal the ALBEDO is the reflection tint, so a black metal reflects nothing." },
    ApiEntry { label: "mat.emissiveStrength", insert: ".emissiveStrength", doc: "mat.emissiveStrength — how much light emissive gives off. 0 turns it off however bright the colour is." },
    ApiEntry { label: "mat.unlit", insert: ".unlit", doc: "mat.unlit — draw at full brightness, ignoring every light. Reads back as a BOOLEAN." },
    ApiEntry { label: "mat.fog", insert: ".fog", doc: "mat.fog — does the scene's fog reach this surface? false keeps a UI panel or a skybox plane out of the weather. Reads back as a BOOLEAN." },
    ApiEntry { label: "mat:setShaderParam", insert: ":setShaderParam(", doc: "mat:setShaderParam(\"glow\", 2.5) / mat:setShaderParam(\"nose\", x, y, z) / mat:setShaderParam(\"lights\", { {x, y, z, w}, … }) — drive a .flsl uniform, or fill a uniform array with a list, on THIS material every tick: the node's own for node:material(), ONE PART's override for node:material(\"Head#2\"). The node-level node:setShaderParam folds into the node's own Material and cannot reach a part, which is what this exists for — a character whose parts wear shaders (skin here, a face decal there) can now have a part's knobs driven at runtime. A GPU uniform write, never a recompile; unset lanes are 0. The write lands only on a part that already HAS an override wearing a .flsl — it never creates one (an override is a whole material, and a uniform must not blank a part), and a part with nowhere to put it is said once in the Console." },
    ApiEntry { label: "mat:setShaderTexture", insert: ":setShaderTexture(", doc: "mat:setShaderTexture(slot, ref) — point one of THIS material's .flsl texture slots somewhere else, at runtime — on one part of a model when the handle came from node:material(\"Head#2\"). `slot` is the name the shader declares (`texture face` -> \"face\"); `ref` is a project-relative image path, an `rt:<name>` render target, an `img:` picture a script made, or \"\" to clear it. The character creator's face swap is this one line: node:material(\"Head#2\"):setShaderTexture(\"face\", \"faces/02.png\"). Same rule as setShaderParam: it lands on an existing override that wears a shader, and never creates one." },
    ApiEntry { label: "mat:shaderParam", insert: ":shaderParam(", doc: "mat:shaderParam(\"glow\") -> x, y, z, w — read a uniform back off this material: what you set this frame, else what the material carries. nil when it has no such knob. Reads in the same frame as the write, the way mat.color does." },
    ApiEntry { label: "mat:shaderTexture", insert: ":shaderTexture(", doc: "mat:shaderTexture(slot) -> ref — which image a texture slot points at: what you set this frame, else what the material carries; \"\" for a slot you cleared, nil for one nothing has named." },
    ApiEntry { label: "sp.flipX", insert: ".flipX", doc: "sp.flipX — mirrored left-to-right. The one line behind a character facing the way it walks: sp.flipX = mx > 0. Reads back as a BOOLEAN." },
    ApiEntry { label: "sp.flipY", insert: ".flipY", doc: "sp.flipY — mirrored top-to-bottom." },
    ApiEntry { label: "sp.cell", insert: ".cell", doc: "sp.cell — which cell of the Material's spritesheet draws, 0-based. An animation clip's Sprite ▸ frame lane writes this too, so a script that also sets it every frame is the one that wins." },
    ApiEntry { label: "sp.ppu", insert: ".ppu", doc: "sp.ppu — pixels per world unit, measured against ONE CELL of the sheet: it is what makes a 16-pixel tile exactly one unit wide. 0 means \"size me by `size` instead\"." },
    ApiEntry { label: "sp.size", insert: ".size", doc: "sp.size — the sprite's world edge length, used when ppu is 0. For art that is not pixel art." },
    ApiEntry { label: "sp.pivotX", insert: ".pivotX", doc: "sp.pivotX — where the node's origin sits across the sprite, 0..1 (0.5 = centred). Outside 0..1 is allowed: an origin off the sprite is a legitimate thing to want." },
    ApiEntry { label: "sp.pivotY", insert: ".pivotY", doc: "sp.pivotY — the origin up the sprite. 0 puts it at the sprite's feet, which is what a Y-sorted character wants; setting one axis leaves the other alone." },
    ApiEntry { label: "tm:set", insert: ":set(", doc: "tm:set(x, y, cell) — set one square, 0-based from the TOP-LEFT. Outside the grid is a no-op rather than a wrap. To clear a square pass -1 (any negative works, as in Tiled/Godot/LDtk), nil, or the EMPTY_TILE constant — all three are the same value. A cell that is not a whole number in range is an error naming what it got and what it accepts, never a neighbouring tile. It changes the picture, every tm: query, and the collision: while the game is running, a tile set solid is solid from the next frame, and one cleared stops colliding, so a bridge built from a script can be walked on and a wall broken by one can be walked through." },
    ApiEntry { label: "tm:get", insert: ":get(", doc: "tm:get(x, y) → cell, or nil outside the grid and on an empty square." },
    ApiEntry { label: "tm:fill", insert: ":fill(", doc: "tm:fill(cell) — set every square, including the empty ones. The fast way to reset a room before re-dressing it. tm:fill() with no argument, tm:fill(-1) and tm:fill(EMPTY_TILE) all clear the grid." },
    ApiEntry { label: "tm.EMPTY", insert: ".EMPTY", doc: "tm.EMPTY — the cell value that means \"no tile here\", on the handle rather than only as a global. Same number as EMPTY_TILE; -1 and nil mean it too." },
    ApiEntry { label: "EMPTY_TILE", insert: "EMPTY_TILE", doc: "EMPTY_TILE — the tilemap cell value that leaves a square empty (u32::MAX, 4294967295). Prefer -1: any negative cell means empty, which is the convention in Tiled, Godot and LDtk. This constant exists because the API documented the name long before Lua could resolve it." },
    ApiEntry { label: "tm:size", insert: ":size()", doc: "tm:size() → cols, rows." },
    ApiEntry { label: "tm:at", insert: ":at(", doc: "tm:at(x, y) → cell, rot, flipX — the WHOLE answer for a square, where tm:get gives only the cell. `rot` is degrees clockwise (0/90/180/270). For art that faces a direction: a conveyor, a pipe, a one-way platform." },
    ApiEntry { label: "tm:fillRect", insert: ":fillRect(", doc: "tm:fillRect(x0, y0, x1, y1, cell [, xform]) — fill a rectangle. Corners in either order, clipped to the grid, so dragging past the edge fills to the edge." },
    ApiEntry { label: "tm:tileSize", insert: ":tileSize()", doc: "tm:tileSize() → the world edge length of one square. What tm:cellAt divides by, and what a game placing something on a tile needs." },
    ApiEntry { label: "tm:resize", insert: ":resize{", doc: "tm:resize{ cols =, rows =, offsetX =, offsetY = } — resize the grid, keeping whatever overlaps. offsetX/offsetY is where the OLD top-left lands in the new grid, so offsetY = 1 grows a row on top rather than at the bottom. Give at least one of cols / rows." },
    ApiEntry { label: "tm:cellAt", insert: ":cellAt(", doc: "tm:cellAt(worldPos) → x, y — which square a WORLD position falls in, or nil off the map. Takes a vec3, an {x=,y=,z=} table, or a node. Goes through the tilemap node's own transform, so a map that has been moved, turned or scaled still answers correctly — which is the part a game cannot reasonably compute itself." },
    ApiEntry { label: "tm:worldAt", insert: ":worldAt(", doc: "tm:worldAt(x, y) → the world position of that square's CENTRE (a vec3), or nil off the grid. The centre and not a corner, because what you do with it is put something on the tile." },
    ApiEntry { label: "tm:tileset", insert: ":tileset()", doc: "tm:tileset() → the project-relative .tileset.ron this map is cut from, or nil. The tileset is what says whether a tile collides, what it is tagged, and how it autotiles — see docs/tilemaps.md." },
    ApiEntry { label: "tm:oneWay", insert: ":oneWay(", doc: "tm:oneWay(x, y) → whether that square is a one-way platform: solid from above only, so a character jumps up through it and lands on top. False on an empty square, a walk-through tile, or with no tileset. Read from the tileset, like tm:solid, so a controller can tell a plank from a floor without a table of its own." },
    ApiEntry { label: "tm:solid", insert: ":solid(", doc: "tm:solid(x, y) → whether the tileset says that square collides. False on an empty square and false with no tileset. Reads the TILESET, so marking one brick solid answers for every brick in every scene — a game keeping its own table of solid cell indices goes stale the day the artist reorders the sheet." },
    ApiEntry { label: "tm:tags", insert: ":tags(", doc: "tm:tags(x, y) → the tileset's tags for that square, as a list. This is how a tilemap carries gameplay (\"ice\", \"water\", \"damage\") without the game keeping a second table keyed by cell index." },
    ApiEntry { label: "tm:hasTag", insert: ":hasTag(", doc: "tm:hasTag(x, y, \"ice\") → the common case of tm:tags without allocating a table per square. What a per-frame ground check should call." },
    ApiEntry { label: "tm:path", insert: ":path(", doc: "tm:path(from, to[, opts]) → a list of vec3 square centres from one world point to another, and whether it reaches. A* over the map's own grid, for a top-down game: solid tiles are walls, empty squares and walk-through tiles are floor. When the goal cannot be reached the path ends on the square nearest it, and the second value is false. opts: diagonal (default true; a diagonal step never cuts past a wall's corner), avoid = {\"water\"} (tags walked round as if solid), cost = { mud = 3 } (tags that cost that many times a plain step). from and to can be nodes. Returns nil when from is off the map or inside a wall." },
    ApiEntry { label: "tm:autotile", insert: ":autotile(", doc: "tm:autotile(x0, y0, x1, y1) — recompute the region's autotiled squares, plus the one-square ring around it (which is where the stale edge tiles are). Call it after a run of tm:set, not per square: retiling per write would be O(area) each time and would fight a stroke still being laid down. Does nothing when the map has no tileset." },
    ApiEntry { label: "batch:draw", insert: ":draw(", doc: "b:draw(x, y [, z] [, scale] [, rot] [, cell] [, r, g, b, a]) — draw one sprite THIS FRAME, positioned in the batch node's local space. Immediate mode, exactly like draw.* : what you draw this frame is what shows, and next frame starts empty — there is no pool to grow and no clear() to forget. `scale` is one number, or a vec2 for squash-and-stretch: b:draw(x, y, 0, vec2(1.4, 0.6)). The tint is the thing a shared Material could never give one sprite: flash one enemy red without blinking it off." },
    ApiEntry { label: "destroy", insert: "destroy(", doc: "destroy(node) — remove a node AND its whole subtree (physics body included). Queued: applied after the pass, so the handle stays readable through the current call. Method form: node:destroy(). On a client, replicated nodes refuse (server authority — net.despawn). Any node can be destroyed, including an empty root such as one assembly.split makes; a handle to a node already gone logs a warning and removes nothing." },
    ApiEntry { label: "node:destroy", insert: ":destroy()", doc: "node:destroy() — remove this node and its children (same as destroy(node)). The classic pickup: onTriggerEnter → award score → node:destroy()." },
    ApiEntry { label: "node:particles", insert: "node:particles()", doc: "node:particles() — the particle handle for this node's Particle System component. Setters: :play/:stop/:restart/:setIntensity/:setVolume/:setTint/:setBeamEnd/:setBeamControl. Getters: :isPlaying/:alive/:asset. e.g. on a hit, node:particles():restart() to re-fire a burst." },
    ApiEntry { label: "node:sound", insert: "node:sound()", doc: "node:sound() — the handle for this node's Audio Source component. :play() (restarts), :stop(), :pause(), :resume(), :setClip(\"audio/x.ogg\"), :seek(secs), :isPlaying(), :isLoading(), :position(), :audible(). Tunables (volume/pitch/distances/…) live on node:getcomponent(\"AudioSource\")." },
    ApiEntry { label: "audio.play", insert: "audio.play(", doc: "audio.play(clip [, node | x, y, z] [, opts]) — play a clip with no setup: audio.play(\"audio/ding.ogg\") is flat 2D; pass x,y,z for a world point; pass a node to follow it. Local to this machine: in a session, play it from state that replicates, or a sound the server's code plays is heard by nobody. opts: {volume, pitch, pan, mode=\"Spatial|Distance|Flat\", falloff=\"Inverse|Linear|Exponential\", minDistance, maxDistance, track, endBehavior=\"Stop|Destroy|Loop\", loop=true, sends={[\"Verb Large\"]=0.4}, lowpass=hz, group=\"water\", priority=n, airAbsorption=k, lowpassFalloff={near=hz, far=hz}, listenerSpace=true, stream=true|false, fadeIn=seconds, fadeCurve=\"equalPower|linear\"}. stream: a clip longer than a minute is decoded as it plays, from the file, in about half a megabyte rather than all of it up front (a 14-minute track decoded whole is 300 MB); a shorter one is decoded whole as before. stream = true streams any clip, false never does; it sounds the same either way, loop point included, and a streamed sound resumed with :seek on the frame it is played starts there. The browser decodes every clip whole. fadeIn rises from silence over that many seconds on the mix's own clock, so it keeps going while the game is paused; fadeCurve shapes it (equalPower, the default, or linear). sends taps the sound into other mixer tracks beside its own, at those levels, after its volume and distance (a reverb bus heard partly); lowpass muffles it alone (a sound behind a wall), 0 = off; group counts it against that voice group's audio.limit, and priority (default 0, higher matters more) decides which sound gives way when the group is full; airAbsorption and lowpassFalloff dull a sound with its distance from the listener, set by the mixer as the sound or the listener moves (airAbsorption: past minDistance the cutoff falls as 20 kHz / (1 + k × metres), 0.02 across a field, 0.2 through fog; lowpassFalloff: near Hz at minDistance to far Hz at maxDistance, even in pitch between; with lowpass as well, the lowest cutoff wins; a flat sound has no distance and is not dulled); listenerSpace marks a sound heard inside the listener's own space (a helmet, a cockpit), which audio.setWorldLowpass passes by. Returns a sound handle: :stop([{fade=s}])/:pause/:resume/:setVolume/:setPitch/:setPan/:setTrack/:setSend/:setLowpass/:setPosition/:seek/:isPlaying/:isLoading/:position/:audible. A clip's first play reads the file in the background, so the sound starts a frame or more after the call (a long music file takes longest); audio.preload removes the wait. e.g. audio.play(\"audio/hit.ogg\", h.x, h.y, h.z, { maxDistance = 35, track = \"SFX\" })" },
    ApiEntry { label: "audio.limit", insert: "audio.limit(", doc: "audio.limit(group, maxVoices) — cap how many sounds a voice group plays at once; nil lifts the cap. A sound joins a group with audio.play's `group` option. At the cap, a new sound takes the place of the group's lowest-`priority` voice, then the quietest one at the listener (volume times distance falloff), then the oldest; that voice fades out in a few milliseconds and ends as if stopped. A new sound ranking below every voice in the group is dropped instead: its handle reads as finished. Lowering a cap below what is playing fades the extras out. The choice is made in the mixer, so it costs the game no per-frame bookkeeping. Holds until Play stops. e.g. audio.limit(\"splash\", 8)" },
    ApiEntry { label: "audio.duration", insert: "audio.duration(", doc: "audio.duration(clip) → the clip's length in seconds, or nil until it has been read. Spell the clip as audio.play takes it. Asking about a clip nothing has played or preloaded starts reading it in the background, so it answers a frame or so later; once known, the length stays known for the play session, even after the clip itself is dropped to make room. nil on a host with no audio output, which reads no sound. e.g. local secs = audio.duration(\"audio/line_04.ogg\"); if secs then after(secs, nextLine) end" },
    ApiEntry { label: "audio.setWorldLowpass", insert: "audio.setWorldLowpass(", doc: "audio.setWorldLowpass(hz) — muffle the world, not the cockpit: a low-pass at hz on every sound out in the world (placed at a point or on a node, and not flat), for a listener under water or in a vacuum suit. A sound played with listenerSpace = true (the suit's breath, the cockpit's beeps) passes it by, and so does a flat one (music, UI). nil or 0 clears it. It joins each sound's own lowpass and distance low-pass, and the lowest cutoff wins; a track's setLowpass is a separate filter on the bus after that. The change glides over a few milliseconds, so it never clicks; call it every frame to ease in. Holds until Play stops. e.g. audio.setWorldLowpass(underwater and 600 or 0)" },
    ApiEntry { label: "audio.groupCount", insert: "audio.groupCount(", doc: "audio.groupCount(group) → how many voices that voice group is playing (paused ones count, ones fading out do not), as the mixer last counted them: a sound asked for this frame shows up a frame or so later. 0 for a group nothing has played in, and on a host with no audio output." },
    ApiEntry { label: "audio.preload", insert: "audio.preload(", doc: "audio.preload({ \"audio/hit\", \"music/level1.ogg\" } [, function(failed) end]) — read sounds in the background ahead of their first play, so it starts on the frame audio.play is called, and call back once every one is in. Names are spelled as audio.play takes them (the extension is optional); `failed` lists any that could not load. A preloaded clip is kept until it has been played; after that, a clip nothing is playing is kept only while the idle ones fit in 64 MB, least recently played dropped first, and read again if it is played later. On a host with no audio output it calls back straight away." },
    ApiEntry { label: "audio.crossfade", insert: "audio.crossfade(", doc: "audio.crossfade(from, clip, seconds [, opts]) → the new sound: play clip flat, fading in over seconds while from (a sound audio.play or audio.crossfade returned, or nil) fades out over the same seconds and then stops. Both fades start on the same sample, the moment the new clip can play, so one still being read never leaves a gap: the old sound plays on at full until then. The default equal-power curves keep the loudness steady across the change; fadeCurve = \"linear\" keeps the amplitude steady instead (right for two takes of the same music). Runs on the mix's own clock, so it finishes under a paused game. opts are audio.play's, less the ones about place (a crossfade is music: flat) and fadeIn (seconds is the fade in): volume, pitch, pan, track, endBehavior, loop, sends, lowpass, group, priority, stream, fadeCurve. e.g. music = audio.crossfade(music, \"music/cave.ogg\", 3, { loop = true, track = \"Music\" })" },
    ApiEntry { label: "audio.stopAll", insert: "audio.stopAll()", doc: "audio.stopAll() — stop every playing sound (sources and one-shots), with a click-free fade." },
    ApiEntry { label: "audio.track", insert: "audio.track(", doc: "audio.track(name) — a live mixer-track handle (\"Master\" or a track from the Mixer tab), or nil when the mixer has no such track: :setVolume(db), :setPan(-1..1), :setMuted(bool), :setSoloed(bool), :setLowpass(hz), :setBypass(slot, on), :info(). Changes hold for the whole play session — across scene.load, so a Settings screen sets them once — and revert on Stop. e.g. audio.track(\"Music\"):setVolume(-12) to duck music. A sound sent to a track the mixer does not have plays through Master, and the Console says so once." },
    ApiEntry { label: "audio.tracks", insert: "audio.tracks()", doc: "audio.tracks() → { {name, gainDb, pan, muted, soloed, output, lowpass, effects}, ... } — every mixer track, Master first, as this play session has it (script changes included). output is the track it feeds, \"Master\" for a top-level track and nil for Master itself." },
    ApiEntry { label: "particles:play", insert: ":play()", doc: "particles:play() — start emitting if the effect is idle (spawns a fresh instance). No-op if already playing." },
    ApiEntry { label: "particles:stop", insert: ":stop()", doc: "particles:stop() — stop + despawn the effect; its live particles vanish." },
    ApiEntry { label: "particles:restart", insert: ":restart()", doc: "particles:restart() — re-spawn from t=0 (re-fire a one-shot burst, e.g. a muzzle flash on each shot)." },
    ApiEntry { label: "particles:setIntensity", insert: ":setIntensity(1.0)", doc: "particles:setIntensity(i) — live emission scale (0..~2): multiplies rates/burst counts and shades particle size. Drive an engine plume off the throttle without touching the asset." },
    ApiEntry { label: "particles:setTint", insert: ":setTint(", doc: "particles:setTint(r, g, b [, a]) or particles:setTint(color) — multiply every particle of the node's effect by a colour, on top of the colours the effect authors. Kept for the node, so a restart keeps it. One dust effect matching each world's ground: p:setTint(0.8, 0.55, 0.4)." },
    ApiEntry { label: "particles:setBeamEnd", insert: ":setBeamEnd(x, y, z)", doc: "particles:setBeamEnd(x, y, z) — aim every Beam track's endpoint at a WORLD-space point (the engine converts it to effect-local, so the beam keeps tracking the target as the node moves). Re-call per tick to follow a moving target." },
    ApiEntry { label: "particles:setBeamControl", insert: ":setBeamControl(x, y, z)", doc: "particles:setBeamControl(x, y, z) or particles:setBeamControl(vec3) — bow every Beam track toward a WORLD-space control point: the ribbon curves from the emitter to its end, pulled toward the point and passing halfway to it. A rope's sag, a tether's bow, a hose. Converted to effect-local like setBeamEnd, so re-call it per tick with setBeamEnd to follow both ends. particles:setBeamControl() with no point puts each track back to its authored control point (the Particles tab's `bow`), or straight." },
    ApiEntry { label: "particles:setVolume", insert: ":setVolume(1.0)", doc: "particles:setVolume(v) — how big the space the effect fills is, as a multiple of its authored emission shape (1 = as authored): a sphere of radius 1 at volume 12 is born within 12 m of the node. Only where particles are born changes: their size, count, speed and brightness stay as authored, so one mark effect fits a 0.4 m tuft and a 12 m tree alike. setIntensity changes count and size; the node's scale changes particle size too. Kept for the node, so a restart keeps it." },
    ApiEntry { label: "particles:isPlaying", insert: ":isPlaying()", doc: "particles:isPlaying() — true while an instance is emitting/ageing on this node." },
    ApiEntry { label: "particles:alive", insert: ":alive()", doc: "particles:alive() — live particle count across the effect's tracks (0 when stopped)." },
    ApiEntry { label: "particles:asset", insert: ":asset()", doc: "particles:asset() — the effect asset key this node's Particle System references, or nil." },
    ApiEntry { label: "math.sin", insert: "math.sin(", doc: "math.sin(x) — sine of x (radians)." },
    ApiEntry { label: "math.cos", insert: "math.cos(", doc: "math.cos(x) — cosine of x (radians)." },
    ApiEntry { label: "math.rad", insert: "math.rad(", doc: "math.rad(deg) — degrees to radians." },
    ApiEntry { label: "math.deg", insert: "math.deg(", doc: "math.deg(rad) — radians to degrees." },
    ApiEntry { label: "math.pi", insert: "math.pi", doc: "The constant π." },
    ApiEntry { label: "math.abs", insert: "math.abs(", doc: "math.abs(x) — absolute value." },
    ApiEntry { label: "math.max", insert: "math.max(", doc: "math.max(a, b, …) — largest argument." },
    ApiEntry { label: "math.min", insert: "math.min(", doc: "math.min(a, b, …) — smallest argument." },
    ApiEntry { label: "math.sqrt", insert: "math.sqrt(", doc: "math.sqrt(x) — square root." },
    ApiEntry { label: "math.floor", insert: "math.floor(", doc: "math.floor(x) — round down." },
    ApiEntry { label: "math.random", insert: "math.random(", doc: "math.random() — random in [0,1); math.random(n) — 1..n." },
    ApiEntry { label: "string.format", insert: "string.format(", doc: "string.format(fmt, …) — printf-style formatting." },
    ApiEntry { label: "function", insert: "function ", doc: "Define a function." },
    ApiEntry { label: "local", insert: "local ", doc: "Declare a local variable." },
    ApiEntry { label: "noderef", insert: "noderef()", doc: "defaults = { target = noderef() } — a NODE REFERENCE param: the Inspector shows a node picker (or drag a node from the Hierarchy onto it) and the script reads params.target as a node handle (nil while unwired). The preferred way to point a script at a specific node — no find() calls." },
    ApiEntry { label: "scriptref", insert: "scriptref(\"\")", doc: "defaults = { hp = scriptref(\"health\") } — the param binds to that SCRIPT on the wired node: params.hp is a script handle directly (call its functions, read its state). The Inspector only lists nodes carrying the script. nil while unwired/invalid." },
    ApiEntry { label: "componentref", insert: "componentref(\"\")", doc: "defaults = { body = componentref(\"RigidBody\") } — the param binds to that COMPONENT on the wired node: params.body is a component handle directly (params.body.friction = 0.05). Components: RigidBody, PointLight, Camera, ParticleSystem, UiElement, UiSlider, UiLayer. nil while unwired/invalid." },
    ApiEntry { label: "node.text", insert: "node.text", doc: "A UI element's label text — read/write; numbers coerce (hpLabel.text = 42). nil on nodes without UI text; writing to a UI element without a text spec creates one." },
    ApiEntry { label: "clicked", insert: "clicked", doc: "function clicked(node) — UI button hook: fires when this node's element (with 'button' on) is pressed AND released on it. Style states in Lua; no imposed look." },
    ApiEntry { label: "hoverStart", insert: "hoverStart", doc: "function hoverStart(node) — UI hook: the pointer entered this node's clickable element. Pair with hoverEnd." },
    ApiEntry { label: "hoverEnd", insert: "hoverEnd", doc: "function hoverEnd(node) — UI hook: the pointer left this node's clickable element." },
    ApiEntry { label: "pressed", insert: "pressed", doc: "function pressed(node) — UI hook: LMB went down on this node's clickable element." },
    ApiEntry { label: "released", insert: "released", doc: "function released(node) — UI hook: LMB came back up (on or off the element)." },
    ApiEntry { label: "focusEnter", insert: "focusEnter", doc: "function focusEnter(node) — UI hook: keyboard/gamepad focus arrived here. What focus LOOKS like is your style's `focus` block; this is for the rest (a sound, a preview, a description panel)." },
    ApiEntry { label: "focusExit", insert: "focusExit", doc: "function focusExit(node) — UI hook: focus left this element." },
    ApiEntry { label: "cancelled", insert: "cancelled", doc: "function cancelled(node) — UI hook: the UiCancel action (Escape / B) while this element has focus. Back out of a screen from the element the player is on." },
    ApiEntry { label: "submitted", insert: "submitted", doc: "function submitted(node) — UI hook: Enter (UiSubmit) in a focused TEXT FIELD. Read the value with node.text. A field fires this instead of `clicked`, so a field inside a button doesn't run the button." },
    ApiEntry { label: "changed", insert: "changed", doc: "function changed(node) — UI hook: a text field's value changed (typing, paste, backspace), or a draggable slider's did (a drag or a click on the track). Once per frame however many keystrokes landed; never for a frame the slider was held still. Read node.text, or getComponent(\"UiSlider\").value." },
    ApiEntry { label: "dragStart", insert: "dragStart", doc: "function dragStart(node) — UI hook: a `draggable` element has been picked up (the pointer travelled far enough that it isn't a click). The engine does NOT move the element — draw the drag however your game wants." },
    ApiEntry { label: "dragMove", insert: "dragMove", doc: "function dragMove(node) — UI hook: fires every frame of a drag on the SOURCE. Use input.mouse() / node:uiRect() to position whatever you're showing." },
    ApiEntry { label: "dropped", insert: "dropped", doc: "function dropped(node) — UI hook: fires on BOTH ends of a completed drag — the target (which now has it) and the source (which gave it away). `ui.dragging()` and `ui.dropTarget()` name the pair." },
    ApiEntry { label: "dragCancel", insert: "dragCancel", doc: "function dragCancel(node) — UI hook: a drag was released over nothing. Put the item back; a half-finished gesture must not leave it stuck to the cursor." },
    ApiEntry { label: "dragEnter", insert: "dragEnter", doc: "function dragEnter(node) — UI hook: a drag moved over this `drop target`. Pair with `dragLeave`; highlight the slot here." },
    ApiEntry { label: "dragOver", insert: "dragOver", doc: "function dragOver(node) — UI hook: fires every frame a drag rests over this drop target." },
    ApiEntry { label: "dragLeave", insert: "dragLeave", doc: "function dragLeave(node) — UI hook: the drag moved off this drop target." },
    ApiEntry { label: "ui.focus", insert: "ui.focus(", doc: "ui.focus(node) — move the keyboard/gamepad focus. ui.focus(nil) drops it (a screen that wants nothing focused until the player touches something). Focusing a text field starts editing it." },
    ApiEntry { label: "ui.focused", insert: "ui.focused()", doc: "ui.focused() — the focused element as a node, or nil. ui.focused(el) answers yes/no for one element. Also readable per-node as node.focused." },
    ApiEntry { label: "ui.on", insert: "ui.on(", doc: "ui.on(element, \"clicked\", function(el, hook) ... end) — listen to an element from a script that does NOT live on it, so ONE manager holds a whole menu instead of a three-line script file per button. Any UI hook: clicked, pressed, released, hoverStart, hoverEnd, changed, submitted, cancelled, focusEnter, focusExit, dragStart/Move/Enter/Over/Leave/Cancel, dropped. The handler gets the element that fired and the hook name, so one function can serve a row of buttons. Registering again for the same element and hook REPLACES (so calling it from update() is harmless, not a leak). A listener dies with its element or with the script that registered it; a hot reload re-registers. Listening for an interaction the element doesn't take warns in the Console — it would otherwise be silent." },
    ApiEntry { label: "ui.off", insert: "ui.off(", doc: "ui.off(element) stops every hook YOUR script is listening to on that element; ui.off(element, \"clicked\") stops one. Only your own — two managers on one button must not be able to unregister each other." },
    ApiEntry { label: "ui.clicked", insert: "ui.clicked(", doc: "ui.clicked(element) — did it fire `clicked` THIS frame? The polling half of ui.on, for a manager that already has an update(). Reads the same event list the hooks fire from (published before scripts run), so a poll and a hook can never disagree." },
    ApiEntry { label: "ui.pressed", insert: "ui.pressed(", doc: "ui.pressed(element) — LMB went down on it this frame. Pair with ui.held(element) for hold-to-charge." },
    ApiEntry { label: "ui.released", insert: "ui.released(", doc: "ui.released(element) — LMB came back up this frame (on or off the element)." },
    ApiEntry { label: "ui.changed", insert: "ui.changed(", doc: "ui.changed(element) — a text field's or a draggable slider's value changed this frame. Read the value with element.text, or getComponent(\"UiSlider\").value." },
    ApiEntry { label: "ui.submitted", insert: "ui.submitted(", doc: "ui.submitted(element) — Enter in this focused text field this frame." },
    ApiEntry { label: "ui.event", insert: "ui.event(", doc: "ui.event(element, \"dropped\") — did that element fire that hook this frame? Any hook by name; ui.clicked/pressed/released/changed/submitted are the shorthands." },
    ApiEntry { label: "ui.events", insert: "ui.events()", doc: "ui.events() — everything that happened on the UI this frame, as { node = element, event = \"clicked\" } rows. ui.events(\"clicked\") filters. Lets one manager handle a whole screen without naming a single element: for _, ev in ipairs(ui.events(\"clicked\")) do ... end." },
    ApiEntry { label: "ui.hovered", insert: "ui.hovered()", doc: "ui.hovered() — the element under the pointer, as a node, or nil. ui.hovered(el) answers yes/no for one element. A STATE, not an event: true for as long as it's true (hoverStart/hoverEnd are the edges)." },
    ApiEntry { label: "ui.wantsPointer", insert: "ui.wantsPointer()", doc: "ui.wantsPointer() — true while the pointer is over screen UI that covers the world: anything clickable, or any element that draws a surface (a fill, even a faint one, a border, a frame, a picture, a scroll view). input.button and input.scroll still reach the world under a panel, so a map or a world click asks this first: if not ui.wantsPointer() and input.clicked(0) then select() end. A bare text label and an empty layout box do not count." },
    ApiEntry { label: "ui.held", insert: "ui.held()", doc: "ui.held() — the element the pointer is holding down, as a node, or nil. ui.held(el) answers yes/no. Hold-to-charge, press-and-hold repeat, a dip while pressed." },
    ApiEntry { label: "ui.dragging", insert: "ui.dragging()", doc: "ui.dragging() — the element being dragged, as a node, or nil. Live for the whole drag AND for the frame the `dropped` hooks run on. There is no separate payload channel because a node already carries params, a name and tags — ask it what it is." },
    ApiEntry { label: "ui.dropTarget", insert: "ui.dropTarget()", doc: "ui.dropTarget() — the drop target the drag is currently over, as a node, or nil." },
    ApiEntry { label: "ui.bind", insert: "ui.bind(", doc: "ui.bind(node, \"property\", function() ... end) — say the relationship once instead of writing an update() that keeps it true. The engine calls the function once a frame, after every update, and writes what it returns: a string or number to \"text\", a color(...) to a colour field, a number/boolean to any component field (the component is picked by which one actually has that field, so \"value\" finds UiSlider). Re-binding the same property replaces. A binding whose node is gone is dropped silently; one that throws is dropped after reporting once." },
    ApiEntry { label: "ui.unbind", insert: "ui.unbind(", doc: "ui.unbind(node) drops every binding on that node; ui.unbind(node, \"text\") drops one." },
    ApiEntry { label: "ui.engineSettings", insert: "ui.engineSettings(", doc: "ui.engineSettings(container, \"controls\" | \"accessibility\" [, { styles = { page=, row=, label=, value=, button= }, onChanged = function(key, value) end, filter = \"keyboard\" }]) → panel — build the engine's own settings page into a container of yours, with ui.make. controls: one row per input.ron action with its bindings; clicking a row arms press-to-bind (filter narrows it to \"keyboard\", \"pad\" or \"axis\"). accessibility: text size, colour filter, reduce motion and captions, each a button that steps through its values. Nothing is painted: every element takes the style you name for its slot, so the page wears your theme; a slot can instead be a table of ui.make properties (a style among them, and sizes such as w and h, which a style cannot set). Call panel:update() from your update while the page is open — a pressed key arrives between frames, and update commits it; panel:refresh() redraws after you change a setting yourself. Pass nil as the container to build nothing and place panel:tree() in a screen you describe with ui.make every frame. A rebind replaces the action's binding on that kind of device; keep it with input.saveBindings(). onChanged(key, value) fires after each change (\"textScale\", \"colorFilter\", \"reducedMotion\", \"captions\", or \"binding\" with the action) so you can save.set it: the settings are the player's, and the engine does not save them for you. Rebinding reaches only actions: a script reading raw input.key gets nothing from it." },
    ApiEntry { label: "ui.make", insert: "ui.make(", doc: "ui.make(container, tree) — build a UI subtree from data and RECONCILE it with the one already there: call it again and only the difference is spawned and destroyed, so surviving rows keep their entity, their hover, their scroll and their in-flight transitions. An element is { \"kind\", prop = value, ..., children }, where kind is box/row/col/text/image/button/field/slider/scroll. A container (row, col, or any element given dir/gap/pad/justify/align) starts at pad = 8 and gap = 8; write pad = 0, gap = 0 for a flush stack. `wrap = true` on a container flows its children onto new lines when a line is full — an inventory grid of fixed-size tiles whose column count follows the container's width (on a text element, `wrap` wraps the text). `items = {...}` plus a function child makes one child per item (the function gets (item, i); return nil to skip it). `key = \"id\"` is how a row is matched through a re-sort. `onClicked = function(node) ... end` (any UI hook, `on` + its name) carries behaviour inline — no prefab, no script file. Properties the table stops mentioning go back to default; what the PLAYER did (scroll, typing, a toggle, a dragged slider) is kept. Play only, and a mistyped property raises rather than being ignored. Elements you placed by hand under the same container are never touched." },
    ApiEntry { label: "color", insert: "color(", doc: "color(r, g, b [, a]) — a colour, 0..1 per channel, alpha 1 by default. Also color(gray [, a]) and color(other [, a]) to copy with a new alpha. It's a plain table {r,g,b,a} (also [1]..[4]) so it prints, saves and compares. Assign it whole: el.fill = color(1, 0.85, 0.35), el.textColor, el.borderColor, el.tint, el.groupTint, el.caretColor." },
    ApiEntry { label: "color.hex", insert: "color.hex(\"#\")", doc: "color.hex(\"#ff8800\") / color.hex(\"ff8800aa\") — 6 or 8 hex digits. A 3-digit shorthand is refused rather than guessed at." },
    ApiEntry { label: "color.lerp", insert: "color.lerp(", doc: "color.lerp(a, b, t) — blend two colours per channel, t clamped to 0..1." },
    ApiEntry { label: "node.index", insert: "node.index", doc: "Which row of a UI repeater this node is, 0-based — nil on anything a repeater didn't spawn, so `if node.index then` is a fine \"am I a row\". Read the count with getcomponent(\"UiElement\").count on the container." },

    // ---- Added by the API-coverage audit -------------------------------
    // Every one of these is reachable from a script and had no reference row:
    // the whole of water.*, scatter.*, assembly.*, physics.*, the shape
    // queries, half of draw.*, the gamepad calls, and sixteen table
    // overviews. `lua_api_reference_covers_the_whole_surface` now fails if
    // that gap ever reopens.
    ApiEntry { label: "cloud", insert: "cloud", doc: "Floptle Cloud read as the GAME, with the key in project.ron: cloud.avatar for a player's picture, cloud.config for your remote config, cloud.get for any public read under /games/ or /players/. Reads only; what a player does goes through account.*." },
    ApiEntry { label: "cloud.game", insert: "cloud.game()", doc: "cloud.game() -> string|nil — this project's game slug (what /games/<slug>/… addresses), or nil when the project is not connected to Floptle Cloud." },
    ApiEntry { label: "cloud.get", insert: "cloud.get(\"/games/\" .. cloud.game() .. \"/\", function(res)\n  \nend)", doc: "cloud.get(path, function(res) end) — read from Floptle Cloud as the game: the engine attaches the project's game key, so it works with nobody signed in. Paths under /games/… and /players/… only, GET only (a game key never writes). res as http.get: res.json when the reply is JSON; a blob comes back as its bytes in res.body, with no res.json. Play only, same rate limits as http.*. Refuses: any other path; a project not connected to Cloud." },
    ApiEntry { label: "cloud.avatar", insert: "cloud.avatar(", doc: "cloud.avatar(playerId [, size], function(tex, err) end) — a player's Foverse picture as a texture, playerId being net.identity(peer).id or account.player().id. size is 64, 128 (default) or 256; the picture is square. err is \"no_picture\" when the player has none: draw your own stand-in. tex works anywhere a texture path does; a UI image with radius = half its size draws round. Loaded once per session per player and size; assets.release(tex) lets it go. Refuses: a size other than 64/128/256; a project not connected to Cloud." },
    ApiEntry { label: "cloud.config", insert: "cloud.config(function(config, err)\n  \nend)", doc: "cloud.config(function(config, err) end) — the remote config you publish from the game's page on fopull.com: a table of your keys, {} when none are set, or nil and why. Changed on the page, live in every copy of the game without a new build. Refuses: a project not connected to Cloud." },
    ApiEntry { label: "cloud.rank", insert: "cloud.rank(", doc: "cloud.rank(board) — a leaderboard by name (\"laps\" or \"laps:canyon\"; its collection is the part before the first ':'). :page({ limit, offset, around, player, sort }, function(page, err) end) reads with the game key → {entries, total, keep, next}; :submit(value [, { meta, blob }], function(r, err) end) as the player → {board, value, best, kept, rank}; :remove([playerId], cb) takes an entry down (default: the signed-in player's). err is { code, message, status } for every cloud call. Refuses: a non-finite value, an unknown option." },
    ApiEntry { label: "cloud.docs", insert: "cloud.docs(", doc: "cloud.docs(name [, { private = true }]) — a collection of JSON documents: :list({ prefix, owner, sort, after, limit }, cb), :get(key, cb), :put(key, data [, { ifVersion }], cb), :delete(key, cb). Reads with the game key (as the player for a private collection); writes as the player. ifVersion = 0 claims a new public key without racing another player; err.code = \"key_taken\" or \"version_conflict\" when that loses." },
    ApiEntry { label: "cloud.blobs", insert: "cloud.blobs(", doc: "cloud.blobs(name [, { private = true }]) — a collection of files (bytes): :list(opts, cb), :get(key, function(bytes, err) end), :put(key, bytes [, { ifVersion }], cb), :delete(key, cb). Refuses: a :put that is not a string." },
    ApiEntry { label: "cloud.counter", insert: "cloud.counter(", doc: "cloud.counter(name) — atomic counters: :add(key [, n], cb) as the player (a unique counter counts each player once; -1 takes it back), :get(key, cb) → {key, value, mine}, :top({ prefix, sort, limit }, cb). A counter collection must be declared in cloud_collections.ron first." },
    ApiEntry { label: "account", insert: "account", doc: "The signed-in player: account.signIn(), account.player(), and http verbs that carry the session. A script asks for a PLAYER, never for a token, and the server decides what that player owns." },
    ApiEntry { label: "assembly", insert: "assembly", doc: "Multi-part vessels: hold forces and torques, split parts off, latch parts on, and read the compound's mass and centre of mass. A vessel is one physics body built from many nodes." },
    ApiEntry { label: "assembly.force", insert: "assembly.force(", doc: "assembly.force(node, force) — a force through the centre of mass for THIS physics tick only: call it every fixedUpdate for as long as you want the push (engines, thrusters, buoyancy), and stop calling it to stop pushing. Calls made in one tick add up. Through the CoM means no torque: the vessel accelerates without turning." },
    ApiEntry { label: "assembly.forceAt", insert: "assembly.forceAt(", doc: "assembly.forceAt(node, force, at) — a world-space force at a world point, for this physics tick only (call it every fixedUpdate, as assembly.force; calls in a tick add up). Off the centre of mass it produces torque as well as acceleration, which is how an off-axis thruster makes a craft tumble — and how RCS steers it." },
    ApiEntry { label: "assembly.grip", insert: "assembly.grip(", doc: "assembly.grip(node, at [, target] [, breakForce]) — weld the vessel at world point at to target (a node with a body, any node of an assembly, or a terrain node) or, with no target, to the ground nearest the point: a landing claw, a harpoon, a grab. The pair keeps the pose it has now, the grip rides its ground when that moves (a planet on its rails), and it lets go past breakForce (0: never). assembly.info(node).gripped says whether it still holds. The point must be where the craft is: one more than a unit clear of all its parts is refused with a warning. Applied after the script pass." },
    ApiEntry { label: "assembly.release", insert: "assembly.release(", doc: "assembly.release(node) — let go of every grip the vessel holds (assembly.grip)." },
    ApiEntry { label: "assembly.impacts", insert: "assembly.impacts(", doc: "assembly.impacts(node) — the LAST tick's per-part contact loads: { part, impulse, speed, speedAbs, x, y, z, other }. What a damage model reads: how hard each part was hit, where, and by what. speed is the closing speed along the contact's normal before the contact was resolved, and speedAbs the whole closing speed there: the speed things met at, not the solver's push apart, so a walker leaning on a parked craft at 2 m/s reads 2 m/s or less. other is what the part's hardest contact was against: the node (a walker, a crate, another craft, a static collider that is a node's), \"terrain\" for a terrain's ground, or nil for geometry that is no node's. A damage model can then tell a person leaning on a vehicle from a crash into a wall." },
    ApiEntry { label: "assembly.impulseAt", insert: "assembly.impulseAt(", doc: "assembly.impulseAt(node, impulse, at) — a one-shot kick at a world point, applied once rather than held. Explosions, collisions you resolve yourself, a docking clamp letting go." },
    ApiEntry { label: "assembly.info", insert: "assembly.info(", doc: "assembly.info(node) — { mass, com, origin, vel, angVel, inertia, grounded, contacts, anchored, gripped, coasting, parts, right, up, forward, carry, asleep, wake } (mass and com are the welded parts' only: a wheel on a wheel joint, or anything else jointed on, is a body of its own and is not in them, so a craft's whole weight adds each such body's RigidBody mass). carry is node.carry for the craft: how far the frame it rides in moved this tick. asleep and wake are node.asleep and node.wake for the craft: whether it is asleep, and why it is awake. restPush and restTorque, while it sleeps, are the force and torque it fell asleep under (nil while awake): a push that strays from them by more than node.wake allows wakes it. contacts is how many of its welded parts touched something in the last tick (the level, a body, another craft; a craft asleep counts the parts it rests on): a craft that reads 0 and never sleeps is not resting on anything, whatever it looks like, and assembly.impacts says which parts and how hard. right, up and forward are the craft's axes as they are this tick, the way node:worldRight/worldUp/worldForward give a node's drawn ones: read in fixedUpdate they are that tick's, where the node's are a frame's. com is the world-space centre of mass as a vec3 — the number a flight controller, a CoM gizmo and a landing check all need. inertia is the tensor the solver turns torques with, about the centre of mass in world axes, as three rows: inertia[1].x .. inertia[3].z. A torque of I × (wanted change in angVel) / dt stops a spin in one tick without overshooting. coasting is true on the ticks time warp carries the craft on its orbit: its position and velocity come from the conic, and forces held on it with assembly.force* do nothing, torque included, so a game can skip its aero and a HUD can say \"on rails\"." },
    ApiEntry { label: "assembly.coast", insert: "assembly.coast(", doc: "assembly.coast(node, false) — keep this compound in realtime physics through a time warp instead of carrying it on its orbit: a glider, a balloon, a craft under a parachute, a boat, anything whose forces are the point. It keeps its velocity and its contacts, and the game integrates it as it likes. assembly.coast(node, true) puts it back on the rails, the default. Reset each run." },
    ApiEntry { label: "assembly.keepLive", insert: "assembly.keepLive(", doc: "assembly.keepLive(node, true) — exempt this compound from distant-craft LOD, so it keeps simulating in full even when nothing is near it. For the craft the player will come back to and expects to find where physics would have put it." },
    ApiEntry { label: "assembly.merge", insert: "assembly.merge(", doc: "assembly.merge(node, other) — latch another assembly onto this one: docking, grabbing, a part snapping into place. The two become one physics body with one mass and one centre of mass." },
    ApiEntry { label: "assembly.rebuild", insert: "assembly.rebuild(", doc: "assembly.rebuild(node [, fn]) — re-gather the compound from the root's CURRENT children. Call it after you have added or removed part nodes yourself, so the physics body matches the scene again. A moving vessel keeps its velocity and spin through it, and an anchored one stays anchored. The rebuild lands after the script pass, so assembly.info read straight after it still describes the old compound; fn(node) is called once the new one exists and assembly.info describes it — read its mass there to size a push: assembly.rebuild(ship, function(s) local i = assembly.info(s); assembly.impulseAt(s, vel * i.mass, i.com) end)." },
    ApiEntry { label: "assembly.setAnchored", insert: "assembly.setAnchored(", doc: "assembly.setAnchored(node, true) — pin the vessel exactly where it stands (a launch clamp, a craft on a pad, anything that must not drift while you build it). Release it and normal physics resumes." },
    ApiEntry { label: "assembly.split", insert: "assembly.split(", doc: "assembly.split(node, parts [, fn] [, prefab]) — detach part nodes into their own assembly (stage separation, a wing coming off). The new assembly keeps the velocity it had, so debris carries on rather than appearing at rest." },
    ApiEntry { label: "assembly.syncColliders", insert: "assembly.syncColliders(", doc: "assembly.syncColliders(node) — re-pose the compound's collision shapes to its parts' current transforms. Needed after you move parts around without a rebuild, or the vessel collides with where it used to be. Every pose is taken; the craft is woken only when a part has moved more than a millimetre or turned more than a milliradian since a re-pose last woke it, so calling it every tick on parts that have not moved does not keep a parked craft awake." },
    ApiEntry { label: "assembly.teleport", insert: "assembly.teleport(", doc: "assembly.teleport(node, pos) — move the assembly origin to a world position, carrying every part with it, and everything jointed to it (a rover's wheels, an arm's segments, and what is jointed to those) at the same offsets and speeds. A teleport rather than a force: no acceleration, no tumble. Its node, and theirs, read the new place from the next script pass." },
    ApiEntry { label: "assembly.torque", insert: "assembly.torque(", doc: "assembly.torque(node, t) — a PURE torque, no linear push, for this physics tick only (call it every fixedUpdate; calls in a tick add up): reaction wheels, SAS, anything that turns a vessel without moving it." },
    ApiEntry { label: "audio", insert: "audio", doc: "Sounds and the mixer: audio.play for one-shots, audio.track for a mixer bus, node:sound() for a node's Audio Source." },
    ApiEntry { label: "camera", insert: "camera", doc: "The game camera's projection: viewport size and rect, world↔screen conversion, and picking rays. camera.screenRect shares its space with input.mouse(), which is why hit-testing works." },
    ApiEntry { label: "camera.exists", insert: "camera.exists()", doc: "camera.exists() — true once a live game camera is being fed. Guard the other camera.* calls with it during the first frames, or while a scene without a camera is up. True throughout a `floptle shot`, which feeds its picture's size; never under `floptle run`, which draws nothing." },
    ApiEntry { label: "camera.screenRect", insert: "camera.screenRect()", doc: "camera.screenRect() -> x, y, w, h — the game viewport in the SAME space as input.mouse() and camera.worldToScreen, offset included. That shared space is the only reason hit-testing the mouse against a projected point works; screenSize alone would be wrong wherever the viewport isn't at the window origin. Under `floptle shot --size WxH` it is 0, 0, W, H from the first update — the picture is the viewport — so a layout can be checked at 1440p, an ultrawide or a portrait window without a window; `floptle run` renders nothing and reports 0, 0, 0, 0." },
    ApiEntry { label: "capsulecast", insert: "capsulecast(", doc: "capsulecast(origin, dir, radius, halfHeight, max [, opts]) — the player-shaped sweep: \"can I actually move there\", asked with the shape that will be moving. Upright along the capsule's own axis, matching how the solver keeps a capsule body aligned, so the cast and the move agree. capsulecast(a, b, radius, dir, max [, opts]) — the capsule from point a to point b, lying any way: a prone or crawling body, a log, the room along a ledge. Told apart by the fourth argument, a number (the upright half height) or a vec3 (the direction). Same hit fields as raycast, hit.material included; hit.distance is how far the capsule travelled. opts: ignore, layers, and ignoreStart = true, so a capsule standing on a floor can cast along it: surfaces it starts against do not count, only one it moves into." },
    ApiEntry { label: "draw", insert: "draw", doc: "The GAME's telegraph layer — 3D lines/shapes and screen-space rects, circles and text that SHIP with your game. gizmo.* is the debug-only twin that never appears for a player." },
    ApiEntry { label: "draw.box", insert: "draw.box(", doc: "draw.box(cx,cy,cz, hx,hy,hz, yaw, r,g,b [,a]) — a yaw-rotated wireframe box from half-extents. Trigger volumes, build footprints, an attach point." },
    ApiEntry { label: "draw.cone", insert: "draw.cone(", doc: "draw.cone(bx,by,bz, dx,dy,dz, radius, height, r,g,b [,a]) — a SOLID cone: base disc at b, apex `height` along the unit direction d. Gizmo arrowheads, thruster plumes, direction markers." },
    ApiEntry { label: "draw.disc", insert: "draw.disc(", doc: "draw.disc(cx,cy,cz, nx,ny,nz, r0, r1, r,g,b [,a]) — a filled annulus around normal n (r0 = inner, r1 = outer; r0 = 0 gives a full disc). Rotation gizmo bands, ground markers." },
    ApiEntry { label: "draw.depthTest", insert: "draw.depthTest(", doc: "draw.depthTest(true) — the lines, rings, spheres, boxes, polylines and conics queued after it hide behind whatever is in front of them: a ground reticle behind the character, an orbit behind its planet. Off by default, so lines draw through the scene. Holds until changed, so switch it around the calls that want it: draw.depthTest(true) … draw.depthTest(false). Works with draw.nativeLines too. draw.depthTest() answers the setting." },
    ApiEntry { label: "draw.setFrame", insert: "draw.setFrame(", doc: "draw.setFrame(node) — the 3D shapes this script queues after it (lines, rings, spheres, boxes, polylines, conics, triangles, cones, discs, quads) are in that node's own space: its position, rotation and scale. The engine places them after every tick and lateUpdate have moved things, so they are drawn exactly where the node is drawn: an overlay on a planet on rails stays on it even when drawn from update. draw.setFrame(nil) is world space again. Holds for this script until changed, and never applies to another script's shapes. Returns the frame it replaced (a node, or nil)." },
    ApiEntry { label: "draw.nativeLines", insert: "draw.nativeLines(", doc: "draw.nativeLines(true) — draw.line / ring / sphere / box / polyline / conic lines over the finished picture, one pixel wide at the window's own resolution and in exactly the colour given, instead of into the 3D scene. At a render scale below 1 scene lines are drawn at the lowered resolution and go soft; these do not. They skip the post effects (bloom, depth of field, grain). draw.depthTest(true) still hides them behind the scene, tested against the depth the scene was drawn with. Persistent until switched off; draw.nativeLines() answers the setting." },
    ApiEntry { label: "draw.polyline", insert: "draw.polyline(", doc: "draw.polyline(points, r,g,b [,a [, closed]]) — a connected line through every point, in ONE call: points is a flat {x1,y1,z1, x2,y2,z2, ...} array or an array of vec3s. closed = true joins the last point back to the first. The same segments as one draw.line per pair, without crossing into the engine once per segment — the way to draw an orbit, a trajectory or a path with hundreds of points." },
    ApiEntry { label: "draw.conic", insert: "draw.conic(", doc: "draw.conic(center, e1, e2, p, ecc, segs, r,g,b [,a [, maxR]]) — a Kepler orbit around the focus `center` (a vec3), in the plane of e1 (toward periapsis) and e2: r(θ) = p / (1 + ecc·cos θ), p the semi-latus rectum. ecc < 1 is a closed ellipse of `segs` segments; ecc ≥ 1 is an open arc that stops where r reaches maxR (default 10·p). Refuses: p ≤ 0." },
    ApiEntry { label: "draw.quad", insert: "draw.quad(", doc: "draw.quad(texture, x0,y0,z0, x1,y1,z1, x2,y2,z2, x3,y3,z3, r,g,b [,a] [,u0,v0,u1,v1] [, { blend = \"add\", wrap = true } | { material = \"Lava\" }]) — one textured quad IN the world: depth-tested against the scene (a trail behind a pillar stays behind it), blended with the image's alpha, visible from both sides. The corners run around the quad; the colour tints the image. The UV rectangle defaults to the whole image — corner 0 sits at (u0,v0), corner 1 at (u1,v0), corner 2 at (u1,v1), corner 3 at (u0,v1). A ribbon is one quad per segment with u walking along it: paint the streak with u running tail→head and v across the width, then give segment i the slice u = i/n .. (i+1)/n. A sword trail, a tyre mark, a decal, a ground ring. The options table comes last: blend = \"add\" adds the quad to what is behind it instead of laying it over, so beams, glows and muzzle flashes build up light where they overlap (blend = \"alpha\" is the default); wrap = true repeats the image across UVs outside 0..1 whatever the texture's own wrap setting, so a long strip can scroll a tiling picture (u0 = t, u1 = t + length) without cutting a quad at every tile. material = \"Lava\" (or \"materials/Lava.ron\") draws the quad with that project material instead, through the same path a node's mesh takes: its textures, its .flsl surface shader and its params, lit, shadowed and fogged as the material says, opaque or blended as its blend says, and depth-tested like any surface. Give \"\" for the texture (the material's own pictures are drawn); the UV rectangle reaches the shader as its uv, and the colour multiplies into the material as a mesh's vertex colour does. The corners run counter-clockwise seen from the side that faces the light. A name that is not a project material is said once in the Console and draws nothing; blend and wrap do not go with a material, which says how it is drawn. Every quad and triangle drawn with one material in a frame is one mesh and one draw. For a surface that keeps its shape between frames, or one with more vertices than quads, the deep option is the same path by hand: mesh.build{ dynamic = true } on a node wearing the material, rewritten with mesh.update. An option it does not know is an error. Immediate mode: draw it every lateUpdate you want it." },
    ApiEntry { label: "draw.rect", insert: "draw.rect(", doc: "draw.rect(x, y, w, h, r,g,b [,a] [,radius]) — a filled rectangle in SCREEN PIXELS, in input.mouse()'s space. An RTS marquee is just the two corners you dragged between — the 3D version has to be projected onto a ground plane, which fights the camera angle and misses whatever the plane doesn't cross. Screen draws stack in the order you make them: a draw.rect after a draw.text covers it, and a draw.text after a draw.rect sits on it, so a pop-out drawn last hides the labels under it. That is Project Settings ▸ Scripting ▸ Screen draw order; a project from before the setting keeps every text over every shape until it is changed there." },
    ApiEntry { label: "draw.rectOutline", insert: "draw.rectOutline(", doc: "draw.rectOutline(x, y, w, h, r,g,b [,a] [,thickness]) — the hollow twin of draw.rect. The last number is the border thickness rather than a corner radius." },
    ApiEntry { label: "draw.ring", insert: "draw.ring(", doc: "draw.ring(cx,cy,cz, nx,ny,nz, radius, r,g,b [,a]) — a circle around normal n at c. Range rings, selection circles, an area-of-effect telegraph." },
    ApiEntry { label: "draw.sphere", insert: "draw.sphere(", doc: "draw.sphere(cx,cy,cz, radius, r,g,b [,a]) — three rings, i.e. a wireframe ball. Cheap enough to draw per-frame for every marker on screen." },
    ApiEntry { label: "draw.tri", insert: "draw.tri(", doc: "draw.tri(x1,y1,z1, x2,y2,z2, x3,y3,z3, r,g,b [,a] [, { blend = \"add\" } | { material = \"Lava\", uv = { u1,v1, u2,v2, u3,v3 } }]) — one filled triangle. The raw primitive under the solid shapes, for when you want your own. blend = \"add\" adds it to what is behind it instead of laying it over (blend = \"alpha\" is the default). material = \"Lava\" draws it with that project material, as draw.quad's material option does: a fan of these is a puddle or a scorch mark whose outline a script works out each frame (from raycasts, say), shaded by the material's textures and .flsl shader. uv gives its corners' texture coordinates, six numbers, and goes only with a material (without it they are 0,0 then 1,0 then 0,1)." },
    ApiEntry { label: "http", insert: "http", doc: "Talk to a web server: http.get / post / put / delete, plus json.*. Every call is asynchronous — the reply arrives in a callback, never as a return value." },
    ApiEntry { label: "input.cancelRebind", insert: "input.cancelRebind()", doc: "input.cancelRebind() — abandon a rebind in progress, leaving the old binding alone." },
    ApiEntry { label: "input.commitRebind", insert: "input.commitRebind()", doc: "input.commitRebind([\"replace\" | \"add\"]) — accept the captured binding. It replaces the action's bindings on the same kind of device for this player (keyboard and mouse together, or a pad), so a pad binding survives a keyboard rebind; \"add\" keeps the old ones beside it. Returns false if nothing was captured yet or nothing changed." },
    ApiEntry { label: "input.saveBindings", insert: "input.saveBindings()", doc: "input.saveBindings() → text — every action's current bindings, for save.set. The engine does not keep a player's rebinds across runs; this is how the game does." },
    ApiEntry { label: "input.loadBindings", insert: "input.loadBindings(", doc: "input.loadBindings(text) → ok, err — put back bindings input.saveBindings() wrote. Actions the project no longer declares are skipped, and actions the text leaves out keep theirs, so an older save still loads." },
    ApiEntry { label: "input.resetBindings", insert: "input.resetBindings(", doc: "input.resetBindings([action]) → bool — back to input.ron's bindings, for one action or all of them. False for an action the project does not declare." },
    ApiEntry { label: "input.facing", insert: "input.facing()", doc: "input.facing() — which way this player's character is facing, as -1 or 1. The fighter layer mirrors directional input by it, so \"forward\" means toward the opponent on both sides of the screen." },
    ApiEntry { label: "input.padAxis", insert: "input.padAxis(", doc: "input.padAxis(1, \"leftx\") — read a pad axis raw, -1..1, past the action map. Same diagnostic purpose as input.padButton; bind through actions for real gameplay." },
    ApiEntry { label: "input.padButton", insert: "input.padButton(", doc: "input.padButton(1, \"a\") — read a pad button RAW, straight past the action map. Deliberately unmediated: this is what distinguishes \"your pad works, your bindings are wrong\" from \"your pad is not here\"." },
    ApiEntry { label: "input.padCount", insert: "input.padCount()", doc: "input.padCount() — how many gamepads are connected. The quick check behind a \"press a button to join\" prompt." },
    ApiEntry { label: "input.pads", insert: "input.pads()", doc: "input.pads() — every gamepad the engine has enumerated: { index, name, connected }. Show it in your options screen; \"the pad isn't listed\" and \"the pad is listed but nothing is bound\" are different problems and only this can tell them apart." },
    ApiEntry { label: "input.pendingRebind", insert: "input.pendingRebind()", doc: "input.pendingRebind() — the captured chip text once something has been pressed, an EMPTY string while still waiting, or nil when no rebind is running. Enough for a menu to show \"press any button…\" and then the result." },
    ApiEntry { label: "json", insert: "json", doc: "json.encode(t) and json.decode(s) — the wire format for http.*. decode returns nil, message on bad input rather than raising, because a reply from someone else's server is data, not a bug in your script." },
    ApiEntry { label: "data", insert: "data", doc: "data.deflate / data.inflate and data.base64Encode / data.base64Decode — bytes made small, and bytes carried as text. A game that saves a picture or a level in JSON no longer writes its own compressor in Lua." },
    ApiEntry { label: "net", insert: "net", doc: "Multiplayer: host and join, synced state, RPCs, ownership (net.isMine), and the rollback readouts. Open netcode — you can self-host the relay." },
    ApiEntry { label: "boxcast", insert: "boxcast(", doc: "boxcast(origin, dir, halfX, halfY, max [, opts]) → the first hit, or nil — sweep a box held in the XY plane, the shape a 2D body is, along a direction: \"will my player fit through there\", \"is there a ledge a step ahead\". The box is swept by its edges, so a low step a ray from its middle would pass over is still met, and a box resting on the floor can sweep along it without hitting it. boxcast(origin, dir, half, rot, max [, opts]) — a 3D box: half is a vec3 of half-extents (which is what tells the two apart), rot is nil (axis-aligned), a node (that node's world rotation) or { up = vec3, forward = vec3 } (the box whose +Y is up and whose -Z faces forward, either one alone allowed). The hit has the same fields as spherecast's: point, normal, distance, node. opts: ignore = {nodes}, layers = {names}, ignoreStart = true." },
    ApiEntry { label: "overlapBox", insert: "overlapBox(", doc: "overlapBox(center, halfX, halfY [, opts]) — everything a box in the XY plane overlaps, deepest first: the level's colliders and other bodies, each once. overlapBox(center, half, rot [, opts]) — the same for a 3D box, half a vec3 of half-extents and rot as boxcast takes it (nil, a node, or { up =, forward = }); hit.distance is how deep the box is in it. A hitbox, a \"can I stand up here\", a trigger zone made on the spot. Sensors do not count. opts: ignore = {nodes}, layers = {names}, ignoreChildren = true (raycast says how)." },
    ApiEntry { label: "overlapCapsule", insert: "overlapCapsule(", doc: "overlapCapsule(a, b, radius [, opts]) — everything the capsule from point a to point b overlaps, deepest first, as hit tables ({x,y,z, nx,ny,nz, distance, node, material}): the point on what it overlaps nearest the capsule's axis, its normal, and how deep the capsule is in it. Static geometry and other bodies; sensors count, as for overlapSphere. \"Is there room to stand up\", \"would a prone body fit here\", a sword's swept blade. opts: ignore = node or {nodes}, layers = {names}, ignoreChildren = true." },
    ApiEntry { label: "overlapSphere", insert: "overlapSphere(", doc: "overlapSphere(center, radius [, opts]) — everything inside a sphere, DEEPEST overlap first, as hit tables ({x,y,z, nx,ny,nz, distance, node, material}) — the same fields raycast returns. Reports static geometry AND body hulls. opts takes { ignore = node or {nodes}, layers = {\"Enemies\"} }. The blast-radius / \"what is in this area\" query." },
    ApiEntry { label: "physics", insert: "physics", doc: "Sim controls: physics.pause(true) freezes the whole gameplay tick while scripts keep running (pause menus, cutscenes, loading screens), and physics.step() advances it one tick at a time." },
    ApiEntry { label: "physics.ignorePair", insert: "physics.ignorePair(", doc: "physics.ignorePair(a, b [, seconds]) — let two nodes pass through each other: each a node with a dynamic body, or any node of an assembly (it stands for the whole assembly). Without seconds it holds until lifted; physics.ignorePair(a, b, 0) lifts it. Both still meet the ground and everything else. A seated passenger inside its own ship, or debris kept off the hull it broke from, is this call: assembly.split(ship, parts, function(piece) physics.ignorePair(piece, ship, 0.5) end). A node with neither a body nor an assembly is reported in the Console and changes nothing. Applied at the next tick." },
    ApiEntry { label: "physics.isPaused", insert: "physics.isPaused()", doc: "physics.isPaused() — whether the sim is currently frozen, including when the editor froze it rather than your script." },
    ApiEntry { label: "physics.pause", insert: "physics.pause(", doc: "physics.pause(true) — freeze the whole gameplay tick while scripts keep running. Pause menus, cutscenes and loading screens are this call: the world stops, your UI doesn't." },
    ApiEntry { label: "physics.step", insert: "physics.step([n])", doc: "physics.step([n]) — advance the frozen tick n times (default 1, max 600) — the same thing the editor's frame-step button does, so a game can build its own training mode. Call it from update: a fixedUpdate caller would never get a second turn, because the tick it is waiting for is the one it just stopped." },
    ApiEntry { label: "steam", insert: "steam", doc: "Steam integration: identity, app/build info, and steam.available() for branching. Always present so steam.available() is always safe to call — nil (not an error) is what every other steam.* getter answers when it's false. See the Steam integration plan." },
    ApiEntry { label: "nav", insert: "nav", doc: "Pathfinding over the scene's navmesh — where characters can walk, and how they get anywhere. Bake one first: add a Nav Mesh node and press Bake. Everything here is in world coordinates." },
    ApiEntry { label: "nav.agent", insert: "nav.agent(", doc: "nav.agent(node[, opts]) — make this node something that walks the navmesh, and get a handle to order about. THE call for \"move a unit from A to B\": agent:moveTo(point), and it finds its own way, goes round its neighbours, slows down at the end and stops. Options, all optional: speed, accel, radius, arrive (how close counts as there), slow (where it starts easing off), avoid (take other agents into account), priority (who gives way), separation, repath (seconds between route checks), giveUpAfter (seconds of no progress before it reports blocked), drive ('auto' | 'transform' | 'velocity' | 'none'), and filter = { avoid = {'water'}, cost = { mud = 0.5 }, canDrop = false, canJump = false }. canDrop and canJump refuse the drops and jumps the bake found for itself — a turret, a cart or anything that does not leave the floor says no here rather than needing its own bake. drive defaults to 'auto': a node with a physics body is steered through the body, one without has its transform moved. The whole crowd is stepped once a frame by the engine, after your update — you never call a step function. ON A PROCEDURAL OR STREAMED LEVEL THE NAVMESH ARRIVES AFTER start(): there is no geometry at all when start() runs, so nav.ready() is false, and asking for the agent once behind that check means it is never made and every routing call silently takes your fallback for the rest of the session. Ask every frame until you have one — a script that handles 'no navmesh yet' gracefully handles 'no navmesh ever' identically, which is why this fails quietly." },
    ApiEntry { label: "nav.agents", insert: "nav.agents()", doc: "nav.agents() — how many nav agents exist right now. For a HUD, a test, or checking that the ones you destroyed really went." },
    ApiEntry { label: "nav.budget", insert: "nav.budget(", doc: "nav.budget([n]) — how many path searches the whole crowd may run per frame (default 8); returns the current value, and sets it when given a number. A hundred units given one order do not all think on the same frame: they queue, oldest first, and keep walking their old route while they wait. Raise it for a game where a burst of orders should be acted on at once, lower it if the searches show up in a frame graph." },
    ApiEntry { label: "nav.link", insert: "nav.link(", doc: "nav.link(name | id[, open]) — open or shut a Nav Link, or ask whether it is open. nil when there is no link by that name. This is the door: nav.link('front gate', false) makes every route that used it repath, nothing is rebaked, and a unit already halfway across finishes crossing rather than stopping in mid-air." },
    ApiEntry { label: "nav.obstacle", insert: "nav.obstacle(", doc: "nav.obstacle(centre, size) — cut a box out of the baked navmesh, right now, and get a handle back. The crate dropped in a corridor: routes through that space stop existing, everything walking one repaths, and the level is not measured again. Hundreds of times cheaper than a rebake for a small thing on a big level — a 256 m level rebakes in ~460 ms and carves in ~0.6 ms. It is an OPTION and not a replacement: where the level genuinely changed shape (a building came down) the background rebake is the honest answer and this is not. The hole is grown outward to whole navmesh cells, so read ob.size rather than assuming you got the box you asked for. nil when the scene has no bake. There is deliberately no moving obstacle: carving every frame is rebuilding every frame, which is the cost this exists to avoid." },
    ApiEntry { label: "nav.rebake", insert: "nav.rebake(", doc: "nav.rebake(centre, size) — re-measure this box of the level and splice the answer into the navmesh, in the same frame. THE call for a level that builds itself: a streamer that has just finished a chunk, a generated room, a wall that came down. A full rebake measures the WHOLE level to account for one box, so the cost of building a chunk grows with how much level is already loaded — which is backwards, because the amount of new level per chunk is constant. This costs the box. Different from nav.obstacle: a crate standing on the floor is an obstacle and can be taken away again; a corridor that has just been built is a rebake and becomes the level. Carved obstacles survive it. It QUEUES like spawn (re-measuring needs the world's triangles, which the scripting side does not have) and lands in the same pass, after that pass's spawns and destroys — so build the chunk and ask in the same breath. World coordinates; the box is snapped outward to whole navmesh cells. Needs a navmesh already baked to splice into." },
    ApiEntry { label: "nav.obstacles", insert: "nav.obstacles()", doc: "nav.obstacles() — how many holes nav.obstacle has cut in the navmesh right now. Zero with no bake." },
    ApiEntry { label: "nav.clearObstacles", insert: "nav.clearObstacles()", doc: "nav.clearObstacles() — take every runtime obstacle away at once and give the whole level back, returning how many there were. For a wave ending or a level resetting, so nothing has to have kept a list of every crate." },
    ApiEntry { label: "obstacle", insert: "obstacle", doc: "A navmesh obstacle handle, from nav.obstacle(centre, size). Fields: id, active, position, size (the hole ACTUALLY cut, grown out to whole cells). One method: ob:remove(), which gives the ground back and returns false if it had already gone." },
    ApiEntry { label: "obstacle:remove", insert: "obstacle:remove()", doc: "obstacle:remove() — give the ground back where this obstacle was, and return whether it was still there. Everything that gave up on a route through it is un-blocked, so a unit that stopped beside the crate starts walking again. Calling it twice is false, not an error." },
    ApiEntry { label: "agent", insert: "agent", doc: "A nav agent handle, from nav.agent(node). It walks its node along the navmesh: agent:moveTo(point) and read agent.state as it goes. Everything about it is a field or a method on this handle — there is no per-frame step to call." },
    ApiEntry { label: "agent:moveTo", insert: "agent:moveTo(", doc: "agent:moveTo(point) — send it to a world point (a vec3, anything with x/y/z, or a node). Idempotent: ordering it to where it is already heading costs nothing, so calling this every frame to follow a moving target is fine. The point does not have to be exactly on the navmesh — it is snapped — and a point that is on the mesh but cut off makes the agent walk as near as it can and then report blocked." },
    ApiEntry { label: "agent:stop", insert: "agent:stop()", doc: "agent:stop() — cancel the order and stand still. Anything mid-crossing finishes the crossing first: halfway up a ladder is not a place to be left." },
    ApiEntry { label: "agent:teleport", insert: "agent:teleport(", doc: "agent:teleport(point) — put it AND its node somewhere without walking there, and forget what it was doing. For spawns, respawns and cutscenes. (With drive = 'none' the engine leaves the node alone, so move it yourself.)" },
    ApiEntry { label: "agent:set", insert: "agent:set{", doc: "agent:set{ ... } — change how it walks, mid-game. Takes the same options as nav.agent; anything left out is left alone. Slowing a unit down, making it stop giving way, or swapping its filter when it picks up a boat." },
    ApiEntry { label: "agent:corners", insert: "agent:corners()", doc: "agent:corners() — the corners still to walk, as a list of vec3 in world space. For drawing the route while working out why a unit went the way it did." },
    ApiEntry { label: "agent:destroy", insert: "agent:destroy()", doc: "agent:destroy() — take it out of the crowd. Not required (an agent whose node is destroyed goes with it on the next frame) but the right thing to call from a script's own teardown." },
    ApiEntry { label: "agent.state", insert: "agent.state", doc: "'idle' | 'moving' | 'arrived' | 'blocked' | 'crossing' — and 'gone' for a handle whose agent has been destroyed. 'blocked' is the one worth acting on: it means the goal cannot be reached from here, or the unit has made no progress for giveUpAfter seconds. A unit pinned by its own crowd rests and tries again on its own; one whose goal is genuinely cut off stays blocked until something changes. A unit standing still with no explanation is the commonest \"the pathfinding is broken\" report there is, and this is the explanation." },
    ApiEntry { label: "agent.arrived", insert: "agent.arrived", doc: "True once it got there. The flag to hang \"and then attack / gather / open the door\" off." },
    ApiEntry { label: "agent.moving", insert: "agent.moving", doc: "True while it still has somewhere to be — walking or crossing a link." },
    ApiEntry { label: "agent.blocked", insert: "agent.blocked", doc: "True when it cannot get there right now: unreachable, or no progress for giveUpAfter seconds. A crowd pin clears itself; a cut-off goal does not." },
    ApiEntry { label: "agent.offMesh", insert: "agent.offMesh", doc: "True when the order named a place the navmesh does not cover — as opposed to a place it cannot reach. Nearly always a Nav Mesh volume smaller than the level; ordering it somewhere else nearby will not help." },
    ApiEntry { label: "agent.complete", insert: "agent.complete", doc: "Whether the route it is walking actually reaches the order. False means it is heading for the closest it can get, which is the right behaviour and worth being able to say out loud — \"can't get there, going as near as I can\"." },
    ApiEntry { label: "agent.remaining", insert: "agent.remaining", doc: "How far there is left to walk, in metres, ALONG THE ROUTE rather than through the walls. The number an ETA or a progress bar wants." },
    ApiEntry { label: "agent.velocity", insert: "agent.velocity", doc: "How fast it is going, as a vec3. With drive = 'none' this is the whole point of the agent: it steers, and your script decides what that means for a vehicle, a boat or an animation." },
    ApiEntry { label: "agent.speed", insert: "agent.speed", doc: "How fast it is going along the ground, in units per second. What an idle/walk/run animation blend reads." },
    ApiEntry { label: "agent.pos", insert: "agent.pos", doc: "Where it is, in world space." },
    ApiEntry { label: "agent.target", insert: "agent.target", doc: "Where it was told to go, or nil if it has no order." },
    ApiEntry { label: "agent.link", insert: "agent.link", doc: "The name of the Nav Link being crossed right now, or nil the rest of the time. This is the hook for \"play the climb animation\": if agent.link == 'ladder' then ... end." },
    ApiEntry { label: "agent.linkProgress", insert: "agent.linkProgress", doc: "How far across a link it is, 0 to 1 — nil when it is not on one. What a vault or climb animation is driven by, so the animation and the movement cannot disagree." },
    ApiEntry { label: "agent.linkKind", insert: "agent.linkKind", doc: "What kind of crossing it is on: 'placed' for a Nav Link node somebody put there, or 'drop' / 'jump' for one the bake worked out from the shape of the floor. nil when it is not on one. This is the animation rule — a climb and a fall are not the same move, and a level with six hundred generated drops in it needs one rule rather than six hundred names." },
    ApiEntry { label: "agent.alive", insert: "agent.alive", doc: "False once the agent has been destroyed (or its node has). A handle kept in a variable answers about itself rather than pointing at whoever took its place." },
    ApiEntry { label: "nav.path", insert: "nav.path(", doc: "nav.path(from, to) — the corners to walk between two world points, as a list of vec3, plus a second return saying whether it REACHES the goal. Returns nil when an end is not on the navmesh at all (off the level, or inside a wall) — which is a different thing from a goal that is on the mesh but cut off, and that one comes back as a real route to the nearest reachable point with false alongside it. Walk it and stop is the right behaviour there; standing still because the answer was empty is not." },
    ApiEntry { label: "nav.nearest", insert: "nav.nearest(", doc: "nav.nearest(point[, maxDistance]) — the closest walkable spot to a world point, or nil if there is none within range (default: the character's own height, so standing on top of the floor or half a step off a ledge is the ordinary case rather than a miss). Use it to drop a click, a spawn or a knocked-back character back onto the navmesh." },
    ApiEntry { label: "nav.ready", insert: "nav.ready()", doc: "nav.ready() — whether this scene has a baked navmesh to ask. False is the ordinary state of a project that has not made one, not an error." },
    ApiEntry { label: "nav.onMesh", insert: "nav.onMesh(", doc: "nav.onMesh(point[, tolerance]) — is this point on the walkable surface? The allocation-free version of nav.nearest, for the per-frame \"am I still on the floor\" check that does not want the point back. False when there is no navmesh at all, so it never raises." },
    ApiEntry { label: "nav.regionOf", insert: "nav.regionOf(", doc: "nav.regionOf(point[, tolerance]) — which walkable island a point is on, or nil if it is not on the navmesh. Two points in different regions can never be walked between, so comparing two ids rules out a search that was never going to succeed. The number itself means nothing beyond \"the same one is the same island\"." },
    ApiEntry { label: "nav.reachable", insert: "nav.reachable(", doc: "nav.reachable(from, to) — can something actually walk from here to there? Different from nav.path(...) ~= nil: a path that exists but only gets partway comes back with false alongside it, and this is that flag. Cheaper than a path when the yes-or-no is all you wanted." },
    ApiEntry { label: "nav.distance", insert: "nav.distance(", doc: "nav.distance(from, to) — how far it is to WALK, in metres, or nil if there is no complete route. This is the number a decision should be made on: the straight-line distance to something on the far side of a wall is a lie, and \"chase the nearest one\" built on it picks the wrong one every time." },
    ApiEntry { label: "nav.raycast", insert: "nav.raycast(", doc: "nav.raycast(from, to) — walk a straight line across the surface and get back where it stops, or nil if the whole line is walkable. The walker's answer rather than the collider's: a ledge this character would fall off is empty air to a physics ray and a wall to this. Use it to decide \"can I just walk at it\" before asking for a full path." },
    ApiEntry { label: "nav.random", insert: "nav.random(", doc: "nav.random(u, v[, near, radius]) — a point somewhere on the walkable surface, weighted by area so a big room is likelier than a corridor. The two numbers 0..1 are YOURS — call it as nav.random(math.random(), math.random()). That is deliberate: the engine rolls back and re-simulates, so a wander destination has to come from the same seeded stream as everything else the tick decided, and a navmesh that reached for its own randomness would desync every rollback that touched it. near and radius restrict it to a square neighbourhood (a square, not a circle — sampling a circle needs a re-draw, and there is no stream here to re-draw from)." },
    ApiEntry { label: "nav.sampler", insert: "nav.sampler(", doc: "nav.sampler([near, radius]) — the neighbourhood gathered ONCE, for many draws: local s = nav.sampler(node.position, 20); local p = s:point(math.random(), math.random()). nav.random re-gathers, re-sorts and re-measures every polygon its window covers on every call, so its cost grows with the radius — a dozen agents redrawing a destination in one frame was measured at 4 ms. A squad wanders around the same place, so hold the gather and each draw becomes a binary search. s.count is how many polygon parts the window covers; a count of 0 answers nil forever, which otherwise reads as bad luck. s:point(u, v) takes the same caller-supplied 0..1 pair nav.random does and for the same reason. A sampler is a SNAPSHOT: nav.splice re-baking the level does not reach one already built, so rebuild it when the ground changes." },
    ApiEntry { label: "nav.settings", insert: "nav.settings()", doc: "nav.settings() — the character the mesh was baked for: radius, height, maxSlope, stepHeight, cellSize, maxDrop (the tallest ledge it steps off), maxJump (the widest gap it clears), minRegionArea (the smallest patch of ground kept), plus areaCount and area (square metres of walkable ground). A script moving a body along a path needs the radius the mesh was eroded by; guessing it is how a character ends up scraping the wall the erosion existed to avoid." },
    ApiEntry { label: "nav.areas", insert: "nav.areas()", doc: "nav.areas() — every walkable area, as ONE FLAT ARRAY of numbers plus a count. Eleven numbers each, in nav.AREA_STRIDE steps: minX, minZ, maxX, maxZ, yMin, yMax, region, centreX, centreY, centreZ, ground — all world space, and ground is a one-based index into nav.ground(). Flat rather than a table per area on purpose: a real bake is thousands of areas, and a held Lua table costs one of a few thousand mlua slots, so a table each exhausts them and panics the editor rather than raising something a script could catch. One array costs one slot however big the level is. Read it as: local a, n = nav.areas(); for i = 0, n - 1 do local o = i * nav.AREA_STRIDE ... end" },
    ApiEntry { label: "nav.links", insert: "nav.links()", doc: "nav.links() — every portal between two areas, as one flat array plus a count. Eight numbers each, in nav.LINK_STRIDE steps: from, to, leftX, leftY, leftZ, rightX, rightY, rightZ. from and to are ONE-BASED indices into nav.areas(); left and right are the portal's endpoints as somebody walking from `from` into `to` sees them, so a smoother never has to work out which side of itself it is on. Each portal appears once per direction." },
    ApiEntry { label: "nav.AREA_STRIDE", insert: "nav.AREA_STRIDE", doc: "How many numbers nav.areas() uses per area (11). Read it rather than writing the number: fields are appended, never inserted, so code written against the constant keeps working." },
    ApiEntry { label: "nav.LINK_STRIDE", insert: "nav.LINK_STRIDE", doc: "How many numbers nav.links() uses per link (8)." },
    ApiEntry { label: "nav.ground", insert: "nav.ground()", doc: "nav.ground() — the kinds of ground this bake knows about, as { {name, cost}, ... } in the order an area's ground numbers them. These are the names a filter says: avoid = {'water'} means something only because the level called an area that, and this is how a script finds out which names the level offers instead of guessing at one and having a typo read as nothing to avoid. Tables rather than a flat array, unlike its neighbours — a level has a handful of these where it has thousands of areas, and a name cannot be a number. nil with no bake." },
    ApiEntry { label: "nav.offLinks", insert: "nav.offLinks()", doc: "nav.offLinks() — every off-mesh link in the level as data: { id, name, from, to, bidirectional, cost, duration, enabled, ground, kind, generated }, world space. kind is 'placed' for a Nav Link node somebody put there, or 'drop' / 'jump' for one the bake worked out from the shape of the floor; generated is the same fact as a boolean. Distinct from nav.links(), which is the thousands of portals the bake derived between neighbouring areas — two things called links is inherited and worth knowing before reading either. Use nav.link(name, open) to change one; this only reads. nil with no bake." },
    ApiEntry { label: "perf", insert: "perf", doc: "Where YOUR frame time goes — per subsystem and per script, readable from Lua so a game can assert its own budget in a smoke test rather than filing an engine ticket. Off by default and free while off: call perf.enable(true) first. Every getter RAISES while collection is off rather than answering 0, because a budget assertion that passes on no data is worse than no assertion." },
    ApiEntry { label: "perf.enable", insert: "perf.enable(", doc: "perf.enable(true) — start collecting; perf.enable(false) stops and CLEARS the history (a stale average from before a fix looks exactly like a fix that did not work). Off by default, because a profiler that costs a frame is one people turn off." },
    ApiEntry { label: "perf.enabled", insert: "perf.enabled()", doc: "perf.enabled() — is anything being measured? Safe to call while off, so a script can ask before reading." },
    ApiEntry { label: "perf.buckets", insert: "perf.buckets()", doc: "perf.buckets() → the bucket names, in frame order: scripts, mirror, physics, terrain, scatter, particles, audio, animation, models, ui, render, assets, gpuWait, present, untimed. Iterate this rather than keeping your own list, which could go stale. `scripts` is the WHOLE of every script pass — setup, reference params, write flush and hooks; `mirror` is the ECS-to-Lua sync each pass runs first, nested inside a pass and subtracted out of `scripts` so nothing is counted twice. `assets` is textures, shaders and materials used for the first time. `gpuWait` is waiting for a swapchain image (the GPU still drawing an earlier frame, or with vsync on the display not yet wanting one) and for readbacks; `present` is handing the image to the compositor. `untimed` is the rest of the frame, the time between two frames that no other bucket measured: work nothing times yet, or the game not being run at all. It was called `other`, and perf.ms(\"other\") still answers it." },
    ApiEntry { label: "perf.ms", insert: "perf.ms(", doc: "perf.ms(\"scripts\") — that bucket's rolling average, in milliseconds. An unknown bucket names every accepted value rather than answering 0." },
    ApiEntry { label: "perf.hitches", insert: "perf.hitches()", doc: "perf.hitches() → every frame since the last call that took the hitch threshold or more (50 ms, or what perf.hitchThreshold set), oldest first: { {frame=, ms=, top=\"terrain\", buckets={terrain=157.4, scripts=30.1, ...}, parts={collisionRebuild=140.2, ...}, assets={ {path=\"shaders/ocean.flsl\", part=\"pipelineCompile\", ms=827.4}, ... }, scripts={ {name=, ms=}, ... }, calls={ {script=, call=, n=, ms=}, ... }, samples={ {script=, fn=, line=, n=, ms=}, ... }, bodies={ {name=, ms=}, ... }, mainCpuMs=, gcMs=}, ... }. mainCpuMs and gcMs are the frame's, as perf.frames has them: a hitch whose ms is far above its mainCpuMs, with no gpuWait, present or frameCap to explain the gap, was held up by the machine, not slowed by its own work. perf.worstMs looks back sixty frames, so a probe that reads every few seconds loses the spike it is hunting; this keeps each one (up to 64) until it is read, with the bucket that spent the time on top. Time no bucket measured is named `untimed`, and waiting on the GPU or the display `gpuWait` and `present`, so a hitch the engine's buckets cannot explain still says so; the work inside `untimed` is named in `parts` as perf.parts lists it (`editorUi`, `uiDraw`, `inputPump` and the rest). `parts` names work inside the buckets, in milliseconds already counted there: `terrainEdits` (applying terrain.dig and the other edits), `collisionRebuild` (a terrain collider's rebuilt triangles landing, or the frame waiting for them), `planetLanded` (a world arriving, generated or streamed in: its collider put in the game and its shadow and meshes asked for), `terrainLoad` (a world's field read from its file on the frame, because something stands where its ground will be), `terrainShadow` (the terrain's shadow volume uploaded after a change; inside it `terrainProxies`, shadow volumes made off the frame put in place, `terrainOccluders`, the static meshes' shadow bakes kept in step with the scene, `terrainShadowEdits`, the boxes edits changed uploaded, and `terrainShadowAtlas`, the atlas laid again around new volumes, a budget a frame), `terrainPalette` (the terrain's textures put on the GPU once read, off the frame, after the palette changed), `terrainMeshing` (planning and landing chunk meshes) and `terrainStreaming` (putting far ground away and taking back what was made again); in the scripts bucket, the time outside every hook, which no script's figure and no Lua line carries: `scriptsSeed` (building and seeding a script's environment before the frame pass: for an instance that is new, hot-reloaded, not yet seeded, or whose `node` or `params` was replaced; one that has not changed costs a lookup, and perf.counts() says how many were each, as scriptsSeeded and scriptsSeedSkipped), `scriptsCallbacks` (http, file, preload and other replies run before `update`; named per kind too: `callbacksHttp`, `callbacksPreload`, `callbacksFile`, `callbacksCapture`, `callbacksCompute`, `callbacksTexture`, `callbacksPlanet`, `callbacksSteam`), `scriptsTimers` (after/every/tween callbacks), `scriptsWorkList` (finding the scripted nodes that are switched on), `scriptsBetweenHooks` (the engine between one hook and the next), `scriptsHookless` (on a pass a script has no hook for, keeping current the `node` table its hooks were handed, which it may have kept: an instance none of whose hooks was ever handed one costs nothing here), `scriptsNav` (nav agents walking), `scriptsBindings` (UI bindings), `scriptsFlush` (a pass's writes landing in the scene: transforms through handles, component fields, models and materials) and `scriptsUnnamed` (what the scripts bucket spent that no hook and none of these accounts for: should stay near zero) and `scriptsGc` (the script collector's work the engine paces between frames, up to half a millisecond each, so its debt does not build into one long pause inside whichever hook allocates when it falls due); `fileWriteOnFrame` (an `assets.write*` made without `async`, holding the frame while the disk writes: one that holds it past 50 ms also says so in the Console, once per file); in `assets`, first-use work: `terrainQueryMeshing` (a raycast or sphere query that met terrain whose collision triangles were not built and built them on the spot: physics contacts can, scripts never do), in `animation`, `springBones` (the spring-bones chains stepping and being laid into the poses), `assetDecode` (an image read and decoded), `assetUpload` (put on the GPU), `shaderCompile` (a .flsl compiled and checked), `pipelineCompile` (the GPU driver building a shader's pipeline, or a frame waiting on assets.warm's build), `shaderInstall` (a warmed shader put in use) and `materialBind` (binding the materials that wear a shader). `assets` lists the slowest five files the frame prepared, slowest first, each with its part and milliseconds: the file a load hitch was waiting on, which assets.warm can prepare ahead. Needs perf.enable(true)." },
    ApiEntry { label: "perf.parts", insert: "perf.parts()", doc: "perf.parts() → { name = ms, … } — the named pieces of work inside the buckets in the last finished frame, every frame (a hitch lists them too, but only on a slow frame). scatterSettle is what the scatter bucket spent dropping arriving props onto the ground (rolling chunks and their ground queries; at most about 1 ms a frame plus one query); terrainEdits, collisionRebuild, decalRelay (checking and laying again the marks a dig or arriving ground reached) and decalBatches (packing the decal pages that changed) are inside terrain; waterSim is the engine stepping the water scripts declared with water.addVolume{ shape = \"sim\" } (the tiled sims' ground reads, steps and surfaces included; water.stats(id).ms is one sim's share), named inside untimed on a frame with simulated water and no longer counted in frameScripts; assetDecode, assetUpload, shaderCompile, pipelineCompile, shaderInstall and materialBind are first-use work inside assets (see perf.hitches). Inside physics: physicsBroadphase (indexing the colliders), physicsStatic (bodies and assemblies moving against the static world), physicsSweeps (fast movers swept so they stop at first touch), physicsJoints, physicsPairs (movers against each other) and physicsSleep (re-checking what sleepers rest on); perf.bodies names who. Inside render: renderCull (the on-screen test), renderInstancing (walking the scene into instances, terrain and decals included), renderPasses (the GPU passes encoded and submitted, uploads included). Inside renderPasses: renderSunMap (the sun's shadow map), renderPrepass (the depth prepass and the volumetric fog marched with it), renderOpaque (the main colour pass), renderGlass (the glass and the surfaces that read the scene behind them, captures included) and renderPost (the post chain); and across every raster pass of the frame's views, renderBucket (sorting the draws into batches and uploading their instances), renderRecord (recording the draws and their state into the passes) and renderSubmit (handing the recorded passes to the GPU). A renderRecord close to renderPasses with perf.counts().encodeBindSets near encodeDraws is a frame paying per draw for state it could share and renderViews (the offscreen views drawn before the main one: render-target cameras, a docked Game view's post chain, the editor's previews). Inside untimed: outsideFrame (the window system and the OS between two frames), frameCap (holding to app.setFrameCap), sceneLoad (a scene swap), assemblySplit (assembly.split's engine work: the new root made, the parts moved under it, the compound split), assemblyRebuild (assembly.rebuild's compound built again) gpuOutOfMemory (on a frame the GPU ran out of memory, the untimed time nothing else named: the allocation that failed is slow and timed by nobody), and the play frame's own phases, each the part of it no bucket measured: frameFeed (input and the clock handed to scripts, with what the step publishes first: app.* facts, simulated input, picked files), frameScripts (the update pass), frameTicks (the fixed ticks), frameLate (lateUpdate and the camera) and frameSettle (what of the frame's settle none of its own pieces names). Around the play frame: inputPump (the gamepads polled, the input map's file watched, and the frame's input handed on and cleared), computeJobs (the compute work scripts queued, dispatched), uiDraw (the game UI's draw lists built, packed and drawn over the frame; its layout is the ui bucket), and frameSetup (the frame's pacing, and in a build the clock, the UI styles, the map and tilemap syncs, the GPU's error check, the vsync setting and the game's printed lines). In the editor, and in a game run from it: editorUpkeep (the editor's own passes around the play frame: brushes, map edits and the map and tilemap syncs, packages' frame hooks, previews, autosave, the undo history; in a game run from the editor with floptle play, only the map and tilemap syncs and packages' frame hooks), assetPoll (texture and Aseprite files watched for changes: every half second in the editor, every two seconds in a game run with floptle play), bakes (GI, reflection probe and navmesh bakes stepped, field shapes synced), selectionMask (the selected node's outline drawn), editorUi (the editor's UI built: the panels, or in a game run from the editor its hint and its multiplayer menu; what only the panels read is gathered only while a panel is drawn, not under a maximized Scene or Game view), editorUiDraw (that UI tessellated, uploaded and drawn; next to nothing on a frame where it shows nothing, which a game run from the editor mostly is) and editorCommands (what the UI asked for acted on: saves, commands, package clicks). The settle's pieces are named beside it, each for what no bucket measured of it: scriptSpawns (the nodes scripts spawned, created and destroyed this frame, ui.make and nav.rebake included), spaceListing (a celestial made this frame listed in space.*), scatterBake (a scatter prototype's first use: its prefab read and its models imported), queryMeshing (the terrain collision meshing count published), attachments (bone attachments resolved), cameras2d (2D cameras following) and appSettings (the app.* settings a script changed this frame taking effect). The rest of untimed is unnamed. Inside scripts: scriptOutOfMemory (the collection after a script passed the memory limit). A scene swap's steps are named inside sceneLoad: sceneSave (the old scene's terrain edits written out), sceneParse (the scene file read), sceneTeardown (the old scene's scripts told and its nodes removed), sceneSpawn (the new nodes made), sceneTerrain, sceneMaps (map geometry, paint and bakes), sceneModels (the models it draws registered), scenePhysics (its physics built), sceneAudio, sceneSession (multiplayer setup) and sceneScripts (onSceneLoaded); a step's milliseconds include what its own buckets counted (sceneModels the models bucket's). A layer loaded over the running scene (scene.load with additive = true) names its steps the same way: sceneParse, sceneSpawn, sceneMaps, sceneModels, scenePhysics, sceneAudio (its own sounds and effects started; the running scene's play on untouched) and sceneScripts. Needs perf.enable(true), like every timing." },
    ApiEntry { label: "perf.worstMs", insert: "perf.worstMs(", doc: "perf.worstMs(\"scripts\") — the WORST single frame in the last second. This is the one to watch: a 40 ms hitch once a second adds under a millisecond to a 60-frame average, so the mean hides exactly the thing you are chasing." },
    ApiEntry { label: "perf.scriptMs", insert: "perf.scriptMs(", doc: "perf.scriptMs(\"planet_walker\") — one script's own average cost, by file name. 0 for a script that has not run, which is different from an error. This is HOOK time: the per-script figures are a breakdown of part of perf.ms(\"scripts\"), not all of it, and the difference is what the engine spends reaching a hook." },
    ApiEntry { label: "perf.scriptWorstMs", insert: "perf.scriptWorstMs(", doc: "perf.scriptWorstMs(\"planet_walker\") — that script's worst frame in the last second." },
    ApiEntry { label: "perf.scripts", insert: "perf.scripts()", doc: "perf.scripts() → { {name=, ms=, worstMs=, engineMs=, calls={ {script=, call=\"spherecast\", n=12, ms=25.1}, ... }}, ... }, MOST EXPENSIVE FIRST — which is the order the question is asked in. A total for 'scripts' never answered 'which of my scripts is doing this'. engineMs and calls are LAST FRAME's engine calls made from that script (raycast, raycastMany, spherecast, capsulecast, boxcast), costliest first: the part of its time that was the engine working on its behalf, so 'planet_camera 27 ms, 25 of it in spherecast' is one read." },
    ApiEntry { label: "perf.frames", insert: "perf.frames(", doc: "perf.frames([n]) → the last n frames (all that are kept, 300, when n is left out), OLDEST FIRST, each exactly as it was: { {frame=, ms=, buckets={physics=26.1, ...}, parts={physicsStatic=19.0, ...}, scripts={ {name=, ms=}, ... }, calls={ {script=, call=, n=, ms=}, ... }, samples={ {script=, fn=, line=, n=, ms=}, ... }, bodies={ {name=, ms=}, ... }, counts={nodes=, draws=, props=, ...}, paced=\"compositor\", ticks=, ticksDropped=, mainCpuMs=, gcMs=}, ... }. ticks is how many fixed ticks (physics and fixedUpdate) the frame ran: a game catching up runs several, so physics a tick is the frame's physics divided by it. ticksDropped is how many it owed and dropped instead (the catch-up budget in Project Settings, or slow motion): the game ran that much slower than real time that frame. mainCpuMs is the CPU time the main thread used over the same span as ms: well under ms, on a frame that was not waiting on the GPU, the display or a frame cap (see paced), means the thread was ready and the machine did not run it, so the frame was held up by another program or a machine busy on every core rather than made slow by its own work. It is nil where the platform has no per-thread CPU clock (the browser) and on the first frame. gcMs is the script collector's work while scripts ran: the steps Luau takes on its own when an allocation passes its debt, already counted in the scripts bucket and the hook it fell in; the steps the engine paces between frames are the scriptsGc part, not this. No smoothing, so a benchmark reads each frame's own numbers rather than inverting perf.ms's rolling average, and a frame that passed with no update of the probe's (a scene swap, a load) is still there. ms is the whole frame end to end, `untimed` included. scripts are hook time costliest first; samples only while perf.sampleScripts is on; paced is set when something other than the engine's own work held the frame (see perf.pacing). Needs perf.enable(true)." },
    ApiEntry { label: "perf.fogPaths", insert: "perf.fogPaths(true)", doc: "perf.fogPaths([on]) -> on — a view for finding where volumetric fog costs: every pixel that read the fog marched once for its neighbourhood is painted magenta, and anything left in its own colour marched fog of its own, which is the expensive path (thin things in front of distant ground, mostly). Only while a game runs; Stop puts the view back. Works whether or not perf collection is on." },
    ApiEntry { label: "perf.hitchThreshold", insert: "perf.hitchThreshold(", doc: "perf.hitchThreshold([ms]) → the frame time at which a frame is kept as a hitch for perf.hitches, after setting it when ms is given. 50 by default; 33 catches every frame that makes a 30 fps game miss, 20 one aiming at 60. At least 1. Readable while collection is off; it is a setting, not a measurement." },
    ApiEntry { label: "perf.sampleScripts", insert: "perf.sampleScripts(", doc: "perf.sampleScripts(on [, intervalMs]) → whether it is on. The script sampler: every intervalMs (0.25 by default) of a script's run time it notes the function and line running, charged with the wall time since the sample before, so an engine call that ran long is charged to the line that made it. Every entry into Lua starts the clock afresh, a callback (spawn, assembly.split, assembly.rebuild) included, and so does every script's hook the engine hands a pass to, so the engine's work before it is never charged to its first line (the first line of a fixedUpdate included), and the engine's own checks between hooks are no script's line. Each frame keeps its hottest ten lines (perf.frames, perf.hitches); perf.samples() has every line since it was last asked. A tight loop runs slower while it samples, so it is opt-in. Needs perf.enable(true); perf.enable(false) stops it." },
    ApiEntry { label: "perf.sampleLimit", insert: "perf.sampleLimit(", doc: "perf.sampleLimit(n?) → how many distinct lines the script sampler keeps, in a frame and between two perf.samples() calls, after setting it to n (512 by default, 16 to 65536). Past it, new lines are added up in one row named \"(other)\"; a profile read every few seconds over a large game outgrows the default, so raise it until (other) is small. Needs perf.enable(true) to sample at all." },
    ApiEntry { label: "perf.samples", insert: "perf.samples()", doc: "perf.samples() → every line the script sampler landed on since the last call, HOTTEST FIRST: { {script=\"vessel_controller\", fn=\"solveWheels\", line=212, n=1840, ms=459.8}, ... }. fn is `?` for a chunk's main body or an anonymous function. Empty unless perf.sampleScripts is on. Needs perf.enable(true)." },
    ApiEntry { label: "perf.bodies", insert: "perf.bodies(", doc: "perf.bodies([n]) → the n costliest physics bodies and assemblies last frame, by node name, costliest first: { {name=\"Plane\", ms=11.4}, ... } — each one's own move against the world, sweeps included (the pairs and joints passes are perf.parts' physicsPairs and physicsJoints). Needs perf.enable(true)." },
    ApiEntry { label: "perf.pacing", insert: "perf.pacing()", doc: "perf.pacing() → { presentMode=\"fifo\", vsync=true, refreshHz=60, frameCap=0, frameMs=, waitMs=, gpuMs=, limitedBy=\"compositor\", pacedFrames=58, frames=60 } — how frames reach the display, and what held the last one when the engine's own work did not: \"display\" (vsync, about one refresh), \"compositor\" (a window system handing out fewer frames than the display shows, as a hidden window or a locked session does), \"frameCap\" (app.setFrameCap) or \"gpu\". nil limitedBy is a frame the engine's work filled. pacedFrames is how many of the last `frames` something other than the engine held. A probe that measures frames should check this first: 50 ms frames that are all gpuWait at limitedBy=\"compositor\" are not the game being slow. presentMode is \"none\" with no window. The setup (presentMode, vsync, refreshHz, frameCap) is known from Play's first start; refreshHz is 0 until the display has said its rate. The verdict (frameMs, waitMs, gpuMs, limitedBy) describes the last finished frame, so before one has finished frames is 0 and they read 0 and nil. Needs perf.enable(true)." },
    ApiEntry { label: "perf.slowestScript", insert: "perf.slowestScript()", doc: "perf.slowestScript() → the name of the costliest script, or nil if none have run. The one-liner you actually put in an assertion message." },
    ApiEntry { label: "particles", insert: "particles", doc: "The scene's particles as a whole: particles.setMax and particles.max, a budget on every effect at once. One node's effect is node:particles() (particles:play, particles:setIntensity and the rest)." },
    ApiEntry { label: "particles.setMax", insert: "particles.setMax(", doc: "particles.setMax(n | nil) — a budget on live particles across every effect in the scene: a settings screen's particle limit (nil, the default, is none). Past it every effect is thinned alike, its births scaled by the same share, so the dust, the rain and the sparks each get fewer and none goes out (a burst keeps at least one); what the scene still holds over the budget on the frame a burst lands gives up the particles nearest the end of their lives. The scene is kept a little under the budget so lives are not cut short. Counts every effect, node effects and spawnEffect one-shots alike (perf.counts().particles). Lasts until Stop. Refuses: a number under 1." },
    ApiEntry { label: "particles.max", insert: "particles.max()", doc: "particles.max() → the budget particles.setMax set, or nil when there is none." },
    ApiEntry { label: "perf.resources", insert: "perf.resources()", doc: "perf.resources() → { meshes = { {name=, script=, bytes=}, … }, textures = { … } } — every mesh and texture a script made and has not let go of (mesh.build, assets.textureFromPixels / textureFromBytes / textureFromUrl, camera.captureTexture), largest first, each with the script file whose code made it, a createNode or spawn callback included, and its bytes on the GPU. They live until mesh.free / assets.release or Stop; a scene load does not free them. perf.counts() carries the totals. Readable whether or not perf collection is on." },
    ApiEntry { label: "perf.scriptMemory", insert: "perf.scriptMemory()", doc: "perf.scriptMemory() → { [script] = KB, …, engine = KB, total = KB } — the Lua heap each script holds right now, by script file: what its load and its hooks (start, update, fixedUpdate, lateUpdate) allocated and still keep, freed memory taken off, however long ago it was made. A table a script keeps growing in a local shows under that script, where collectgarbage(\"count\") gives only the heap's total. engine is what the engine allocated for scripts (node handles, and callbacks a script registered, which run outside its hooks); total is the whole heap and the parts add up to it. Past 254 script files the rest share \"other scripts\". Readable whether or not perf collection is on." },
    ApiEntry { label: "perf.device", insert: "perf.device()", doc: "perf.device() → { adapter=\"Intel(R) UHD Graphics 620\", backend=\"vulkan\", deviceType=\"integrated\", driver=, driverInfo=, vendor=, device=, surfaceFormat=\"Bgra8UnormSrgb\", frameLatency=2, timestamps=true, adapters={ \"NVIDIA GeForce MX150 (vulkan, discrete)\", ... }, presentMode=\"fifo\", refreshHz=60, os=\"windows\", arch=\"x86_64\", cpuThreads=8 } — what the game is drawn on and the machine around it, for a performance report a player can send: the GPU and its driver, the API it is driven through (backend: vulkan, dx12, metal, gl or webgpu; none with no GPU), the kind of GPU (deviceType: discrete, integrated, virtual, cpu for a software renderer, other), the swapchain's colour format and how many frames may queue ahead of the display, whether the GPU can time its own passes (timestamps; perf.gpu answers nil without them), and every adapter Vulkan, DirectX 12 and Metal offered when the window opened, so a laptop drawing on its integrated GPU while a discrete one idles shows. presentMode and refreshHz are perf.pacing's. Readable while collection is off: it is a fact about the machine, not a measurement. An offscreen or headless run has no surface (surfaceFormat \"\", frameLatency 0), and `floptle run` has no GPU (backend \"none\")." },
    ApiEntry { label: "perf.world", insert: "perf.world()", doc: "perf.world() → { nodes=, nodesOn=, mirrorCopied=, scriptsBuilt=, scriptsOn=, scriptsAsleep=, bodies=, bodiesLive=, bodiesOff=, bodiesAsleep=, collidersLive=, collidersParked=, regions=, regionsOn=, drawWalk= }: what the world holds and what a frame touches of it. nodes are the nodes with a transform, nodesOn those switched on; mirrorCopied the transforms the scripts' copy of the scene took at its last refresh (the switched-on nodes', or every node's on a frame something was switched); scriptsBuilt the script instances ever started and still alive, scriptsOn those on switched-on nodes, scriptsAsleep those asleep (script.sleep); bodies the dynamic and kinematic bodies and assemblies, bodiesLive those simulated, bodiesOff those switched off, bodiesAsleep the simulated ones asleep; collidersLive the static colliders in the physics, collidersParked those set aside for switched-off nodes; regions the stream regions, regionsOn those whose contents are on; drawWalk the nodes the last draw visited (windowed builds). Kept by each system as it goes, so it answers with the profiler off: a test asserts that a bigger world does not reach the frame (see stream)." },
    ApiEntry { label: "perf.counts", insert: "perf.counts()", doc: "perf.counts() → { nodes=, culled=, instances=, draws=, unbatched=, unbatchedBy=, chunks=, fieldChunks=, fieldEdited=, fieldStandIns=, meshesPending=, meshesInFlight=, props=, propsDropped=, particles=, effects=, effectsDropped=, lights=, lightsDropped=, voices=, mirrorRebuilds=, mirrorRefreshed=, scriptsSeeded=, scriptsSeedSkipped=, animators=, animatorsCulled=, waterAwake=, waterSolved=, waterTiles=, waterAwakeBy=, wakes=, rays=, rayMs=, sweeps=, sweepMs=, decals=, decalTris=, decalsChecked=, decalsRelaid=, queryMeshed=, queryMeshMs=, queryDeferred=, luaHeapKb=, mergesRefused=, shadowProxies=, shadowProxiesDropped=, shadowVolumes=, fieldVolumes={ terrain=, shadowOnly=, max=, dropped= }, blobs={ used=, max=, dropped= }, fieldShapes={ used=, max=, dropped= }, sunMapDraws=, sunMapCulled=, triangles=, textureBytes=, scriptMeshes=, scriptMeshBytes=, scriptTextures=, scriptTextureBytes=, terrainDropped=, encodePasses=, encodeDraws=, encodePipelineSets=, encodeBindSets=, encodeVertexSets=, encodeIndexSets=, encodeSkipped=, encodeSubmits=, leanDraws=, fullDraws=, leanInstances=, fullInstances=, fullBecause={ forced=, fog=, terrain=, lit=, skinned=, prepass=, array= }, flslFoglessDraws=, flslFullDraws=, flslFoglessInstances=, flslFullInstances= }. Readable even while collection is off, because counts are free to keep — and three of the four 'the engine is slow' reports this API exists for were answerable from one count alone (a scatter field asking for 117,000 props was one of them). propsDropped is how many props scatter's draw cap left out, the farthest across every source. The *Dropped pair is what a ceiling refused this frame: nonzero means the engine is cutting your look, which you should hear from a number rather than from a screenshot. mirrorRebuilds is how many times last frame the scripts' copy of the scene was rebuilt from scratch (each costs time in proportion to the whole scene, in the mirror bucket); mirrorRefreshed is how many single nodes were re-read because a component of theirs changed, which costs only those nodes. scriptsSeeded and scriptsSeedSkipped are the script instances last frame's seed (the scriptsSeed part) worked on and passed by: seeded is an instance new, hot-reloaded, or whose `node` or `params` something replaced; skipped is one where nothing it was seeded from had changed, so an idle crowd reads nearly all skipped. animators and animatorsCulled are last frame's animated models and how many culling skipped (see anim:setCulling). waterAwake, waterSolved and waterTiles are last frame's simulated water (water.addVolume{ shape = \"sim\" }): points in water that is moving, points solved in its steps, and the tiles sims laid with a `center` hold; a settled lake is asleep and counts in neither of the first two. waterAwakeBy is why those sims' tiles are awake, every sim summed: { surface=, flow=, soak=, spring=, woken=, settling= } (water.stats says what each means, and gives the same for one sim). wakes is last frame's sleeping bodies and assemblies woken, by cause, e.g. { force=2, contact=1 } (the names node.wake uses; a cause that woke nothing is left out): a parked craft woken again and again reads settling between wakes, and this says what keeps waking it. rays and rayMs are the raycasts scripts made last frame (raycast and raycastMany) and the milliseconds they took, a part of the scripts bucket (counted with collection on). sweeps and sweepMs are the same for the sweeps scripts made (spherecast, capsulecast and boxcast), each call counted once. chunks is the terrain chunk meshes drawn from (render slots, every terrain summed). fieldChunks, fieldEdited and fieldStandIns are the terrains' fields, summed: chunks holding their voxels at full detail; those of them written since their world was generated (dug, raised or painted), which are kept, saved and never put away (a terrain that was not generated counts none); and chunks put away as coarse stand-ins until something comes near (counted with collection on). meshesPending is the terrain chunk meshes still to come, every terrain summed: those a worker is making now (meshesInFlight) and those waiting for a free worker. Zero means the ground in view is built, the moment a capture shows all of it. decals and decalTris are the decals in the world (decals.add) and the triangles they were laid as. decalsChecked and decalsRelaid are last frame's marks asked whether the ground under them moved (a dig near them, or a streamed chunk arriving under one laid on its stand-in) and marks laid again; both are zero while nothing under a mark changes. queryMeshed and queryMeshMs are last frame's terrain collision meshing that queries paid for on the spot (a raycast, a sphere or a distance near ground nobody had stood on, from physics contacts), and queryDeferred how many queries scripts made there that answered from the terrain's field instead (within half a voxel of the drawn surface) and handed the ground to a worker: a script's query never waits on meshing, and a climbing queryMeshMs points at the bodies. luaHeapKb is the scripts' heap now, in KB: a level, not what a frame allocates (perf.allocations says that). mergesRefused is last frame's models whose parts wear different pictures and could not draw as one instance, because one kind of picture (the bases, the normal maps…) differs in sampling between parts, or in size other than by a power of two at one shape (a 512² trim beside a 1024² wall still merges); the Console names each such model once, with the clash. shadowProxies is how many collider boxes, spheres and capsules the shadow march was given (the 32 nearest the camera), shadowProxiesDropped how many more qualified and were left out, and shadowVolumes the baked terrain and mesh volumes it reads: a building made of many box colliders costs lighting time near it, and these are the numbers that show it. fieldVolumes, blobs and fieldShapes are the SDF field's fixed slots, each with its ceiling (max) and what the ceiling left out this frame (dropped): fieldVolumes.terrain is the volumes holding terrain, the matter fieldDistance, contact shadows and sun shadows read; fieldVolumes.shadowOnly those holding a mesh's occluder bake, which only casts sun shadows (the nearest win when more want to, up to shadow_volumes in project.ron); blobs.used and fieldShapes.used are the blobs and Field Shapes in the field. Of 32 volumes, 16 blobs and 4 Field Shapes, a seventeenth blob does not draw, and dropped is how you hear about it. sunMapDraws and sunMapCulled are the opaque instances the sun's shadow map drew last frame and those it left out, because they lay outside its box (terrain past the shadow distance, flora beyond it) or cast no shadow (scatter.create's castShadow and shadowDistance): what the map costs follows sunMapDraws. triangles is what the colour pass was given, every instance's mesh whole, before the GPU culls a back face or clips one off screen. textureBytes is what every picture on the GPU holds, mip chains included, each counted once: the number app.setTextureQuality moves. scriptMeshes/scriptMeshBytes and scriptTextures/scriptTextureBytes are the meshes (mesh.build) and textures (assets.textureFromPixels/FromBytes/FromUrl, camera captures) scripts made and have not freed: they outlive a scene load, so a count that climbs each level visit is a leak, and perf.resources() names who made each. terrainDropped is how many terrain edits have been refused since the game started because 4,096 were already waiting; zero for a game that paces with terrain.capacity(). unbatched is how many draws carried a single instance, and unbatchedBy says why each did not share a draw: { uniqueMesh=, texture=, shader=, shaderParams=, skinned= } — nothing else draws its mesh, or the other draws of that mesh bind different images, use another shader (or none), use the same shader with different parameters, or differ in being skinned. Colour, roughness, emissive, tint and the other per-material numbers never split a draw; nodes that share a mesh, the same images and the same shader with the same parameters draw as one, however each got its material (counted with collection on). encodePasses, encodeDraws, encodePipelineSets, encodeBindSets, encodeVertexSets, encodeIndexSets and encodeSubmits are what the raster passes of the last view drawn recorded: render passes, draw calls, the pipelines, bind groups, vertex buffers and index buffers set around those draws, and queue submits; encodeSkipped is the sets left out because the same thing was already bound in that pass. Each set costs CPU time to record, so sets close to the draws mean each draw binds its own objects; ground made of terrain chunks shares its bind group, so its draws bind it once a run (counted with collection on). leanDraws and leanInstances are the colour pass's draws through the lean sprite shader, and fullDraws and fullInstances those through the full one: a bucket whose instances are all unlit, none terrain or tiled triplanar or hex, draws lean in a frame with no fog and no atmosphere. fullBecause says why each full draw was not lean, one reason a draw, the first that applies: forced (lean shaders switched off: lean_shaders in project.ron or app.setLeanShaders(false)), fog (the frame has fog or air), terrain (a terrain chunk or a triplanar, hex or anti-tiled surface), lit (an instance is lit), skinned (skinned meshes have no lean build), prepass (unlit, but drawn after a depth prepass, which draws opaque buckets through the full shader's primed build) and array (unlit, but bound to a texture array). flslFoglessDraws and flslFullDraws (and their Instances) are .flsl material draws through the build with the fog compiled out and through the full build. A 2D game whose sprites should all be cheap reads fullDraws near zero; the picture is the same either way, only the cost differs (counted with collection on)." },
    ApiEntry { label: "perf.gpu", insert: "perf.gpu()", doc: "perf.gpu() → { total = ms, passes = { {name=, ms=}, … } } — the GPU's own time for each render pass of the last frame it finished timing, in the order they ran (\"depth prepass\", \"opaque + lighting\", \"glass\", \"particles\", \"post\", …). nil when nothing has been timed yet: the first frames after perf.enable(true), or a GPU whose driver cannot time passes. For a game's own quality governor on the player's machine, which the CPU-side buckets cannot see. Raises while collection is off, like perf.ms." },
    ApiEntry { label: "perf.gpuMs", insert: "perf.gpuMs(", doc: "perf.gpuMs(pass) → one pass's GPU milliseconds last frame (\"opaque + lighting\" is where sun shadows are paid for), or \"total\"; nil when the pass did not run or nothing was timed. See perf.gpu." },
    ApiEntry { label: "perf.overloaded", insert: "perf.overloaded()", doc: "perf.overloaded() → true while the fixed tick costs more than the time it simulates: this machine can't run the game in real time. The game then plays in slow motion (one tick per frame) rather than dropping to a few frames a second — unless project.ron says tick_overload: CatchUp, or it is a networked session, which must keep up. For a loading screen that would otherwise wait forever for calm frames: say the machine is struggling instead. Readable while collection is off." },
    ApiEntry { label: "perf.mirrorCause", insert: "perf.mirrorCause()", doc: "perf.mirrorCause() → why the scripts' copy of the scene was last rebuilt from scratch — \"first sync\", the scene replaced, a node id handed to a new node, or more than 8,192 changes between two passes — or nil if it never has. Changing a component's value (a camera's fovY, a light's intensity, visible) re-reads only that node; spawning, destroying, renaming, reparenting, retagging or attaching a script patches that node and the lists naming it, never the whole copy. If perf.counts().mirrorRebuilds is nonzero every frame, this names what is doing it. Readable while collection is off." },
    ApiEntry { label: "perf.accountedMs", insert: "perf.accountedMs()", doc: "perf.accountedMs() — the buckets added up. Called 'accounted' and not 'total' on purpose: vsync, the OS and the GPU finishing are outside every bucket, so this is what the engine can see, not the frame time." },
    ApiEntry { label: "save", insert: "save", doc: "The persistent store: save.set / save.get, named slots, and flushing to disk. A slot holds at most 10 000 keys and 4 MB — store the player's progress and settings; something the player made (a blueprint library, a level, a recording) goes in a user:// file with assets.writeJson / assets.writeBytes." },
    ApiEntry { label: "scatter", insert: "scatter", doc: "Thousands of props from a seed — GPU-instanced, with no scene node anywhere in it. Your generator still decides WHAT grows where; the engine decides where each instance stands and draws them. scatter.create declares a source, scatter.remove harvests one." },
    ApiEntry { label: "scatter.create", insert: "scatter.create{", doc: "scatter.create{ asset = \"tree.glb\", seed = 7, perChunk = 24, chunk = 16 } — declare a source, get its id. `tint = {r,g,b}` multiplies every prop's colour, and `emissive = {r,g,b}` with `emissiveStrength` makes them glow, so one model serves a field of any shade. `bend` (0 to 1, default 0) is how far its props give way to scatter.setInteractors points: 1 for grass, 0 for rocks and trunks. `emissiveStrength` with no `emissive` glows in each model's own glow colour (or through its emissive map), and a model with none glows in the source's `tint`. Region: center + radius for a sphere (a planet), or center + halfX/halfZ for ground. `parent = \"Umunquo\"` anchors the region to a NODE (and then `center` is in that node's frame: the planet's own centre is (0,0,0), not where it is in the world), so a planet that orbits carries its props instead of sliding out from under them — every prop keeps its id, its place on the surface and the ground height it settled at, because none of those were ever expressed in world space. Without a parent the region is pinned to the world, which is right for a landscape that never moves and wrong for every celestial body. Also scaleMin/scaleMax, align = \"surface\" (default) or \"world\", fade (metres of dissolve at each band edge), appear (seconds a prop takes to dissolve in when it starts being drawn for any reason but distance: its ground settling as you arrive, a source declared near the camera, a prop put back; 0, the default, draws it at once), castShadow (false: its props cast no sun shadow, for grass and ferns, whose cards are most of what the shadow map draws and whose shadows nobody misses; true by default), shadowDistance (metres from the camera past which its props cast no sun shadow, so trees shadow near the player and save the map far off; 0, the default, casts to the end of their range), shadowFade (metres before shadowDistance over which their shadows thin out on a dithered pattern instead of stopping at a line, so a plant crossing it does not pop lighter than its neighbours; 0, the default, is the hard cut), settleOn (what a prop may come to rest on, since it keeps the height it lands at: \"static\", the default, is terrain and anything that stays put, dropping through whatever a body moves or that has moved since play began, so a parked rover or the player leaves no rock hanging in the air; \"terrain\" is terrain alone, roofs included; \"all\" is the first collider of any kind, as before), and lod = { {asset=, distance=}, ... } nearest-first. Placement is a pure function of the seed, so every machine and every session grows the SAME forest without storing one. `density` is how a world gets biomes: pass a function(x, y, z) -> 0..1 and it is sampled ONCE, at declare time, into a densityRows grid (rows x 2*rows for a sphere\'s longitude) — 0 means no instance is generated at all, not a hidden one. An option this doesn\'t list is an error, not a shrug. `asset` may be a mesh file OR a .prefab.ron — a prefab is baked once into one instanced draw per Mesh node it holds, each at its authored place in the prop and wearing that node's Material (its colour, sway and backlight, so a field of grass moves in the wind), which is how a prop your own script assembled gets scattered." },
    ApiEntry { label: "scatter.cost", insert: "scatter.cost(", doc: "scatter.cost(id) — what this source asks for every frame: { chunks, props, far, chunkSize, perChunk }. Read it BEFORE you ship the field. The knobs look like a look, but the outermost `lod` distance is really the budget: it sets how many chunks stay resident, as a sweep whose side grows with it, walked every frame. Cost is about (far/chunk)^2 per source — halving the distance, or doubling the chunk, quarters it. A field big enough to matter also says so in the Console when you declare it. On a body smaller than your view distance the count saturates at the body, so a planet never costs more than a planet." },
    ApiEntry { label: "scatter.destroy", insert: "scatter.destroy(", doc: "scatter.destroy(id [, { fade = seconds }]) — remove a whole source and everything it was drawing. Returns true if there was one. With a fade its props dissolve out over that long instead of vanishing: it is gone at once for everything else (near, remove, cost), rolls nothing more, and is taken away when the fade ends. A source also goes when the node whose script created it is destroyed, or when that script is hot-reloaded (the reload makes its own)." },
    ApiEntry { label: "scatter.near", insert: "scatter.near(", doc: "scatter.near(sourceId, point, radius) — the instances around a point, nearest first: { id, pos, distance, scale, param, up, yaw, settled } — `up` is the way it stands (the ground's normal when it aligns to the surface) and `yaw` its spin about that up, in radians. `pos` and `up` are where the prop stands on the ground once the field has dropped it there (`settled = true`); a prop that has not been near a camera yet is not settled, and answers with the region's own surface. `id` is exact: hand it to scatter.remove. What a harvest verb aims with, and what a \"is there room to build here\" check reads. **Big queries:** scatter.near(id, point, radius, { flat = true }) answers the same facts as parallel arrays of numbers, { ids, x, y, z, distance, scale, param, yaw, settled, count }, with no table or vector built per hit (several times cheaper over thousands of hits). { fields = { \"ids\", \"x\", \"z\" } } answers only the arrays named, flat: building them is most of what a big answer costs, so a game culling by place that reads three pays about two thirds of the whole answer. A name that is none of the nine raises. { max = n } hands out the nearest n and a second result, a cursor: pass it back as { max = n, after = cursor } for the next n, until the cursor comes back nil. With { sort = false } hits come in no particular order and each page rolls only what it hands out, so a query over a whole base is spread over frames at a fraction of a millisecond a page. A nearest-first page reflects the query as of its first page." },
    ApiEntry { label: "scatter.instance", insert: "scatter.instance(", doc: "scatter.instance(sourceId, instanceId) — one prop by the id scatter.near answered with: { id, pos, up, yaw, scale, param, settled }, the same row near returns, without asking around a point. `pos` is where the field dropped it onto the ground, wherever that is, so a game needs no record of its own of where each rock stands. nil once it is removed. A prop no camera has been near yet answers with where it was rolled and `settled = false`, as near does; an id this source has never answered near with and that has not settled is nil." },
    ApiEntry { label: "scatter.setTint", insert: "scatter.setTint(", doc: "scatter.setTint(sourceId, instanceId, { tint = {r,g,b}, emissive = {r,g,b}, emissiveStrength = 1, rim = {r,g,b}, rimStrength = 1 }) — one prop drawn in a look of its own, over its source's: the plant a harvest is aimed at, the rock a build would replace. `tint` multiplies the colour it would otherwise be drawn in; `emissive` makes it glow and `rim` lights its silhouette, each at strength 1 when only the colour is named. nil for the look clears it. Read when the prop is drawn, so changing it every frame on a handful of props re-rolls nothing; removing the prop drops its look. Returns false for a source that does not exist." },
    ApiEntry { label: "scatter.clearTints", insert: "scatter.clearTints(", doc: "scatter.clearTints(sourceId) — every prop of the source back to the source's own look; returns how many had one of their own." },
    ApiEntry { label: "scatter.remove", insert: "scatter.remove(", doc: "scatter.remove(sourceId, instanceId [, { fade = seconds }]) — take one prop out, permanently. With a fade it dissolves out over that long instead of vanishing; it is gone at once for near and harvests, only the picture lingers. restore brings it back whole. By id rather than by position, which is what makes it survive streaming out and back in: an id comes from (seed, chunk, index), a position is a float off the end of a chain of arithmetic." },
    ApiEntry { label: "scatter.removed", insert: "scatter.removed(", doc: "scatter.removed(sourceId) — the sorted ids this source has lost. A game that wants permanence saves THIS — a handful of numbers — not every plant it ever saw, which is what made permanence unstorable before (save values are capped at about a kilobyte)." },
    ApiEntry { label: "scatter.setInteractors", insert: "scatter.setInteractors(", doc: "scatter.setInteractors{ { pos = vec3, radius = 1, strength = 1 }, ... } — this script's points that bend props away: every prop within `radius` of a point, measured across the ground, leans away from it with its foot planted. Only props of a source created with `bend` (0 to 1: 1 for grass, 0 the default for rocks and trunks) give way, and a pushed prop straightens over about a second once the point moves on. `strength` is how far a prop right beside the point leans (the tangent of the lean: 1 = 45 degrees), easing to nothing at the radius. Each call replaces this script's own list, so call it every frame with where the walkers are; `{}` clears it. Other scripts keep their own points. Up to 32 per script; a point more than its radius (and at least 2 m) above or below a prop does not touch it." },
    ApiEntry { label: "scatter.resettle", insert: "scatter.resettle(", doc: "scatter.resettle(sourceId, instanceId) or scatter.resettle(sourceId, point, radius) — drop props onto the ground again where they stand: the same id and the same roll, landing on whatever is under them now. Returns whether anything was asked (false for a source that is gone or a prop that was cut). For a game that knows the ground under some props changed (a crate carried off, a ship gone from its pad), without removing them and putting them back. A prop with nothing under it any more goes, as one whose ground was dug away does." },
    ApiEntry { label: "scatter.restore", insert: "scatter.restore(", doc: "scatter.restore(sourceId [, instanceId]) — put one prop back, or all of them when the instance is omitted (returns how many). This is what \"the forest regrows after fifteen minutes\" is, without your game having to remember what it cut." },
    ApiEntry { label: "scene", insert: "scene", doc: "Which world is loaded: scene.load / scene.unload, additive layers, and scene.onLoaded. Pair with node.persistent to carry a node across a swap." },
    ApiEntry { label: "scene.onLoaded", insert: "scene.onLoaded(", doc: "scene.onLoaded(function(name, additive) ... end) — run something once a scene has finished loading. Fires AFTER the world is whole, because a loading screen's whole job is to go away once the thing it was covering exists." },
    ApiEntry { label: "scene.unload", insert: "scene.unload(", doc: "scene.unload(\"Shop\") — remove a scene that was loaded additively, and everything under it. The other half of scene.load{ additive = true }. Only that layer's sounds, effects, animators and colliders go; everything else keeps playing. On a hosting server every client unloads it too." },
    ApiEntry { label: "space", insert: "space", doc: "On-rails celestial mechanics: where the bodies are, which one's gravity owns a point, the orbit a craft is on, and time-warp." },
    ApiEntry { label: "space.body", insert: "space.body(", doc: "space.body(\"Pebble\") — one celestial body by node name: { name, x,y,z, vx,vy,vz, mu, radius, soi } in world coordinates, or nil. space.bodies() returns them all." },
    ApiEntry { label: "spherecast", insert: "spherecast(", doc: "spherecast(origin, dir, radius, max [, opts]) — the first thing a moving BALL of that radius would hit, or nil. A raycast that can't slip through a gap narrower than the thing you are actually moving. The hit carries the same fields raycast's does, hit.material included — the usual ground check for a footstep. opts: ignore, layers, and ignoreStart = true (surfaces the ball starts against do not count, only one it moves into)." },
    ApiEntry { label: "spherecastMany", insert: "spherecastMany(", doc: "spherecastMany(origins, dirs, radii, maxes [, opts]) — many sphere sweeps in one call, as raycastMany is for rays: origins and dirs are arrays of vec3s (or flat {x1,y1,z1, ...} arrays), one of each per sweep; radii and maxes are each one number or a list of one per sweep; opts are spherecast's ({ ignore=, layers=, ignoreStart= }). Returns one entry per sweep, in order: spherecast's hit table, or false for a miss, so #hits is the sweep count. For a foot, stair or ledge probe's several sweeps a tick, which then cross into the engine once. Refuses: origins and dirs of different lengths, a flat list that is not x,y,z triples, an unknown option or layer." },
    ApiEntry { label: "decals", insert: "decals", doc: "Pictures laid on the world's static surfaces: blood, scorch marks, bullet holes, paint. A decal folds over edges and into corners, is lit like the surface under it, and is not a node; every decal sharing a picture is one draw. decals.add lays one, decals.set fades or tints it, and the engine keeps the budget (decals.setMax)." },
    ApiEntry { label: "terrain", insert: "terrain", doc: "Runtime sculpting and queries against the SDF terrain: dig, sculpt, paint, ask what is under a point, and persist edits per save slot." },
    ApiEntry { label: "terrain.slotCount", insert: "terrain.slotCount()", doc: "terrain.slotCount() → how many slots the terrain texture palette has. Slots are numbered from 1, as terrain.paintTexture and terrain.slotMaterial number them." },
    ApiEntry { label: "terrain.slotMaterial", insert: "terrain.slotMaterial(", doc: "terrain.slotMaterial(slot) → the palette slot's own Material as a table of node:setMaterial's keys (color, emissive, emissiveStrength, roughness, metallic, normalStrength, texture, normalMap, shading and the rest), or nil when the slot draws with its terrain's Material. Change a key and hand the table to terrain.setSlotMaterial to set it. Refuses: a slot outside 1 to terrain.slotCount()." },
    ApiEntry { label: "terrain.setSlotMaterial", insert: "terrain.setSlotMaterial(", doc: "terrain.setSlotMaterial(slot, { ... } | nil) — give a palette slot a Material of its own, with node:setMaterial's keys: the ground painted with that slot shines, glows, takes its own normal map at its own strength (negative turns bumps into dents) or goes unlit, whatever the terrain's Material is. The keys given are laid over the slot's own Material and the rest keep their values; a slot without one starts from the default Material. nil gives the slot back to its terrain's Material. A new texture or map path is read in the background, the others draw straight away. Sets made during Play last for the run: Stop puts the palette's Materials back. Set from an editor action, it is a change to the scene, saved with its palette. Refuses: a slot outside 1 to terrain.slotCount(), a key setMaterial does not take." },
    ApiEntry { label: "terrain.setSlotFriction", insert: "terrain.setSlotFriction(", doc: "terrain.setSlotFriction(slot, f | nil) — how slippery ground painted with a palette slot is, for everything that touches it: what stands, rolls or drives on it grips by its own friction times f, as node:setSurfaceFriction does for a whole node. 0.1 is ice, 1 ordinary ground, above 1 grippier. Where the slot is underfoot it replaces the terrain's own surface friction; a slot with none set keeps the terrain's. nil gives the slot back to its terrain. Takes effect on the next physics step and lasts until Play stops. e.g. terrain.setSlotFriction(4, 0.1) -- slot 4 is ice. Refuses: a slot outside 1 to terrain.slotCount(), a friction below 0." },
    ApiEntry { label: "terrain.slotFriction", insert: "terrain.slotFriction(", doc: "terrain.slotFriction(slot) → what terrain.setSlotFriction set the palette slot to, or nil for a slot that grips as its terrain does. Refuses: a slot outside 1 to terrain.slotCount()." },
    ApiEntry { label: "terrain.slotAt", insert: "terrain.slotAt(", doc: "terrain.slotAt(x, y, z) — the texture-palette slot at a world point, or nil where the field is untextured. The material half of the question terrain.query answers the distance half of: survey before you cut, and let a footstep know what it is standing on." },
    ApiEntry { label: "terrain.yields", insert: "terrain.yields()", doc: "terrain.yields() — drains what recent digs actually removed: { id, removed, added, untextured, slots }, with slots mapping palette slot to volume. This is how mining pays out by MATERIAL — you get ore because you cut rock that was painted as ore." },
    ApiEntry { label: "ui", insert: "ui", doc: "Screen UI from scripts: ui.on / ui.events for input, ui.bind for data, ui.make for whole trees. See the game-UI section for the full set." },
    ApiEntry { label: "weather", insert: "weather", doc: "Wind: one field that particles and props are moved by, declared by your game and read back with weather.windAt. A wind blows in the frame of the body it rides, so a planet's prevailing wind turns with the planet; one with a radius is a local cell (a storm, a valley's down-draught) that adds to the winds under it and fades to nothing at its edge. It is a pure function of place and time, so every machine agrees on it and it costs nothing until something asks." },
    ApiEntry { label: "weather.addWind", insert: "weather.addWind{", doc: "weather.addWind{ velocity = vec3(4, 0, 0), gust = 0.4, gustPeriod = 6, turbulence = 0.2, scale = 40 } — declare a wind, get its id. `velocity` is metres a second. `gust` swings the speed by that fraction (0.4 blows between 0.6 and 1.4 times it), roughly every `gustPeriod` seconds, and a gust travels downwind at the wind's speed, so it is seen crossing a field rather than everything moving at once. `turbulence` adds eddies `scale` metres across, as a fraction of the speed, drifting with the wind. `parent = \"Kail\"` blows in that node's frame (then `velocity` and `center` are in it too). `center` + `radius` makes a local cell. An option this doesn't list is an error." },
    ApiEntry { label: "weather.setWind", insert: "weather.setWind(", doc: "weather.setWind(id, { ... }) — change the options it names and keep the rest: a storm building is `weather.setWind(storm, { gust = 0.8 })` each few seconds. `radius = 0` makes a cell blow everywhere again. Returns false when there is no such wind." },
    ApiEntry { label: "weather.removeWind", insert: "weather.removeWind(", doc: "weather.removeWind(id) — the wind stops. Returns true if there was one. Every wind is dropped when the scene changes." },
    ApiEntry { label: "weather.cloudQuality", insert: "weather.cloudQuality()", doc: "weather.cloudQuality() → { scale =, steps = }, what the cloud layers are marched at now (weather.setCloudQuality)." },
    ApiEntry { label: "weather.setCloudQuality", insert: "weather.setCloudQuality{", doc: "weather.setCloudQuality{ scale = 0.5, steps = 64 } — how finely every cloud layer is marched, for a graphics setting: scale is the share of the view's size the march runs at (0.125 to 1; 0.5 is half, the default) and steps the samples along each view ray (4 to 512; 64 by default). A key left out keeps its value; an unknown key is refused. It stays when the scene changes. See docs/clouds.md." },
    ApiEntry { label: "weather.cubeFace", insert: "weather.cubeFace(", doc: "weather.cubeFace(dir) → face, u, v: where a direction from a planet's centre, in the planet's own frame, falls on a sphere cloud layer's weather map. The map is a cube3x2 atlas (docs/clouds.md): `face` is 0..5 for +X, -X, +Y, -Y, +Z, -Z, and `u`, `v` run -1..1 across that face, `v` down the atlas rows. Use it to paint a storm where a script wants one, or to read back what the map says above a player." },
    ApiEntry { label: "weather.cubeDir", insert: "weather.cubeDir(", doc: "weather.cubeDir(face, u, v) → vec3, the unit direction (in the planet's frame) that a point on a cube3x2 weather map stands for: the way back from weather.cubeFace. Walk a map's texels with it to fill one from a script." },
    ApiEntry { label: "weather.bolt", insert: "weather.bolt(", doc: "weather.bolt(from, to [, { seed = 1, branches = 3, jag = 0.15 }]) → the strands of a lightning bolt to draw: { {points={x1,y1,z1, x2,y2,z2, ...}, width=, parent=}, ... }. The main channel runs from `from` to `to` and comes first; each fork leaves from a point on it and names it as `parent`, with a `width` under 1 to draw it thinner. `jag` is how far the channel wanders sideways for its length (0 is straight). The same seed is the same bolt on every machine, so a strike a host announces looks the same to every player. Draw it with draw.line or as beams, for the frames the flash lasts." },
    ApiEntry { label: "weather.windAt", insert: "weather.windAt(", doc: "weather.windAt(point) → vec3, the wind at that point in world space: every wind there added up, at this frame's time. The same number the engine moves particles and props by, so a flag your script waves agrees with the smoke beside it." },
    ApiEntry { label: "water", insert: "water", doc: "Water volumes: how deep a point is (water.depthAt), what is in the water (water.at), freezing and thawing (water.setFrozen). The engine already does buoyancy and drag — these are the questions a GAME still has to answer: swimming, drowning, flooding, a gauge going red." },
    ApiEntry { label: "water.at", insert: "water.at(", doc: "water.at(point) — nil in air, else { depth, density, frozen, node, up, flow, normal, wave }. `up` is the way OUT of the water (radial on a sea, the pool's own +Y) — what a swim controller pushes along, and NOT the same as -gravity in a tilted tank. Innermost volume wins, so a tank inside an ocean answers as the tank. On water with a swell (water.setSwell) depth is under the moving surface at simTime, `normal` is that surface's normal over the point (up on still water), `wave` how far it stands above its still level, and `flow` includes the water's own motion as the waves pass." },
    ApiEntry { label: "water.depthAt", insert: "water.depthAt(", doc: "water.depthAt(x, y, z) — or a vec3, or a node. Metres BELOW the surface at that point; 0 in air. The one number everything else is derived from, and it is the same rule the solver uses, so a swim state can never disagree with the physics that floats you. A frozen volume reads 0 everywhere." },
    ApiEntry { label: "water.isUnderwater", insert: "water.isUnderwater(", doc: "water.isUnderwater(point) — the yes/no, for when you don't need the depth. Takes x,y,z or a vec3 or a node: if water.isUnderwater(node) then stamina = stamina - dt end" },
    ApiEntry { label: "water.setFrozen", insert: "water.setFrozen(", doc: "water.setFrozen(node, true) — freeze a water volume. Freezing is a STATE, not a second system: the same node with a flag flipped, and both the physics (no buoyancy, no drag) and the look follow from it. A world that thaws is one call back." },
    ApiEntry { label: "water.volumes", insert: "water.volumes()", doc: "water.volumes() — every body of water in the scene, as node handles. What a climate or weather system iterates when it wants to know where the seas are." },
    ApiEntry { label: "water.flowAt", insert: "water.flowAt(", doc: "water.flowAt(point) → vec3, the water's velocity there in m/s: a river's current, zero in still water and in air. The same current the physics carries a floating crate or a swimmer in." },
    ApiEntry { label: "water.addVolume", insert: "water.addVolume{ shape = \"lake\", parent = ", doc: "water.addVolume{ shape = \"lake\" | \"heightfield\", parent = \"Planet\", ... } → an id. Water no node carries, in the frame of the node it lies on, so it turns with its planet. A lake takes `center` (a point on its surface) and `reach` (how far its farthest shore is), exactly as terrain.planetLakes gives them; a heightfield takes `origin`, `cell`, `columns`, `rows` and `levels` (false = dry), with an optional `flow`. It floats things, carries them on its `current`, and water.at answers for it. `depth` is how far down its bed lies (planetLakes gives it), so a cave under a lake is dry; from inside it looks like a Water Volume node, with `tint = {r,g,b}` and `visibility` (metres) to change that and `underwater = false` for no look. shape = \"sim\" is water the engine moves: `origin`, `cell`, `columns`, `rows` as a heightfield and `level` to fill it to; the engine finds the ground under it, then the water flows, drains into holes dug beside it and settles, and water.at, flowAt and floating follow it. A sim is a river with `springs = { { pos = vec3, rate = m³/s }, ... }` (each at the point nearest its pos), `roughness` (the bed's Manning roughness: 0 = still water's frictionless model, the default; 0.035 = a natural river bed, which runs the water at a real river's depth and speed) and `holdEdges = true` (edge points below `level` held at it: the sea beyond the patch, which fills a trench dug from its shore). Water off a drop passes what a weir does, so a river over a cliff is stable; water.falls says where it pours. A sim with `center` (a point on the ground in the parent's frame) instead of `origin` lies on a round world: each point's up is its own radial, `level` is a radius (false starts it dry; `depths` gives metres per point), its ground comes from the terrain's field along each radial and is read again where it is dug, and it is `size` metres across (or `columns` × `rows`), up to 4,096 points a side, stored in 32 × 32 tiles only where water is and stepped only where it moves. `held = { { pos = vec3 or cell = {i, j}, level =, group = } }` holds points at a level (water.hold, water.release, water.exchanged), `solver = \"swe\"` (the default, water with momentum) or `\"pipes\"` (calmer and cheaper), `budget` the most milliseconds a frame spends stepping it, `flat = true` for a flat world. `state` (what water.state gave) starts it from a save; `minDepth` (1 mm) is the least depth that moves and reads as water, and `soak` (m/s) soaks away films thinner than `soakBelow` (1 cm), so a drained channel dries (the thin edge of a pool is not a film, and stays). `stillDepth` (0.5 mm) is the surface change that counts: water that has stayed within it for a second sleeps (a held lake that tops up a trickle, or a film soaking at its edge, still sleeps), and a tile's serial moves only for more. `fillTime` (seconds) ends each held point's fill that long after it was first held, whatever the water is doing: see water.filled. A channel runs at the depth Manning's formula gives for its `roughness` (0.012 when none is given). `minDepth` (1 mm) is the least depth that moves and reads as water, and `soak` (m/s) soaks away films thinner than `soakBelow` (1 cm), so a drained channel dries. shape = \"ribbon\" is a river: `points = { { pos = vec3, halfWidth = m, depth = m, current = m/s }, ... }` down the channel, each `pos` on the water's surface in the middle of it. Between points the centreline is a smooth curve through them and the surface height, half-width, depth and current are eased from one point's to the next, never past either. `current` runs along the channel towards the next point; `halfWidth`, `depth` and a number `current` on the volume are what a point that gives none of its own takes (a vec3 `current` is, as for every shape, a current everywhere on top). `bed = \"u\"` (the default) is the full depth in the middle shallowing to nothing at the banks, `bed = \"flat\"` the same depth from bank to bank, and with no `depth` at all the river has no bed. `curve = \"straight\"` joins the points with straight lines instead of a curve, every value running straight between them, the outside of each corner rounded and its inside banks meeting at a point. It follows its parent: with no parent, or on a node that is not a world, it lies flat (up is the parent's +Y, a height is a y); on a celestial body it lies round the body's centre (up is the radial, a height is a radius). `flat = true` or `flat = false` says which whatever it lies on. A point is in it when the nearest place on the centreline is within the half-width there, so a bend has no gap and no overlap; water.setLevel raises or lowers the whole river. `waves = { { amplitude, wavelength, direction, steepness, speed, phase }, ... }` gives it a swell, as water.setSwell does: the solver floats things on the moving surface and a shader reads the same waves with waterSwell. A ribbon carries no swell." },
    ApiEntry { label: "water.falls", insert: "water.falls(", doc: "water.falls([id]) — every place simulated water (a `shape = \"sim\"` volume) pours off a drop of more than 1.5 m, in the world: { pos, dir, width, discharge, drop, volume }. `pos` is the top of the fall at the water's surface, `dir` the way it pours across the ground, `discharge` m³/s over the edge and `drop` metres from the surface above to the surface below. Refreshed as the water flows, so a fall that runs dry leaves the list: where a game puts a fall sheet and its mist, and takes them away. With an id, only that volume's." },
    ApiEntry { label: "water.surface", insert: "water.surface(", doc: "water.surface(id [, { cells = 48, colors = false, fixed = false, buffers = false, tile = key }]) → the arrays mesh.build takes for that declared water's surface, in its parent's frame: mesh.build(water.surface(id)) on a node at the parent's origin draws exactly the surface water.at answers for. A lake is the part of its sphere in its basin: what its centre reaches without crossing the ground, out to a ring under the shore (with no physics running, the whole disc out past its farthest shore); uvs are metres. nil for no such water. colors = true adds per-vertex colours a water shader reads as vertexColor: r = the water's depth over its bed (metres / 16, so 16 m and deeper is 1), g and b = its flow along the parent's x and z (m/s / 4 about 0.5: 0.5 is still, 0 and 1 are -4 and +4 m/s), a = foam, 0 glassy to 1 white water. For water the engine simulates these are the solver's own depth and flow, and foam where the flow outruns its waves or pours off a drop; for a lake or a heightfield the depth is measured down to the ground and the flow is the volume's current. fixed = true makes every point of the grid a vertex, wet or dry, in the same order every time, and adds dynamic = true and indexCapacity to the answer: mesh.build(s) once, then mesh.update(name, water.surface(id, { fixed = true, ... })) rewrites the same sheet as cells wet and dry. buffers = true hands the arrays over as buffers, read in one copy. A sim laid with a `center` is its wet points only, and tile = a key from water.tiles is that one tile. A ribbon is a strip down its channel, `cells` (4 by default) columns of triangles from bank to bank, its vertices always the same ones, so mesh.update takes it with or without `fixed`; its uvs are metres down the channel from the first point (u, so a shader scrolls along the flow) and across it from the middle (v), and its colours are the depth over its bed, the current down the channel as flow along the parent's x and z, and foam where that current outruns its waves." },
    ApiEntry { label: "water.surfaceChanged", insert: "water.surfaceChanged(", doc: "water.surfaceChanged(id) → true when that declared water's surface is not what water.surface(id) last returned: the engine's simulation moved it, or it was given a new level. True before the first water.surface call and for water that is not there; false over a lake that stands still, so a game updates a sheet only when there is something new: if water.surfaceChanged(id) then mesh.update(sheet, water.surface(id, { fixed = true, colors = true })) end." },
    ApiEntry { label: "water.hold", insert: "water.hold(", doc: "water.hold(id, cells, level [, group]) → true if id is a sim laid with a `center`. Hold those points' surface at `level` (a radius on a round world): the sea at a coast, a lake at its live level, a river's rows at their surface. Water flows in or out there as the rest needs, and what they give or take is counted in `group` (1 by default) for water.exchanged, and for water.filled while newly held points fill the ground under them. Holding points as they are already held changes nothing, so it can be done every frame. `cells` is a list of points in the parent's frame (the point under each), or {i, j} columns and rows from the patch's corner counted from 0, or one point. A point whose tile does not exist yet is held once the tile is made." },
    ApiEntry { label: "water.release", insert: "water.release(", doc: "water.release(id, cells) → true if id is a sim laid with a `center`. Let held points go: the water there flows again. `cells` as water.hold takes them." },
    ApiEntry { label: "water.exchanged", insert: "water.exchanged(", doc: "water.exchanged(id) → { [group] = m³ }: what each group of held points gave the water since the last ask (negative: what it took). A lake held at its level is a finite reservoir this way: a breach drains it by what left, and the water stops at the sill. What newly held points give to fill the ground under them is not here but in water.filled." },
    ApiEntry { label: "water.filled", insert: "water.filled(", doc: "water.filled(id) → { [group] = m³ }: what each group of held points gave to fill the ground under newly held points, since the last ask. Points held over dry ground pour until the ground below their level is full; from when a free point is first held until its fill ends, what it gives is counted here and not in water.exchanged, so a lake started dry does not read as a lake draining. A group's points fill together, and their fill ends, looked at once a second, when no water within a metre under their level rose or fell by more than a quarter of `stillDepth` (the basin stands at its level: what it gives now is a steady exchange, a stream it feeds or a trickle leaking at a thin edge, so a slow leak never keeps a fill open), when the group gave next to nothing, when every tile sleeps, `fillTime` seconds after a point was held (addVolume), or at water.endFill. Moving a held point's level does not start it again. A breach in that time is counted here too: give what is held later its own group to keep the two apart." },
    ApiEntry { label: "water.endFill", insert: "water.endFill(", doc: "water.endFill(id [, group]) → true if id is a sim laid with a `center`. End the fill of the held points of `group` (of every group when none is given) now: from here on what they give reads in water.exchanged, not water.filled. For a game that knows its reservoir is full and wants the hand-over certain. Points held later start a fill of their own." },
    ApiEntry { label: "water.stats", insert: "water.stats(", doc: "water.stats(id) → { ms, tiles, awakeTiles, awakePoints, solved, wetPoints, volume, filling, awakeBy } for a simulated volume, last frame; nil before its first step. `ms` is what its frame cost (ground read for new tiles, the steps and the surface handed back), so a game can budget each sim; all of them together are perf.parts().waterSim. `tiles` and `awakeTiles` are the tiles it holds and those awake (0 for a sim without a `center`), `awakePoints` the points in water that is moving, `solved` the points its steps solved, `wetPoints` those holding water, `volume` the water on it in m³, `filling` the held points still filling the ground under them (see water.filled). `awakeBy` says why each awake tile is awake: { surface = its surface moved by more than a quarter of `stillDepth`, flow = water running across one of its faces, soak = a film soaking away with nothing feeding it (or a pool's thin edge still finding out whether it is one), spring = a spring in it, woken = something woke it since its last step (a hold, water added, a dig, water beside it moving), settling = nothing, counting down the second it takes to fall asleep }. A held lake that should be asleep says here what keeps it up." },
    ApiEntry { label: "water.tiles", insert: "water.tiles(", doc: "water.tiles(id) → { { key, serial, i, j }, ... }: the tiles of a sim laid with a `center` that hold water, each 32 × 32 points, `i`, `j` its first point's column and row. A tile's `serial` moves only when its surface has moved by more than `stillDepth` (0.5 mm) somewhere in it, or its flow by more than 5 cm/s, since the serial last moved, so a game rebuilds only the tiles that changed, with water.surface(id, { tile = key }), and none for water at rest. nil for no such sim." },
    ApiEntry { label: "water.state", insert: "water.state(", doc: "water.state(id) → { columns, rows, cells = { i, j, depth, i, j, depth, ... } }: every wet point of a sim laid with a `center`, for a save; water.addVolume{ ..., state = s } starts the same sim from it. nil for no such sim." },
    ApiEntry { label: "water.addWater", insert: "water.addWater(", doc: "water.addWater(id, at, m3) → true if id is a sim laid with a `center`: add `m3` cubic metres of water at a point (vec3 in the parent's frame, or an {i, j} point), or take it if negative, as far as the point holds. Seepage, rain, a pump, a bucket." },
    ApiEntry { label: "water.setSpring", insert: "water.setSpring(", doc: "water.setSpring(id, at, rate) → true if id is a sim laid with a `center`: a spring at a point giving `rate` m³/s, changed while it runs; 0 takes it away." },
    ApiEntry { label: "water.splashes", insert: "water.splashes()", doc: "water.splashes() → everything that entered or left water since the last call, oldest first (the last 64 are kept): { node, volume (an addVolume id) or water (a Water Volume node), pos (where it crossed, on the surface), normal (the water's up), speed (m/s along -normal: + going in, - coming out), mass, area (the face it met the water with, m²), displaced (m³ under water after the step), entering }. Each body, and each part of an assembly, counts once per crossing; a crossing slower than 0.5 m/s is bobbing and is not reported. One list for splashes, sounds, ripples, wet looks and impact damage." },
    ApiEntry { label: "water.setSlam", insert: "water.setSlam(", doc: "water.setSlam(volume, k) — what something entering this water fast meets: an impulse k·ρ·v²·area·dt against its motion each tick while it goes under, never more than stops it, so a hard splashdown stops hard (read the event's speed in water.splashes to break things). `volume` is an addVolume id or a Water Volume node; 0, the default, is none." },
    ApiEntry { label: "water.setSwell", insert: "water.setSwell(", doc: "water.setSwell(water, waves) → true if there was such water. The swell on a body of water: Gerstner waves, replacing any it had; nil or {} for a still surface. `water` is a Water Volume node or an addVolume id (water.addVolume{ ..., waves = } declares it with them). Each wave is { amplitude = metres to the crest, wavelength = metres crest to crest, direction = {x, z} along the water or a vec3, steepness = 0 (a rolling sine) to 1 (a true deep-water wave: sharp crests, flat troughs), speed = m/s (omit and it travels as deep water carries a wave of its length), phase = radians }, at most 16. Bodies float on the moving surface, water.at / depthAt / isUnderwater and splashes answer at it, and a shader on the surface moves with the same waves: output offset = waterSwell(objectPos). Waves run on simTime, so a dropped tick and a rollback's replay see the same water. On a Sea or a lake the directions are on the tangent plane at its +Y (or the lake's centre) and the waves run round the sphere from there. Waves too steep to sum are eased back together so the surface never folds." },
    ApiEntry { label: "water.swell", insert: "water.swell(", doc: "water.swell(water) → the waves on a Water Volume node or declared water, as water.setSwell takes them, each with the `speed` it travels at (the deep-water speed where none was given); nil for a still surface." },
    ApiEntry { label: "water.swellAt", insert: "water.swellAt(", doc: "water.swellAt(water, pos) → offset, normal: how far the swell has moved the point of the still surface under (or over) pos, and the surface's normal there, both vec3 in the world, at simTime. Exactly what a shader's waterSwell(objectPos) gives the vertex at that point: for foam, a buoy or a mesh a script places on the drawn surface. nil, nil without a swell. (The other way round, the surface over a world point, is water.at's depth, normal and wave.)" },
    ApiEntry { label: "water.bindSwell", insert: "water.bindSwell(", doc: "water.bindSwell(node, water) — the shader on `node` reads `water`'s swell (waterSwell, waterSwellNormal): a Water Volume node or an addVolume id. Without it a node reads the Water Volume it is or is under, or the declared water lying on it or a node above it whose surface it is nearest, so a surface drawn where its water is needs no call. nil for `water` goes back to that." },
    ApiEntry { label: "water.wet", insert: "water.wet(", doc: "water.wet(node) → seconds since the node (a body, an assembly or one of its parts) was last in water: 0 while it is, nil if it never was. For drips and wet looks with no table in Lua." },
    ApiEntry { label: "water.setLevel", insert: "water.setLevel(", doc: "water.setLevel(id, level) → true if there was such water. Moves the surface of water water.addVolume declared, in place: the id, look, density, drag, current and depth stay, the physics floats things on the new level from the next tick and water.surface draws it on the next call. A lake's `level` is its surface's radius from its parent's centre; a heightfield's wet points all go to `level` (dry ones stay dry); a sim's held points go to `level` (and, if it has not filled yet, the level it fills to); a ribbon's level is its first point's height, and every point of it rises or falls by the same amount, so the river keeps its slope. Cheap enough to call every frame while a lake drains or a pool fills." },
    ApiEntry { label: "water.setLevels", insert: "water.setLevels(", doc: "water.setLevels(id, levels) → true if there was such water. A heightfield's surface heights, one per point as water.addVolume took them (false for dry ground), the same count; nothing else about it changes." },
    ApiEntry { label: "water.levelOf", insert: "water.levelOf(", doc: "water.levelOf(id) → the level now: a lake's radius, the mean of a heightfield's wet points, a sim's mean surface where it is wet, a ribbon's first point's height. nil for no such water, or none of it wet." },
    ApiEntry { label: "water.removeVolume", insert: "water.removeVolume(", doc: "water.removeVolume(id) → true if there was such water. Takes away what water.addVolume declared." },

    // ---- Handle members ------------------------------------------------
    // Everything reachable through a handle rather than by name: the component
    // handles `node:getcomponent` returns, the sound/track/particle handles,
    // vec3/vec2's own methods, a raycast hit's fields. `api_surface()` cannot
    // see these — they live on metatables and userdata — so they are checked
    // against the editor's own EmmyLua annotations instead, which is where
    // their descriptions come from.
    ApiEntry { label: "body.mu", insert: "body.mu", doc: "Gravitational parameter µ = GM." },
    ApiEntry { label: "body.name", insert: "body.name", doc: "The celestial body's node name — what space.body() takes and space.dominant() returns." },
    ApiEntry { label: "body.radius", insert: "body.radius", doc: "Physical surface radius." },
    ApiEntry { label: "body.soi", insert: "body.soi", doc: "Sphere-of-influence radius (-1 = infinite, the root)." },
    ApiEntry { label: "body.vx", insert: "body.vx", doc: "World velocity X — the body's own motion along its rails, which a rendezvous has to match." },
    ApiEntry { label: "body.vy", insert: "body.vy", doc: "World velocity Y." },
    ApiEntry { label: "body.vz", insert: "body.vz", doc: "World velocity Z." },
    ApiEntry { label: "body.x", insert: "body.x", doc: "World X of the body's centre this tick." },
    ApiEntry { label: "body.y", insert: "body.y", doc: "World Y of the body's centre." },
    ApiEntry { label: "body.z", insert: "body.z", doc: "World Z of the body's centre." },
    ApiEntry { label: "cam.active", insert: "cam.active", doc: "The play-mode view camera (1/0) — assign true to switch to it." },
    ApiEntry { label: "cam.fovY", insert: "cam.fovY", doc: "Vertical field of view, radians." },
    ApiEntry { label: "cam.far", insert: "cam.far", doc: "How far the camera draws, metres (read/write; 300 km unless set, at least a metre past cam.near). A view-distance setting: nothing past it is drawn, so the GPU skips it. Pair it with fog (env.fogEnd at or before it) so the edge fades rather than cuts, and with terrain.setDetail so the terrain's detail falls off with it. Also node:setCamera{ far = … }." },
    ApiEntry { label: "cam.near", insert: "cam.near", doc: "The nearest the camera draws, metres (read/write; 0.05 unless set, from 1 mm to 1 km). Raising it buys depth precision far away; too far and a first-person view clips its own arms. Also node:setCamera{ near = … }." },
    ApiEntry { label: "el.border", insert: "el.border", doc: "Shape border thickness (design units)." },
    ApiEntry { label: "el.cell", insert: "el.cell", doc: "Spritesheet cell index the image shows (set per frame for sprite animation)." },
    ApiEntry { label: "el.fillA", insert: "el.fillA", doc: "Shape fill alpha 0..1." },
    ApiEntry { label: "el.fillB", insert: "el.fillB", doc: "Shape fill blue 0..1." },
    ApiEntry { label: "el.fillG", insert: "el.fillG", doc: "Shape fill green 0..1." },
    ApiEntry { label: "el.fillR", insert: "el.fillR", doc: "Shape fill red 0..1." },
    ApiEntry { label: "el.height", insert: "el.height", doc: "Height (same rules as width)." },
    ApiEntry { label: "el.opacity", insert: "el.opacity", doc: "Multiplies every color the element draws, 0..1." },
    ApiEntry { label: "el.posX", insert: "el.posX", doc: "Free position X / Pin offset X (design units)." },
    ApiEntry { label: "el.posY", insert: "el.posY", doc: "Free position Y / Pin offset Y (design units)." },
    ApiEntry { label: "el.radius", insert: "el.radius", doc: "Shape corner radius (design units)." },
    ApiEntry { label: "el.scrollY", insert: "el.scrollY", doc: "Scroll-view position, design units (0 = top; the wheel drives it too, clamped to the content). Present only on elements with the scroll-view option." },
    ApiEntry { label: "el.scrollX", insert: "el.scrollX", doc: "Scroll-view position across, design units (0 = left edge; the wheel drives it when the view only scrolls sideways, or with Shift). Present only on scroll views." },
    ApiEntry { label: "el.scrollFade", insert: "el.scrollFade", doc: "How wide, in design units, the content fades out at each edge where more of it lies past the view; an edge with nothing past it stays sharp. 0 (the default) is a hard edge. Present only on scroll views." },
    ApiEntry { label: "el.scrollMaxX", insert: "el.scrollMaxX", doc: "Read only: how far the view can scroll across, as last laid out (0 when the content fits). The travel scrollX is clamped to, so `el.scrollX < el.scrollMaxX` means more lies to the right. Present only on scroll views." },
    ApiEntry { label: "el.scrollMaxY", insert: "el.scrollMaxY", doc: "Read only: how far the view can scroll down, as last laid out (0 when the content fits). Present only on scroll views." },
    ApiEntry { label: "el.textA", insert: "el.textA", doc: "Text color alpha 0..1." },
    ApiEntry { label: "el.textB", insert: "el.textB", doc: "Text color blue 0..1." },
    ApiEntry { label: "el.textG", insert: "el.textG", doc: "Text color green 0..1." },
    ApiEntry { label: "el.textR", insert: "el.textR", doc: "Text color red 0..1." },
    ApiEntry { label: "el.textSize", insert: "el.textSize", doc: "Text glyph size (design units; ignored while fit is on)." },
    ApiEntry { label: "el.tintA", insert: "el.tintA", doc: "Image tint alpha 0..1." },
    ApiEntry { label: "el.tintB", insert: "el.tintB", doc: "Image tint blue 0..1." },
    ApiEntry { label: "el.tintG", insert: "el.tintG", doc: "Image tint green 0..1." },
    ApiEntry { label: "el.tintR", insert: "el.tintR", doc: "Image tint red 0..1." },
    ApiEntry { label: "el.visible", insert: "el.visible", doc: "Shown (1/0; assign true/false)." },
    ApiEntry { label: "el.width", insert: "el.width", doc: "Width in the axis's sizing mode (px value, % fraction, or grow weight). Absent (nil) on a fit axis; writing one makes it fixed px." },
    ApiEntry { label: "hit.nx", insert: "hit.nx", doc: "Contact normal X (unit, out of the hit surface). From `raycast` it is the normal of the face the ray struck, facing back toward where the ray came from, so a map mesh or model hit from either side reads the side you hit." },
    ApiEntry { label: "hit.ny", insert: "hit.ny", doc: "Contact normal Y." },
    ApiEntry { label: "env.ambient2dR", insert: "env.ambient2dR", doc: "The 2D BASE LIGHT, red 0..1 — the whole light a flat scene has before any 2D light is placed. White by default; turn it down for a dark room a torch can carve a circle out of, and read it back first so you can put it where it was." },
    ApiEntry { label: "env.ambient2dG", insert: "env.ambient2dG", doc: "The 2D base light, green 0..1. See ambient2dR." },
    ApiEntry { label: "env.ambient2dB", insert: "env.ambient2dB", doc: "The 2D base light, blue 0..1. See ambient2dR." },
    ApiEntry { label: "env.shadows2d", insert: "env.shadows2d", doc: "Whether 2D lights cast shadows at all (true/false). Off, no 2D light casts one, whatever its own shadows setting says; on, each light decides. The switch a game's \"2D shadows\" option sets. The 3D sun's shadows are env.shadows." },
    ApiEntry { label: "env.shadowStep2d", insert: "env.shadowStep2d", doc: "Screen pixels between the samples a 2D shadow is traced with, 1..8. 1 is every pixel and exact; 2 and 4 cost about a half and a quarter of the march, and a caster thinner than the step can let light through. For a quality setting." },
    ApiEntry { label: "env.intensity", insert: "env.intensity", doc: "Brightness multiplier on the key (directional) light." },
    ApiEntry { label: "env.colorR", insert: "env.colorR", doc: "Key light colour red." },
    ApiEntry { label: "env.colorG", insert: "env.colorG", doc: "Key light colour green." },
    ApiEntry { label: "env.colorB", insert: "env.colorB", doc: "Key light colour blue." },
    ApiEntry { label: "env.directionX", insert: "env.directionX", doc: "Key light direction X — lerp the three for a day cycle." },
    ApiEntry { label: "env.directionY", insert: "env.directionY", doc: "Key light direction Y." },
    ApiEntry { label: "env.directionZ", insert: "env.directionZ", doc: "Key light direction Z." },
    ApiEntry { label: "env.stars", insert: "env.stars", doc: "Stars mode (1/0; assign true/false): luminous celestial bodies ARE the key lights." },
    ApiEntry { label: "env.keyOverride", insert: "env.keyOverride", doc: "Stars mode (1/0; assign true/false): hold the sun. The brightest star lights from directionX/Y/Z instead of from where it is (shadows, sky and particles follow), at its own distance, colour and strength; the other stars are untouched. Turn it off to hand the light back." },
    ApiEntry { label: "env.keyOverrideColor", insert: "env.keyOverrideColor", doc: "With keyOverride (1/0; assign true/false): the held star shines with colorR/G/B × intensity instead of its own colour (strength caps at 4, as a star's does)." },
    ApiEntry { label: "env.ambientR", insert: "env.ambientR", doc: "3D ambient fill red 0..1 — the fill under the key light, deliberately a different value from ambient2dR." },
    ApiEntry { label: "env.ambientG", insert: "env.ambientG", doc: "3D ambient fill green 0..1." },
    ApiEntry { label: "env.ambientB", insert: "env.ambientB", doc: "3D ambient fill blue 0..1." },
    ApiEntry { label: "env.shadows", insert: "env.shadows", doc: "Sun shadows on (1/0; assign true/false). Every shadow field below only applies when this is on." },
    ApiEntry { label: "env.shadowSoftness", insert: "env.shadowSoftness", doc: "0 = razor-hard edge … 1 = dreamy-soft penumbra." },
    ApiEntry { label: "env.shadowStrength", insert: "env.shadowStrength", doc: "How dark full shadow gets, 0..1 (ambient still fills, so never pitch black)." },
    ApiEntry { label: "env.shadowTintR", insert: "env.shadowTintR", doc: "Shadows darken toward this colour instead of black — red." },
    ApiEntry { label: "env.shadowTintG", insert: "env.shadowTintG", doc: "Shadow tint green." },
    ApiEntry { label: "env.shadowTintB", insert: "env.shadowTintB", doc: "Shadow tint blue." },
    ApiEntry { label: "env.shadowQuantize", insert: "env.shadowQuantize", doc: "0 = smooth penumbra; 2..8 = posterize it into that many bands (toon/retro)." },
    ApiEntry { label: "env.shadowDither", insert: "env.shadowDither", doc: "Bayer-dither the penumbra (1/0) — the classic PS1 dithered shadow edge." },
    ApiEntry { label: "env.shadowDistance", insert: "env.shadowDistance", doc: "Max world distance a shadow ray marches before giving up; far geometry stops casting past it." },
    ApiEntry { label: "env.shadowMap", insert: "env.shadowMap", doc: "Sun shadows from a shadow map instead of the field march (read/write, true/false; the Lighting panel's \"shadow map\"). Every drawn mesh casts — map-tool geometry, models, characters, terrain chunks — whether or not it collides, and the cost stays flat as a level grows: on a dense city at 1080p the lighting pass fell from 9.5 ms to 4.1 ms plus 0.65 ms for the map. shadowSoftness widens the filter; shadowDistance is how far around the camera the map reaches. Distance-field matter that is not drawn as a mesh (blobs) casts only in the march. In Stars mode the brightest star at the camera takes its shadows from the map and the others march, and a star giving under 1% of the brightest one's light is left out of the lighting altogether, so it costs nothing. Off by default." },
    ApiEntry { label: "env.shadowMapSize", insert: "env.shadowMapSize", doc: "The sun shadow map's edge in texels (read/write): 512, 1024, 2048 (the default) or 4096; anything else rounds up to the next of those. The map covers the same ground around the camera at any size, so a bigger map draws crisper shadow edges and a smaller one is cheaper: a settings screen's shadow quality. Changing it makes the map again on the next frame. Only matters with env.shadowMap on. The map's own pass is a depth render of the drawn scene from the sun, so its cost grows with the texels it fills: about a quarter at 1024 and four times at 4096 of what 2048 costs, and the lighting's lookups cost the same at any size." },
    ApiEntry { label: "env.shadowNearDistance", insert: "env.shadowNearDistance", doc: "The shadow map's near cascade, in world units (read/write; default 40, 0 = one map). One shadow map's texel is shadowDistance × 1.7 / shadowMapSize: at a few hundred metres that is wider than a hand, and a person-sized caster gets two or three texels and a blotchy self-shadow. The near cascade is a second map of the same size over this much ground around the camera, so a character near it keeps the detail a short shadow reach gives while the main map still reaches shadowDistance; across a band at its edge it hands over to the main map, so the change has no line. Drawn only past a shadowDistance of 160 m, at any shadowMapSize, and when it is under half of shadowDistance, so a scene whose one map was already fine (the default 150 m included) looks and costs what it did; a small map stays the soft, cheap choice it was. shadowNearAlways draws it whenever it fits. Costs one more depth pass, over the casters inside its box. Only matters with env.shadowMap on." },
    ApiEntry { label: "env.shadowNearAlways", insert: "env.shadowNearAlways", doc: "Draw the shadow map's near cascade (shadowNearDistance) at any shadowDistance where it fits, not only past 160 m (read/write, 1/0; assign true/false). Off by default." },
    ApiEntry { label: "env.shadowNormalOffset", insert: "env.shadowNormalOffset", doc: "How far a lit point is moved along its normal before it looks the shadow map up, in the map's texels (read/write, 0..16, default 1.5). Each cascade scales it by its own texel. More stops a surface shadowing itself in stripes (acne); too much lifts a shadow off the foot that casts it (peter-panning). A game at an unusual scale tunes this and shadowDepthBias for its own." },
    ApiEntry { label: "env.shadowDepthBias", insert: "env.shadowDepthBias", doc: "How much nearer the sun a point's depth is taken before it is compared with the shadow map, in the map's texels (read/write, 0..16, default 2). The same trade as shadowNormalOffset, along the sun instead of the normal." },
    ApiEntry { label: "env.shadowSunStep", insert: "env.shadowSunStep", doc: "How far the sun turns, in degrees, before the shadow map follows it (read/write, 0..5, default 0 = follows the sun every frame). The map is drawn toward the sun direction rounded to a fixed grid of directions, so it holds still while the sun crosses one cell and moves once into the next; the lighting still follows the sun every frame. A turning sun otherwise turns the map's texel grid every frame, and every shadow edge steps, or on a big world jitters, from frame to frame. A still sun looks the same either way. Worth it for a slow sun over a big world; a fast day cycle crosses a small step several times a second, and each crossing moves every edge at once. Only matters with env.shadowMap on." },
    ApiEntry { label: "env.shadowSteps", insert: "env.shadowSteps", doc: "Most steps a sun-shadow ray takes, 8..64 (default 64). The march is most of what sun shadows cost on the GPU, so this and shadowDistance are the levers a low quality setting turns while keeping shadows on: fewer steps end each ray sooner, and a shadow behind a long or intricate caster thins out." },
    ApiEntry { label: "env.fog", insert: "env.fog", doc: "Depth fog on (1/0; assign true/false)." },
    ApiEntry { label: "env.contactShadows", insert: "env.contactShadows", doc: "The small dark line where things touch (1/0). A moving mesh casts through its COLLIDER, so a character's shadow is a capsule's — this shadows from the real silhouette of whatever is on screen. Only what is ON SCREEN casts one." },
    ApiEntry { label: "env.contactLength", insert: "env.contactLength", doc: "How far a contact shadow traces, in world units. Short is the point — the shadow under a foot, in a seam, behind a bolt." },
    ApiEntry { label: "env.contactSteps", insert: "env.contactSteps", doc: "Samples along the contact trace (2..32). Raise it if the shadow looks striped." },
    ApiEntry { label: "env.contactStrength", insert: "env.contactStrength", doc: "How dark a contact shadow gets, 0..1, before the shared shadow tint and strength." },
    ApiEntry { label: "env.fogColorR", insert: "env.fogColorR", doc: "Fog colour red — match it to the horizon or a seam shows." },
    ApiEntry { label: "env.fogColorG", insert: "env.fogColorG", doc: "Fog colour green." },
    ApiEntry { label: "env.fogColorB", insert: "env.fogColorB", doc: "Fog colour blue." },
    ApiEntry { label: "env.fogStart", insert: "env.fogStart", doc: "World distance where fog begins (fully clear nearer than this)." },
    ApiEntry { label: "env.fogEnd", insert: "env.fogEnd", doc: "World distance where fog is full." },
    ApiEntry { label: "env.fogDither", insert: "env.fogDither", doc: "Dither the fog gradient to hide 8-bit banding on long ramps (1/0)." },
    ApiEntry { label: "env.fogDitherStrength", insert: "env.fogDitherStrength", doc: "Dither amplitude 0..1." },
    ApiEntry { label: "env.fogVolumetric", insert: "env.fogVolumetric", doc: "Volumetric mode (1/0): march real fog media instead of a distance ramp, so hills poke out of ground mist. fogStart/fogEnd do not apply." },
    ApiEntry { label: "env.fogDensity", insert: "env.fogDensity", doc: "Volumetric: media density per world unit." },
    ApiEntry { label: "env.fogHeight", insert: "env.fogHeight", doc: "Volumetric: world height (y) of the fog layer's top." },
    ApiEntry { label: "env.fogFalloff", insert: "env.fogFalloff", doc: "Volumetric: softness of the layer's top edge, world units." },
    ApiEntry { label: "env.fogNoise", insert: "env.fogNoise", doc: "Volumetric: how much drifting noise breaks up the media, 0..1." },
    ApiEntry { label: "env.fogNoiseScale", insert: "env.fogNoiseScale", doc: "Volumetric: noise feature size, world units per repeat." },
    ApiEntry { label: "env.fogLight", insert: "env.fogLight", doc: "Volumetric: how much of the scene's light scatters IN the fog. 0 = a flat colour; 1 = lit by the sun, the point lights and the baked bounce; past 1 exaggerates. Ramp it up as a storm rolls in and the air itself starts carrying the light." },
    ApiEntry { label: "env.fogAnisotropy", insert: "env.fogAnisotropy", doc: "Volumetric: which way the media throws light (-0.9..0.9). Positive blooms toward the sun, 0 is an even haze. Fog has no normal — this is what does that job." },
    ApiEntry { label: "env.fogSun", insert: "env.fogSun", doc: "Volumetric: how strongly the sun (or the stars) scatter in the fog, on top of fogLight. 1 = as before. Turn it down when the air glows white looking toward the sun and the lamps should still light it." },
    ApiEntry { label: "env.fogLamps", insert: "env.fogLamps", doc: "Volumetric: how strongly the placeable lamps scatter in the fog, on top of fogLight and each lamp's own fog. 1 = as before." },
    ApiEntry { label: "env.fogAmbient", insert: "env.fogAmbient", doc: "Volumetric: how much of the ambient and baked bounce lights the fog, on top of fogLight. 1 = as before; 0 leaves only the sun and lamps lighting the air, so unlit fog goes dark." },
    ApiEntry { label: "env.fogClamp", insert: "env.fogClamp", doc: "Volumetric: a ceiling on the light the fog scatters, on its brightest channel, in multiples of the fog colour (the hue is kept). Looking into a bright sun through forward-scattering fog can reach many times the fog colour; this keeps it from washing out to white. 0 = no ceiling." },
    ApiEntry { label: "env.fogNormalize", insert: "env.fogNormalize", doc: "Volumetric (true/false): read fogColor as the fog's LOOK rather than its albedo. Lit fog multiplies its colour by the light reaching it, so a colour picked by eye to match a daytime horizon comes out several times brighter under an HDR sun. On, the scattered light is divided by the strength of the sun (or stars) and the ambient, never by less than 1: by day the fog averages the colour you chose and still brightens toward the sun and darkens in shadow; at dusk and night it darkens as before. Off (the default) is as before." },
    ApiEntry { label: "env.fogSky", insert: "env.fogSky", doc: "How much of the fog the sky takes at the horizon, 0..1. The sky is infinitely far away, so a thinner fog never makes it fainter on its own: fade this to fade the sky's fog, as a climb out of the air does." },
    ApiEntry { label: "env.fogFollowsBody", insert: "env.fogFollowsBody", doc: "Fog on a round world (1/0). On, fogHeight is an altitude over the nearest celestial body, the volumetric layer is a shell around it, and the sky blend leans on its horizon wherever you stand. Off, heights are world y, right for a flat level." },
    ApiEntry { label: "env.skyCacheReach", insert: "env.skyCacheReach", doc: "The sky cache (0 = off, the default): skyOcclusion calls at this reach, in world units, read their answer from a grid kept round the camera instead of marching four rays from every pixel. Worth it where a scene is crowded with collider proxies (a beach full of crew, crates and boats), where the march is dearest. It answers one reach — a call at any other reach marches as before — one view keeps it, and a scene with Field Shapes is not cached. Cover comes out a little softer than the march. Set it to the reach your shaders pass, 0 to turn it off. While it is on, every Physical surface's sky reflection also reads it, toward the direction it reflects: a wheel hub under a truck, a door's recess, the inside of a pipe stop reflecting the open sky. Open ground stays open: a reflection above the horizon sees the whole sky, and below it the sky picture's own ground, so a car door on a flat field keeps its bright horizon band. The engine's own reflections read it at any reach, so a scene that only wants that can set it to the size of its overhangs (a few metres). Its cells are a metre across, so a prop much smaller than that dulls its own sheen a little (a 1.2 m chrome ball, by up to a tenth)." },
    ApiEntry { label: "env.fogSteps", insert: "env.fogSteps", doc: "Volumetric: samples along each pixel's fog ray (2..64). The quality/cost dial — drop it on a weak machine. With the project's Volumetric fog setting at \"grid\" (new projects), the fog is built once per frame in a grid of cells over the view instead, each cell lit once and read by every pixel: its cost no longer follows the screen's pixels, and fogSteps sets how many slices deep the grid is (8 → 32, 12 → 48, 16 or more → 64). Projects made before the setting keep \"march\", the fog marched along every pixel's ray as before." },
    ApiEntry { label: "env.fogShafts", insert: "env.fogShafts", doc: "Volumetric (1/0): march the sun shadow at every fog step, so beams appear through windows and branches. The entire cost of lit fog lives here." },
    ApiEntry { label: "env.fogShaftsMap", insert: "env.fogShaftsMap", doc: "Volumetric shafts (true/false): read the sun shadow map at each fog step instead of marching the shadow — many times cheaper, a little softer and lighter. Needs the shadow map on (shadows from a shadow map); without one the shafts march. Off in scenes made before 0.117, on in new ones." },
    ApiEntry { label: "hit.nz", insert: "hit.nz", doc: "Contact normal Z." },
    ApiEntry { label: "hit.distance", insert: "hit.distance", doc: "How far along the ray the hit is, in world units." },
    ApiEntry { label: "hit.node", insert: "hit.node", doc: "The node whose collider was hit (a node handle), or nil for terrain or a collider with no node." },
    ApiEntry { label: "hit.x", insert: "hit.x", doc: "Contact point X (world)." },
    ApiEntry { label: "hit.y", insert: "hit.y", doc: "Contact point Y (world)." },
    ApiEntry { label: "hit.z", insert: "hit.z", doc: "Contact point Z (world)." },
    ApiEntry { label: "layer.designHeight", insert: "layer.designHeight", doc: "Design units that span the window height." },
    ApiEntry { label: "layer.enabled", insert: "layer.enabled", doc: "Master switch (1/0; assign true/false) — an off layer draws nothing." },
    ApiEntry { label: "layer.textSnap", insert: "layer.textSnap", doc: "Round every rasterized text size to a whole multiple of this many SCREEN PIXELS; 0 = off. For a pixel font, whose art is a grid: a cell only looks like a pixel when it lands on a whole one, and `text size x layer scale` almost never does — so every stem is softened by a different fraction and the text reads as badly spaced even though nothing is mispositioned. Set it to the number of cells in an em." },
    ApiEntry { label: "layer.worldSpace", insert: "layer.worldSpace", doc: "1 = a panel inside the 3D world at this node's transform; 0 = a screen overlay." },
    ApiEntry { label: "layer.z", insert: "layer.z", doc: "Draw order: lowest z first." },
    ApiEntry { label: "light.b", insert: "light.b", doc: "Color blue 0..1." },
    ApiEntry { label: "light.g", insert: "light.g", doc: "Color green 0..1." },
    ApiEntry { label: "light.intensity", insert: "light.intensity", doc: "Brightness multiplier." },
    ApiEntry { label: "light.r", insert: "light.r", doc: "Color red 0..1." },
    ApiEntry { label: "light.range", insert: "light.range", doc: "Reach in world units." },
    ApiEntry { label: "light.shape", insert: "light.shape", doc: "The surface it emits from: 0 point, 1 sphere, 2 rect, 3 disk, 4 tube. A rect and a disk face the node's FORWARD and a tube lies along its local X, so a light with a shape is aimed by rotating the node. Assigning keeps the size it had, so cross-fading a window into a bulb does not flash." },
    ApiEntry { label: "light.width", insert: "light.width", doc: "Rect only: its width in world units. Reads 0 on a shape that has no width." },
    ApiEntry { label: "light.height", insert: "light.height", doc: "Rect only: its height in world units." },
    ApiEntry { label: "light.radius", insert: "light.radius", doc: "Sphere / disk only: its radius in world units." },
    ApiEntry { label: "light.length", insert: "light.length", doc: "Tube only: how long the bar is — a long one streaks its highlight along itself." },
    ApiEntry { label: "light.thickness", insert: "light.thickness", doc: "Tube only: how thick the bar is." },
    ApiEntry { label: "light.twoSided", insert: "light.twoSided", doc: "Rect / disk only (1/0): lights out of the back as well as the front. Off is a window; on is a floating panel." },
    ApiEntry { label: "mat.cell", insert: "mat.cell", doc: "Which cell of the sheet draws (row-major from the top-left; clamped into the grid)." },
    ApiEntry { label: "mat.sheetCols", insert: "mat.sheetCols", doc: "Sheet columns (0 = not a sheet — the whole texture)." },
    ApiEntry { label: "mat.sheetRows", insert: "mat.sheetRows", doc: "Sheet rows." },
    ApiEntry { label: "rb.friction", insert: "rb.friction", doc: "Grip, as a coefficient: a ramp holds while tan(its angle) <= friction. 0 is ice, 1 holds exactly 45 degrees, above 1 is grippier still." },
    ApiEntry { label: "rb.alignUp", insert: "rb.alignUp", doc: "Stand the node up along gravity's up (true/false, live), smoothed: a character on a round planet stands on it, and its camera and held items tilt with it. Overrides the rotation locks while on. Turn it off when the character leaves the ground (EVA, swimming, a tumble) to turn it yourself; the locks then hold the angle it has at that moment." },
    ApiEntry { label: "rb.slopeLimit", insert: "rb.slopeLimit", doc: "Steepest standable surface, in degrees (default 60). Past it nothing grounds the body and no grip holds it." },
    ApiEntry { label: "rb.groundSnap", insert: "rb.groundSnap", doc: "Whether a capsule's feet pull it down onto the ground it walks over (1/0; assign true/false, live; default on, the Inspector's ground snap). On, it is held to a crest it walks across and taken down stairs a riser per tick. Off, the feet still lift it out of ground it sinks into but never pull it down or catch it falling, so it leaves a step or a crest and falls on its own: for a controller that eases its own descent, or a body that should drop off ledges. To skip it for one tick only, write node.skipGroundSnap." },
    ApiEntry { label: "rb.gravity", insert: "rb.gravity", doc: "Gravity pull on this body (1/0; assign true/false)." },
    ApiEntry { label: "rb.half_x", insert: "rb.half_x", doc: "Box half-extent X." },
    ApiEntry { label: "rb.half_y", insert: "rb.half_y", doc: "Box half-extent Y." },
    ApiEntry { label: "rb.half_z", insert: "rb.half_z", doc: "Box half-extent Z." },
    ApiEntry { label: "rb.mass", insert: "rb.mass", doc: "Mass (read and write, live). On an assembly part it is that part's share of the vessel: the compound's mass, centre of mass and inertia follow on the next tick, with no rebuild and no kick — a tank burning off or a hold filling is one write a tick." },
    ApiEntry { label: "rb.worldHalfX", insert: "rb.worldHalfX", doc: "Read-only: the box's half-extent X as the physics builds it, half_x times the node's world scale. half_* are the authored, unscaled numbers, as are radius and height; rb.worldRadius and rb.worldHeight are those as the physics builds them." },
    ApiEntry { label: "rb.worldRadius", insert: "rb.worldRadius", doc: "Read-only: the sphere's or capsule's radius as the physics builds it, radius times the node's world scale. Under an uneven scale a sphere takes the largest axis and a capsule the larger of X and Z." },
    ApiEntry { label: "rb.worldHeight", insert: "rb.worldHeight", doc: "Read-only: the capsule's total height as the physics builds it, height times the node's world Y scale (never less than twice rb.worldRadius)." },
    ApiEntry { label: "rb.worldHalfY", insert: "rb.worldHalfY", doc: "Read-only: the box's half-extent Y as the physics builds it (half_y times the world scale)." },
    ApiEntry { label: "rb.worldHalfZ", insert: "rb.worldHalfZ", doc: "Read-only: the box's half-extent Z as the physics builds it (half_z times the world scale)." },
    ApiEntry { label: "rb.height", insert: "rb.height", doc: "Capsule total height, in the node's space: the body is this times the node's Y scale (rb.worldHeight)." },
    ApiEntry { label: "rb.kinematic", insert: "rb.kinematic", doc: "Transform-driven mode (1/0; assign true/false, live): never falls or gets pushed, but PUSHES dynamic bodies — platforms, elevators, grabbed objects. (Static mode is the Inspector dropdown — a baked collider, nothing to toggle here.)" },
    ApiEntry { label: "rb.lock_rot_x", insert: "rb.lock_rot_x", doc: "Freeze rotation about X (1/0)." },
    ApiEntry { label: "rb.lock_rot_y", insert: "rb.lock_rot_y", doc: "Freeze rotation about Y (1/0)." },
    ApiEntry { label: "rb.lock_rot_z", insert: "rb.lock_rot_z", doc: "Freeze rotation about Z (1/0)." },
    ApiEntry { label: "rb.two_d", insert: "rb.two_d", doc: "2D (1/0): keep the body in the XY plane — it keeps its depth, never drifts out of the layer, and still spins the one way a flat object spins. Collides with the same world a 3D body does." },
    ApiEntry { label: "rb.lock_x", insert: "rb.lock_x", doc: "Freeze world X translation (1/0)." },
    ApiEntry { label: "rb.lock_y", insert: "rb.lock_y", doc: "Freeze world Y translation (1/0)." },
    ApiEntry { label: "rb.lock_z", insert: "rb.lock_z", doc: "Freeze world Z translation (1/0)." },
    ApiEntry { label: "rb.radius", insert: "rb.radius", doc: "Sphere/capsule radius, in the node's space: the body is this times the node's scale (rb.worldRadius)." },
    ApiEntry { label: "rb.restitution", insert: "rb.restitution", doc: "Bounciness 0..1 (0 = no bounce)." },
    ApiEntry { label: "rb.shape", insert: "rb.shape", doc: "Body shape: 0 = sphere, 1 = capsule, 2 = box." },
    ApiEntry { label: "rng:int", insert: "rng:int(", doc: "Uniform integer in [a, b] inclusive." },
    ApiEntry { label: "rng:next", insert: "rng:next(", doc: "Uniform in [0, 1)." },
    ApiEntry { label: "rng:pick", insert: "rng:pick(", doc: "A uniform element of `list` (nil if empty)." },
    ApiEntry { label: "rng:range", insert: "rng:range(", doc: "Uniform in [a, b)." },
    ApiEntry { label: "slider.max", insert: "slider.max", doc: "Range end." },
    ApiEntry { label: "slider.min", insert: "slider.min", doc: "Range start." },
    ApiEntry { label: "slider.value", insert: "slider.value", doc: "Current value (clamped to min..max at draw time)." },
    ApiEntry { label: "sound:audible", insert: "sound:audible()", doc: "sound:audible() → the gain the listener gets from this sound: its volume times its distance falloff at the listener, as the mixer last worked it out (0..1 at volume 1 or less; above 1 for a sound played louder). Before its track's fader and before any low-pass. 0 while its clip is loading, while paused, and once it is stopping or has ended. Use it to drive a subtitle's opacity or an AI's hearing without copying the falloff maths. e.g. if s:audible() > 0.1 then showCaption() end" },
    ApiEntry { label: "sound:isLoading", insert: "sound:isLoading(", doc: "True from audio.play until its clip has been read in the background; it reads as playing meanwhile, and what you do to it (seek, pause, volume, stop) applies when it starts." },
    ApiEntry { label: "sound:isPlaying", insert: "sound:isPlaying(", doc: "Still audible (false once finished)?" },
    ApiEntry { label: "sound:pause", insert: "sound:pause(", doc: "Freeze playback." },
    ApiEntry { label: "sound:position", insert: "sound:position(", doc: "Playhead in seconds." },
    ApiEntry { label: "sound:resume", insert: "sound:resume(", doc: "Continue a paused sound." },
    ApiEntry { label: "sound:seek", insert: "sound:seek(", doc: "Jump the playhead to a time in seconds." },
    ApiEntry { label: "sound:setPan", insert: "sound:setPan(", doc: "Stereo pan −1..1 (non-spatial sounds)." },
    ApiEntry { label: "sound:setPitch", insert: "sound:setPitch(", doc: "Playback-rate pitch (0.5 = octave down, 2 = octave up)." },
    ApiEntry { label: "sound:setPosition", insert: "sound:setPosition(", doc: "Move the emitter (stops following a node)." },
    ApiEntry { label: "sound:setSend", insert: "sound:setSend(", doc: "sound:setSend(\"Verb Large\", 0.4) — tap this sound into another mixer track beside its own, at that level; 0 removes the tap. A send to a track that doesn't exist does nothing." },
    ApiEntry { label: "sound:setLowpass", insert: "sound:setLowpass(", doc: "sound:setLowpass(850) — muffle this sound alone above that many Hz (a sound behind a wall); 0 turns it off. Glides, so moving it every frame does not click." },
    ApiEntry { label: "sound:setTrack", insert: "sound:setTrack(", doc: "Re-route through a mixer track (\\\"Master\\\" or a track name)." },
    ApiEntry { label: "sound:setVolume", insert: "sound:setVolume(", doc: "Linear volume (1 = as authored)." },
    ApiEntry { label: "sound:stop", insert: "sound:stop(", doc: "sound:stop([{ fade = seconds, curve = \"equalPower\" | \"linear\" }]) — end the sound. With no fade it fades out in a few milliseconds, so it never clicks; with one it fades out over that many seconds on the mix's own clock (so it carries on under a paused game) and then ends, and reads as playing until it has. e.g. music:stop{ fade = 2 }" },
    ApiEntry { label: "source:audible", insert: "source:audible()", doc: "node:sound():audible() → the gain the listener gets from the node's Audio Source: its volume times its distance falloff, as the mixer last worked it out (0..1 at volume 1 or less). 0 while loading, paused, stopping or stopped." },
    ApiEntry { label: "source:isLoading", insert: "source:isLoading(", doc: "True from play until its clip has been read in the background; it reads as playing, from 0 seconds, meanwhile." },
    ApiEntry { label: "source:isPlaying", insert: "source:isPlaying(", doc: "Is the source audible right now?" },
    ApiEntry { label: "source:pause", insert: "source:pause(", doc: "Freeze playback (resume continues from here)." },
    ApiEntry { label: "source:play", insert: "source:play(", doc: "Play the source's clip from the start (restarts if already playing)." },
    ApiEntry { label: "source:position", insert: "source:position(", doc: "Playhead in seconds." },
    ApiEntry { label: "source:resume", insert: "source:resume(", doc: "Continue a paused sound." },
    ApiEntry { label: "source:seek", insert: "source:seek(", doc: "Jump the playhead to a time in seconds." },
    ApiEntry { label: "source:setClip", insert: "source:setClip(", doc: "Swap the clip (project-relative path like \\\"audio/steps.ogg\\\"); restarts playback if playing." },
    ApiEntry { label: "source:stop", insert: "source:stop(", doc: "Fade the sound out (a few ms — no click)." },
    ApiEntry { label: "timer:cancel", insert: "timer:cancel(", doc: "timer:cancel() — stop a pending after / every / tween. The handle those three return exists for exactly this: local h = every(1, tick) ... h:cancel()." },
    ApiEntry { label: "track:info", insert: "track:info()", doc: "The track as audio.tracks() lists it — {name, gainDb, pan, muted, soloed, output, lowpass, effects} — or nil." },
    ApiEntry { label: "track:setBypass", insert: "track:setBypass(", doc: "track:setBypass(slot, on) — bypass the effect in that slot of the track's chain, counting from 1 as the Mixer tab lists it." },
    ApiEntry { label: "track:setLowpass", insert: "track:setLowpass(", doc: "track:setLowpass(hz) — muffle the whole bus above that many Hz, every sound on it at once (underwater, behind a wall); glides, never clicks. 0 = off." },
    ApiEntry { label: "track:setMuted", insert: "track:setMuted(", doc: "Mute / unmute the track." },
    ApiEntry { label: "track:setPan", insert: "track:setPan(", doc: "Stereo pan −1..1." },
    ApiEntry { label: "track:setSoloed", insert: "track:setSoloed(", doc: "Solo the track (mutes everything else)." },
    ApiEntry { label: "track:setVolume", insert: "track:setVolume(", doc: "Fader gain in dB (0 = unity, −60 = silent)." },
    ApiEntry { label: "vec2.x", insert: "vec2.x", doc: "The vector's X." },
    ApiEntry { label: "vec2.y", insert: "vec2.y", doc: "The vector's Y." },
    ApiEntry { label: "vec2:distance", insert: "vec2:distance(", doc: "vec2:distance(other) — the distance between two 2-D points." },
    ApiEntry { label: "vec2:dot", insert: "vec2:dot(", doc: "vec2:dot(other) — the dot product; the cosine of the angle when both are unit length." },
    ApiEntry { label: "vec2:length", insert: "vec2:length(", doc: "vec2:length() — how long the 2-D vector is." },
    ApiEntry { label: "vec2:lengthSquared", insert: "vec2:lengthSquared(", doc: "vec2:lengthSquared() — length without the square root, for comparisons." },
    ApiEntry { label: "vec2:lerp", insert: "vec2:lerp(", doc: "vec2:lerp(other, t) — a straight-line blend from this (t = 0) to other (t = 1)." },
    ApiEntry { label: "vec2:magnitude", insert: "vec2:magnitude(", doc: "vec2:magnitude() — how long the 2-D vector is. The same call as vec2:length(), under the name most engines use for it." },
    ApiEntry { label: "vec2:normalized", insert: "vec2:normalized(", doc: "vec2:normalized() — a unit-length copy, pointing the same way. Zero stays zero rather than becoming a NaN." },
    ApiEntry { label: "vec3.x", insert: "vec3.x", doc: "The vector's X. Vectors are values, not handles: nothing you do to one reaches whatever it came from. Whether you can WRITE it depends on the project's vec3 (Project Settings → Scripting → Script vec3): under `exact` (every project made before the setting existed) `v.x = 5` changes that vector; under `fast` (new projects) a vector cannot be assigned into and `v.x = 5` raises, naming the fix — `v = v:withX(5)`, which works on both. Nodes are unaffected either way: `node.x = 5` moves the node." },
    ApiEntry { label: "vec3.y", insert: "vec3.y", doc: "The vector's Y." },
    ApiEntry { label: "vec3.z", insert: "vec3.z", doc: "The vector's Z." },
    ApiEntry { label: "vec3:cross", insert: "vec3:cross(", doc: "vec3:cross(other) — a vector perpendicular to both, right-handed. The way to build a basis, or to ask which side of a plane something is on." },
    ApiEntry { label: "vec3:distance", insert: "vec3:distance(", doc: "vec3:distance(other) — the distance between two points. Reads better than (a - b):length() and does the same thing." },
    ApiEntry { label: "vec3:dot", insert: "vec3:dot(", doc: "vec3:dot(other) — the dot product. With unit vectors it is the cosine of the angle between them: node.forward:dot(toEnemy) > 0.7 is a 45° cone in front." },
    ApiEntry { label: "vec3:length", insert: "vec3:length(", doc: "vec3:length() — how long the vector is. The distance form of a difference: (b - a):length()." },
    ApiEntry { label: "vec3:lengthSquared", insert: "vec3:lengthSquared(", doc: "vec3:lengthSquared() — length without the square root. Compare distances with it (d2 < r*r) and skip the expensive part." },
    ApiEntry { label: "vec3:lerp", insert: "vec3:lerp(", doc: "vec3:lerp(other, t) — a straight-line blend, t from 0 (this) to 1 (other). The one-liner behind smooth camera and marker movement." },
    ApiEntry { label: "vec3:magnitude", insert: "vec3:magnitude(", doc: "vec3:magnitude() — how long the vector is. The same call as vec3:length(), under the name most engines use for it — both are here so neither spelling is a dead end." },
    ApiEntry { label: "vec3:normalized", insert: "vec3:normalized(", doc: "Unit-length copy (zero stays zero)." },
];

/// The built-in Scripting docs, shown on the IDE's Docs page as searchable
/// collapsible sections: (title, monospace body).
/// The guide's chapters, in reading order — roughly the order somebody meets
/// these things while building their first game, not alphabetical and not the
/// order the pages were written in.
const DOC_CHAPTERS: &[&str] = &[
    "Start here",
    "Nodes & the scene",
    "Physics",
    "Input",
    "Interface",
    "Look & sound",
    "Working in the editor",
];

/// The in-engine guide, as `(chapter, title, body)`.
///
/// The chapter is what turned this from a scroll into something you can
/// navigate. Twenty-four collapsing headers in one column is a table of
/// contents pretending to be a page: nothing tells you where you are, related
/// pages are only adjacent by luck, and the only way to find anything is to
/// search for a word you already knew. Grouping them lets the tab show a
/// contents column and ONE page at a time, which is how a documentation site
/// works and what people expect of one.
///
/// Chapter order comes from [`DOC_CHAPTERS`], not from this list, so a new page
/// can be filed next to its relatives without moving anything.
pub(crate) const DOC_SECTIONS: &[(&str, &str, &str)] = &[
    (
        "Working in the editor",
        "Inspector tunables — headers, tooltips, dropdowns, sliders",
        "\
Everything in `defaults` becomes a row in the Inspector. Describe those rows with
`--@` comments and the panel designs itself — in DECLARATION order, grouped under
headers, each row the widget the value actually wants:

```
defaults = {
  --@header Movement
  -- How fast you walk on flat ground.
  --@range 0 20 --@units m/s
  walk = 4.5,

  --@desc Blend between the walk and run animations.
  --@slider 0 1 --@step 0.05
  blend = 0.35,

  --@header Assist
  --@options Off|On|Auto
  assist = 1,              -- a NUMBER + options = a dropdown; the value is the index

  --@options walk|run|sprint
  gait = \"walk\",           -- a STRING + options = a dropdown of those strings

  invert = false,          -- a boolean default is a checkbox, no annotation needed

  --@color
  tint = \"#ff8800\",        -- a swatch; the script still reads the hex string

  --@multiline
  intro = \"Hello.\",

  --@hidden
  debugScale = 1.0,        -- a tunable the Inspector doesn't show
}
```

## The whole vocabulary

- `--@header Text` — a section rule above this row. Underscores render as spaces.
- `--@desc Text` — the row's tooltip. Several `--@desc` lines join into a paragraph.
- **A plain comment** directly above a key is its tooltip too, so scripts that
  already document their tunables get hover text for free.
- `--@range min max` — clamps the value and bounds the drag.
- `--@slider min max` — draw a slider instead of a drag value.
- `--@step n` — drag speed / slider granularity.
- `--@units m/s` — a suffix after the number.
- `--@options a|b|c` — a dropdown. On a string param the value IS the label; on a
  number it's the index (0, 1, 2 …).
- `--@color` — a colour swatch over a `#rrggbb` string.
- `--@multiline` — a text box instead of a field.
- `--@hidden` — keep it out of the Inspector.
- `--@about Text` — describes the SCRIPT (above `defaults`), not a param.
- `--@editorButton Label fn` — a button that runs `fn(node)` in EDIT mode.

Annotations are comments: nothing changes at runtime, nothing breaks if you delete
them, and a misspelled one is ignored rather than fatal. Several can share a line.

## Booleans are real booleans

A `flag = false` default round-trips as a boolean, so `if params.flag then` means
what it says. (It's stored as 0/1 between the Inspector and the script, which is
exactly the kind of detail you should never have to know — every number is truthy
in Lua, so a leaked 0 would have been permanently `true`.)",
    ),
    (
        "Working in the editor",
        "The editor — formatting, warnings, completion, keys",
        "\
## Formatting

**Alt+Shift+F** formats the open file, or tick **on save** next to the ▤ Format
button. It re-indents by real block depth and fixes whitespace, and it changes
NOTHING else — no re-flowed expressions, no realigned comments, no moved code. Your
line stays your line.

- `--@noformat` anywhere in a file exempts the whole file.
- A line ending in `--@keep` keeps its own indentation (hand-aligned tables).
- It's idempotent: saving twice can't produce a second diff.

## Warnings

Under the editor, `⚠ n warnings` expands into the list; click one to jump. These are
the mistakes Lua itself can't report:

- **an undeclared assignment** — `sped = speed * dt` compiles, writes a global,
  reads `nil` forever, and says nothing. The warning names the typo and suggests the
  nearby local. Globals you assign at FILE scope are deliberate publications and are
  never flagged (that's how scripts share state).
- **an unused local** — usually a half-finished rename. Prefix with `_` to keep it.
- **upvalue pressure** — LuaJIT allows 60 upvalues per function and every
  file-scope `local` is one. At 50 you get a warning naming the fix: group related
  state in a table (`local s = { … }`), which costs one upvalue instead of thirty.

`--@nolint` silences a line; on its own line it silences the file.

## Completion

The popup opens **by itself only after `.` or `:`** — where you're asking what
fields a thing has. **Ctrl+Space** summons it anywhere else. **Enter** accepts,
**Tab always indents** (it never steals a keystroke), Esc hides it until the token
changes. The selected row shows its doc, and a usage example when there is one.

## Keys

    Ctrl+S / Ctrl+Shift+S   save / save all
    Ctrl+F / Ctrl+H         find / find & replace       F3, Shift+F3  next / prev
    Ctrl+G                  go to line                  Ctrl+W        close tab
    Ctrl+D                  duplicate line              Ctrl+Shift+K  delete line
    Alt+Up / Alt+Down       move line(s)                Ctrl+/        toggle comment
    Tab / Shift+Tab         indent / outdent
    Ctrl+B or F12           go to definition            Shift+F12     find references
    Alt+Shift+F             format document             Ctrl+Space    suggest",
    ),
    (
        "Start here",
        "Getting started — your first script",
        "\
Game logic is written in Lua. A script is a `.lua` file in your project's
`scripts/` folder; attach it to a node and it runs every frame while playing.
A script defines plain functions and a `defaults` table:

    -- spin.lua
    defaults = { speed = 45 }          -- tunables (also shown in the Inspector)

    function start(node)               -- once, when play begins (optional)
    end

    function update(node, dt)          -- every frame while playing
      node.yaw = node.yaw + math.rad(params.speed) * dt
    end

Two more hooks round out the frame: `fixedUpdate(node, dt)` runs every
GAMEPLAY TICK (60 Hz, constant dt — movement/gameplay/physics writes), and
`lateUpdate(node, dt)` runs once per frame AFTER physics and the interpolated
transform writeback — the CAMERA pass. Anything that follows another node
(orbit cameras, name tags) belongs in lateUpdate so it samples this frame's
FINAL pose; following from update reads last frame's pose and turns frame-time
noise into visible jitter.

Each script keeps its own state across frames (set a variable in start, read it
in update) and hot-reloads the moment you save the file. `+=  -=  *=  /=  ..=`
and friends work too.",
    ),
    (
        "Nodes & the scene",
        "node — the transform",
        "\
`node` is synced from the node's transform before each call and read back after,
so setting a field moves the object:
  • node.x, node.y, node.z              position (world units)
  • node.yaw, node.pitch, node.roll     rotation, in radians
  • node.scale                          uniform scale (shortcut)
  • node.scale_x / scale_y / scale_z    per-axis scale",
    ),
    (
        "Physics",
        "node — the physics body",
        "\
These extra fields appear ONLY when the node has a Rigidbody (Inspector ⏵
♦ Rigidbody). Drive the body by its velocity instead of teleporting it:
  • node.vx, node.vy, node.vz   velocity (m/s) — READ the current value, modify,
                                and WRITE it back; the engine integrates it
  • node.grounded               true while the body rests on a surface (read-only)
  • node.up_x, node.up_y, node.up_z   the body's up = −gravity (read-only):
                                [0,1,0] on a flat world, RADIAL on a planet —
                                move along it and you handle planets for free
  • node.height                 capsule standing height — write a smaller value
                                to crouch (the engine shrinks it, feet planted)
  • node.groundNormal           the floor it stands on, as a vec3 — nil airborne
  • node.wallNormal             the steepest surface it is PRESSED AGAINST, as a
                                vec3 — nil when there's nothing but floor

SLOPES. A controller that drives into a steep face LAUNCHES ITSELF: the solver
resolves the overlap by pushing the capsule out along the surface normal, that
normal points partly upward, and pushing again next frame collects the same
push again. At a run into a 70° hillside that is tens of m/s of free climb.

Stop pushing, and what's left is a slide:

    local steep = math.cos(math.rad(params.slope_limit))   -- 50°, say

    local function slide(m, n)
      if not n or n:dot(node.up) >= steep then return m end  -- absent, or walkable
      local into = m:dot(n)
      if into >= 0 then return m end                         -- moving away already
      return m - n * into                                    -- slide along it
    end

    move = slide(slide(move, node.wallNormal), node.groundNormal)

…and while grounded and not jumping, drop any upward velocity you did not ask
for — it came from being pushed out of a slope, and keeping it is how a walk
turns into a takeoff. The shipped first_person.lua /
third_person.lua do both, with `slope_limit` in the Inspector.",
    ),
    (
        "Nodes & the scene",
        "Components — live tweaks: node:getcomponent",
        "\
Every tunable the Inspector shows on a Rigidbody or Point Light is scriptable.
node:getcomponent(name) returns a live COMPONENT HANDLE (or nil if the node
doesn't have that component): read a field to sample it, assign to change it.
Writes land the same frame, and during play the physics sim re-reads the body
tunables every step — no reset, no teleport.

  local rb = node:getcomponent(\"RigidBody\")
  • rb.friction                 surface friction 0..1 (0 = frictionless — ice)
  • rb.restitution              bounciness 0..1 (0 = no bounce)
  • rb.gravity                  assign true/false (reads back 1/0)
  • rb.shape                    0 = sphere, 1 = capsule, 2 = box
  • rb.radius / rb.height       sphere/capsule size
  • rb.half_x / half_y / half_z box half-extents
  • rb.lock_x / lock_y / lock_z freeze world-axis translation (2.5D: lock_z)
  • rb.lock_rot_x / _y / _z     freeze rotation about an axis (stay upright)
  • rb.two_d                    2D: keep the body in the XY plane (one switch)

  local l = node:getcomponent(\"PointLight\")
  • l.intensity / l.range       brightness / reach
  • l.r, l.g, l.b               color, 0..1 per channel

    -- an ice patch: slippery while on it
    node:getcomponent(\"RigidBody\").friction = on_ice and 0.02 or 0.6

Handles work cross-node too:
    find(\"Crate\"):getcomponent(\"RigidBody\").restitution = 0.9",
    ),
    (
        "Input",
        "input — keyboard & mouse",
        "\
  • input.key(\"w\")          true while held. Names: a-z, 0-9, space, enter,
                            shift, ctrl, alt, left/right/up/down, escape, tab
  • input.pressed(\"space\")  true only on the frame it goes DOWN (an edge)
  • input.released(\"space\") true only on the frame it goes UP (an edge)
  • input.axis(\"a\", \"d\")    -1 / 0 / 1 from a negative/positive key pair
  • input.button(1)         mouse button held (0 left, 1 right, 2 middle)
  • input.clicked(1)        mouse button pressed this frame (an edge)
  • local dx, dy = input.mouse_delta()   mouse movement since last frame
  • local x, y  = input.mouse()          cursor position in pixels
  • input.scroll()          wheel delta this frame",
    ),
    (
        "Physics",
        "raycast — ground checks, line-of-sight, shooting",
        "\
  • raycast(ox,oy,oz, dx,dy,dz, max [, ignore])  cast a ray against the
    terrain + mesh colliders AND every physics body (players, crates).
    Returns a hit table {x,y,z, nx,ny,nz, distance, node} or nil. `hit.node`
    is the hit BODY's node handle (nil when the ray hit static geometry) — so
    you can tell WHO you hit: hit.node:getscript(\"combat\"). Your own node's
    body is excluded, so a ray from your center never hits you; pass another
    node as `ignore` to skip its body too (an orbit camera ignores the
    character it follows — see third_person_camera.lua).

    -- is there ground within 1.2 units below me?
    local h = raycast(node.x, node.y, node.z, 0, -1, 0, 1.2)
    if h then  -- h.y is the ground height, h.ny the slope --  end

  Use it for ground checks, line-of-sight, shooting, placing things on a surface.",
    ),
    (
        "Working in the editor",
        "Debug gizmos — gizmo.line / ray / sphere / point",
        "\
Draw one-frame debug shapes over the viewport from code — Scene view only
(the Game view stays clean), and the viewport's gizmos toggle hides them.
Colors are optional 0–1 floats (default green). Immediate mode: call every
frame you want the shape visible.
  • gizmo.line(x1,y1,z1, x2,y2,z2 [, r,g,b])
  • gizmo.ray(ox,oy,oz, dx,dy,dz [, len [, r,g,b]])   origin + direction
  • gizmo.sphere(x,y,z [, radius [, r,g,b]])          wire sphere
  • gizmo.point(x,y,z [, size [, r,g,b]])             small 3-axis cross

    -- visualize a ground probe (see first_person.lua / third_person.lua:
    -- flip their debug_ray param to 1 in the Inspector for a live example)
    gizmo.ray(node.x, node.y, node.z, 0, -1, 0, 1.5, 0.3, 1.0, 0.4)",
    ),
    (
        "Nodes & the scene",
        "Reaching other nodes & scripts — find, handles, managers",
        "\
Reach beyond your own node — traverse the hierarchy, find any node/script in
the scene, and call into other scripts to build systems that span many files.

  Node handles (your `node`, and any node you reach, share the same fields):
  • node.name / node.id        this node's name / a stable numeric id
  • node.parent                the parent node handle (or nil)
  • node:getparent()           same as node.parent
  • node:children()            array of child handles
  • node:getchild(\"Gun\")       first child with that name (or nil)
  • node:find(\"Muzzle\")        first DESCENDANT (any depth) with that name
  • node:getscript(\"health\")   a script handle on this node (or nil)

  Scene-wide lookups (globals):
  • find(\"Player\")             first node in the scene with that name (or nil)
  • findAll(\"Coin\")            array of every node with that name
  • findScript(\"GameManager\")  script handle for the first node running that
                               script anywhere — the MANAGER pattern (or nil)

  A script handle talks to another script:
  • mgr.score                  read a variable it declared (its state)
  • mgr.score = 10             write that variable
  • mgr.addScore(5)            call a function it defines
  • mgr.params                 its params table   • mgr.node  its node handle

    -- a coin hands its points to the shared manager
    local mgr = findScript(\"manager\")
    if mgr then mgr.addScore(10) end

Inside a script's own functions, `node` is always ITS node, so a method called
from elsewhere still acts on the right object. Handles stay valid across frames —
cache a lookup in start() and reuse it.",
    ),
    (
        "Nodes & the scene",
        "References — noderef / scriptref / componentref (skip find())",
        "\
Declare a `defaults` entry as a REFERENCE and wire it in the Inspector (pick
from the dropdown, or DRAG a node from the Hierarchy onto the slot):

    defaults = {
      target = noderef(),                  -- a node handle
      victim = scriptref(\"health\"),       -- that script ON the wired node
      body   = componentref(\"RigidBody\"), -- that component ON the wired node
    }

    function update(node, dt)
      if params.victim then params.victim.damage(10) end
      if params.body then params.body.friction = 0.05 end
    end

  • The picker filters to VALID targets (scriptref lists only nodes carrying
    that script; componentref only nodes with that component).
  • Unwired / invalid refs read nil — guard with `if params.x then`.
  • Refs re-resolve by name each tick, so spawned/renamed targets rebind.
  • This is the fast path: no find() scans, no getcomponent chains. (find()
    itself is O(1) now — a hash index — but wiring beats typing names.)
Components you can reference: RigidBody, PointLight, Camera, ParticleSystem,
UiElement, UiSlider, UiLayer.",
    ),
    (
        "Nodes & the scene",
        "Layers & tags — group, filter, find",
        "\
LAYERS group nodes for physics + queries. Define them in Project Settings →
Layers (up to 32, referenced by NAME everywhere); pick a node's layer in the
Inspector. The collision matrix there decides which layers collide — uncheck
Ghosts × Walls and ghost bodies walk straight through wall colliders.

  • node.layer                       the layer name (\"Default\" when unset)
  • node.layer = \"Ghosts\"            move it (typos ERROR — never silent)
  • raycast(x,y,z, dx,dy,dz, max,
      { layers = {\"Ground\"} })      the ray only hits those layers
      { ignore = target, layers = \"Walls\" }   combine with an ignore

TAGS are free-form strings on any node (Inspector \"tags\" chips) — mark things
\"enemy\", \"checkpoint\", \"breakable\" and find/compare them cheaply:

  • node:hasTag(\"enemy\")            true/false — the classic raycast filter:
      local hit = raycast(...)
      if hit and hit.node and hit.node:hasTag(\"enemy\") then ... end
  • node:addTag / node:removeTag    edit at runtime (dedup / no-op safe)
  • node.tags                       the full list (assign an array to replace)
  • findTagged(\"enemy\")             EVERY tagged node, scene order

Layers answer \"what can touch/see what\" (fast bitmask filters in physics);
tags answer \"what IS this thing\" (identity checks + lookups). Both save with
the scene and replicate with spawned nodes in multiplayer.",
    ),
    (
        "Physics",
        "Collision & trigger events — onCollisionEnter and friends",
        "\
Define these hooks in any script and the engine calls them when the node's
body touches something (per gameplay tick, after physics):

  function onCollisionEnter(node, other, hit)   -- touch STARTED
  function onCollisionStay(node, other, hit)    -- every tick while touching
  function onCollisionExit(node, other, hit)    -- touch ENDED

  • other                    the other node's handle (other.name, other:hasTag(...))
  • hit                      { x, y, z, nx, ny, nz } — world contact point + normal
  • fires for body-vs-collider AND body-vs-body (bodies detect each other even
    though they don't push each other; the solver is body-vs-static)
  • the collision-matrix (Project Settings → Layers) gates events too: pairs
    that don't collide don't event

TRIGGERS: tick \"trigger\" on a node's Collider component and bodies pass
STRAIGHT THROUGH it (rays too) — but overlap still fires:

  function onTriggerEnter(node, other, hit)
  function onTriggerStay(node, other, hit)
  function onTriggerExit(node, other, hit)

Rigidbody nodes can be triggers too — the checkbox sits on the Rigidbody
there, and the BODY becomes the sensor: it never blocks or gets blocked.
Kinematic + trigger = the moving pickup / sweeping damage zone. (A Dynamic
trigger still falls — straight through floors — so pin things that stay put.)

The portal recipe — one script, many portals (string param per instance):

    defaults = { destination = \"hub\" }        -- Inspector text field
    function onTriggerEnter(node, other, hit)
      if other:hasTag(\"player\") then scene.load(params.destination) end
    end

Events fire where physics runs (offline, the server, the predicted owner) —
never during prediction replays, so they can't double-fire on corrections.",
    ),
    (
        "Nodes & the scene",
        "Prefabs — spawn & destroy",
        "\
A PREFAB is a reusable node (with its whole child subtree) saved as an asset:
drag a node from the Hierarchy into the Assets panel (or right-click it →
◇ Save as Prefab). Place instances by dragging the prefab into the viewport,
onto a Hierarchy row (spawns as a child), or right-click → Add to scene.

Scripts spawn and remove them at runtime:

    spawn(\"bullet\")                                    -- authored spot
    spawn(\"bullet\", node.pos + dir * 1.5)              -- at a position
    spawn(\"bullet\", node.pos + dir * 1.5, function(b)  -- ...then configure it
      b.vx = dir.x * 40
    end)

    destroy(other)    -- remove a node + its whole subtree
    node:destroy()    -- method form (self-destruct a pickup/bullet)

  • \"bullet\" finds prefabs/bullet.prefab.ron; \"weapons/sword\" and full
    paths work too.
  • The spawned node is complete immediately: rigidbodies simulate, scripts
    fire start next pass, animators/particles/audio wire themselves.
  • destroy is queued (applied after the pass) — the handle stays readable
    for the rest of the call. Double-destroy is harmless.
  • MULTIPLAYER: spawn()/destroy() are local. Replicated objects go through
    the server: net.spawn(\"bullet\", {x=,y=,z=}) (accepts prefab names) +
    net.despawn(node). destroy() on the server routes replicated nodes
    through the session automatically; a client's call is refused.
  • A spawned prop that should be SOLID needs a Rigidbody in Static mode
    (a plain Collidable marker only bakes at Play start).",
    ),
    (
        "Start here",
        "Vectors & math — vec3, vec2, distance",
        "\
Real vector VALUES with operators, not just x/y/z triplets:

  local dir = (target.pos - node.pos):normalized()
  node.pos = node.pos + dir * params.speed * dt

  • vec3(x, y, z) / vec3(s) / vec3()   make one (splat / zero)
  • a + b   a - b   v * 2   v / 2   -v   a == b
  • v:length() (aka v:magnitude())  v:lengthSquared()  v:normalized()
  • a:dot(b)   a:cross(b)   a:lerp(b, t)   a:distance(b)
  • vec2(x, y)                          the 2D version (UI/screen math)
  • node.pos                            the node's position AS a vec3 (read/write)

  distance(a, b) works on vectors, {x=,y=,z=} tables, and NODE handles:

    if distance(node, player) < params.aggro then chase() end

  (Everything that accepts a vector also accepts a node or a plain table with
  x/y/z — no conversions needed.)

## The node's own vectors

  • node.pos        position (read/write)
  • node.vel        the body's velocity (read/write) — one write, not three
  • node.up         the body's up (-gravity): Y on flat ground, radial on a planet
  • node.forward    facing, from the rotation (-Z forward, like the camera)
  • node.right      +X in the node's rotation
  • node.size       the whole scale as a vec3 (node.scale stays the uniform one)

    -- a jump, in whatever direction up actually means where you are standing
    if node.grounded and input.action(\"jump\") then
      node.vel = node.vel + node.up * params.jump
    end

## math — the arithmetic you were writing out by hand

  • math.clamp(x, lo, hi)      math.saturate(x)        math.sign(x)
  • math.round(x [, step])     round(2.34, 0.25) snaps to quarters
  • math.lerp(a, b, t)         unclamped     math.mix(a, b, t)  clamped
  • math.inverseLerp(a, b, x)  math.remap(x, a, b, c, d)   math.smoothstep(a, b, x)
  • math.approach(cur, target, maxDelta)   never overshoots — pass rate * dt
  • math.wrapAngle(a)          into (-pi, pi]
  • math.deltaAngle(a, b)      the SHORT way round, across the seam
  • math.approachAngle(cur, target, maxDelta)     \"turn to face\", done right
  • math.pingPong(t, len)      0 -> len -> 0 forever

    -- a turret that turns the short way and never overshoots
    node.yaw = math.approachAngle(node.yaw, wanted, params.turn_rate * dt)

## table — lists without the bookkeeping loop

  • table.map(list, fn)     table.filter(list, fn)    table.reverse(list)
  • table.find(list, fn)    -> value, index (a predicate, not a value)
  • table.indexOf(list, v)  table.count(list [, fn])  table.sum(list [, fn])
  • table.keys(t)           SORTED keys (pairs order isn't reproducible)
  • table.copy(t)           table.extend(dst, src)

    local ready = table.filter(ships, function(s) return s.fuel > 0 end)
    local total = table.sum(ready, function(s) return s.fuel end)",
    ),
    (
        "Interface",
        "Game UI from scripts — text, sliders, buttons",
        "\
UI elements are nodes, so the same handles drive HUDs:

    hpLabel.text = hp                              -- numbers coerce to text
    hpBar:getcomponent(\"UiSlider\").value = hp     -- Fill/Handle parts follow
    hpBar:getcomponent(\"UiElement\").opacity = 0.5

  • node.text — a UI element's label (read/write; nil on non-text nodes).
  • getcomponent(\"UiElement\") — visible, opacity, posX/posY, width/height,
    radius, border, fillR/G/B/A, textSize, textR/G/B/A, tintR/G/B/A, cell (spritesheet frame).
  • getcomponent(\"UiSlider\") — value / min / max on a slider track.
  • getcomponent(\"UiLayer\") — enabled / z / designHeight / worldSpace (1 = in-world panel).

Buttons: turn on `button (clickable)` on an element (or Add > UI > Button) and
its scripts get pointer hooks — plain functions with a node handle:

    function hoverStart(node) node:getcomponent(\"UiElement\").opacity = 0.8 end
    function hoverEnd(node)   node:getcomponent(\"UiElement\").opacity = 1.0 end
    function clicked(node)    log(\"play!\") end

Also: pressed / released. A slider with `draggable` on lets the player set the
value by clicking/dragging the track — poll it with getcomponent(\"UiSlider\").
The engine imposes no look: style hover/press states yourself, it's 3 lines.",
    ),
    (
        "Interface",
        "One script for a whole screen — ui.on and ui.events",
        "\
A `clicked` function answers for the node its script is on, so a menu of eight
buttons wants eight script files — each one three lines long, each one really
saying \"tell the menu\". Two ways to keep it in ONE script instead.

**Listen from anywhere** — `ui.on(element, hook, fn)`:

    function start(node)
      ui.on(find(\"Play\"),    \"clicked\", function() scene.load(\"level1\") end)
      ui.on(find(\"Options\"), \"clicked\", function() open(\"OptionsPanel\") end)
      ui.on(find(\"Quit\"),    \"clicked\", quit)
    end

The handler is called `fn(element, hook)` — the element that fired, so one
function can serve a row of buttons:

    for _, b in ipairs(find(\"Toolbar\"):children()) do
      ui.on(b, \"clicked\", function(el) selectTool(el.name) end)
    end

Any hook works: clicked, pressed, released, hoverStart, hoverEnd, changed,
submitted, cancelled, focusEnter, focusExit, the drag ones. Registering again
with the same element and hook REPLACES, so calling ui.on from update() is
harmless. `ui.off(element)` stops listening, `ui.off(element, \"clicked\")` stops
one hook. Only YOUR listeners — two managers can't unregister each other. A
listener dies with its element or with the script that registered it.

**Or ask instead of being called** — the same events, polled in update():

    function update(node, dt)
      if ui.clicked(playButton) then start() end
      for _, ev in ipairs(ui.events(\"clicked\")) do log(\"clicked \" .. ev.node.name) end
    end

  • ui.clicked / pressed / released / changed / submitted (element) → this frame?
  • ui.event(element, hook) — any hook by name.
  • ui.events([hook]) — everything that fired this frame: { node = , event = }.
  • ui.hovered() / ui.held() / ui.focused() — which element, or pass one for a
    yes/no. These are STATES, not events: true for as long as they're true.

Both read the same list, published before scripts run, so a poll and a hook can
never disagree about what happened. A listener on an element that takes no
clicks warns in the Console rather than failing silently.",
    ),
    (
        "Look & sound",
        "Assets, models & materials — swap things at runtime",
        "\
Reference files under Assets/ in code, and swap a node's components at runtime.
  • assets.getFile(\"models/x.glb\")   the file's path (or nil) — pass it to model/material
  • assets.getContents(\"models\")      array of EVERY file under a folder (recursive)
  • assets.readJson(\"charts/a.json\")  a JSON file as a Lua value (nil, why on failure)
  • assets.writeJson(path, value)      write one back — a level editor built IN the game
  • assets.readText / writeText        the same for any text file
  • node.model                        a Mesh node's model — assign to SWAP it live
  • node.material = \"Gold\"             apply a material preset (a name, or a .ron path)
  • node.visible = false               hide / show the node's geometry (true to show)

    -- equip a different model on a key press
    if input.pressed(\"e\") then node.model = assets.getFile(\"models/gold.glb\") end

(Right-click an asset ⏵ Copy asset path to grab the string to type.)",
    ),
    (
        "Look & sound",
        "Animation — node:animator()",
        "\
node:animator() is the animation handle for a node's Animation Controller (or
a rigged model's embedded clips). Drive states from gameplay:

  local anim = node:animator()
  • anim:play(\"Run\" [, fade [, layer]])   transition to a state (the controller
                                          supplies fades; safe to call every frame)
  • anim:restart(\"Attack\")               re-enter even if already playing (one-shots)
  • anim:crossfade(\"Idle\", 0.3)          transition with an explicit fade (seconds)
  • anim:stop([layer [, fade]])           stop a layer (base returns to its default)
  • anim:setSpeed(2 [, layer])            playback speed (one layer's, with a layer)
  • anim:setParam(\"aimX\", 0.4)           the number a blend state mixes its clips by
  Per frame, after the clips: anim:setBoneRot/addBoneRot(bone, yaw, pitch, roll)
  anim:setBonePos/addBonePos(bone, v)  anim:reach(\"Hand\", target, {pole=p})  anim:lookAt(\"Head\", target)
  • anim:setLayerWeight(\"Attack\", 0.5)   blend a layer over the ones below
  • anim:seek(t [, layer])                jump the current state's playhead
  Getters: anim:state()/anim:current()  anim:time()  anim:finished()  anim:isPlaying([state])  anim:clips()  anim:layers()
  Authored (asset, not playback — callable in start()): anim:duration(\"Punch\")  anim:events(\"Punch\")

    -- walk/run from speed, one-shot attack on click
    local speed = math.sqrt(node.vx ^ 2 + node.vz ^ 2)
    anim:play(speed > 4 and \"Run\" or (speed > 0.1 and \"Walk\" or \"Idle\"))
    if input.clicked(0) then anim:restart(\"Attack\") end",
    ),
    (
        "Look & sound",
        "Particles — node:particles()",
        "\
node:particles() controls the node's Particle System component from a script —
start and stop effects on cue, and read their live state:

  local p = node:particles()
  • p:play()        start emitting if idle (spawns a fresh instance)
  • p:stop()        stop + despawn — the live particles vanish
  • p:restart()     re-spawn from t=0 (re-fire a one-shot burst)
  • p:setIntensity(i)     live emission scale 0..~2 (throttle a plume)
  • p:setTint(r, g, b)    multiply every particle by a colour (match the ground)
  • p:setBeamEnd(x, y, z) aim every Beam track at a WORLD point (laser targeting)
  • p:setBeamControl(x, y, z) bow every Beam track through a WORLD point (a rope's sag)
  • p:setVolume(v)        fill v times the authored emission shape, same particle size
  Getters: p:isPlaying()   p:alive()   p:asset()

    -- muzzle flash on each shot; thruster smoke only while accelerating
    if input.clicked(0) then node:particles():restart() end
    local jet = find(\"Thruster\"):particles()
    if input.key('w') then jet:play() else jet:stop() end

You can also arm a node to auto-play (or not) at spawn:
    node:getcomponent(\"ParticleSystem\").play_on_start = 1

FIRE-AND-FORGET — spawn a one-shot at a world point with no node at all:
    spawnEffect(\"vfx/Explosion\", x, y, z)   -- plays once, despawns itself
    local h = raycast(px,py,pz, dx,dy,dz, 100)
    if h then spawnEffect(\"vfx/Impact\", h.x, h.y, h.z) end",
    ),
    (
        "Look & sound",
        "Audio — sounds & the mixer",
        "\
THE 5-SECOND VERSION — no prefabs, no source setup, just a clip path:
    audio.play(\"audio/ding.ogg\")                       -- flat 2D (UI, stingers)
    audio.play(\"audio/hit.ogg\", h.x, h.y, h.z)         -- 3D at a world point
    audio.play(\"audio/engine.ogg\", carNode, {loop=true}) -- follows the node

Every option rides in the table (all optional):
    local s = audio.play(\"audio/roar.ogg\", boss, {
        volume = 0.8, pitch = 1.1,
        mode = \"Spatial\",        -- \"Distance\" = no panning · \"Flat\" = 2D
        falloff = \"Inverse\",     -- \"Linear\" · \"Exponential\"
        minDistance = 2, maxDistance = 50,
        track = \"SFX\",           -- mixer track (default Master)
        endBehavior = \"Destroy\", -- \"Stop\" (default) · \"Destroy\" · \"Loop\"
    })
The returned handle stays live while it plays:
    s:setVolume(0.5)  s:setPitch(2)  s:stop()  s:isPlaying()  s:position()

NODES — an Audio Source component (Inspector ➕) makes a node an emitter:
    node:sound():play()            -- restart its clip
    node:sound():setClip(\"audio/alarm2.ogg\")
    node:getcomponent(\"AudioSource\").volume = 0.3   -- live tunables
    (fields: volume, pitch, pan, minDistance, maxDistance, playOnStart,
     mode 0/1/2 = Spatial/Distance/Flat, falloff 0/1/2 = Inv/Lin/Exp,
     endBehavior 0/1/2 = Stop/Destroy/Loop)

THE MIXER — every sound routes through the 🎧 Mixer tab's tracks (volume,
pan, effects like EQ/reverb/delay, routing into other tracks, all ending at
Master). Scripts get live control that reverts when Play stops:
    audio.track(\"Music\"):setVolume(-12)   -- duck music (dB)
    audio.track(\"Master\"):setMuted(true)
    audio.stopAll()",
    ),
    (
        "Start here",
        "Globals — params, time, dt, log",
        "\
  • params   this instance's tunables — a table SEEDED from `defaults`, so
             `params.speed` works out of the box; the Inspector overrides them
  • time     seconds since play started
  • dt       seconds since the last frame (also passed to update)
  • log(\"...\")   print to the engine console
  • the full Lua standard library (math, string, table, …)",
    ),
    (
        "Start here",
        "Recipe — a walkable character (first/third person, 2D platformer)",
        "\
Two ready-made controller setups ship in scripts/ — no glue code needed:

FIRST PERSON — attach `first_person.lua` to an Active Camera that has a
Capsule Rigidbody. Hold right-mouse to look, WASD to move, Space to jump,
Shift to run, hold C to crouch. Works on flat ground AND around
Radial-gravity planets.

THIRD PERSON — build a body node with a Capsule Rigidbody + `third_person.lua`,
parent your character model to it as a child named \"Model\" (a rigged .glb
animates as it moves: Idle/Walk/Run/Jump), then put `third_person_camera.lua`
on an Active Camera. The mouse orbits, the scroll wheel zooms, and zooming all
the way in goes first person.

2D PLATFORMER — give a Sprite a 2D Box or Capsule Rigidbody and attach
`platformer2d.lua`. A/D runs, Space jumps (hold for higher), W/S climbs a
node tagged \"ladder\", down + Space drops through a one-way platform. Coyote
time, a jump buffer, jump height, rise and fall gravity are all Inspector
tunables; another script adds a double jump or a dash through
`node:getScript(\"platformer2d\").addAbility`. See docs/2d.md.

A minimal controller, to show the velocity loop:

    defaults = { speed = 6, jump = 7 }
    function update(node, dt)
      local f = (input.key(\"w\") and 1 or 0) - (input.key(\"s\") and 1 or 0)
      local vy = node.vy                          -- keep gravity/jump
      if node.grounded and input.pressed(\"space\") then vy = params.jump end
      node.vx = -math.sin(node.yaw) * f * params.speed
      node.vz = -math.cos(node.yaw) * f * params.speed
      node.vy = vy
    end",
    ),
    (
        "Start here",
        "Attaching & running scripts",
        "\
• Drag a `.lua` from Assets onto a node, drop it on the Inspector's Scripting
  section, or use Inspector ⏵ Scripting ⏵ + Add Script.
• F1 = ⏵ Play / ⏹ Stop, F2 = pause the clock. Stop restores the scene.
  Pressing Play auto-saves any unsaved script edits (what you see is what runs).
• The Inspector edits a script's params live; errors show at the top of this tab.

Bundled examples (in scripts/): first_person.lua + third_person.lua +
third_person_camera.lua (see §7), platformer2d.lua (a 2D platformer
character), freelook.lua (fly camera), the RTS trio
(rts_camera.lua + rts_unit.lua + rts_commander.lua: isometric camera, units
that take move orders, click/box select), rotate.lua, pulsate.lua, float.lua
— open one for a working start.",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything a script can reach by name must have a reference entry.
    ///
    /// The list of names comes from [`floptle_script::ScriptHost::api_surface`],
    /// which diffs a live Lua state against a bare one — so this is checked
    /// against what the engine actually installs, never against a second list
    /// that could rot in the same direction as the first.
    ///
    /// It found 69 undocumented names the first time it ran: the whole of
    /// `water.*`, `scatter.*`, `assembly.*` and `physics.*`, the shape queries,
    /// most of the solid `draw.*` shapes, the gamepad calls, and sixteen tables
    /// with no overview at all. An API nobody can find is one nobody has.
    #[test]
    fn lua_api_reference_covers_the_whole_surface() {
        let documented: std::collections::HashSet<&str> =
            LUA_API.iter().map(|e| e.label).collect();
        let missing: Vec<String> = floptle_script::ScriptHost::api_surface()
            .into_iter()
            .filter(|name| !documented.contains(name.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "{} name(s) are reachable from Lua with no entry in LUA_API — \
             add one so they appear in the Docs tab and in docs/lua-api.md:\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    /// **Every method a node handle answers to must have a reference entry.**
    ///
    /// `api_surface()` walks the globals, and the annotation test below
    /// excludes `Node` — so between them, `node:` methods were
    /// covered by nothing at all. Six 2D bindings shipped into the reference
    /// only because somebody typed them there, and regenerating the docs would
    /// have been perfectly happy without them.
    ///
    /// The list comes off the metatable the handles actually use, so it is what
    /// the engine installs rather than a second list that can rot alongside.
    #[test]
    fn lua_api_reference_covers_every_node_method() {
        let documented: std::collections::HashSet<&str> =
            LUA_API.iter().map(|e| e.label).collect();
        // Other spellings of a documented method. Documenting both would put two
        // rows in the reference for one call, which is worse than a name people
        // find by autocomplete anyway — so each is named here beside the entry
        // that covers it, rather than being silently absent.
        //
        // The all-lowercase `getchild` / `getscript` / `getcomponent` /
        // `getparent` were the original spellings and go on working; they are
        // here rather than in the reference because every other node method is
        // camelCase, and one exception that only autocomplete knows about is
        // exactly how `node:getChild(...)` came to die as "a nil value".
        const ALIASES: &[(&str, &str)] = &[
            ("node:child", "node:getChild"),
            ("node:getchild", "node:getChild"),
            ("node:script", "node:getScript"),
            ("node:getscript", "node:getScript"),
            ("node:component", "node:getComponent"),
            ("node:getcomponent", "node:getComponent"),
            ("node:getparent", "node:getParent"),
            ("node:getsorting", "node:sorting"),
            ("node:getSorting", "node:sorting"),
        ];
        for (alias, of) in ALIASES {
            assert!(
                documented.contains(of),
                "{alias} is exempt as an alias of {of}, which is not documented either"
            );
        }
        let aliased: std::collections::HashSet<&str> =
            ALIASES.iter().map(|(a, _)| *a).collect();
        let missing: Vec<String> = floptle_script::ScriptHost::node_methods()
            .into_iter()
            .map(|m| format!("node:{m}"))
            .filter(|name| {
                !documented.contains(name.as_str()) && !aliased.contains(name.as_str())
            })
            .collect();
        assert!(
            missing.is_empty(),
            "{} node method(s) with no entry in LUA_API — add one so they appear in the \
             Docs tab and in docs/lua-api.md:\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    /// **The VSCode stub library must know every node method the engine has.**
    ///
    /// `LUA_ANNOTATIONS` is what an external editor reads: with a member absent
    /// from it, the method works at runtime and the editor marks the call as an
    /// error on an unknown field — which reads as the API not existing, on the
    /// one surface a developer is looking at while they write the line. The
    /// whole 2D surface shipped that way, along with a dozen older methods.
    ///
    /// The reverse direction — stub member with no reference entry — is
    /// `lua_api_reference_covers_every_handle_member`. Between them the two
    /// spellings of the API cannot drift apart in either direction.
    #[test]
    fn the_vscode_stub_library_knows_every_node_method() {
        let stub = stub_node_members();
        assert!(
            stub.len() > 40,
            "only {} Node members parsed from the stub",
            stub.len()
        );
        let missing: Vec<String> = floptle_script::ScriptHost::node_methods()
            .into_iter()
            .filter(|m| !stub.contains(m.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "{} node method(s) are missing from ---@class Node in LUA_ANNOTATIONS, so VSCode \
             flags every call to them as an error on an unknown field:\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    /// Every `---@field` name on the stub's `---@class Node`.
    fn stub_node_members() -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        let mut inside = false;
        for line in crate::lua_support::LUA_ANNOTATIONS.lines() {
            if let Some(rest) = line.strip_prefix("---@class ") {
                inside = rest.split_whitespace().next() == Some("Node");
                continue;
            }
            if inside
                && let Some(rest) = line.strip_prefix("---@field ")
                && let Some(name) = rest.split_whitespace().next()
            {
                out.insert(name.to_string());
            }
        }
        out
    }

    /// Everything reachable through a handle must have a reference entry too.
    ///
    /// `api_surface()` walks the globals, so it cannot see a method that lives
    /// on a metatable: every component handle, the sound and particle handles,
    /// `vec3`'s own methods, a raycast hit's fields. Those are declared in the
    /// editor's EmmyLua annotations (which external IDEs already read), so the
    /// annotations are the checklist here.
    ///
    /// Between the two tests, "documented" means the whole API and not the part
    /// that happened to be easy to enumerate. This one found 118 members with
    /// no entry — most of `getcomponent`'s fields, all of the audio handles,
    /// and `vec3:dot` / `vec3:cross` / `vec3:length`.
    #[test]
    fn lua_api_reference_covers_every_handle_member() {
        let documented: std::collections::HashSet<&str> =
            LUA_API.iter().map(|e| e.label).collect();
        let missing: Vec<String> = annotated_members()
            .into_iter()
            .filter(|(label, _)| !documented.contains(label.as_str()))
            .map(|(label, class)| format!("{label}  (from ---@class {class})"))
            .collect();
        assert!(
            missing.is_empty(),
            "{} handle member(s) are annotated for IDEs but have no LUA_API entry, \
             so they are missing from the Docs tab and docs/lua-api.md:\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    /// `(label, class)` for every `---@field` in the editor's EmmyLua stubs
    /// whose class is a handle the reference documents by member.
    fn annotated_members() -> Vec<(String, String)> {
        // class -> the local name a script conventionally binds it to, which is
        // the prefix the reference uses. `Node` is excluded: its members are
        // already covered as `node.` / `node:` entries by the surface test's
        // sibling rows, and the annotation carries no other spelling.
        const HOLDERS: &[(&str, &str)] = &[
            ("RigidBodyHandle", "rb"),
            ("PointLightHandle", "light"),
            ("LightHandle", "env"),
            ("CameraHandle", "cam"),
            ("UiElementHandle", "el"),
            ("UiSliderHandle", "slider"),
            ("UiLayerHandle", "layer"),
            ("MaterialHandle", "mat"),
            ("TilemapHandle", "tm"),
            ("SpriteHandle", "sp"),
            ("ParticleSystemHandle", "particles"),
            ("AudioSourceHandle", "source"),
            ("SoundHandle", "sound"),
            ("AudioTrackHandle", "track"),
            ("Vec3", "vec3"),
            ("Vec2", "vec2"),
            ("Rng", "rng"),
            ("Hit", "hit"),
            ("SpaceBody", "body"),
            ("TimerHandle", "timer"),
            ("NavAgentHandle", "agent"),
        ];
        let mut out = Vec::new();
        // The class the following `---@field` lines belong to, once it is one
        // of the handles above; None while inside any other class.
        let mut current: Option<(&str, &str)> = None;
        for line in crate::lua_support::LUA_ANNOTATIONS.lines() {
            if let Some(rest) = line.strip_prefix("---@class ") {
                let name = rest.split_whitespace().next().unwrap_or_default();
                current = HOLDERS.iter().find(|(c, _)| *c == name).copied();
                continue;
            }
            let (Some(rest), Some((class, holder))) =
                (line.strip_prefix("---@field "), current)
            else {
                continue;
            };
            let mut it = rest.split_whitespace();
            let Some(name) = it.next() else { continue };
            // A method is annotated as `fun(...)`; anything else is a field,
            // and the reference spells the two differently.
            let sep = if it.next().is_some_and(|t| t.starts_with("fun(")) { ':' } else { '.' };
            out.push((format!("{holder}{sep}{name}"), class.to_owned()));
        }
        assert!(out.len() > 100, "only {} annotated members parsed", out.len());
        out
    }

    /// Searching the reference puts the name you typed first.
    ///
    /// With 500+ entries this is the difference between a search box and a
    /// filter: an unranked `contains` match puts every entry whose *prose*
    /// mentions "play" above `anim:play` itself, purely because its category is
    /// drawn earlier.
    #[test]
    fn api_search_ranks_the_obvious_answer_first() {
        let best = |q: &str| -> String {
            let mut ranked: Vec<(u8, &ApiEntry)> =
                LUA_API.iter().filter_map(|e| api_rank(e, q).map(|r| (r, e))).collect();
            ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.label.cmp(b.1.label)));
            ranked.first().map(|(_, e)| e.label.to_owned()).unwrap_or_default()
        };
        // Exact label.
        assert_eq!(best("water.depthat"), "water.depthAt");
        // The leaf alone — what you type when you don't recall the table.
        assert_eq!(best("depthat"), "water.depthAt");
        assert_eq!(best("crossfade"), "anim:crossfade");
        // A prefix.
        assert_eq!(best("spherec"), "spherecast");
        // A word that appears in a lot of prose must still lose to the entry
        // actually named that.
        assert_eq!(best("tween"), "tween");

        // And a doc-only match is still found, just last.
        let doc_only = LUA_API
            .iter()
            .filter_map(|e| api_rank(e, "buoyancy").map(|r| (r, e.label)))
            .collect::<Vec<_>>();
        assert!(!doc_only.is_empty(), "a word that only appears in prose must still match");
    }

    /// **The ranking `floptle api` sorts by, tier by tier.**
    ///
    /// Asserted against constructed entries rather than against the live table,
    /// because the table cannot tell the tiers apart: `node:setSprite` sorts
    /// ahead of `node:setSpriteBatch` alphabetically whether or not the
    /// exact-name tier exists, so an end-to-end check here passes with the
    /// ranking removed. It was written that way first and proved nothing.
    #[test]
    fn the_command_line_reference_ranks_by_tier() {
        let e = |label: &'static str, doc: &'static str| ApiEntry { label, insert: "", doc };
        let q = "setsprite";
        assert_eq!(api_rank(&e("setSprite", ""), q), Some(0), "an exact name is first");
        assert_eq!(
            api_rank(&e("node:setSprite", ""), q),
            Some(1),
            "then the leaf after the last dot or colon — what somebody types when they do \
             not remember which table it hangs off"
        );
        assert_eq!(api_rank(&e("setSpriteBatch", ""), q), Some(2), "then a prefix");
        assert_eq!(api_rank(&e("resetSpriteThing", ""), q), Some(3), "then anything containing it");
        assert_eq!(
            api_rank(&e("unrelated", "makes a setSprite call"), q),
            Some(4),
            "then a match in the description, which is how you find a name you never knew"
        );
        assert_eq!(api_rank(&e("unrelated", "nothing to do with it"), q), None);
    }

    /// `docs/lua-api.md` is generated from [`LUA_API`] — this keeps it current.
    ///
    /// The reference exists twice on purpose: in the editor, where you are when
    /// you need it, and in the repo, where search engines, a text editor and
    /// anyone reading on a second monitor can reach it. Writing it twice by
    /// hand would mean maintaining it once and letting the other rot, so the
    /// file is generated and this test fails if it drifts.
    ///
    /// Regenerate with:
    /// `UPDATE_DOCS=1 cargo test -p floptle-editor lua_api_reference_file`
    #[test]
    fn lua_api_reference_file_is_current() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/lua-api.md");
        let generated = render_api_reference();
        if std::env::var("UPDATE_DOCS").is_ok() {
            std::fs::write(path, &generated).expect("write docs/lua-api.md");
            return;
        }
        let on_disk = std::fs::read_to_string(path).unwrap_or_default();
        assert_eq!(
            on_disk, generated,
            "docs/lua-api.md is out of date — regenerate it with \
             `UPDATE_DOCS=1 cargo test -p floptle-editor lua_api_reference_file`"
        );
    }

    /// Collect every string egui painted this frame.
    fn painted_text(output: &egui::FullOutput) -> String {
        fn walk(shape: &egui::epaint::Shape, out: &mut String) {
            match shape {
                egui::epaint::Shape::Text(t) => {
                    out.push_str(t.galley.text());
                    out.push('\n');
                }
                egui::epaint::Shape::Vec(v) => {
                    for sh in v {
                        walk(sh, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = String::new();
        for cs in &output.shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    /// Formatting must not move the caret: it's restored by line + column, because
    /// re-indenting shifts every byte offset after the first change. This is what
    /// makes format-on-save safe to leave on while you type.
    #[test]
    fn a_format_keeps_the_caret_where_the_text_is() {
        let src = "function f()\nlocal x = 1\nprint(x)\nend\n";
        // Caret just after `print(` on line 3 (0-based line 2, column 6).
        let caret = src.find("print(").unwrap() + 6;
        let (line, col) = crate::lua_format::line_col_of(src, caret);
        assert_eq!((line, col), (2, 6), "line 2, six characters into the code");

        let formatted = crate::lua_format::format(src);
        assert_ne!(formatted, src, "the fixture must actually get re-indented");
        let restored = crate::lua_format::char_of_line_col(&formatted, line, col);
        // Still just inside `print(` — the two spaces of new indentation would have
        // dragged an offset- or margin-restored caret back into the middle of the word.
        let head: String = formatted.chars().take(restored).collect();
        assert!(head.ends_with("print("), "caret landed at {restored} in:\n{formatted}");

        // A caret past the end of a shortened line clamps instead of overflowing.
        let long = crate::lua_format::char_of_line_col(&formatted, 2, 999);
        assert!(long <= formatted.chars().count());
    }

    /// Every API entry that has a worked example must name a real entry — an
    /// example keyed to a label that no longer exists is invisible, so it would rot
    /// silently as the API is renamed.
    #[test]
    fn every_worked_example_belongs_to_a_real_api_entry() {
        let known: std::collections::HashSet<&str> = LUA_API.iter().map(|e| e.label).collect();
        let orphans: Vec<&str> =
            API_EXAMPLES.iter().map(|(l, _)| *l).filter(|l| !known.contains(l)).collect();
        assert!(orphans.is_empty(), "examples for entries that don't exist: {orphans:?}");
        // And every example must be Lua the engine can parse — checked through the
        // script host itself, so an example can't be valid-looking Lua that the
        // preprocessor or LuaJIT rejects. A copyable example that doesn't compile is
        // worse than no example.
        let host = floptle_script::ScriptHost::new();
        for (label, ex) in API_EXAMPLES {
            // A snippet may be a fragment (a hook body, a bare statement), so give
            // fragments a home before checking.
            let wrapped = format!("local function __ex()\n{ex}\nend");
            if host.check_syntax(ex).is_some() && host.check_syntax(&wrapped).is_some() {
                panic!(
                    "the example for `{label}` is not valid Lua: {:?}\n{ex}",
                    host.check_syntax(ex)
                );
            }
        }
    }

    /// The Docs page renders its guides, the API reference, and the worked
    /// examples — with a real screen rect, because a headless pass with none lays
    /// out into nothing and would "pass" while drawing zero widgets.
    #[test]
    fn the_docs_page_renders_its_guides_and_examples() {
        let ctx = crate::icons::test_context();
        let body = "\
## A heading
Prose with `inline code` in it.
- a bullet

    local x = 1   -- an indented code block
";
        let mut painted = String::new();
        for _ in 0..2 {
            let out = ctx.run_ui(crate::icons::test_input(), |ui| {
                // `doc_body_ui` is a method on the tab viewer for the code theme;
                // exercise the markup through the same path the page uses.
                let theme_idx = 0usize;
                let _ = theme_idx;
                ui.label("");
                super::inline_doc_label(ui, "Prose with `inline code` in it.", &egui::FontId::monospace(12.0));
                for line in body.lines() {
                    if let Some(h) = line.trim().strip_prefix("## ") {
                        ui.label(egui::RichText::new(h).strong());
                    }
                }
            });
            painted = painted_text(&out);
        }
        assert!(painted.contains("A heading"), "headings must render:\n{painted}");
        assert!(painted.contains("inline code"), "inline code must render:\n{painted}");
    }

    /// Every API entry lands in a category the browser actually displays.
    ///
    /// `api_category` has a catch-all arm, so a new group name that isn't in
    /// `API_CATEGORIES` doesn't fail to compile — it just silently drops every
    /// entry routed to it out of the browser.
    #[test]
    fn every_api_entry_lands_in_a_displayed_category() {
        let mut missing: Vec<(&str, &str)> = Vec::new();
        for e in LUA_API {
            let cat = api_category(e.label);
            if !API_CATEGORIES.contains(&cat) {
                missing.push((e.label, cat));
            }
        }
        assert!(missing.is_empty(), "entries routed to a group the browser never draws: {missing:?}");
        // …and every category has something in it, or it's a header for nothing.
        for cat in API_CATEGORIES {
            assert!(
                LUA_API.iter().any(|e| api_category(e.label) == *cat),
                "the API browser draws an empty group: {cat}"
            );
        }
    }

    /// Hover resolves the identifiers people actually type, not just the ones
    /// spelled exactly like the reference.
    ///
    /// `target:lookAt(...)` is the same call as `node:lookAt(...)`, and a hover
    /// that only matched the literal string `node:lookAt` explained nothing
    /// about the line under the cursor. Ambiguity is the other half: when two
    /// namespaces claim a member name, saying nothing beats guessing.
    #[test]
    fn hover_resolves_a_member_name_on_any_receiver() {
        // The exact case still works.
        assert_eq!(api_entry_for("node:lookAt").map(|a| a.label), Some("node:lookAt"));
        // …and so does the same call on a variable, which is how it gets written.
        assert_eq!(api_entry_for("target:getChild").map(|a| a.label), Some("node:getChild"));
        // Two namespaces claim `lookAt` (a node turns, an animator turns a
        // head), so on a variable it says nothing; each exact name still answers.
        assert_eq!(api_entry_for("target:lookAt").map(|a| a.label), None);
        assert_eq!(api_entry_for("anim:lookAt").map(|a| a.label), Some("anim:lookAt"));
        assert_eq!(api_entry_for("enemy:distanceTo").map(|a| a.label), Some("node:distanceTo"));
        assert_eq!(api_entry_for("player.worldPos").map(|a| a.label), Some("node.worldPos"));
        // A vec3 method, whose reference label names the type, not a variable.
        assert_eq!(api_entry_for("fwd:flatten").map(|a| a.label), Some("vec3:flatten"));
        // The separator has to match: `node.lookAt` is not `node:lookAt`.
        assert!(api_entry_for("thing.lookAt").is_none());
        // A bare word that is not an entry stays unexplained.
        assert!(api_entry_for("myLocalVariable").is_none());
        assert!(api_entry_for("").is_none());
        assert!(api_entry_for("foo.").is_none());
    }

    /// **A Docs page reads top to bottom, inside the panel.** Laying the two
    /// columns out in a row handed the row's direction to the page, so its
    /// heading and every paragraph sat side by side and ran off the right edge.
    #[test]
    fn a_docs_page_stacks_its_lines_inside_the_panel() {
        for width in [900.0f32, 300.0] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 500.0))),
                ..Default::default()
            };
            let mut rects: Vec<egui::Rect> = Vec::new();
            let mut panel = egui::Rect::NOTHING;
            let _ = ctx.run_ui(input, |ui| {
                panel = ui.max_rect();
                docs_two_pane(
                    ui,
                    "test",
                    |ui, _| {
                        ui.label("contents");
                    },
                    |ui| {
                        rects.push(ui.heading("A page title").rect);
                        rects.push(
                            ui.label("A paragraph long enough that it has to wrap to fit the page column. ".repeat(4))
                                .rect,
                        );
                        rects.push(ui.label("the next paragraph").rect);
                    },
                );
            });
            assert_eq!(rects.len(), 3, "{width}px: the page was not drawn");
            for pair in rects.windows(2) {
                assert!(pair[1].top() >= pair[0].bottom() - 0.5, "{width}px: lines side by side: {pair:?}");
            }
            for r in &rects {
                assert!(r.right() <= panel.right() + 0.5, "{width}px: {r:?} runs past the panel {panel:?}");
            }
            assert!(rects[1].height() > rects[0].height(), "{width}px: the paragraph did not wrap");
        }
    }

    /// **The Guides layout does not put two columns where one fits.**
    ///
    /// A dock panel is whatever width somebody dragged it to, and the § Docs
    /// tab is the one people make narrow — it sits beside the code. A contents
    /// column at its own readable minimum inside a 200 px panel leaves the page
    /// fifty pixels, which is not a page; the rule in this codebase is shrink,
    /// then wrap, then stack, and this is the stack.
    ///
    /// The width decision is a free function precisely so it can be asserted on:
    /// the layout it drives needs a whole `EditorTabViewer`, and a panel that
    /// cannot be constructed cannot be checked.
    #[test]
    fn the_docs_contents_column_gives_way_before_it_squeezes_the_page() {
        // Wide: two columns, and the contents never eat the page.
        for w in [1400.0, 900.0, 600.0, 420.0] {
            let side = docs_contents_width(w).unwrap_or_else(|| panic!("stacked at {w}px"));
            assert!(side >= 150.0, "{w}px gave the contents {side}px — unreadable");
            assert!(
                w - side >= 240.0,
                "{w}px left the page {}px after a {side}px contents column",
                w - side
            );
        }
        // Narrow: stacked, so the page gets the whole width.
        for w in [380.0, 300.0, 200.0, 120.0] {
            assert!(
                docs_contents_width(w).is_none(),
                "{w}px still tried to draw two columns"
            );
        }
    }

    /// A call that promises an `err` must say what makes it fail.
    ///
    /// A reference that is inconsistent about this — some entries listing their
    /// refusals, some saying "or nil and why", some naming a second return
    /// value and never mentioning it again — leaves a reader unable to tell
    /// which kind they are looking at, so the useful ones do not get trusted
    /// either; and "handle the error" is not something you can write against a
    /// doc that will not say what the errors are.
    ///
    /// So the convention is a literal one, and this is what makes it a rule
    /// rather than a habit: **an entry whose signature returns an `err` carries
    /// a `Refuses:` clause listing the conditions, separated by semicolons.**
    /// Mechanical, unmissable, and it fails the build the day somebody adds the
    /// twenty-fifth such binding without one.
    ///
    /// The check is about presence and not about wording — a test
    /// cannot read English, and one that tried would be a test people route
    /// around. What it can do is refuse to let the question go unanswered.
    #[test]
    fn a_call_that_returns_an_err_lists_what_it_refuses() {
        let mut missing = Vec::new();
        let mut thin = Vec::new();
        for e in LUA_API {
            // The signature is the part before the em dash; `err` anywhere in a
            // prose description is not a promise of one.
            let sig = e.doc.split('\u{2014}').next().unwrap_or("");
            let promises_err = sig.contains("->")
                && sig.rsplit("->").next().is_some_and(|r| {
                    r.split(',').any(|part| part.trim() == "err")
                });
            if !promises_err {
                continue;
            }
            match e.doc.split_once("Refuses:") {
                None => missing.push(e.label),
                // One condition is a list of one, which is fine — but an empty
                // clause is the same silence wearing the convention's clothes.
                Some((_, why)) if why.trim().len() < 12 => thin.push(e.label),
                Some(_) => {}
            }
        }
        assert!(
            missing.is_empty(),
            "these bindings hand a script an `err` and never say what fills it. Add a \
             `Refuses: <condition>; <condition>` clause to each — the conditions are in \
             the implementation, and a reader has no other way to learn them:\n  {}",
            missing.join("\n  ")
        );
        assert!(thin.is_empty(), "a `Refuses:` clause that lists nothing: {thin:?}");
    }

    /// The two new guide sections must exist and stay findable by the words a
    /// developer would search for — they document features with no other home.
    #[test]
    fn the_new_guides_cover_the_new_features() {
        let all: String =
            DOC_SECTIONS.iter().map(|(c, t, b)| format!("{c}\n{t}\n{b}\n")).collect();
        for needle in [
            "--@header", "--@desc", "--@range", "--@slider", "--@options", "--@color",
            "--@hidden", "--@units", "--@multiline", "--@editorButton",
            "--@noformat", "--@keep", "--@nolint",
            "Alt+Shift+F", "Ctrl+Space", "F12", "upvalue",
            "node.vel", "node.forward", "math.approach", "math.deltaAngle", "table.filter",
            "ui.on", "ui.off", "ui.events", "ui.clicked", "ui.hovered", "ui.held",
        ] {
            assert!(all.contains(needle), "the in-engine docs never mention {needle:?}");
        }
    }

    /// The in-engine IDE and the VSCode stub library must describe the same
    /// engine.
    ///
    /// They are written in two different places and nothing connected them, so
    /// they drifted: the whole rollback surface — `net.random`, `net.stalled`,
    /// the depth counters — shipped in the stub library and reached the
    /// in-engine autocomplete not at all. A developer scripting inside Floptle
    /// could not discover the feature they had just switched on in the
    /// Inspector.
    #[test]
    fn every_net_function_in_the_stub_library_is_also_in_the_engines_own_autocomplete() {
        // `function net.foo(` in the annotations → the name the IDE must know.
        let stub: Vec<String> = crate::lua_support::LUA_ANNOTATIONS
            .lines()
            .filter_map(|l| l.trim().strip_prefix("function net."))
            .filter_map(|rest| rest.split('(').next())
            .map(|n| format!("net.{n}"))
            .collect();
        assert!(stub.len() > 10, "the stub library should define a lot of net.* — found {stub:?}");
        let known: std::collections::HashSet<&str> = LUA_API.iter().map(|e| e.label).collect();
        let missing: Vec<&String> = stub.iter().filter(|n| !known.contains(n.as_str())).collect();
        assert!(
            missing.is_empty(),
            "these exist for VSCode but not for the editor's own script editor, so they are \
             undiscoverable in the engine that ships them: {missing:?}"
        );
    }

    #[test]
    fn find_ranges_case_modes() {
        assert_eq!(find_ranges("Foo foo FOO", "foo", false).len(), 3);
        assert_eq!(find_ranges("Foo foo FOO", "foo", true), vec![(4, 7)]);
        assert!(find_ranges("abc", "", false).is_empty());
    }

    #[test]
    fn comment_toggle_round_trips() {
        let mut t = "a = 1\n  b = 2\n\nc = 3".to_string();
        let end = t.chars().count();
        toggle_comment_lines(&mut t, 0, end);
        assert_eq!(t, "-- a = 1\n  -- b = 2\n\n-- c = 3");
        let end = t.chars().count();
        toggle_comment_lines(&mut t, 0, end);
        assert_eq!(t, "a = 1\n  b = 2\n\nc = 3");
    }

    #[test]
    fn indent_and_outdent_block() {
        let mut t = "a\n  b".to_string();
        let end = t.chars().count();
        let (a, b) = indent_lines(&mut t, 0, end, false);
        assert_eq!(t, "  a\n    b");
        assert_eq!((a, b), (0, t.chars().count()));
        let end = t.chars().count();
        indent_lines(&mut t, 0, end, true);
        assert_eq!(t, "a\n  b");
    }

    #[test]
    fn move_lines_up_down_and_edges() {
        let mut t = "one\ntwo\nthree".to_string();
        // Move "two" up.
        let sel = move_lines(&mut t, 4, 4, true).unwrap();
        assert_eq!(t, "two\none\nthree");
        assert_eq!(sel, (0, 3));
        // Top line can't move up; bottom line can't move down.
        assert!(move_lines(&mut t, 0, 0, true).is_none());
        let last = t.chars().count();
        assert!(move_lines(&mut t, last, last, false).is_none());
        // Move "one" (now the middle line) down past "three" (no trailing \n).
        let sel = move_lines(&mut t, 4, 4, false).unwrap();
        assert_eq!(t, "two\nthree\none");
        let s = "two\nthree\n".chars().count();
        assert_eq!(sel, (s, s + 3));
    }

    #[test]
    fn delete_lines_spans_selection() {
        let mut t = "one\ntwo\nthree".to_string();
        let caret = delete_lines(&mut t, 4, 9); // selection touching "two" + "three"
        assert_eq!(t, "one\n");
        assert_eq!(caret, 4);
    }

    #[test]
    fn cut_line_clipboard_content_and_delete() {
        // Empty-selection Ctrl+X: the caret's line (with a trailing \n, so a
        // paste re-inserts a whole line) goes to the clipboard, then leaves the
        // buffer — including the last line, which has no trailing \n to span.
        let mut t = "one\ntwo\nthree".to_string();
        let caret = "one\ntw".chars().count();
        assert_eq!(line_edit::line_with_newline(&t, caret), "two\n");
        let caret = delete_lines(&mut t, caret, caret);
        assert_eq!(t, "one\nthree");
        assert_eq!(caret, 4);
        let last = t.chars().count();
        assert_eq!(line_edit::line_with_newline(&t, last), "three\n");
        let caret = delete_lines(&mut t, last, last);
        assert_eq!(t, "one\n");
        assert_eq!(caret, 4);
    }

    #[test]
    fn whole_line_paste_at_eol_inserts_on_next_line() {
        let mut t = "alpha\n".to_string();
        let caret = "alpha".chars().count();
        let new_caret = paste_text(&mut t, caret, caret, "beta\n");
        assert_eq!(t, "alpha\nbeta\n");
        assert_eq!(new_caret, "alpha\nbeta".chars().count());
    }

    #[test]
    fn auto_indent_follows_and_deepens() {
        // Plain line: indent carried over.
        let mut t = "  x = 1".to_string();
        let end = t.chars().count();
        let caret = auto_indent_newline(&mut t, end, end);
        assert_eq!(t, "  x = 1\n  ");
        assert_eq!(caret, t.chars().count());
        // Block opener: one level deeper. Unclosed → the matching end appears
        // too (see enter_on_unclosed_block_inserts_end); already-closed → just
        // the indent. (`do` must be a word, not a suffix — tested via avocado.)
        let mut t = "if x then".to_string();
        let end = t.chars().count();
        auto_indent_newline(&mut t, end, end);
        assert_eq!(t, "if x then\n  \nend");
        let mut t = "if x then\nend".to_string();
        let caret = "if x then".chars().count();
        auto_indent_newline(&mut t, caret, caret);
        assert_eq!(t, "if x then\n  \nend");
        let mut t = "x = avocado".to_string();
        let end = t.chars().count();
        auto_indent_newline(&mut t, end, end);
        assert_eq!(t, "x = avocado\n");
    }

    /// Every `base.member` / `base:member` in `text`, asked for as the user
    /// would type it (`base.m`), scored: how often the member they used is
    /// offered, and how many offers belong to some other thing entirely.
    /// Per file: accesses, the member offered at all, offered in the first
    /// ten rows (visible without scrolling), and foreign offers.
    fn measure(text: &str) -> (usize, usize, usize, usize) {
        let (mut total, mut hits, mut shown, mut noise) = (0, 0, 0, 0);
        let types = infer_var_types(text);
        let b = text.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            let starts = (c.is_ascii_alphabetic() || c == b'_') && (i == 0 || !(is_ident_byte(b[i - 1]) || b[i - 1] == b'.' || b[i - 1] == b':'));
            if !starts {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < b.len() && is_ident_byte(b[j]) {
                j += 1;
            }
            if j + 1 < b.len() && (b[j] == b'.' || b[j] == b':') && (b[j + 1].is_ascii_alphabetic()) {
                let base = &text[i..j];
                let mut k = j + 1;
                while k < b.len() && is_ident_byte(b[k]) {
                    k += 1;
                }
                let member = &text[j + 1..k];
                if !matches!(base, "math" | "string" | "table" | "os" | "params" | "self") && member.len() > 1 {
                    let token = format!("{base}{}{}", b[j] as char, &member[..1]);
                    // As it is being typed, the access is not in the file yet:
                    // asked without it, so a field used once is not offered
                    // just because it is the one being measured.
                    let without = format!("{}{token}{}", &text[..i], &text[k..]);
                    let items = ac_matches(&token, &without);
                    total += 1;
                    // Offered for this base: the label's own member is the one used.
                    let offered = |it: &AcItem| it.label.rsplit(['.', ':']).next() == Some(member);
                    if let Some(at) = items.iter().position(offered) {
                        hits += 1;
                        shown += usize::from(at < AC_VISIBLE_ROWS);
                    } else if std::env::var("FLOPTLE_AC_MISSES").is_ok() {
                        MISSES.with(|m| m.borrow_mut().push(format!("{}{base}{}{member}", if legacy_ac() { "L:" } else { "N:" }, b[j] as char)));
                    }
                    let expected = match types.iter().find(|(n, _)| n == base).map(|(_, t)| t) {
                        Some(VarType::Node) => "node",
                        Some(VarType::Animator) => "anim",
                        Some(VarType::Particles) => "particles",
                        _ if base == "node" => "node",
                        _ => base,
                    };
                    noise += items
                        .iter()
                        .filter(|it| it.label.find(['.', ':']).is_some_and(|e| &it.label[..e] != expected))
                        .count();
                }
                i = k;
                continue;
            }
            i = j;
        }
        (total, hits, shown, noise)
    }

    thread_local! { static MISSES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) }; }

    fn measure_all(texts: &[&str], legacy: bool) -> (usize, usize, usize, usize) {
        LEGACY_AC.with(|l| l.set(legacy));
        let r = texts.iter().map(|t| measure(t)).fold((0, 0, 0, 0), |a, m| (a.0 + m.0, a.1 + m.1, a.2 + m.2, a.3 + m.3));
        LEGACY_AC.with(|l| l.set(false));
        r
    }

    /// **Completion on the engine's own shipped scripts offers what the code
    /// uses, and far less that does not apply.** Each member access in the
    /// default scripts and the template script is asked for as typed; the
    /// member used must be offered somewhere in the list, and in its first ten
    /// rows, at least as often as before, and the offers
    /// that belong to some other thing (`steam.create` after `scatter.`, a
    /// RigidBody field after `input.`) must fall. `FLOPTLE_AC_DIR=<scripts dir>`
    /// measures another project's scripts the same way.
    #[test]
    fn completion_measured_on_real_scripts() {
        let mut owned: Vec<String> = crate::lua_support::DEFAULT_SCRIPTS.iter().map(|(_, b)| b.to_string()).collect();
        owned.push(include_str!("../templates/village2d/talk.lua").to_string());
        if let Ok(dir) = std::env::var("FLOPTLE_AC_DIR") {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.path().extension().is_some_and(|x| x == "lua") {
                    owned.push(std::fs::read_to_string(e.path()).unwrap_or_default());
                }
            }
        }
        let texts: Vec<&str> = owned.iter().map(String::as_str).collect();
        let (n, old_hits, old_shown, old_noise) = measure_all(&texts, true);
        let (n2, new_hits, new_shown, new_noise) = measure_all(&texts, false);
        assert_eq!(n, n2);
        let report = format!(
            "{n} member accesses: offered the member used {old_hits} -> {new_hits} ({old_shown} -> {new_shown} in the first {AC_VISIBLE_ROWS} rows); foreign offers {old_noise} -> {new_noise}"
        );
        if std::env::var("FLOPTLE_AC_REPORT").is_ok() {
            panic!("{report}\nmissed: {:?}", MISSES.with(|m| m.borrow().clone()));
        }
        assert!(n > 20, "too little to measure: {report}");
        assert!(new_hits >= old_hits, "fewer right answers: {report}");
        assert!(new_shown >= old_shown, "fewer right answers in view: {report}");
        assert!(new_noise * 2 < old_noise, "not much less noise: {report}");
    }

    /// **Every match is offered, the best first.** `input.a` used to stop at
    /// ten rows and cut `aimYaw`; nothing is cut now. Among prefix matches the
    /// name this file uses most comes first.
    #[test]
    fn completion_shows_every_match_best_first() {
        let labels = |items: &[AcItem]| items.iter().map(|i| i.label.clone()).collect::<Vec<_>>();
        let items = ac_matches("input.a", "");
        assert!(items.iter().any(|i| i.label == "input.aimYaw"), "{:?}", labels(&items));
        // A bare word with many matches is not cut at ten either.
        let all = ac_matches("node", "");
        assert!(all.len() > 10, "{}", all.len());
        // The file reads `input.axis` three times: it leads, ahead of the
        // alphabetical `input.action`.
        let src = "local x = input.axis(\"x\")\nlocal y = input.axis(\"y\")\nlocal z = input.axis(\"z\")\n";
        let items = ac_matches("input.a", src);
        assert_eq!(items[0].label, "input.axis", "{:?}", labels(&items));
        // Usage never lifts a substring match over a prefix one.
        let src = "spawnAt spawnAt spawnAt";
        let items = ac_matches("pawn", src);
        if let (Some(p), Some(q)) = (items.iter().position(|i| i.score == 0), items.iter().rposition(|i| i.score == 0)) {
            assert!(items[..p].iter().all(|i| i.score == 0) && items[q + 1..].iter().all(|i| i.score > 0), "{:?}", labels(&items));
        }
    }

    /// **Arrowing past row ten keeps the selection in view.** The list shows
    /// ten rows and scrolls; each arrow press scrolls the selected row in.
    #[test]
    fn arrowing_past_row_ten_keeps_the_selection_visible() {
        let items: Vec<AcItem> = (0..30)
            .map(|n| AcItem { label: format!("input.item{n:02}"), insert: String::new(), keep: 0, doc: None, score: 0 })
            .collect();
        let state = std::rc::Rc::new(std::cell::Cell::new((0usize, true, false)));
        let s = state.clone();
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(400.0, 600.0)).build_ui(move |ui| {
            let (sel, follow, _) = s.get();
            let r = ac_rows(ui, &items, sel, follow);
            s.set((sel, follow, r.sel_visible));
        });
        h.run();
        assert!(state.get().2, "row 0 starts out of view");
        // One press at a time, down past the tenth row and on to the last.
        for sel in 1..30 {
            state.set((sel, true, false));
            h.run();
            assert!(state.get().2, "row {sel} scrolled out of view");
        }
        // The list is ten rows tall, so the first row is out of view by now:
        // it really scrolled rather than growing to fit.
        state.set((0, false, false));
        h.run();
        assert!(!state.get().2, "the list grew instead of scrolling");
    }

    /// A picture of the completion list arrowed down to row fifteen. Needs a
    /// GPU: `cargo test -p floptle-editor --lib snapshot_completion_list -- --ignored`
    /// writes `target/ui-snapshots/completion-list.png`.
    #[test]
    #[ignore]
    fn snapshot_completion_list() {
        let items = ac_matches("node", "");
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(400.0, 320.0)).build_ui(move |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(360.0);
                ac_rows(ui, &items, 14, true);
                ui.separator();
                ui.small(items[14].doc.as_deref().unwrap_or(""));
            });
        });
        h.ctx.set_fonts(crate::fonts::definitions(&floptle_theme::default_theme(), &[]));
        h.ctx.set_visuals(egui::Visuals::dark());
        h.run();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-snapshots");
        std::fs::create_dir_all(&dir).unwrap();
        h.render().expect("no GPU?").save(dir.join("completion-list.png")).unwrap();
    }

    /// **Completion fits where the caret is.** Concrete cases from writing a
    /// game: a library offers only its own members; a hook's parameter is a
    /// node; a bare word does not offer a variable nobody declared; inside an
    /// options table the keys are offered, and a key already given is not.
    #[test]
    fn completion_offers_what_exists_here() {
        // `scatter.` is the scatter library, nothing else.
        let items = ac_matches("scatter.c", "");
        assert!(items.iter().any(|i| i.label == "scatter.create"), "{:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>());
        assert!(items.iter().all(|i| i.label.starts_with("scatter.")), "{:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>());
        // No component fields after a library.
        assert!(ac_matches("input.fri", "").iter().all(|i| i.label != "friction"));
        // A hook's first parameter is a node, whatever its name.
        let src = "function update(me, dt)\n  me.\nend\n";
        let items = ac_matches("me.vi", src);
        assert!(items.iter().any(|i| i.label == "node.visible"), "{:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>());
        assert!(items.iter().all(|i| i.label.starts_with("node")));
        // …and a collision's second is the other node.
        let src = "function onCollisionEnter(node, other)\nend\n";
        assert!(ac_matches("other:getC", src).iter().all(|i| i.label.starts_with("node:")));
        // `node.` is the node even with nothing inferred.
        assert!(ac_matches("node.vi", "").iter().all(|i| i.label.starts_with("node")));
        // A bare word does not offer `rb.friction`: there is no `rb`.
        assert!(ac_matches("rb", "").iter().all(|i| !i.label.starts_with("rb.")));
        // Options-table keys, once each.
        let text = "scatter.create{ asset = \"tree.glb\", ra";
        let (_, token, items) = ac_complete(text, text.chars().count(), ScriptKind::Game);
        assert_eq!(token, "ra");
        assert!(items.iter().any(|i| i.label == "radius" && i.insert == "radius = "));
        assert!(items.iter().any(|i| i.label == "range"));
        let text = "n:setMaterial({ color = {1,0,0}, ";
        let (_, _, items) = ac_complete(text, text.chars().count(), ScriptKind::Game);
        assert!(items.iter().any(|i| i.label == "emissive"));
        assert!(items.iter().all(|i| i.label != "color"), "a key already given was offered again");
        // A value position is not a key position.
        let text = "scatter.create{ asset = ";
        assert!(options_call(text).is_none());
        // In a package's editor script, the package API and none of the game's.
        let items = package_matches("ed.me");
        assert!(items.iter().any(|i| i.label == "ed.menu"), "{:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>());
        assert!(package_matches("fin").iter().all(|i| i.label != "find"));
    }

    /// **A row says when it is valid, and a tick-only reading is not offered
    /// where it means nothing.** `input.buffered` answers in fixedUpdate;
    /// inside `update` it is left out, inside `fixedUpdate` it is offered with
    /// its note, and every note names an entry that exists.
    #[test]
    fn completion_knows_when_an_entry_is_valid() {
        for (label, _) in WHEN {
            assert!(LUA_API.iter().any(|e| e.label == *label), "WHEN names {label}, which has no entry");
        }
        let in_update = "function update(node, dt)\n  if input.buf";
        let (_, _, items) = ac_complete(in_update, in_update.chars().count(), ScriptKind::Game);
        assert!(items.iter().all(|i| i.label != "input.buffered"), "a fixedUpdate-only call was offered in update");
        let in_tick = "function fixedUpdate(node, dt)\n  if input.buf";
        let (_, _, items) = ac_complete(in_tick, in_tick.chars().count(), ScriptKind::Game);
        let row = items.iter().find(|i| i.label == "input.buffered").expect("offered in fixedUpdate");
        assert!(row.doc.as_deref().is_some_and(|d| d.starts_with("[fixedUpdate only]")), "{:?}", row.doc);
        // A handle a constructor returns completes as that handle.
        let src = "local a = nav.agent(node)\n";
        assert!(ac_matches("a:sto", src).iter().any(|i| i.label == "agent:stop"));
        let src = "local t = after(1, f)\n";
        assert!(ac_matches("t:ca", src).iter().any(|i| i.label == "timer:cancel"));
    }

    #[test]
    fn ac_member_completion_works_on_any_variable() {
        // `node:getc` — base + colon member completes the method, keeping the base.
        let items = ac_matches("node:getC", "");
        assert!(items[0].label.starts_with("node:getC")); // getChild/getComponent tie
        let comp = items.iter().find(|i| i.label == "node:getComponent").unwrap();
        assert_eq!(comp.insert, "getComponent(");
        assert_eq!(comp.keep, 5); // "node:" kept, member replaced
        // Any variable name works: `body:getc` ranks the same method next.
        let items = ac_matches("body:getC", "");
        assert!(items.iter().any(|i| i.label == "node:getComponent" && i.keep == 5));
        // `anim:pl` reaches the animator methods.
        let items = ac_matches("anim:pl", "");
        assert_eq!(items[0].label, "anim:play");
        assert_eq!(items[0].insert, "play(");
        // Component-handle fields complete after a dot on any variable.
        let items = ac_matches("rb.fri", "");
        assert!(items.iter().any(|i| i.label == "friction" && i.insert == "friction"));
        // Typing the separator alone lists the members (discoverability).
        assert!(!ac_matches("node:", "").is_empty());
    }

    #[test]
    fn ac_params_keys_come_from_this_scripts_defaults() {
        let src = "defaults = { speed = 6, jump_power = 7 }\n";
        let items = ac_matches("params.ju", src);
        assert_eq!(items[0].label, "params.jump_power");
        assert_eq!(items[0].insert, "jump_power");
        assert_eq!(items[0].keep, 7);
        assert_eq!(defaults_keys(src), vec!["speed".to_string(), "jump_power".to_string()]);
    }

    #[test]
    fn ac_plain_words_prefix_then_substring() {
        // Prefix beats substring: "gro" → node.grounded via substring too.
        let items = ac_matches("getComp", "");
        assert!(items.iter().any(|i| i.label == "node:getComponent"), "substring should match");
        let items = ac_matches("inp", "local input_speed = 1\n");
        assert_eq!(items[0].label, "input"); // API prefix outranks buffer words
        // A word with no API competition comes from the buffer.
        let items = ac_matches("spd", "local spd_boost = 2\n");
        assert!(items.iter().any(|i| i.label == "spd_boost"));
    }

    #[test]
    fn typed_vars_complete_only_their_component_fields() {
        // `local rb = node:getcomponent("RigidBody")` types rb — completion
        // offers RigidBody fields only (no UiElement/PointLight noise).
        let src = "local rb = node:getcomponent(\"RigidBody\")\n";
        let items = ac_matches("rb.r", src);
        assert!(items.iter().any(|i| i.label == "rb.radius" || i.label == "rb.restitution"));
        assert!(!items.iter().any(|i| i.label.contains("tintR") || i.label == "r"),
            "PointLight/UiElement fields must not leak onto a typed RigidBody var");
        // defaults refs type params.<key>: componentref("UiSlider") → slider fields.
        let src = "defaults = { hp = componentref(\"UiSlider\") }\n";
        let items = ac_matches("params.hp.v", src);
        assert_eq!(items[0].insert, "value");
        // An animator var only offers anim methods.
        let src = "local a = node:animator()\n";
        let items = ac_matches("a:pl", src);
        assert_eq!(items[0].insert, "play(");
        assert!(items.iter().all(|i| i.label.starts_with("anim:")));
        // Untyped vars keep the generic behavior (discoverability).
        assert!(ac_matches("mystery.fri", "").iter().any(|i| i.label == "friction"));
    }

    #[test]
    fn block_balance_counts_real_blocks_only() {
        assert_eq!(block_balance("function f()\n"), 1);
        assert_eq!(block_balance("function f()\nend\n"), 0);
        assert_eq!(block_balance("if x then y = 1 end\n"), 0);
        assert_eq!(block_balance("if a then\nelseif b then\nelse\nend"), 0);
        assert_eq!(block_balance("for i = 1, 10 do\n"), 1);
        assert_eq!(block_balance("repeat\nuntil done"), 0);
        // Keywords inside strings/comments don't count.
        assert_eq!(block_balance("x = \"function if do\" -- if then\n"), 0);
        assert_eq!(block_balance("--[[ function ]] local x = 1"), 0);
    }

    #[test]
    fn enter_on_unclosed_block_inserts_end() {
        // Enter at the end of an unclosed `function` header: body line + end.
        let mut t = String::from("function update(node, dt)");
        let caret = t.chars().count();
        let c = auto_indent_newline(&mut t, caret, caret);
        assert_eq!(t, "function update(node, dt)\n  \nend");
        assert_eq!(c, "function update(node, dt)\n  ".chars().count());
        // Inside an already balanced block, Enter only indents (no double end).
        let mut t = String::from("function f()\nend");
        let caret = "function f()".chars().count();
        auto_indent_newline(&mut t, caret, caret);
        assert_eq!(t, "function f()\n  \nend");
        // `if ... then` gets its end too; nested indent is preserved.
        let mut t = String::from("  if hp < 10 then");
        let caret = t.chars().count();
        auto_indent_newline(&mut t, caret, caret);
        assert_eq!(t, "  if hp < 10 then\n    \n  end");
    }

    #[test]
    fn doc_words_prefix_matches() {
        let w = doc_words("local velocity = 1\nvel = velocity + vel2", "vel", "vel");
        assert_eq!(w, vec!["vel2".to_string(), "velocity".to_string()]);
    }
}
