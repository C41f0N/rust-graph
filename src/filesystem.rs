use std::fs;
use std::path::{Path, PathBuf};

pub fn scan_directory(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension() {
                    if ext == "md" {
                        files.push(path);
                    }
                }
            }
        }
    }
    files.sort();
    files
}

// Recursive whole-tree walk: every `.md` file under `root`, hidden (`.*`)
// directories skipped so the scan never drags in `.git` and the like. Files
// are sorted by full path, which groups a note right after any parent folder
// hierarchy it belongs to. This is the Ctrl+K palette's note index.
pub fn scan_tree(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let hidden = path
                    .file_name()
                    .map(|n| n.to_string_lossy().starts_with('.'))
                    .unwrap_or(false);
                if !hidden {
                    dirs.push(path);
                }
            } else if path.is_file() {
                if let Some(ext) = path.extension() {
                    if ext == "md" {
                        out.push(path);
                    }
                }
            }
        }
        dirs.sort();
        for d in dirs {
            out.extend(scan_tree(&d));
        }
    }
    out.sort();
    out
}

pub fn read_file(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn write_file(path: &Path, content: &str) {
    let _ = fs::write(path, content);
}

pub fn create_file(path: &Path, content: &str) {
    let _ = fs::write(path, content);
}

pub fn delete_file(path: &Path) {
    let _ = fs::remove_file(path);
    delete_board(path);
}

// The vector whiteboard attached to a note: a JSON sidecar with the same stem
// (`note.md` -> `note.board.json`).
pub fn board_path(note_path: &Path) -> PathBuf {
    let stem = note_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    note_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!("{}.board.json", stem))
}

pub fn delete_board(note_path: &Path) {
    let board = board_path(note_path);
    if board.is_file() {
        let _ = fs::remove_file(board);
    }
}

fn rename_board(old: &Path, new: &Path) {
    let old_board = board_path(old);
    if !old_board.is_file() {
        return;
    }
    let new_board = board_path(new);
    if new_board != old_board {
        let _ = fs::rename(old_board, new_board);
    }
}

pub fn create_dir(path: &Path) {
    let _ = fs::create_dir_all(path);
}

pub fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

// The companion sub-graph folder for a note: same directory, same stem,
// no extension. `note.md` owns the nested graph in `note/`.
pub fn subgraph_dir(note_path: &Path) -> PathBuf {
    let stem = note_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    note_path.parent().unwrap_or(Path::new(".")).join(stem)
}

pub fn rename_dir(old: &Path, new_name: &str) -> bool {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return false;
    }
    if let Some(dir) = old.parent() {
        let new_path = dir.join(new_name);
        if new_path.exists() {
            return false;
        }
        return fs::rename(old, &new_path).is_ok();
    }
    false
}

pub fn rename_file(old: &Path, new_stem: &str) -> bool {
    let new_stem = new_stem.trim();
    if new_stem.is_empty() {
        return false;
    }
    let stem = new_stem.trim_end_matches(".md");
    if stem.is_empty() {
        return false;
    }
    if let Some(dir) = old.parent() {
        let new_path = dir.join(format!("{}.md", stem));
        if new_path.exists() {
            return false;
        }
        let renamed = fs::rename(old, &new_path).is_ok();
        if renamed {
            rename_board(old, &new_path);
        }
        return renamed;
    }
    false
}

// Copy `src` into `dst_dir` (created if missing), keeping its file name and
// de-duplicating collisions with `_1`, `_2`, ... suffixes. Returns the path
// the file was written to, or None if it could not be copied.
pub fn copy_file_unique(src: &Path, dst_dir: &Path) -> Option<PathBuf> {
    let name = src.file_name()?.to_string_lossy().to_string();
    create_dir(dst_dir);
    let (stem, ext) = match name.rfind('.') {
        Some(i) => (name[..i].to_string(), name[i..].to_string()),
        None => (name.clone(), String::new()),
    };
    let mut dst = dst_dir.join(&name);
    let mut n = 1;
    while dst.exists() {
        dst = dst_dir.join(format!("{}_{}{}", stem, n, ext));
        n += 1;
    }
    fs::copy(src, &dst).ok()?;
    Some(dst)
}

pub fn unique_filename(dir: &Path, stem: &str) -> String {
    let candidate = format!("{}.md", stem);
    if !dir.join(&candidate).exists() {
        return candidate;
    }
    for i in 1.. {
        let candidate = format!("{}_{}.md", stem, i);
        if !dir.join(&candidate).exists() {
            return candidate;
        }
    }
    unreachable!()
}

// Move `src` (a file or a same-filesystem directory) into `dst_dir` (created
// if missing), keeping its name. Files fall back to copy + delete across
// mounts; directories rename only. Returns the destination path or None when
// the move failed.
pub fn move_into(src: &Path, dst_dir: &Path) -> Option<PathBuf> {
    create_dir(dst_dir);
    let name = src.file_name()?.to_string_lossy().to_string();
    let dst = dst_dir.join(&name);
    if fs::rename(src, &dst).is_ok() {
        return Some(dst);
    }
    if src.is_file() && fs::copy(src, &dst).is_ok() {
        let _ = fs::remove_file(src);
        return Some(dst);
    }
    None
}

// A name in `dir` that does not collide with `name`, appending " (2)", " (3)",
// ... before the extension. Used when restoring packed notes that would
// otherwise overwrite a file the user created in the meantime.
pub fn unique_collision_name(dir: &Path, name: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) => (name[..i].to_string(), name[i..].to_string()),
        None => (name.to_string(), String::new()),
    };
    let mut n = 2;
    loop {
        let candidate = format!("{stem} ({n}){ext}");
        if !dir.join(&candidate).exists() {
            return candidate;
        }
        n += 1;
    }
}

fn move_tree_recursive(src: &Path, dst: &Path, moved: &mut usize, skipped: &mut usize) {
    if src.is_file() {
        if dst.exists() {
            // Collision: uid asset names mean a same-named file is the same
            // asset, so the existing copy is kept. When the packed copy is
            // byte-identical it is a pure duplicate and is dropped so the
            // sub-graph folder can be emptied on unwrap; differing contents
            // are kept in place rather than risking data loss.
            *skipped += 1;
            let same = match (std::fs::read(src), std::fs::read(dst)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if same {
                let _ = std::fs::remove_file(src);
            }
            return;
        }
        if let Some(parent) = dst.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::rename(src, dst).is_ok() {
            *moved += 1;
        } else if fs::copy(src, dst).is_ok() {
            let _ = fs::remove_file(src);
            *moved += 1;
        } else {
            *skipped += 1;
        }
        return;
    }
    if let Ok(entries) = fs::read_dir(src) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            move_tree_recursive(&entry.path(), &dst.join(&name), moved, skipped);
        }
    }
}

// Move every file under `src_dir` into `dst_dir`, mirroring each file's
// relative path below the source (parent directories are created). Files that
// already exist at the destination are skipped. Returns (moved, skipped).
pub fn move_tree_merge(src_dir: &Path, dst_dir: &Path) -> (usize, usize) {
    let mut moved = 0;
    let mut skipped = 0;
    move_tree_recursive(src_dir, dst_dir, &mut moved, &mut skipped);
    (moved, skipped)
}

// Remove `dir` together with any subdirectories that are empty after the move
// (bottom-up). Never removes anything that still contains a file. Returns
// whether `dir` itself was removed.
fn remove_empty_children(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if !remove_empty_dir(&p) {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

fn remove_empty_dir(dir: &Path) -> bool {
    if !remove_empty_children(dir) {
        return false;
    }
    fs::remove_dir(dir).is_ok()
}

pub fn remove_empty_tree(dir: &Path) -> bool {
    remove_empty_dir(dir)
}

// Rebuild one parsed link with its target swapped for `new_stem`, preserving
// the alias, heading anchor, embed marker, width and surrounding Markdown.
fn retarget_link(raw: &str, new_stem: &str) -> String {
    use crate::editor::markdown::link_target_parts;

    // Markdown form: [text](url) or ![alt](url).
    if let Some(mid) = raw.find("](") {
        if raw.ends_with(')') {
            let url = &raw[mid + 2..raw.len() - 1];
            if let Some(inner) = url.strip_prefix("[[") {
                let inner = inner.strip_suffix("]]").unwrap_or(inner);
                let (_base, suffix) = link_target_parts(inner);
                return format!("{}([[{}{}]])", &raw[..=mid], new_stem, suffix);
            }
            let (_base, suffix) = link_target_parts(url);
            return format!("{}({}{})", &raw[..=mid], new_stem, suffix);
        }
    }

    // Wikilink / embed form: [[...]] or ![[...]].
    let open_len = if raw.starts_with("![[") { 3 } else { 2 };
    let inner = raw
        .get(open_len..raw.len().saturating_sub(2))
        .unwrap_or_default();
    let (_base, suffix) = link_target_parts(inner);
    format!(
        "{}{}{}]]",
        &raw[..open_len.min(raw.len())],
        new_stem,
        suffix
    )
}

// Rewrite every link whose target is old_stem -- with or without a ".md"
// extension -- to new_stem, keeping aliases, heading anchors, embed markers
// and Markdown link text intact. `[[alpha|see]]` becomes `[[beta|see]]`,
// `![[alpha.png|300]]` is untouched, and `[go](alpha.md#h)` becomes
// `[go](beta#h)`. Other links and unclosed brackets pass through unchanged.
pub fn replace_links(content: &str, old_stem: &str, new_stem: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut i = 0;

    while i < content.len() {
        if let Some((link, end)) = crate::editor::markdown::parse_link_at(content, i) {
            let base = link.target.trim().trim_end_matches(".md");
            if !link.target.is_empty() && base == old_stem {
                out.push_str(&retarget_link(&content[i..end], new_stem));
            } else {
                out.push_str(&content[i..end]);
            }
            i = end;
            continue;
        }
        let ch = content[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

// Every link target in `content` (wikilinks, embeds and Markdown links) with
// the alias and heading anchor stripped, as written: the form the graph edge
// builder and image preloader want (`[[alpha.md|A]]` -> "alpha.md"). External
// URLs and empty same-note links are omitted.
pub fn parse_links(content: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut i = 0;

    while i < content.len() {
        if let Some((link, end)) = crate::editor::markdown::parse_link_at(content, i) {
            if !link.target.is_empty() && !crate::editor::markdown::is_external_url(&link.target) {
                links.push(link.target.clone());
            }
            i = end;
            continue;
        }
        let ch = content[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_tree_recurses_and_skips_hidden() {
        let root = std::env::temp_dir().join("rg_scan_tree_test");
        let _ = std::fs::remove_dir_all(&root);
        create_dir(&root);
        std::fs::write(root.join("a.md"), "x").unwrap();
        create_dir(&root.join("sub"));
        std::fs::write(root.join("sub").join("b.md"), "x").unwrap();
        create_dir(&root.join("sub").join("deep"));
        std::fs::write(root.join("sub").join("deep").join("c.md"), "x").unwrap();
        // Non-md files, a plain (empty) folder and a hidden dir must be ignored.
        std::fs::write(root.join("pic.png"), "x").unwrap();
        create_dir(&root.join("empty"));
        create_dir(&root.join(".git"));
        std::fs::write(root.join(".git").join("hooks.md"), "x").unwrap();

        let files = scan_tree(&root);
        let names: Vec<String> = files
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["a.md", "sub/b.md", "sub/deep/c.md"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_wikilinks() {
        let content = "see [[alpha]] and [[ beta ]] plus [[alpha]] again";
        assert_eq!(parse_links(content), vec!["alpha", "beta", "alpha"]);
    }

    #[test]
    fn parse_links_strips_aliases_and_anchors() {
        let content = "[[alpha|See Alpha]] [[beta#Part]] [[alpha.md#^blk]]";
        assert_eq!(parse_links(content), vec!["alpha", "beta", "alpha.md"]);
        // Markdown links and embeds are links too; external URLs are not
        // vault targets.
        let content = "[go](notes/guide.md#Setup) ![[pic.png]] [web](https://x.dev)";
        assert_eq!(parse_links(content), vec!["notes/guide.md", "pic.png"]);
    }

    #[test]
    fn replace_links_preserves_alias_anchor_and_form() {
        assert_eq!(
            replace_links("[[alpha|See Alpha]]", "alpha", "beta"),
            "[[beta|See Alpha]]"
        );
        assert_eq!(
            replace_links("[[alpha#Part]]", "alpha", "beta"),
            "[[beta#Part]]"
        );
        assert_eq!(
            replace_links("![[alpha.png|300]]", "alpha", "beta"),
            "![[alpha.png|300]]"
        );
        assert_eq!(
            replace_links("[go](alpha.md#Part)", "alpha", "beta"),
            "[go](beta#Part)"
        );
        assert_eq!(
            replace_links("[see]([[alpha]])", "alpha", "beta"),
            "[see]([[beta]])"
        );
    }

    #[test]
    fn renames_file_and_appends_extension() {
        let dir = std::env::temp_dir().join("rg_rename_test");
        let _ = std::fs::create_dir_all(&dir);
        let old = dir.join("old.md");
        std::fs::write(&old, "hi").unwrap();

        assert!(rename_file(&old, "new"));
        assert!(dir.join("new.md").exists());
        assert!(!old.exists());

        // Sanitizes a trailing explicit extension.
        std::fs::write(&dir.join("a.md"), "x").unwrap();
        assert!(rename_file(&dir.join("a.md"), "b.md"));
        assert!(dir.join("b.md").exists());

        // Rejects empty names.
        assert!(!rename_file(&dir.join("b.md"), "   "));
        // Rejects colliding with an existing file.
        std::fs::write(&dir.join("c.md"), "x").unwrap();
        std::fs::write(&dir.join("b.md"), "x").unwrap();
        assert!(!rename_file(&dir.join("c.md"), "b"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn board_sidecar_follows_rename_and_delete() {
        let dir = std::env::temp_dir().join("rg_board_sidecar_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.md");
        std::fs::write(&old, "note").unwrap();
        std::fs::write(board_path(&old), "{\"version\":1}").unwrap();

        assert!(rename_file(&old, "new"));
        assert!(dir.join("new.md").exists());
        assert!(dir.join("new.board.json").exists());
        assert!(!dir.join("old.board.json").exists());

        delete_file(&dir.join("new.md"));
        assert!(!dir.join("new.md").exists());
        assert!(!dir.join("new.board.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_unclosed_and_bare_brackets() {
        assert_eq!(parse_links("no [[links here"), Vec::<String>::new());
        assert_eq!(parse_links("[single] and plain text"), Vec::<String>::new());
        assert_eq!(parse_links("empty [[]]"), Vec::<String>::new());
    }

    #[test]
    fn replace_links_rewrites_only_matching_targets() {
        assert_eq!(
            replace_links("see [[alpha]] and [[alpha.md]] here", "alpha", "beta"),
            "see [[beta]] and [[beta]] here"
        );
        // Whitespace inside the brackets is tolerated.
        assert_eq!(
            replace_links("a [[ alpha ]] b", "alpha", "beta"),
            "a [[beta]] b"
        );
        // Prefix names and unrelated links survive.
        assert_eq!(
            replace_links("[[alphabeta]] [[x]]", "alpha", "beta"),
            "[[alphabeta]] [[x]]"
        );
        // Unclosed brackets pass through.
        assert_eq!(
            replace_links("no [[alpha here", "alpha", "beta"),
            "no [[alpha here"
        );
    }

    #[test]
    fn creates_and_detects_directories() {
        let dir = std::env::temp_dir().join("rg_is_dir_test");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!is_dir(&dir));
        create_dir(&dir);
        assert!(is_dir(&dir));
        // A nested path also counts as a directory once created.
        let child = dir.join("sub");
        create_dir(&child);
        assert!(is_dir(&child));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subgraph_dir_names_folder_after_note_stem() {
        let dir = std::env::temp_dir().join("rg_subgraph_dir_test");
        let _ = std::fs::remove_dir_all(&dir);
        create_dir(&dir);

        let note = dir.join("alpha.md");
        assert_eq!(subgraph_dir(&note), dir.join("alpha"));

        // Creating that companion folder makes the note "have" a sub-graph.
        create_dir(&dir.join("alpha"));
        assert!(is_dir(&subgraph_dir(&note)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renames_directories_same_folder() {
        let dir = std::env::temp_dir().join("rg_rename_dir_test");
        let _ = std::fs::remove_dir_all(&dir);
        create_dir(&dir);
        create_dir(&dir.join("old"));

        assert!(rename_dir(&dir.join("old"), "new"));
        assert!(is_dir(&dir.join("new")));
        assert!(!dir.join("old").exists());

        // Rejects empty names.
        assert!(!rename_dir(&dir.join("new"), "  "));
        // Rejects colliding with an existing folder.
        create_dir(&dir.join("other"));
        assert!(!rename_dir(&dir.join("new"), "other"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copies_files_into_directory_with_unique_names() {
        let dir = std::env::temp_dir().join("rg_copy_file_test");
        let _ = std::fs::remove_dir_all(&dir);
        create_dir(&dir);
        let src = dir.join("pic.png");
        std::fs::write(&src, "img-bytes").unwrap();
        let assets = dir.join("assets");

        let first = copy_file_unique(&src, &assets).unwrap();
        assert_eq!(first, assets.join("pic.png"));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "img-bytes");

        // A second copy of the same file gets a numeric suffix.
        let second = copy_file_unique(&src, &assets).unwrap();
        assert_eq!(second, assets.join("pic_1.png"));
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "img-bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
