use std::sync::RwLock;

pub struct AutocompleteState {
    pub active: bool,
    pub filter: String,
    pub selected: usize,
    pub matches: Vec<String>,
    pub esc_consumed: bool,
    pub suppress: bool,
    pub suppress_filter: String,
}

pub static AUTOCOMPLETE: RwLock<AutocompleteState> = RwLock::new(AutocompleteState {
    active: false,
    filter: String::new(),
    selected: 0,
    matches: Vec::new(),
    esc_consumed: false,
    suppress: false,
    suppress_filter: String::new(),
});

// If the cursor sits inside an unclosed [[ ... ]], return the text typed
// between "[[" and the cursor (the current completion filter).
pub fn detect(line: &str, cursor_x: usize) -> Option<String> {
    let bytes = line.as_bytes();
    let upto = cursor_x.min(bytes.len());
    let mut last_open: Option<usize> = None;
    let mut i = 0;

    while i + 1 < upto {
        if bytes[i] == b'[' && bytes[i + 1] == b'[' {
            last_open = Some(i);
            i += 2;
        } else if bytes[i] == b']' && bytes[i + 1] == b']' {
            last_open = None;
            i += 2;
        } else {
            i += 1;
        }
    }

    last_open.map(|pos| line[pos + 2..upto].to_string())
}

pub fn match_names(names: &[String], filter: &str) -> Vec<String> {
    let f = filter.to_lowercase();
    names
        .iter()
        .filter(|n| n.to_lowercase().starts_with(&f))
        .cloned()
        .collect()
}

// Visible titles of every ATX heading in `lines`, in document order.
fn heading_titles(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| {
            let (_level, content) = crate::editor::markdown::heading_after_markers(line)?;
            let title = line.get(content..)?.trim().trim_end_matches('#').trim();
            (!title.is_empty()).then(|| title.to_string())
        })
        .collect()
}

// Complete what follows `[[`. Without a `#` the candidates are note names, as
// before. After a `#` they are that note's headings: `[[alpha#` lists alpha's
// headings and `[[#` lists the current note's own.
fn matches(buffer: &[String], filter: &str) -> Vec<String> {
    let Some((note, heading)) = filter.split_once('#') else {
        let nodes = crate::graph::processing::NODES.read().unwrap();
        // The note filtered out of matches is the one being edited. With tabs
        // that is the active document; fall back to the editor's transient
        // node handle when no tab is open.
        let current = crate::editor::tabs::active_name().or_else(|| {
            let editing = crate::graph::processing::EDITING_NODE.read().unwrap();
            (*editing)
                .and_then(|i| nodes.get(i))
                .map(|n| n.name.clone())
        });
        let names = nodes
            .iter()
            .filter(|n| Some(n.name.clone()) != current)
            .map(|n| n.name.clone())
            .collect::<Vec<String>>();
        return match_names(&names, filter);
    };

    let note = note.trim();
    let lines: Vec<String> = if note.is_empty() {
        // Same-note link: use the live buffer so unsaved headings appear.
        buffer.to_vec()
    } else {
        crate::graph::processing::resolve_wikilink(note)
            .map(|(path, _)| {
                crate::filesystem::read_file(&path)
                    .lines()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    match_names(&heading_titles(&lines), heading)
        .into_iter()
        .map(|h| format!("{}#{}", note, h))
        .collect()
}

pub fn refresh(buffer: &[String], cursor_y: usize, cursor_x: usize) {
    let filter = if cursor_y < buffer.len() {
        detect(&buffer[cursor_y], cursor_x)
    } else {
        None
    };

    let mut state = AUTOCOMPLETE.write().unwrap();
    state.esc_consumed = false;

    // Stay hidden after ESC until the user types again (filter changes).
    if state.suppress && filter.as_deref() == Some(state.suppress_filter.as_str()) {
        state.filter = filter.unwrap_or_default();
        state.active = false;
        state.matches.clear();
        state.selected = 0;
        return;
    }
    state.suppress = false;

    state.active = false;
    state.matches.clear();
    state.selected = 0;

    if let Some(f) = filter {
        state.filter = f;
        state.matches = matches(buffer, &state.filter);
        state.active = !state.matches.is_empty();
    }
}

// Replace the in-progress [[ filter ]] with the completion at `state.selected`
// (Enter or a click on the popup). Returns the new cursor X; the caller must
// also set cursor_y/anchor and call buffer::mark_modified() when the buffer
// actually changed.
pub fn apply_selection(
    state: &mut AutocompleteState,
    buffer: &mut Vec<String>,
    y: usize,
    x: usize,
) -> i32 {
    if let Some(candidate) = state.matches.get(state.selected) {
        let filter_len = state.filter.len();
        if x >= filter_len {
            // Links are written extension-less and resolve to the .md file
            // by name, so just close the bracket.
            let replacement = format!("{}]]", candidate);
            buffer[y].replace_range(x - filter_len..x, &replacement);
            state.active = false;
            return (x - filter_len + replacement.len()) as i32;
        }
    }
    state.active = false;
    x as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_inside_link() {
        let line = "see [[alpha";
        assert_eq!(detect(line, line.len()).unwrap(), "alpha");
    }

    #[test]
    fn detect_cursor_partway_into_link() {
        let line = "[[par";
        assert_eq!(detect(line, 4).unwrap(), "pa");
    }

    #[test]
    fn detect_closed_link() {
        let line = "[[done]] here";
        assert_eq!(detect(line, line.len()), None);
    }

    #[test]
    fn detect_last_open_wins() {
        let line = "[[a]] then [[b";
        assert_eq!(detect(line, line.len()).unwrap(), "b");
    }

    #[test]
    fn match_prefix_case_insensitive() {
        let names = vec![
            "Alpha".to_string(),
            "beta".to_string(),
            "alice".to_string(),
        ];
        assert_eq!(match_names(&names, "al"), vec!["Alpha", "alice"]);
    }

    #[test]
    fn heading_titles_come_from_atx_headings() {
        let lines = vec![
            "# Top".to_string(),
            "text".to_string(),
            "- ## Nested".to_string(),
            "   ### Third ###".to_string(),
            "not #heading".to_string(),
        ];
        assert_eq!(heading_titles(&lines), vec!["Top", "Nested", "Third"]);
    }

    #[test]
    fn same_note_heading_filter_splits_at_hash() {
        // `matches` with an empty note part reads the live buffer.
        let buffer = vec!["# Intro".to_string(), "## Setup".to_string()];
        assert_eq!(
            matches(&buffer, "#Set"),
            vec!["#Setup".to_string()]
        );
    }

    #[test]
    fn apply_selection_replaces_filter() {
        let mut buf = vec!["see [[alp".to_string()];
        let mut st = AutocompleteState {
            active: true,
            filter: "alp".into(),
            selected: 0,
            matches: vec!["Alpha".to_string()],
            esc_consumed: false,
            suppress: false,
            suppress_filter: String::new(),
        };
        let nx = apply_selection(&mut st, &mut buf, 0, 9);
        assert_eq!(buf[0], "see [[Alpha]]");
        assert_eq!(nx, 13);
        assert!(!st.active);
    }

    #[test]
    fn apply_selection_no_match_keeps_buffer() {
        let mut buf = vec!["see [[alp".to_string()];
        let mut st = AutocompleteState {
            active: true,
            filter: "alp".into(),
            selected: 0,
            matches: Vec::new(),
            esc_consumed: false,
            suppress: false,
            suppress_filter: String::new(),
        };
        let nx = apply_selection(&mut st, &mut buf, 0, 9);
        assert_eq!(nx, 9);
        assert_eq!(buf[0], "see [[alp");
        assert!(!st.active);
    }
}