// Global Ctrl+K node palette. Unlike the graph's per-folder node list, this
// indexes the whole project tree (the note's [[ links may point anywhere), so
// the search is recursive, from the project root down. It doubles as a quick
// "go to note" launcher and a "type the name of a note that doesn't exist yet"
// creator: Enter on the last `+ Create` row creates and opens the note, and
// Enter with zero matches does the same.
//
// Matching mirrors the command palette's loosened prefix rule: a note whose
// name starts with the filter comes first, then any substring of a word in
// the name, then a bare substring anywhere. Ties keep tree order.
//
// The palette is modal and reachable from both the graph and the editor view;
// main.rs runs its input handler before the view handlers so an open palette
// swallows the keystrokes that would otherwise edit the note or pan the graph.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use raylib::prelude::*;

use crate::config;
use crate::editor::text;
use crate::ui;

#[derive(Debug, Clone, PartialEq)]
pub struct NoteEntry {
    pub name: String,
    pub path: PathBuf,
    // The name, or `parent/name` when the project holds two notes with the
    // same stem so Ctrl+K can tell them apart.
    pub display: String,
    // The note path relative to the project root with the ".md" dropped
    // (`alpha/inner`). Shown dim and small for notes inside a sub-graph.
    pub path_rel: String,
    // Whether the note lives inside a sub-graph folder (a sibling directory
    // of some `owner.md`). The palette flags those nodes so picking a note
    // that would only be reachable by descending into a nested graph is
    // recognisable at a glance.
    pub nested: bool,
    // A referenced-but-missing note: it has a graph node (a ghost) but no
    // file on disk yet. Shown so the user can open and materialise it.
    pub ghost: bool,
}

pub struct PaletteState {
    pub open: bool,
    pub filter: String,
    pub selected: usize,
    pub index: Vec<NoteEntry>,
    // Sorted-match indices into `index`, recomputed on every keystroke.
    pub matches: Vec<usize>,
    // Whether the trailing `+ Create 'filter'` row is offered: the filter is
    // non-empty and no index note has that exact name.
    pub show_create: bool,
    // Whether the leading `Open journal <date>` row is offered: the filter
    // is exactly a calendar date (in either separator), even when no such
    // note exists yet. Journal rows precede the note matches.
    pub show_journal: bool,
    // Last note whose graph node was focused, so typing that keeps the same
    // match selected does not re-centre the graph every keystroke.
    pub last_focused: Option<PathBuf>,
}

pub static STATE: RwLock<PaletteState> = RwLock::new(PaletteState {
    open: false,
    filter: String::new(),
    selected: 0,
    index: Vec::new(),
    matches: Vec::new(),
    show_create: false,
    show_journal: false,
    last_focused: None,
});

fn stem(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().trim_end_matches(".md").to_string())
        .unwrap_or_default()
}

// A directory is a sub-graph folder when a note file with matching name sits
// next to it (`alpha.md` owns `alpha/`). A note is *inside* a sub-graph when
// any ancestor directory (up to the project root) is such a folder, so notes
// nested under `alpha/deep/` still belong to the `alpha` sub-graph.
fn inside_subgraph(p: &Path) -> bool {
    let mut dir = p.parent();
    while let Some(d) = dir {
        let dir_name = d
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if !dir_name.is_empty()
            && d.parent()
                .is_some_and(|pp| pp.join(format!("{dir_name}.md")).exists())
        {
            return true;
        }
        dir = d.parent();
    }
    false
}

fn build_index(root: &Path) -> Vec<NoteEntry> {
    // Ghosts are nodes whose file is not on disk. Copy the data out before
    // dropping the NODES lock: the filesystem helpers below touch other
    // globals.
    let ghosts: Vec<(String, PathBuf)> = {
        let nodes = crate::graph::processing::NODES.read().unwrap();
        nodes
            .iter()
            .filter(|n| !n.path.is_file())
            .map(|n| (n.name.clone(), n.path.clone()))
            .collect()
    };
    build_index_with_ghosts(root, ghosts)
}

// The pure part of build_index: real files from `root` plus the given ghost
// (referenced-but-missing) notes. Split out so tests can exercise ghost
// merging without mutating the global NODES list.
fn build_index_with_ghosts(root: &Path, ghosts: Vec<(String, PathBuf)>) -> Vec<NoteEntry> {
    // (name, path, is_ghost): real files first, then referenced-but-missing
    // graph nodes so Ctrl+K can find a [[link]] target that has no file yet.
    let mut raw: Vec<(String, PathBuf, bool)> = crate::filesystem::scan_tree(root)
        .into_iter()
        .map(|p| (stem(&p), p, false))
        .collect();

    for (name, path) in ghosts {
        // A note that was materialised after the last graph rebuild may still
        // have both a real file and a stale ghost node; keep the real one.
        if raw.iter().any(|(_, p, _)| *p == path) {
            continue;
        }
        raw.push((name, path, true));
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for (name, _, _) in &raw {
        *counts.entry(name.clone()).or_insert(0) += 1;
    }
    raw.into_iter()
        .map(|(name, path, ghost)| {
            let rel_dir = path
                .parent()
                .and_then(|par| par.strip_prefix(root).ok())
                .map(|r| r.to_string_lossy().to_string())
                .unwrap_or_default();
            let path_rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", rel_dir, name)
            };
            let duplicated = counts.get(&name).copied().unwrap_or(0) > 1;
            let display = if duplicated { path_rel.clone() } else { name.clone() };
            let nested = inside_subgraph(&path);
            NoteEntry {
                name,
                path,
                display,
                path_rel,
                nested,
                ghost,
            }
        })
        .collect()
}

// Re-derive `matches`/`show_create` from `filter`. Loosened-prefix buckets in
// tree order, plus a create row whenever the exact (case-insensitive) name is
// absent. The trailing ".md" of the filter is ignored for the exact check so
// typing either `alpha` or `alpha.md` lands on the real note.
fn recompute(st: &mut PaletteState) {
    // Stems drop the ".md", so the filter's trailing ".md" is ignored too:
    // typing `beta.md` matches the `beta` note just like `beta`.
    let target = st.filter.trim().trim_end_matches(".md");
    let f = target.to_lowercase();
    let mut prefix: Vec<usize> = Vec::new();
    let mut loose: Vec<usize> = Vec::new();
    if f.is_empty() {
        prefix = (0..st.index.len()).collect();
    } else {
        for (i, e) in st.index.iter().enumerate() {
            let lower = e.name.to_lowercase();
            let hit = lower.starts_with(&f);
            let word_hit = !hit && lower.split_whitespace().any(|w| w.starts_with(&f));
            let contains_hit = !hit && !word_hit && lower.contains(&f);
            if hit {
                prefix.push(i);
            } else if word_hit || contains_hit {
                loose.push(i);
            }
        }
    }
    prefix.extend(loose);
    st.matches = prefix;

    let exact = target.to_lowercase();
    st.show_create = !st.filter.trim().is_empty()
        && !st
            .index
            .iter()
            .any(|e| e.name.to_lowercase() == exact);

    // A filter that is exactly a date offers the journal row ahead of the
    // note matches. Opening a day with no file yet is lazy: the date note
    // materializes only on a save that has content, so this row stays
    // visible whether or not that day's note already exists and doubles as
    // a calendar confirm.
    st.show_journal = crate::journal::parse_date_filter(&st.filter).is_some();

    let total = st.matches.len() + st.show_create as usize + st.show_journal as usize;
    st.selected = if total == 0 { 0 } else { st.selected.min(total - 1) };
}

// The note row currently under the palette highlight, if any. The journal row
// sits at index 0 when shown and the create row trails the matches, so both
// are skipped here.
fn selected_note_path(st: &PaletteState) -> Option<PathBuf> {
    let m = st.selected.checked_sub(st.show_journal as usize)?;
    if m < st.matches.len() {
        let idx = st.matches[m];
        st.index.get(idx).map(|e| e.path.clone())
    } else {
        None
    }
}

// Point the graph at the highlighted note row. Called after every filter or
// selection change so the graph location follows typing and Up/Down, not just
// the final Enter. The last-focused path suppresses redundant re-centring when
// the same match stays selected across keystrokes.
fn sync_graph_to_selection() {
    let path = {
        let mut st = STATE.write().unwrap();
        let Some(path) = selected_note_path(&st) else {
            return;
        };
        if st.last_focused.as_deref() == Some(path.as_path()) {
            return;
        }
        st.last_focused = Some(path.clone());
        path
    };
    crate::graph::processing::glide_note_in_graph(&path);
}

pub fn open() {
    let root = crate::graph::processing::project_root();
    let index = build_index(&root);
    let mut st = STATE.write().unwrap();
    st.open = true;
    st.filter.clear();
    st.selected = 0;
    st.index = index;
    st.last_focused = None;
    recompute(&mut st);
}

pub fn close() {
    STATE.write().unwrap().open = false;
}

pub(crate) fn is_open() -> bool {
    STATE.read().unwrap().open
}

enum Action {
    Open(PathBuf, String),
    Create(String),
    Journal(crate::journal::Date),
}

// Returns true when the frame was consumed by the palette (Ctrl+K toggle, or
// any keystroke while it is open). Called before the sidebar/editor/graph
// handlers so typing lands in the filter instead of the note.
pub fn handle_input(rl: &mut RaylibHandle, editor_open: &mut bool) -> bool {
    let ctrl = rl.is_key_down(KeyboardKey::KEY_LEFT_CONTROL)
        || rl.is_key_down(KeyboardKey::KEY_RIGHT_CONTROL);
    if ctrl && rl.is_key_pressed(KeyboardKey::KEY_K) {
        if is_open() {
            close();
        } else {
            open();
            sync_graph_to_selection();
        }
        return true;
    }
    if !is_open() {
        return false;
    }

    // Modal while open: everything that follows belongs to the palette.
    if rl.is_key_pressed(KeyboardKey::KEY_ESCAPE) {
        close();
        return true;
    }

    if rl.is_key_pressed(KeyboardKey::KEY_BACKSPACE) {
        let changed = {
            let mut st = STATE.write().unwrap();
            if st.filter.is_empty() {
                false
            } else {
                st.filter.pop();
                recompute(&mut st);
                true
            }
        };
        if changed {
            sync_graph_to_selection();
        }
        return true;
    }

    if rl.is_key_pressed(KeyboardKey::KEY_DOWN) || rl.is_key_pressed(KeyboardKey::KEY_TAB) {
        {
            let mut st = STATE.write().unwrap();
            let total = st.matches.len() + st.show_create as usize + st.show_journal as usize;
            if total > 0 {
                st.selected = (st.selected + 1) % total;
            }
        }
        sync_graph_to_selection();
        return true;
    }

    if rl.is_key_pressed(KeyboardKey::KEY_UP) {
        {
            let mut st = STATE.write().unwrap();
            let total = st.matches.len() + st.show_create as usize + st.show_journal as usize;
            if total > 0 {
                st.selected = (st.selected + total - 1) % total;
            }
        }
        sync_graph_to_selection();
        return true;
    }

    let mut typed_any = false;
    while let Some(code) = rl.get_char_pressed() {
        let ch = char::from_u32(code as u32).unwrap_or(' ');
        if !ch.is_control() {
            let mut st = STATE.write().unwrap();
            st.filter.push(ch);
            recompute(&mut st);
            typed_any = true;
        }
    }
    if typed_any {
        sync_graph_to_selection();
    }

    if rl.is_key_pressed(KeyboardKey::KEY_ENTER) || rl.is_key_pressed(KeyboardKey::KEY_KP_ENTER) {
        let action = {
            let st = STATE.read().unwrap();
            let total = st.matches.len() + st.show_create as usize + st.show_journal as usize;
            if total == 0 {
                None
            } else if st.show_journal && st.selected == 0 {
                crate::journal::parse_date_filter(&st.filter).map(Action::Journal)
            } else {
                let m = st.selected - st.show_journal as usize;
                if m < st.matches.len() {
                    let idx = st.matches[m];
                    st.index
                        .get(idx)
                        .map(|e| Action::Open(e.path.clone(), e.name.clone()))
                } else if st.show_create {
                    let name = st.filter.trim().to_string();
                    if name.is_empty() {
                        None
                    } else {
                        Some(Action::Create(name))
                    }
                } else {
                    None
                }
            }
        };
        let acted = action.is_some();
        let mut opened_editor = false;
        match action {
            Some(Action::Open(path, name)) => {
                // A ghost is a referenced-but-missing note: it has a node and
                // a target path but no file. Materialise an empty file at the
                // ghost's own location (not the current folder) so the editor
                // can open it; the next graph rebuild turns it into a normal
                // note.
                if !path.exists() {
                    if let Some(parent) = path.parent() {
                        crate::filesystem::create_dir(parent);
                    }
                    crate::filesystem::create_file(&path, "");
                }
                if crate::editor::tabs::open(&path, &name).is_ok() {
                    // Also point the graph at the chosen note, so switching
                    // back to the graph view lands on it instead of wherever
                    // the camera happened to be.
                    crate::graph::processing::focus_note_in_graph(&path);
                    opened_editor = true;
                }
            }
            Some(Action::Create(name)) => {
                let dir = crate::graph::processing::DIR_PATH.read().unwrap().clone();
                opened_editor = crate::editor::tabs::create_and_open(&dir, &name).is_some();
            }
            Some(Action::Journal(d)) => {
                if let Some(pending) = crate::journal::open_date(d) {
                    if pending {
                        crate::editor::NAV_MODE
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    opened_editor = true;
                }
            }
            None => {}
        }
        if acted && opened_editor {
            *editor_open = true;
        }
        close();
        return true;
    }

    true
}

// Screen-centred overlay: a dim backdrop with the note list (and the trailing
// create row) boxed in the middle. Drawn by main.rs after the editor and
// sidebar so it always sits on top.
pub fn draw(d: &mut RaylibDrawHandle) {
    let st = STATE.read().unwrap();
    if !st.open {
        return;
    }

    let (sw, sh) = (config::width(), config::height());
    d.draw_rectangle(0, 0, sw, sh, Color::new(0, 0, 0, 170));

    let font_size = config::scaled_size(config::EDITOR_FONT_SIZE);
    let item_h = config::scaled_size(config::AUTOCOMPLETE_ITEM_HEIGHT).max(2);
    let cap = config::AUTOCOMPLETE_MAX_VISIBLE;
    let jrow = st.show_journal as usize;
    let mcap = cap.saturating_sub(st.show_create as usize).saturating_sub(jrow);

    // Keep the selected row in a scrolling window the size of one box-worth;
    // the journal row pins to the top and the create row to the bottom, and
    // only the note matches between them scroll.
    let total = st.matches.len() + st.show_create as usize + jrow;
    let sel = if total == 0 {
        0
    } else {
        st.selected.min(total - 1)
    };
    // The selected row translated into the matches window (None = the pinned
    // journal or create row).
    let match_sel = match (jrow, sel) {
        (1, 0) => None,
        (1, s) if s <= st.matches.len() => Some(s - 1),
        (0, s) if s < st.matches.len() => Some(s),
        _ => None,
    };
    let off = match (mcap, match_sel) {
        (0, _) => 0,
        (_, Some(m)) if m < mcap => 0,
        (_, Some(m)) => (m - mcap + 1).min(st.matches.len().saturating_sub(mcap)),
        (_, None) => 0,
    };
    // The highlighted visual row: the journal row sits at 0, a match is
    // shifted below it by the journal offset, and the create row is last.
    let shown = st.matches.len().saturating_sub(off).min(mcap) + jrow + st.show_create as usize;
    let hl = match match_sel {
        Some(m) => m.saturating_sub(off) + jrow,
        None if jrow == 1 && sel == 0 => 0,
        None => shown.saturating_sub(1),
    };

    let pad_x = 18;
    let path_font = (font_size * 70 / 100).max(11);
    let input_h = font_size + 22;
    // A deliberate 60% of the screen width: the list is not the star here,
    // the typed query is, and the wide box gives long paths room to breathe.
    let box_w = ((sw as f32 * 0.6) as i32).max(420);
    let shown_i32 = shown as i32;
    let box_h = input_h + shown_i32 * item_h + 14;
    let cx = sw / 2 - box_w / 2;
    let cy = sh / 2 - box_h / 2;

    ui::panel(
        d,
        Rectangle::new(cx as f32, cy as f32, box_w as f32, box_h as f32),
        0.06,
    );

    // Input line: the filter text (or a dim placeholder) plus a blinking
    // caret, so typing feels like editing rather than hidden single-key pushes.
    let (input_label, input_color) = if st.filter.is_empty() {
        ("type a note name...".to_string(), ui::TEXT_MUTED)
    } else {
        (st.filter.clone(), ui::TEXT)
    };
    let input_top = cy + 12;
    text::draw(d, &input_label, cx + pad_x, input_top, font_size, input_color);
    let text_w = text::measure(d, &input_label, font_size);
    let blink = ((d.get_time() * 2.0) as i32) % 2 == 0;
    if blink {
        d.draw_rectangle(
            cx + pad_x + text_w + 3,
            input_top + 3,
            2,
            font_size - 5,
            ui::ACCENT,
        );
    }
    d.draw_line(
        cx + 12,
        cy + input_h,
        cx + box_w - 12,
        cy + input_h,
        ui::BORDER,
    );

    for r in 0..shown {
        let row_y = cy + 7 + input_h + r as i32 * item_h;
        // Row order: pinned journal row at the top, the match window next,
        // the pinned create row at the bottom.
        let journal_row = jrow == 1 && r == 0;
        let create_row = !journal_row && r >= shown - st.show_create as usize && st.show_create;
        if r == hl {
            let pill = Rectangle::new(
                (cx + 6) as f32,
                (row_y + 1) as f32,
                (box_w - 12) as f32,
                (item_h - 2) as f32,
            );
            ui::row_pill(d, pill, config::AUTOCOMPLETE_SELECTED_BG);
            d.draw_rectangle_rounded(
                Rectangle::new((cx + 9) as f32, (row_y + 5) as f32, 3.0, (item_h - 10) as f32),
                0.5,
                4,
                ui::ACCENT,
            );
        }
        if journal_row {
            if let Some(date) = crate::journal::parse_date_filter(&st.filter) {
                text::draw(
                    d,
                    &format!("Open journal {}", crate::journal::pretty_date(date)),
                    cx + pad_x,
                    row_y + (item_h - font_size) / 2,
                    font_size,
                    ui::ACCENT,
                );
            }
            continue;
        }
        if create_row {
            text::draw(
                d,
                &format!("+ Create '{}'", st.filter.trim()),
                cx + pad_x,
                row_y + (item_h - font_size) / 2,
                font_size,
                ui::SUCCESS,
            );
            continue;
        }
        let idx = st.matches[off + (r - jrow)];
        let e = &st.index[idx];
        let mut label = crate::journal::pretty_name(&e.display);
        // A ghost has no file yet; say so instead of letting the row look
        // like an ordinary note that happens to fail to open.
        if e.ghost {
            label.push_str("  (ghost)");
        }
        text::draw(
            d,
            &label,
            cx + pad_x,
            row_y + (item_h - font_size) / 2,
            font_size,
            ui::TEXT,
        );
        // Notes inside a sub-graph carry a small dim path (their project-root-
        // relative location) instead of a badge, so the eye distinguishes
        // "lives in a nested graph" from "plain note" without reading every row.
        if e.nested {
            let name_w = text::measure(d, &label, font_size);
            let sub = format!("{}/", e.path_rel);
            text::draw(
                d,
                &sub,
                cx + pad_x + name_w + 8,
                row_y + (item_h - path_font) / 2,
                path_font,
                ui::TEXT_MUTED,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(filter: &str, names: &[&str]) -> PaletteState {
        let index = names
            .iter()
            .enumerate()
            .map(|(i, n)| NoteEntry {
                name: n.to_string(),
                path: PathBuf::from(format!("/n{i}.md")),
                display: n.to_string(),
                path_rel: n.to_string(),
                nested: false,
                ghost: false,
            })
            .collect();
        let mut st = PaletteState {
            open: false,
            filter: filter.to_string(),
            selected: 0,
            index,
            matches: Vec::new(),
            show_create: false,
            show_journal: false,
            last_focused: None,
        };
        recompute(&mut st);
        st
    }

    #[test]
    fn selected_note_path_skips_journal_and_create_rows() {
        let mut st = state("", &["a", "b"]);
        assert_eq!(selected_note_path(&st), Some(PathBuf::from("/n0.md")));

        // The journal row occupies index 0 when offered.
        st.show_journal = true;
        st.selected = 0;
        assert_eq!(selected_note_path(&st), None);
        st.selected = 1;
        assert_eq!(selected_note_path(&st), Some(PathBuf::from("/n0.md")));
        st.selected = 2;
        assert_eq!(selected_note_path(&st), Some(PathBuf::from("/n1.md")));

        // The create row trails every match.
        st.show_create = true;
        st.selected = 3;
        assert_eq!(selected_note_path(&st), None);
    }

    #[test]
    fn prefix_before_loose_substring() {
        let st = state("pro", &["graph project alpha", "projector", "opromo"]);
        // Prefix wins, then any substring hit (`opromo`), tree order kept.
        assert_eq!(st.matches, vec![1, 0, 2]);
    }

    #[test]
    fn empty_filter_lists_everything_in_order() {
        let st = state("", &["zeta", "alpha", "mid"]);
        assert_eq!(st.matches, vec![0, 1, 2]);
        assert!(!st.show_create);
    }

    #[test]
    fn show_create_only_when_exact_absent() {
        let st = state("beta", &["beta", "beta gamma"]);
        assert!(!st.show_create, "exact name exists");
        assert_eq!(st.matches, vec![0, 1]);

        let st = state("bta", &["beta"]);
        assert!(st.show_create, "no exact `bta` note");
    }

    #[test]
    fn trailing_md_counts_as_exact() {
        let st = state("beta.md", &["beta"]);
        assert!(!st.show_create);
        assert_eq!(st.matches, vec![0]);
    }

    #[test]
    fn date_filter_offers_journal_row() {
        // Dashes in the filter never collide with the underscore file stems:
        // the row stands alone with the create row behind it.
        let st = state("2026-10-11", &["2026_10_11", "coffee"]);
        assert!(st.show_journal, "a dashed date is a journal filter");
        assert_eq!(
            st.matches.len() + st.show_create as usize + st.show_journal as usize,
            2,
            "journal + create rows only"
        );

        // Typed with the file's own underscore separator, the existing note
        // also matches on top of the journal row.
        let st = state("2026_10_11", &["2026_10_11"]);
        assert!(st.show_journal);
        assert_eq!(st.matches, vec![0]);

        let st = state("coffee", &["2026_10_11", "coffee"]);
        assert!(!st.show_journal, "a note name is not a date");

        let st = state("2026-02-31", &[]);
        assert!(!st.show_journal, "impossible dates never offer a row");

        let st = state("2026_10_11.md", &[]);
        assert!(st.show_journal, "trailing .md still parses");
    }

    #[test]
    fn duplicate_stems_get_parent_prefix() {
        let root = std::env::temp_dir().join("rg_idx_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("alpha.md"), "x").unwrap();
        std::fs::write(root.join("sub").join("alpha.md"), "x").unwrap();
        std::fs::write(root.join("sub").join("solo.md"), "x").unwrap();

        let index = build_index(&root);
        let dup: Vec<&str> = index.iter().map(|e| e.display.as_str()).collect();
        assert!(dup.contains(&"sub/alpha"), "dup gets parent: {dup:?}");
        assert_eq!(index.iter().filter(|e| e.name == "alpha").count(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn notes_inside_subgraph_folder_are_flagged() {
        let root = std::env::temp_dir().join("rg_nested_test");
        let _ = std::fs::remove_dir_all(&root);
        // `alpha.md` owns the sub-graph folder `alpha/`.
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join("alpha").join("deep")).unwrap();
        std::fs::write(root.join("alpha.md"), "x").unwrap();
        std::fs::write(root.join("alpha").join("inner.md"), "x").unwrap();
        std::fs::write(root.join("alpha").join("deep").join("leaf.md"), "x").unwrap();
        std::fs::write(root.join("plain.md"), "x").unwrap();

        let index = build_index(&root);
        let inner = index.iter().find(|e| e.name == "inner").unwrap();
        assert!(inner.nested, "inside alpha/ sub-graph folder");
        assert_eq!(inner.path_rel, "alpha/inner");
        let leaf = index.iter().find(|e| e.name == "leaf").unwrap();
        assert!(leaf.nested, "deep inside the sub-graph");
        assert_eq!(leaf.path_rel, "alpha/deep/leaf");
        let owner = index.iter().find(|e| e.name == "alpha").unwrap();
        assert!(!owner.nested, "the owning note is not inside a sub-graph");
        let plain = index.iter().find(|e| e.name == "plain").unwrap();
        assert!(!plain.nested);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn index_includes_referenced_but_missing_notes() {
        let root = std::env::temp_dir().join("rg_ghost_idx_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("real.md"), "[[ghost]]").unwrap();

        let ghost_path = root.join("ghost.md");
        let index = build_index_with_ghosts(
            &root,
            vec![("ghost".to_string(), ghost_path.clone())],
        );

        let real = index.iter().find(|e| e.name == "real").unwrap();
        assert!(!real.ghost);
        let ghost = index.iter().find(|e| e.name == "ghost").unwrap();
        assert!(ghost.ghost, "missing target is marked as a ghost");
        assert_eq!(ghost.path, ghost_path);
        assert!(!ghost.path.is_file(), "ghost has no file yet");

        // A stale ghost whose file now exists is dropped in favour of the
        // real file entry.
        let index = build_index_with_ghosts(
            &root,
            vec![("real".to_string(), root.join("real.md"))],
        );
        assert_eq!(
            index.iter().filter(|e| e.name == "real").count(),
            1,
            "no duplicate when the ghost was materialised"
        );
        assert!(!index.iter().find(|e| e.name == "real").unwrap().ghost);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_ghost_match_suppresses_create_row() {
        let mut st = state("ghost", &[]);
        st.index.push(NoteEntry {
            name: "ghost".to_string(),
            path: PathBuf::from("/ghost.md"),
            display: "ghost".to_string(),
            path_rel: "ghost".to_string(),
            nested: false,
            ghost: true,
        });
        recompute(&mut st);
        assert_eq!(st.matches, vec![0], "the ghost is the exact match");
        assert!(!st.show_create, "no `+ Create` row when a ghost exists");
    }
}