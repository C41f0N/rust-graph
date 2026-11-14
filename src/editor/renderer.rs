use raylib::prelude::*;

use crate::config;
use crate::editor;
use crate::editor::blocks;
use crate::editor::buffer;
use crate::editor::hit_test;
use crate::editor::markdown;
use crate::editor::text;
use crate::frontmatter;
use crate::ui;

use std::path::PathBuf;

// One accumulated indent-guide run: a vertical line spanning the visual lines
// that all share the same indent level. x is the guide's column x, y the glyph
// top where the run started, h its accumulated height.
struct GuideRun {
    lvl: u32,
    x: i32,
    y: i32,
    h: i32,
}

// Layout for one visual line: the font size used for its glyphs, its advance
// height (image height for whole-line image links, otherwise the line font
// size; line spacing is added by the caller), and the image to draw (if any).
// The draw loop, the scrollbar and cursor-follow all derive from the same
// layout so they can never disagree about how tall a line is.
fn line_layout(
    line: &buffer::VisualLine,
    line_text: &str,
    kind: blocks::LineKind,
    editing_line: bool,
    editor_x: i32,
    padding: i32,
    max_width: i32,
) -> (i32, i32, Option<(PathBuf, i32, i32)>) {
    let mut line_font_size = config::editor_scaled_size(config::EDITOR_FONT_SIZE);
    let is_fence = matches!(
        kind,
        blocks::LineKind::FencedCode | blocks::LineKind::FenceDelimiter
    );
    if !editing_line
        && !is_fence
        && kind != blocks::LineKind::Frontmatter
    {
        if let Some(level) = markdown::parse_prefix(line_text).heading_level() {
            line_font_size = config::editor_scaled_size(config::EDITOR_HEADING_SIZE[(level - 1) as usize]);
        }
    }

    let mut advance = line_font_size;
    let mut image = None;

    // A fence delimiter row in view mode collapses to a sliver: the ``` markers
    // are hidden and the code panel drawn around the block supplies the visual
    // padding, so a full blank row at each end would read as a hole.
    if kind == blocks::LineKind::FenceDelimiter && !editing_line {
        advance = config::scaled_size(config::EDITOR_CODE_FENCE_PAD);
    }

    // A frontmatter block the cursor is NOT editing collapses to one bar for
    // its whole extent: the opening delimiter line carries the bar height,
    // every remaining line contributes nothing.
    if kind == blocks::LineKind::Frontmatter && !editing_line {
        if line.line == 0 && line.start == 0 {
            advance = config::scaled_size(config::EDITOR_FRONTMATTER_HEIGHT);
        } else {
            advance = 0;
        }
        return (line_font_size, advance, image);
    }

    if !editing_line && line.start == 0 {
        if let Some((target, width)) = markdown::image_link_spec(line_text) {
            if let Some(path) = crate::editor::images::resolve_path(&target) {
                if crate::editor::images::has_texture(&path) {
                    let content_x = editor_x + padding + line.indent;
                    let avail_w = (editor_x + padding + max_width - content_x).max(1);
                    let sized = width
                        .as_deref()
                        .and_then(markdown::parse_image_width)
                        .map(config::scaled_size)
                        .and_then(|w| {
                            crate::editor::images::fit_width(&path, w.min(avail_w))
                        })
                        .or_else(|| {
                            crate::editor::images::fit(
                                &path,
                                avail_w,
                                config::EDITOR_IMAGE_MAX_HEIGHT,
                            )
                        });
                    if let Some((w, h)) = sized {
                        image = Some((path, w, h));
                        advance = h;
                    }
                }
            }
        }
    }

    (line_font_size, advance, image)
}

// The in-content filename title opens the scrollable document. It owns the
// top 20% of the editor panel (the whole window in fullscreen) and scrolls
// away with the text; it is deliberately not a sticky header. A divider marks
// its bottom edge so it reads as a separate widget above the document body.
fn title_height(editor_height: i32) -> i32 {
    ((editor_height.max(1) as f32) * 0.20).round() as i32
}

// Rules use the same glyph frame as text (`padding/2` below the band top), so
// they read as having equal air above and below instead of hugging the line
// above and leaving the next line's gap below.
fn horizontal_rule_y(draw_top: i32, font_size: i32, padding: i32) -> i32 {
    draw_top + padding / 2 + font_size / 2
}

// Whether a visual line renders as editable raw source. Normally that is
// "the cursor is on this line"; a frontmatter line is also raw whenever the
// cursor sits anywhere inside the block, so the header edits as one unit.
fn line_editing(
    line: &buffer::VisualLine,
    fm_range: Option<(usize, usize)>,
    cursor_y: i32,
) -> bool {
    // In navigation mode the cursor is detached: nothing edits, every line
    // renders as formatted view-mode source.
    if crate::editor::NAV_MODE.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    // While a mouse selection is in progress the layout freezes in view mode:
    // the caret line must not shrink when it is a heading, or the row slides
    // out from under the pointer and the hit-test snaps the caret back ("in
    // a loop") on every frame. The frontmatter block stays raw only if the
    // caret is already editing inside it.
    if let Some((start, end)) = fm_range {
        let cy = cursor_y as usize;
        if cy >= start && cy <= end && line.line >= start && line.line <= end {
            return true;
        }
    }
    if hit_test::MOUSE_DRAGGING.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    cursor_y as usize == line.line
}

mod debug {
    use std::sync::Mutex;
    pub(super) static DEBUG_FOLD_LINE: Mutex<String> = Mutex::new(String::new());
}

// Extra space inserted above a visual line, on top of the uniform line
// spacing, so block kinds separate themselves and the page reads as a
// hierarchy. It depends on the previous source line's kind and the current
// one; wrapped continuation rows pass 0 (the caller only asks on a source
// line's first visual line). Magnitudes scale with the text zoom.
fn block_gap(prev: Option<blocks::LineKind>, cur: blocks::LineKind) -> i32 {
    use blocks::LineKind::*;
    let s = config::editor_scaled_size;
    // A fenced block is buffered above (entering) and below (leaving).
    let prev_code = matches!(prev, Some(FencedCode | FenceDelimiter));
    let cur_code = matches!(cur, FencedCode | FenceDelimiter);
    if cur_code && !prev_code {
        return s(config::EDITOR_CODE_SPACE);
    }
    if !cur_code && prev_code {
        return s(config::EDITOR_CODE_SPACE);
    }
    // A blockquote gets air where it starts and where it ends.
    let prev_q = matches!(prev, Some(Blockquote));
    let cur_q = matches!(cur, Blockquote);
    if cur_q && !prev_q {
        return s(config::EDITOR_QUOTE_SPACE);
    }
    if !cur_q && prev_q {
        return s(config::EDITOR_QUOTE_SPACE);
    }
    if matches!(cur, Heading { .. }) {
        return s(config::EDITOR_HEADING_SPACE_BEFORE);
    }
    if matches!(prev, Some(Heading { .. })) {
        return s(config::EDITOR_HEADING_SPACE_AFTER);
    }
    if matches!(cur, HorizontalRule) {
        return s(config::EDITOR_HR_SPACE);
    }
    if matches!(prev, Some(HorizontalRule)) {
        return s(config::EDITOR_HR_SPACE);
    }
    0
}

pub fn draw(d: &mut RaylibDrawHandle, editor_open: bool, editor_dimentions: Vector2) {
    let buf = buffer::BUFFER.read().unwrap();
    // A fold may have hidden the caret since the last frame; snap it out
    // before the cursor guards are taken (generate_visual_lines runs later
    // while those guards are still live).
    buffer::snap_cursors_out_of_folds();
    let cursor_x = buffer::CURSOR_X.read().unwrap();
    let cursor_y = buffer::CURSOR_Y.read().unwrap();
    let anchor_x = buffer::ANCHOR_X.read().unwrap();
    let anchor_y = buffer::ANCHOR_Y.read().unwrap();
    let font_color = config::EDITOR_FONT_COLOR;
    let padding = config::scaled_size(config::editor_padding());

    let editor_height = (editor_dimentions.y * config::height() as f32) as i32;
    let editor_width = (editor_dimentions.x * config::width() as f32) as i32;

    if editor_open {
        let fullscreen = editor::FULLSCREEN.load(std::sync::atomic::Ordering::Relaxed);

        // The background: a rounded translucent panel normally, fully opaque
        // when the editor is fullscreen so nothing bleeds through behind it.
        // The ink is deliberately dark: the graph ghosts through at the edges
        // without stealing contrast from the text.
        if fullscreen {
            d.draw_rectangle(
                0,
                0,
                config::width(),
                config::height(),
                ui::PANEL_SOLID,
            );
        } else {
            d.draw_rectangle_rounded(
                Rectangle::new(
                    config::width() as f32 * (1. - editor_dimentions.x) * 0.5,
                    config::height() as f32 * (1. - editor_dimentions.y) * 0.5,
                    config::width() as f32 * editor_dimentions.x,
                    config::height() as f32 * editor_dimentions.y,
                ),
                0.035,
                12,
                config::EDITOR_PANEL_BG,
            );
        }

        let editor_x = ((1.0 - editor_dimentions.x) * 0.5 * config::width() as f32) as i32;
        let editor_y = ((1.0 - editor_dimentions.y) * 0.5 * config::height() as f32) as i32;

        // In fullscreen the text body keeps a horizontal margin from the screen
        // edges while the heading bar above still spans the full window. All
        // body geometry (origin, wrap width, scrollbar, scissor) uses these.
        let (content_x0, content_w) = {
            let (x, _, w, _) = crate::editor::content_bounds();
            (x, w)
        };

        let max_width = content_w - 2 * padding;
        let editor_bottom = editor_y + editor_height;

        // --- Heading bar ---
        let header_h = config::EDITOR_HEADER_HEIGHT;

        // Header background (slightly lighter than the editor body). Its top
        // corners follow the panel silhouette; the bottom rounding is squared
        // off again so the tab strip below sits flush.
        let panel_radius = (editor_width.min(editor_height) as f32 * 0.035)
            .min(header_h as f32 / 2.0)
            .max(1.0);
        let header_rect = Rectangle::new(
            editor_x as f32,
            editor_y as f32,
            editor_width as f32,
            header_h as f32,
        );
        d.draw_rectangle_rounded(
            header_rect,
            panel_radius / header_h as f32,
            8,
            ui::SURFACE,
        );
        d.draw_rectangle(
            editor_x,
            editor_y + panel_radius as i32,
            editor_width,
            header_h - panel_radius as i32,
            ui::SURFACE,
        );

        // Header text baseline for the right-side controls. The filename no
        // longer lives up here: it opens the document as an in-content title.
        let header_text_y = editor_y + (header_h - config::EDITOR_FONT_SIZE) / 2;

        // Close X button on the right
        let x_label = "X";
        let x_w = text::measure(&d, x_label, config::EDITOR_FONT_SIZE);
        let x_x = editor_x + editor_width - padding - x_w;
        let x_y = header_text_y;

        // Fullscreen toggle just left of the X: an outlined box, with a nested
        // box while active. Drawing it means it does not depend on the font
        // atlas having a glyph.
        let fs_side = config::EDITOR_FONT_SIZE + 8;
        let fs_x = x_x - fs_side - 8;
        let fs_y = editor_y + (header_h - fs_side) / 2;
        let inset = fs_side / 4;
        let over_fs = {
            let m = d.get_mouse_position();
            m.x as i32 >= fs_x
                && m.x as i32 <= fs_x + fs_side
                && m.y as i32 >= fs_y
                && m.y as i32 <= fs_y + fs_side
        };
        let header_hover = |d: &mut RaylibDrawHandle, rect: Rectangle| {
            if d.get_mouse_position().x >= rect.x
                && d.get_mouse_position().x <= rect.x + rect.width
                && d.get_mouse_position().y >= rect.y
                && d.get_mouse_position().y <= rect.y + rect.height
            {
                ui::row_pill(d, rect, ui::SURFACE_HOVER);
            }
        };
        if over_fs {
            header_hover(
                d,
                Rectangle::new(
                    (fs_x - 3) as f32,
                    (fs_y - 3) as f32,
                    (fs_side + 6) as f32,
                    (fs_side + 6) as f32,
                ),
            );
        }
        let fs_icon_color = if over_fs { ui::TEXT } else { ui::TEXT_SECONDARY };
        let fs_bw = fs_side - 2 * inset;
        let fs_bx = fs_x + inset;
        let fs_by = fs_y + inset;
        if fullscreen {
            // Restore glyph: two overlapping boxes offset diagonally.
            d.draw_rectangle_lines(fs_bx + 4, fs_by, fs_bw - 4, fs_bw - 4, fs_icon_color);
            d.draw_rectangle_lines(fs_bx, fs_by + 4, fs_bw - 4, fs_bw - 4, fs_icon_color);
        } else {
            // Expand glyph: a single outline box.
            d.draw_rectangle_lines(fs_bx, fs_by, fs_bw, fs_bw, fs_icon_color);
        }

        // "Whiteboard" / "Markdown" toggle: only shown when the note already
        // has a board (or while that board is showing). Creating the first
        // board is a graph right-click action, so this header never creates
        // one by accident.
        let board_open = crate::editor::board::is_open();
        let board_note = crate::editor::tabs::active_path();
        let has_board = board_note
            .as_ref()
            .map(|p| crate::editor::board::has_board(p))
            .unwrap_or(false);
        let mut left_of_subgraph = fs_x;
        if board_open || has_board {
            let label = if board_open { "Markdown" } else { "Board" };
            let bw = text::measure(&d, label, config::EDITOR_FONT_SIZE);
            let bx = fs_x - bw - 16;
            let by = header_text_y;
            left_of_subgraph = bx;
            let over_board = {
                let m = d.get_mouse_position();
                m.x as i32 >= bx
                    && m.x as i32 <= bx + bw
                    && m.y as i32 >= by
                    && m.y as i32 <= by + config::EDITOR_FONT_SIZE
            };
            let pill = Rectangle::new(
                (bx - 7) as f32,
                (by - 3) as f32,
                (bw + 14) as f32,
                (config::EDITOR_FONT_SIZE + 6) as f32,
            );
            ui::surface(
                d,
                pill,
                0.35,
                if over_board { ui::ACCENT_SOFT } else { ui::SURFACE_HOVER },
            );
            text::draw(
                d,
                label,
                bx,
                by,
                config::EDITOR_FONT_SIZE,
                if over_board { ui::TEXT } else { ui::TEXT_SECONDARY },
            );
            if over_board && d.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
                if let Some(path) = board_note.as_ref() {
                    crate::editor::board::toggle(path);
                }
            }
        }

        // "Open sub-graph" button (leftmost), only when the active tab's note has a
        // companion sub-graph folder. Checked via the filesystem (the node
        // index may be stale after a graph regen; the path never lies).
        let has_subgraph = {
            let dir = crate::graph::processing::DIR_PATH.read().unwrap();
            crate::editor::tabs::active_name()
                .map(|n| crate::filesystem::is_dir(&dir.join(&n)))
                .unwrap_or(false)
        };
        if has_subgraph {
            let sg_label = ">>";
            let sg_w = text::measure(&d, sg_label, config::EDITOR_FONT_SIZE);
            let sg_x = left_of_subgraph - sg_w - 10;
            let sg_y = header_text_y;
            let over_sg = {
                let m = d.get_mouse_position();
                m.x as i32 >= sg_x
                    && m.x as i32 <= sg_x + sg_w
                    && m.y as i32 >= sg_y
                    && m.y as i32 <= sg_y + config::EDITOR_FONT_SIZE
            };
            let sg_color = if over_sg { ui::TEXT } else { ui::TEXT_SECONDARY };
            let pill = Rectangle::new(
                (sg_x - 7) as f32,
                (sg_y - 3) as f32,
                (sg_w + 14) as f32,
                (config::EDITOR_FONT_SIZE + 6) as f32,
            );
            ui::surface(
                d,
                pill,
                0.35,
                if over_sg { ui::ACCENT_SOFT } else { ui::SURFACE_HOVER },
            );
            text::draw(d, sg_label, sg_x, sg_y, config::EDITOR_FONT_SIZE, sg_color);
            if over_sg && d.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
                editor::OPEN_SUBGRAPH_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }

        let mouse = d.get_mouse_position();
        let over_x = mouse.x as i32 >= x_x
            && mouse.x as i32 <= x_x + x_w
            && mouse.y as i32 >= x_y
            && mouse.y as i32 <= x_y + config::EDITOR_FONT_SIZE;

        if over_x {
            header_hover(
                d,
                Rectangle::new(
                    (x_x - 7) as f32,
                    (x_y - 3) as f32,
                    (x_w + 14) as f32,
                    (config::EDITOR_FONT_SIZE + 6) as f32,
                ),
            );
        }
        let x_color = if over_x { ui::DANGER } else { ui::TEXT_SECONDARY };
        text::draw(d, x_label, x_x, x_y, config::EDITOR_FONT_SIZE, x_color);

        if over_x && d.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
            editor::CLOSE_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        if over_fs && d.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
            editor::FULLSCREEN.store(
                !fullscreen,
                std::sync::atomic::Ordering::Relaxed,
            );
        }

        // Separator line below the header
        d.draw_line(
            editor_x,
            editor_y + header_h,
            editor_x + editor_width,
            editor_y + header_h,
            ui::BORDER_STRONG,
        );

        // --- Tab bar: horizontally scrollable strip of open documents, drawn
        // under the header on top of the body background.
        crate::editor::tabs::draw_tab_bar(d, editor_x, editor_y + header_h, editor_width);

        // --- No node open: placeholder instead of a buffer body. The editor
        // is open but has nothing to save, so show guidance and a way to
        // create a note instead of an editable document.
        let has_node = crate::editor::tabs::has_any();
        if !has_node {
            let (cx0, cy0, cw, ch) = crate::editor::content_bounds();
            let body_top = cy0 + header_h;
            let body_h = (ch - header_h).max(1);
            let cx = cx0 + cw / 2;
            let cy = body_top + body_h / 2;

            if crate::editor::CREATING_NODE.load(std::sync::atomic::Ordering::Relaxed) {
                // The filename dialog is drawn by `dialog::draw_active` above
                // every surface; keep the placeholder button disabled while it
                // is open so a click cannot re-arm it.
                *crate::editor::NEW_NODE_BUTTON.write().unwrap() = None;
            } else {
                *crate::editor::NEW_NODE_BUTTON.write().unwrap() = None;

                let msg = "No node open";
                let msg_font = config::scaled_size(24);
                let msg_w = text::measure(d, msg, msg_font);
                text::draw(
                    d,
                    msg,
                    cx - msg_w / 2,
                    cy - config::scaled_size(70),
                    msg_font,
                    ui::TEXT,
                );

                let hint = "Select a node on the graph, or create a new one";
                let hint_font = config::scaled_size(15);
                let hint_w = text::measure(d, hint, hint_font);
                text::draw(
                    d,
                    hint,
                    cx - hint_w / 2,
                    cy - config::scaled_size(34),
                    hint_font,
                    ui::TEXT_MUTED,
                );

                let blabel = "Create New Node";
                let bfont = config::scaled_size(17);
                let bw = text::measure(d, blabel, bfont) + config::scaled_size(40);
                let bh = config::scaled_size(40);
                let bx = cx - bw / 2;
                let by = cy + config::scaled_size(6);
                let m = d.get_mouse_position();
                let over = m.x as i32 >= bx
                    && m.x as i32 <= bx + bw
                    && m.y as i32 >= by
                    && m.y as i32 <= by + bh;
                let button = Rectangle::new(bx as f32, by as f32, bw as f32, bh as f32);
                ui::surface(
                    d,
                    button,
                    0.32,
                    if over {
                        Color::new(255, 255, 255, 44)
                    } else {
                        ui::ACCENT_SOFT
                    },
                );
                ui::border(d, button, 0.32, ui::ACCENT_STRONG);
                let lw = text::measure(d, blabel, bfont);
                text::draw(
                    d,
                    blabel,
                    bx + (bw - lw) / 2,
                    by + (bh - bfont) / 2,
                    bfont,
                    ui::TEXT,
                );
                *crate::editor::NEW_NODE_BUTTON.write().unwrap() = Some((bx, by, bw, bh));
            }

            // Hairline frame, drawn last so the header and tab strip sit
            // inside one continuous rounded surface.
            if !fullscreen {
                d.draw_rectangle_rounded_lines_ex(
                    Rectangle::new(
                        editor_x as f32,
                        editor_y as f32,
                        editor_width as f32,
                        editor_height as f32,
                    ),
                    0.035,
                    12,
                    1.0,
                    ui::BORDER_STRONG,
                );
            }
            return;
        }

        // --- Content area (shifted down by header + tab bar + preview banner) ---
        let preview = crate::editor::tabs::active_preview_view();
        let preview_h = if preview.is_some() {
            config::scaled_size(config::EDITOR_PREVIEW_BANNER_H)
        } else {
            0
        };
        let content_y = editor_y + header_h + crate::editor::tabs::tabs_h() + preview_h;

        // Read-only preview banner: it is sticky (outside the scissor) and
        // states both the page and why editing is unavailable.
        if let Some(view) = &preview {
            let banner_y = editor_y + header_h + crate::editor::tabs::tabs_h();
            d.draw_rectangle(
                editor_x,
                banner_y,
                editor_width,
                preview_h,
                ui::SURFACE_RAISED,
            );
            d.draw_line(
                editor_x,
                banner_y + preview_h,
                editor_x + editor_width,
                banner_y + preview_h,
                ui::BORDER,
            );
            d.draw_rectangle(editor_x, banner_y, config::scaled_size(3), preview_h, ui::ACCENT);
            let last_line = view.first_line + view.line_count.saturating_sub(1);
            let label = if view.line_count == 0 {
                "Large file preview - read-only".to_string()
            } else {
                format!(
                    "Large file preview - read-only - lines {}-{}",
                    view.first_line + 1,
                    last_line + 1
                )
            };
            let fs = config::scaled_size(13);
            let ty = banner_y + (preview_h - fs) / 2;
            let label_w = text::measure(d, &label, fs);
            text::draw(
                &mut *d,
                &label,
                editor_x + padding,
                ty,
                fs,
                ui::TEXT_SECONDARY,
            );

            let mut hint = format!(
                "{} - PgUp/PgDn page",
                crate::editor::document::human_bytes(view.file_bytes)
            );
            if view.truncated {
                hint.push_str(" - long lines clipped");
            }
            let hw = text::measure(d, &hint, fs);
            let hx = (editor_x + editor_width - padding - hw).max(editor_x + padding);
            // Narrow panels drop the right-hand hint rather than drawing it
            // through the page label.
            if hx > editor_x + padding + label_w + config::scaled_size(12) {
                text::draw(&mut *d, &hint, hx, ty, fs, ui::TEXT_MUTED);
            }
        }

        // The whiteboard replaces the whole text body while active; the tab
        // strip and heading bar above stay live so tabs and the Markdown
        // toggle remain reachable.
        if crate::editor::board::is_open() {
            crate::editor::board::draw(d);
            if !fullscreen {
                d.draw_rectangle_rounded_lines_ex(
                    Rectangle::new(
                        editor_x as f32,
                        editor_y as f32,
                        editor_width as f32,
                        editor_height as f32,
                    ),
                    0.035,
                    12,
                    1.0,
                    ui::BORDER_STRONG,
                );
            }
            return;
        }

        // The filename title is the first thing in the scrollable document.
        // Its height counts toward the content, so the scrollbar and cursor
        // follow treat it like any other block above the first text line.
        let title_h = title_height(editor_height);
        let renaming = editor::TITLE_RENAME_ACTIVE.load(std::sync::atomic::Ordering::Relaxed);
        let note_name = crate::editor::tabs::active_name().unwrap_or_default();
        // A dated journal note reads as "19th Aug 2025"; the rename draft is
        // user text and never reformatted.
        let shown_name = if renaming {
            editor::TITLE_RENAME_DRAFT.read().unwrap().clone()
        } else {
            crate::journal::pretty_name(&note_name)
        };

        let kinds = blocks::classify(&buf);
        let fm_range = frontmatter::line_range(&buf);

        // Fold heads (source lines that start a deeper-indented block) and
        // which of them are folded right now; the draw loop paints a caret on
        // each head and the input handler toggles it. Read after the visual
        // pass so stale heads already pruned away never draw a dead caret.
        let folds = crate::editor::buffer::fold_ranges(&buf);

        crate::editor::buffer::generate_visual_lines(max_width, d);

        let folded_heads: std::collections::HashSet<usize> =
            crate::editor::FOLDED_LINES.read().unwrap().iter().copied().collect();
        let mut fold_markers = Vec::new();
        // Screen rects of rendered [[wikilinks]] this frame, published to the
        // input handler (click = open) and used here for hover highlighting.
        let mut link_hits: Vec<hit_test::LinkHit> = Vec::new();

        // Layout every visual line up front. This single layout is the source
        // of truth for the draw loop, the content height (which bounds the
        // scroll offset) and cursor-follow.
        let vlines = buffer::VISUAL_LINES.lock().unwrap();
        // (font size, advance, gap-above, image) per visual line. `gap` is the
        // extra rhythm space above the line (non-zero only on a source line's
        // first visual line); every consumer adds it in the same place so the
        // draw, scrollbar, viewport and hit-test can never disagree.
        let mut layouts: Vec<(i32, i32, i32, Option<(PathBuf, i32, i32)>)> =
            Vec::with_capacity(vlines.len());
        let mut total_h: i32 = title_h;
        // Per source line: pixel top of its first visual line and pixel bottom
        // (advance end) of its last, so a fenced block spanning several source
        // lines can be bracketed by one panel.
        let mut line_top: std::collections::HashMap<usize, i32> = std::collections::HashMap::new();
        let mut line_bottom: std::collections::HashMap<usize, i32> = std::collections::HashMap::new();
        {
            let mut prev_src: Option<usize> = None;
            let mut y: i32 = title_h;
            for vl in vlines.iter() {
                let editing = line_editing(vl, fm_range, *cursor_y);
                let kind = kinds
                    .get(vl.line)
                    .copied()
                    .unwrap_or(blocks::LineKind::Paragraph);
                let (fsz, adv, img) =
                    line_layout(vl, &buf[vl.line], kind, editing, content_x0, padding, max_width);
                let first_of_line = prev_src != Some(vl.line);
                let gap = if first_of_line {
                    let prev_kind = if vl.line == 0 {
                        None
                    } else {
                        kinds.get(vl.line - 1).copied()
                    };
                    block_gap(prev_kind, kind)
                } else {
                    0
                };
                y += gap;
                line_top.entry(vl.line).or_insert(y);
                y += adv + config::line_spacing();
                line_bottom.insert(vl.line, y - config::line_spacing());
                total_h += gap + adv + config::line_spacing();
                layouts.push((fsz, adv, gap, img));
                prev_src = Some(vl.line);
            }
        }

        // One panel per fenced block, keyed by the source line it starts on and
        // carrying its pixel extents across every visual line of the block.
        let mut code_blocks: std::collections::HashMap<usize, (i32, i32)> =
            std::collections::HashMap::new();
        {
            let is_code = |i: usize| {
                matches!(
                    kinds.get(i).copied().unwrap_or(blocks::LineKind::Paragraph),
                    blocks::LineKind::FencedCode | blocks::LineKind::FenceDelimiter
                )
            };
            let mut i = 0;
            while i < buf.len() {
                if !is_code(i) {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < buf.len() && is_code(i) {
                    i += 1;
                }
                let end = i - 1;
                let top = *line_top.get(&start).unwrap_or(&0);
                let bottom = *line_bottom.get(&end).unwrap_or(&top);
                code_blocks.insert(start, (top, (bottom - top).max(1)));
            }
        }

        // Hit-test table for the input handler (consumed on the next frame,
        // so mouse clicks land on exactly what this frame drew). `top` is in
        // content-relative pixels and follows the glyph frame the draw loop
        // paints text/images on (`line_y + padding/2`), not the raw band top;
        // the collapsed frontmatter bar is drawn at the band top and stays
        // there. Without this the clickable band sits padding/2 above the
        // visible glyphs and lower-half clicks land on the next line.
        {
            let mut hits = Vec::with_capacity(vlines.len());
            let mut line_y: i32 = title_h;
            for (vi, vl) in vlines.iter().enumerate() {
                let (fsz, adv, gap, ref img) = layouts[vi];
                line_y += gap;
                if adv > 0 {
                    let editing = line_editing(vl, fm_range, *cursor_y);
                    let kind = kinds
                        .get(vl.line)
                        .copied()
                        .unwrap_or(blocks::LineKind::Paragraph);
                    let is_fence = matches!(
                        kind,
                        blocks::LineKind::FencedCode | blocks::LineKind::FenceDelimiter
                    );
                    let view_mode = !editing && !is_fence;
                    let quote_skip = if view_mode
                        && matches!(kind, blocks::LineKind::Blockquote)
                        && vl.start == 0
                    {
                        markdown::blockquote_marker_len(&buf[vl.line]).unwrap_or(0)
                    } else {
                        0
                    };
                    let fm_bar = kind == blocks::LineKind::Frontmatter && !editing;
                    // Text/images sit padding/2 below the band top; the fm bar
                    // and a non-editing fence sliver are drawn flush with it.
                    let draws_glyphs = !fm_bar
                        && !(kind == blocks::LineKind::FenceDelimiter && !editing);
                    hits.push(hit_test::HitRow {
                        line: vl.line,
                        start: vl.start,
                        end: vl.end,
                        indent_px: vl.indent,
                        font_size: fsz,
                        top: hit_test::glyph_band_top(line_y, padding / 2, draws_glyphs),
                        advance: adv,
                        view_mode,
                        quote_skip,
                        image: img.is_some(),
                        fm_bar,
                    });
                }
                line_y += adv + config::line_spacing();
            }
            *hit_test::VISUAL_HIT.lock().unwrap() = hits;
        }

        // Only the current frame's popup is clickable; cleared before the
        // draw loop so a stale rect from a scrolled-away popup never lingers.
        *hit_test::AUTOCOMPLETE_RECT.lock().unwrap() = None;
        *hit_test::COMMAND_RECT.lock().unwrap() = None;
        *hit_test::FRONTMATTER_PILL.lock().unwrap() = None;
        let mut cleared_markers = hit_test::FOLD_MARKERS.lock().unwrap();
        cleared_markers.clear();
        drop(cleared_markers);
        hit_test::LINK_HITS.lock().unwrap().clear();

        // Clamp the scroll offset to the real content height.
        let content_view_h = editor_height
            - header_h
            - crate::editor::tabs::tabs_h()
            - preview_h;
        let viewport_h = (content_view_h - padding).max(1);
        let max_scroll = (total_h - viewport_h).max(0);
        let mut scroll = (*buffer::SCROLL_Y.read().unwrap()).clamp(0, max_scroll);
        buffer::SCROLL_MAX.store(max_scroll, std::sync::atomic::Ordering::Relaxed);

        // Record which source lines fall inside the scrolled viewport so the
        // main loop's image preload only decodes what the user can see. The
        // same layout data as the draw loop: a visual line is visible when its
        // [line_y, line_y + advance) band overlaps [scroll, scroll + viewport_h).
        {
            let mut min_line = usize::MAX;
            let mut max_line = 0usize;
            let mut line_y: i32 = title_h;
            for (vi, vl) in vlines.iter().enumerate() {
                let advance = layouts[vi].1;
                line_y += layouts[vi].2;
                if line_y + advance >= scroll && line_y <= scroll + viewport_h {
                    min_line = min_line.min(vl.line);
                    max_line = max_line.max(vl.line);
                }
                line_y += advance + config::line_spacing();
            }
            *buffer::DRAW_LINE_RANGE.write().unwrap() =
                if min_line == usize::MAX { (0, 0) } else { (min_line, max_line) };
        }

        // --- Scrollbar (right edge, draggable) ---
        let bar_w = 6;
        // The bar pins to the content's right edge via its own physical gutter
        // (EDITOR_SCROLLBAR_GAP), never shifting with the text padding.
        let bar_x = content_x0 + content_w - bar_w - config::scaled_size(config::EDITOR_SCROLLBAR_GAP);
        let mut dragging_bar = false;
        if max_scroll > 0 {
            let bar_h = viewport_h;
            let m = d.get_mouse_position();
            let over = m.x as i32 >= bar_x
                && m.x as i32 <= bar_x + bar_w
                && m.y as i32 >= content_y
                && m.y as i32 <= content_y + bar_h;
            if over && d.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT) {
                let frac = ((m.y as i32 - content_y) as f32 / bar_h as f32).clamp(0.0, 1.0);
                scroll = (frac * max_scroll as f32) as i32;
                dragging_bar = true;
            }

            d.draw_rectangle_rounded(
                Rectangle::new(bar_x as f32, content_y as f32, bar_w as f32, bar_h as f32),
                0.5,
                6,
                Color::new(255, 255, 255, 14),
            );

            let thumb_h = ((bar_h as f32 * (viewport_h as f32 / total_h as f32)).max(24.0)) as i32;
            let thumb_y = content_y
                + ((scroll as f32 * (bar_h - thumb_h) as f32 / max_scroll as f32) as i32);
            let thumb_color = if over {
                ui::TEXT_SECONDARY
            } else {
                ui::TEXT_MUTED
            };
            d.draw_rectangle_rounded(
                Rectangle::new(bar_x as f32, thumb_y as f32, bar_w as f32, thumb_h as f32),
                0.5,
                6,
                thumb_color,
            );
        }

        let sel = buffer::selection_range(*anchor_x, *anchor_y, *cursor_x, *cursor_y);

        // Cursor line range (content-relative) discovered during the draw
        // loop, used afterwards to keep the cursor visible.
        let mut cursor_line_top: Option<i32> = None;
        let mut cursor_line_bottom: Option<i32> = None;

        // Pixel width of one indent-guide level (a tab width, TAB_WIDTH
        // spaces): guides sit at content-x0 + padding + level * step_px.
        // Measured at the editor text size so a guide always lines up under
        // the same column of text it belongs to.
        let indent_step_px = text::measure(
            d,
            &" ".repeat(markdown::TAB_WIDTH as usize),
            config::editor_scaled_size(config::EDITOR_FONT_SIZE),
        );

        // Clip all content drawing to the area below the heading bar and
        // translate it up by the scroll offset.
        d.draw_scissor_mode(content_x0, content_y, content_w, content_view_h, |mut s| {
            let mut line_y = title_h;
            // Left-gutter chrome (nav-mode selection bar + fold carets): the
            // caret hovers just left of the text start with a little air,
            // while the selection bar rides left of the caret so the two
            // never cover each other. Both track the padding, each clamping
            // in-panel at the smallest paddings.
            let caret_x = (content_x0 + padding - 19).max(content_x0 + 7);
            let indicator_x = (caret_x - 5).max(content_x0 + 2);
            let mut quote_rail: Option<(i32, i32, i32)> = None;
            // Accumulating indent-guide runs (see the GuideRun site below);
            // flushed to screen when a level drops, at hard continuations,
            // and after the loop.
            let mut guide_runs: Vec<GuideRun> = Vec::new();
            // Set so a fold caret links to the FIRST visual line of its head
            // source line, even when that line is a heading or indented prose
            // whose first slice starts past offset 0.
            let mut prev_source_line = usize::MAX;

            // --- In-content title ---
            // The filename opens the document: a band 20% of the editor's
            // height, scrolled with the text (never sticky). It is drawn
            // inside the content scissor so it clips under the header as it
            // scrolls away. Clicking it starts the same inline rename the
            // header used to own.
            let title_top = content_y - scroll;
            if title_h > 0 && title_top + title_h > content_y {
                let mut title_font = config::editor_scaled_size(config::EDITOR_HEADING_SIZE[0])
                    .min((title_h - padding).max(16));
                while title_font > 16 && text::measure(&mut s, &shown_name, title_font) > max_width
                {
                    title_font -= 1;
                }
                let title_w = text::measure(&mut s, &shown_name, title_font);
                let title_x = content_x0 + padding;
                let title_y = title_top + (title_h - title_font) / 2;
                let title_color = if renaming {
                    config::EDITOR_LINK_COLOR
                } else {
                    config::EDITOR_FONT_COLOR
                };
                text::draw(
                    &mut s,
                    &shown_name,
                    title_x,
                    title_y,
                    title_font,
                    title_color,
                );

                let m = s.get_mouse_position();
                let visible_top = title_top.max(content_y);
                let visible_bottom = (title_top + title_h).min(content_y + content_view_h);
                let over_band = (m.y as i32) >= visible_top
                    && (m.y as i32) < visible_bottom
                    && (m.x as i32) >= content_x0
                    && (m.x as i32) <= content_x0 + content_w
                    // The scrollbar owns the right gutter even inside the
                    // title band; clicking it must scroll, not rename.
                    && (m.x as i32) < bar_x - 4;
                let over_text = over_band
                    && (m.x as i32) >= title_x
                    && (m.x as i32) <= title_x + title_w
                    && (m.y as i32) >= title_y
                    && (m.y as i32) <= title_y + title_font;

                if renaming {
                    let blink = ((s.get_time() * 2.0) as i32) % 2 == 0;
                    if blink {
                        s.draw_rectangle(
                            title_x + title_w + 3,
                            title_y + 3,
                            2,
                            (title_font - 5).max(2),
                            Color::WHITE,
                        );
                    }
                } else if over_text {
                    s.draw_line(
                        title_x,
                        title_y + title_font + 2,
                        title_x + title_w,
                        title_y + title_font + 2,
                        ui::ACCENT,
                    );
                }
                if !renaming
                    && preview.is_none()
                    && over_band
                    && s.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT)
                {
                    editor::TITLE_RENAME_DRAFT
                        .write()
                        .unwrap()
                        .clone_from(&note_name);
                    editor::TITLE_RENAME_ACTIVE.store(
                        true,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }

            // Divider under the in-content filename title. It scrolls (and
            // clips) with the title band, so the filename reads as its own
            // widget above the document body rather than floating in it.
            if title_h > 0 {
                let divider_y = title_top + title_h;
                s.draw_line(
                    content_x0 + padding,
                    divider_y,
                    content_x0 + content_w - padding,
                    divider_y,
                    ui::BORDER,
                );
            }

            for (vi, line) in vlines.iter().enumerate() {
                let first_vl_of_line = line.line != prev_source_line;
                prev_source_line = line.line;
                let (line_font_size, advance, gap, ref image) = layouts[vi];
                // Rhythm space above this line (0 on continuation rows).
                line_y += gap;
                let editing_line = line_editing(line, fm_range, *cursor_y);
                let kind = kinds
                    .get(line.line)
                    .copied()
                    .unwrap_or(blocks::LineKind::Paragraph);
                let is_fence =
                    matches!(kind, blocks::LineKind::FencedCode | blocks::LineKind::FenceDelimiter);
                let format = !editing_line && !is_fence;

                // A collapsed frontmatter block shows as one small pill on the very
                // first visual line (line 0, start 0); all remaining block
                // lines contribute zero height from the layout pass and fall
                // through here. Clicking the pill opens the raw block for
                // editing (see the fm_bar branch in the input handler).
                if kind == blocks::LineKind::Frontmatter && !editing_line {
                    if line.line == 0 && line.start == 0 {
                        let draw_top = content_y + line_y - scroll;
                        let fm_h = config::scaled_size(config::EDITOR_FRONTMATTER_HEIGHT);
                        let fs = config::scaled_size(config::EDITOR_FONT_SIZE - 2);
                        // Chevron drawn as a triangle: no font is guaranteed to
                        // carry an arrow glyph.
                        let label = "frontmatter";
                        let lw = text::measure(&mut s, label, fs);
                        let pill_w = lw + 22;
                        let pill_x = content_x0 + padding;
                        s.draw_rectangle_rounded(
                            Rectangle::new(
                                pill_x as f32,
                                draw_top as f32,
                                pill_w as f32,
                                fm_h as f32,
                            ),
                            1.0,
                            8,
                            config::EDITOR_FRONTMATTER_BG,
                        );
                        text::draw(
                            &mut s,
                            label,
                            pill_x + 7,
                            draw_top + (fm_h - fs) / 2,
                            fs,
                            config::EDITOR_FRONTMATTER_COLOR,
                        );
                        let mid = draw_top + fm_h / 2;
                        let ch_x = pill_x + 7 + lw + 6;
                        s.draw_triangle(
                            Vector2::new(ch_x as f32, (mid - 4) as f32),
                            Vector2::new(ch_x as f32, (mid + 4) as f32),
                            Vector2::new((ch_x + 7) as f32, mid as f32),
                            config::EDITOR_FRONTMATTER_COLOR,
                        );
                        *hit_test::FRONTMATTER_PILL.lock().unwrap() =
                            Some((pill_x, draw_top, pill_w, fm_h));
                    }
                    line_y += advance + config::line_spacing();
                    // A collapsed frontmatter bar is a hard break for any
                    // pending indent-guide run.
                    for r in guide_runs.drain(..) {
                        s.draw_line(r.x, r.y, r.x, r.y + r.h, config::EDITOR_INDENT_GUIDE);
                    }
                    continue;
                }

                // Record where the cursor's visual line sits so the view can
                // follow it after this frame. In navigation mode there is no
                // editing caret, so follow the selected line instead (its whole
                // source line, wrapping ignored -- any visual row of it counts).
                let nav_mode = crate::editor::NAV_MODE.load(std::sync::atomic::Ordering::Relaxed);
                let on_selected =
                    editing_line && *cursor_x as usize >= line.start && *cursor_x as usize <= line.end;
                let on_selected = on_selected || (nav_mode && line.line == *cursor_y as usize);
                if on_selected {
                    cursor_line_top = Some(line_y);
                    cursor_line_bottom = Some(line_y + advance);
                }

                let content_x = content_x0 + padding + line.indent;
                let draw_top = content_y + line_y - scroll;

                // Selected line while in navigation mode: a light vertical bar
                // in the left gutter, drawn over every visual line of the
                // selected source line (wrapped lines stay highlighted).
                if crate::editor::NAV_MODE.load(std::sync::atomic::Ordering::Relaxed)
                    && line.line == *cursor_y as usize
                {
                    // Start the indicator at the glyph top (`draw_top +
                    // padding/2`, where the textual layer places every line's
                    // text), not at the raw band top, so it always sits level
                    // with the highlighted lines.
                    s.draw_rectangle(
                        indicator_x,
                        draw_top + padding / 2,
                        3,
                        advance,
                        config::EDITOR_LINE_SELECT_BAR,
                    );
                }

                // Indent guides: consecutive visual lines sharing an indent level merge
// into ONE continuous vertical line -- each covered line extends the run
// by its band plus line spacing -- so a guide reads as a single unbroken
// column instead of per-line segments. Any line that drops below a level
// (or enters a code fence, where guides are skipped as raw source) ends
// the run, and a level re-appearing starts a fresh one. Guides run over
// the glyph band (`padding/2` down from the band top, the same reference
// the text and horizontal rules use) and centered inside their indent
// column rather than pinned to its right edge.
let cols = markdown::content_indent(&buf[line.line]).1;
let levels = if !is_fence {
    markdown::indent_guide_levels(cols, markdown::TAB_WIDTH)
} else {
    Vec::new()
};
let gy = draw_top + padding / 2;
// Include the rhythm gap so a guide run stays unbroken across a heading /
// code / quote gap as well as the uniform line spacing.
let seg_h = advance + gap + config::line_spacing();
for lvl in &levels {
    let gx = content_x0 + padding + indent_step_px * *lvl as i32 - indent_step_px / 2;
    match guide_runs.iter_mut().find(|r| r.lvl == *lvl) {
        Some(r) => r.h += seg_h,
        None => guide_runs.push(GuideRun {
            lvl: *lvl,
            x: gx,
            y: gy,
            h: seg_h,
        }),
    }
}
// End runs whose level this visual line no longer carries.
guide_runs.retain(|r| {
    if levels.contains(&r.lvl) {
        true
    } else {
        s.draw_line(r.x, r.y, r.x, r.y + r.h, config::EDITOR_INDENT_GUIDE);
        false
    }
});

                // Fold caret for a source line that starts a deeper-indented
                // block: a small chevron just left of the head line's text.
                // Following editor convention this app rotates as the state
                // changes — pointing right while the block is collapsed
                // (click to expand) and down once a fold exists to close
                // (click to fold). Drawn on the first visual line of the
                // head, as primitives so it never depends on the font atlas.
                if first_vl_of_line && folds.iter().any(|&(head, _)| head == line.line) {
                    let cw = 13;
                    let ch = 13;
                    let cx = caret_x; // just left of the text, clear of the selection bar
                    let cy = draw_top + padding / 2 + (line_font_size - ch) / 2;
                    let over = {
                        let m = s.get_mouse_position();
                        m.x as i32 >= cx
                            && m.x as i32 <= cx + cw
                            && m.y as i32 >= cy
                            && m.y as i32 <= cy + ch
                    };
                    // Chevrons as thick line strokes (like the HR rules), so
                    // they read as arrows at this size; a filled backing keeps
                    // the control visible whether the block is open or folded.
                    let ccolor = if over {
                        Color::WHITE
                    } else {
                        Color::new(210, 210, 210, 255)
                    };
                    let t = 2.0;
                    if folded_heads.contains(&line.line) {
                        // ">": collapsed, click to expand.
                        let a = Vector2::new((cx + 3) as f32, (cy + 3) as f32);
                        let mid = Vector2::new((cx + cw / 2) as f32, (cy + ch / 2) as f32);
                        let c = Vector2::new((cx + 3) as f32, (cy + ch - 3) as f32);
                        s.draw_line_ex(a, mid, t, ccolor);
                        s.draw_line_ex(mid, c, t, ccolor);
                    } else {
                        // "v": open, click to fold.
                        let a = Vector2::new((cx + 3) as f32, (cy + 3) as f32);
                        let b = Vector2::new((cx + cw / 2) as f32, (cy + ch - 3) as f32);
                        let c = Vector2::new((cx + cw - 3) as f32, (cy + 3) as f32);
                        s.draw_line_ex(a, b, t, ccolor);
                        s.draw_line_ex(b, c, t, ccolor);
                    }
                    s.draw_rectangle_rounded(
                        Rectangle::new(cx as f32, cy as f32, cw as f32, ch as f32),
                        0.5,
                        4,
                        if over {
                            Color::new(255, 255, 255, 26)
                        } else {
                            Color::new(255, 255, 255, 18)
                        },
                    );
                    fold_markers.push((cx, cy, cw, ch, line.line));
                }

                // Horizontal rule: draw a line instead of text. It uses the
                // same glyph frame as text (`padding/2` below the band top),
                // otherwise the rule sits 12px high and reads as having no
                // padding above it while the next line leaves a large gap.
                if !editing_line && matches!(kind, blocks::LineKind::HorizontalRule) {
                    let y_mid = horizontal_rule_y(draw_top, line_font_size, padding);
                    s.draw_line(
                        content_x0 + padding,
                        y_mid,
                        content_x0 + padding + max_width,
                        y_mid,
                        config::EDITOR_HR_COLOR,
                    );
                    line_y += advance + config::line_spacing();
                    // A rule is a hard break for any pending indent-guide run.
                    for r in guide_runs.drain(..) {
                        s.draw_line(r.x, r.y, r.x, r.y + r.h, config::EDITOR_INDENT_GUIDE);
                    }
                    continue;
                }

                // Fenced code block: one rounded panel behind the whole block,
                // drawn once at its first line so it reads as a single object
                // instead of a stack of per-line stripes. The box anchors to
                // the same glyph reference the text uses (`+padding/2` over the
                // band tops of the block's first and last rows), so the code
                // sits centered inside it instead of hugging its top edge.
                if first_vl_of_line && !editing_line {
                    if let Some(&(top, h)) = code_blocks.get(&line.line) {
                        let cpad = config::scaled_size(config::EDITOR_CODE_PANEL_PAD);
                        let panel = Rectangle::new(
                            (content_x0 + padding - cpad) as f32,
                            (content_y + top - scroll - cpad + padding / 2) as f32,
                            (max_width + 2 * cpad) as f32,
                            (h + 2 * cpad) as f32,
                        );
                        s.draw_rectangle_rounded(panel, 0.12, 8, config::EDITOR_CODE_BG);
                        s.draw_rectangle_rounded_lines_ex(panel, 0.12, 8, 1.0, ui::BORDER);
                    }
                }

                // Draw selection highlight for this visual line
                if let Some((sy, sx, ey, ex)) = sel {
                    if let Some((_, iw, ih)) = &image {
                        if line.line >= sy && line.line <= ey {
                            // Same reference line as the image draw below
                            // (`padding/2` down from the band top), so the
                            // highlight sits exactly over the image.
                            s.draw_rectangle(
                                content_x,
                                draw_top + padding / 2,
                                *iw,
                                *ih,
                                config::EDITOR_SELECTION_COLOR,
                            );
                        }
                    } else {
                        if line.line >= sy && line.line <= ey {
// Determine the selection range within this visual line
                            let vis_sel_start = if line.line == sy {
                                sx.max(line.start)
                            } else {
                                line.start
                            };
                            // `.max(line.start)`: a visual line's slice hides
                            // display whitespace before its start, so a
                            // selection ending inside that hidden zone maps to
                            // the line's start.
                            let vis_sel_end = if line.line == ey {
                                ex.min(line.end).max(line.start)
                            } else {
                                line.end
                            };

                            if vis_sel_start < vis_sel_end
                                || (vis_sel_start == vis_sel_end
                                    && line.start == line.end
                                    && vis_sel_start == line.start)
                            {
                                let x_start = content_x
                                    + text::segments_measure(
                                        &*s,
                                        &markdown::render_line(
                                            &buf[line.line][line.start..vis_sel_start],
                                            format,
                                        ),
                                        line_font_size,
                                    );
                                let x_end = content_x
                                    + text::segments_measure(
                                        &*s,
                                        &markdown::render_line(
                                            &buf[line.line][line.start..vis_sel_end],
                                            format,
                                        ),
                                        line_font_size,
                                    );

                                // Start the highlight at the glyph band
                                // (`draw_top + padding/2`, where the text layer
                                // draws every line), not the raw band top, so
                                // it sits level with the highlighted text.
                                s.draw_rectangle(
                                    x_start,
                                    draw_top + padding / 2,
                                    x_end - x_start,
                                    line_font_size,
                                    config::EDITOR_SELECTION_COLOR,
                                );
                            }
                        }
                    }
                }

                // Draw the cursor if it's on this line (never in navigation mode, where
                // the caret is detached and the line is only selected).
                if !crate::editor::NAV_MODE.load(std::sync::atomic::Ordering::Relaxed)
                    && *cursor_y == line.line as i32
                    && *cursor_x >= line.start as i32
                    && *cursor_x <= line.end as i32
                {
                    let cursor_x_abs = content_x
                        + text::segments_measure(
                            &*s,
                            &markdown::render_line(
                                &buf[line.line][line.start..*cursor_x as usize],
                                format,
                            ),
                            line_font_size,
                        );
                    let cursor_y_abs = draw_top + padding / 2;

                    let blink = ((s.get_time() * 2.0) as i32) % 2 == 0;

                    if blink {
                        s.draw_rectangle(
                            cursor_x_abs,
                            cursor_y_abs
                                + (line_font_size as f32 * (1. - config::EDITOR_CURSOR_HEIGHT_RATIO))
                                    as i32,
                            2,
                            (line_font_size as f32 * config::EDITOR_CURSOR_HEIGHT_RATIO) as i32,
                            font_color,
                        );
                    }

                    // Autocomplete popup (drawn below the cursor line); never
                    // in navigation mode, where the cursor is detached.
                    let autocomplete = crate::editor::autocomplete::AUTOCOMPLETE.read().unwrap();
                    if autocomplete.active
                        && !autocomplete.matches.is_empty()
                        && !crate::editor::NAV_MODE.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        let item_h = config::editor_scaled_size(config::AUTOCOMPLETE_ITEM_HEIGHT);
                        let mut box_w = 140;
                        for name in autocomplete
                            .matches
                            .iter()
                            .take(config::AUTOCOMPLETE_MAX_VISIBLE)
                        {
                            let w = text::measure(&*s, name, line_font_size) + 24;
                            if w > box_w {
                                box_w = w;
                            }
                        }
                        let count = autocomplete.matches.len().min(config::AUTOCOMPLETE_MAX_VISIBLE);
                        let box_h = (count as i32) * item_h;

                        let mut pop_x = cursor_x_abs.min(content_x0 + content_w - box_w - padding);
                        let mut pop_y = cursor_y_abs + line_font_size + config::editor_padding();
                        if pop_y + box_h > editor_bottom - padding {
                            pop_y = pop_y - box_h - line_font_size - config::editor_padding();
                        }
                        pop_x = pop_x.max(content_x0 + padding);
                        // Keep the popup inside the clipped content area.
                        pop_y = pop_y.max(content_y);
                        if pop_y + box_h > editor_bottom {
                            pop_y = (editor_bottom - box_h).max(content_y);
                        }

                        *hit_test::AUTOCOMPLETE_RECT.lock().unwrap() = Some((pop_x, pop_y, box_w, box_h));

                        ui::panel(
                            &mut *s,
                            Rectangle::new(
                                pop_x as f32,
                                pop_y as f32,
                                box_w as f32,
                                box_h as f32,
                            ),
                            0.14,
                        );

                        for (i, name) in autocomplete
                            .matches
                            .iter()
                            .enumerate()
                            .take(config::AUTOCOMPLETE_MAX_VISIBLE)
                        {
                            if i == autocomplete.selected {
                                ui::row_pill(
                                    &mut *s,
                                    Rectangle::new(
                                        (pop_x + 3) as f32,
                                        (pop_y + (i as i32) * item_h + 1) as f32,
                                        (box_w - 6) as f32,
                                        (item_h - 2) as f32,
                                    ),
                                    config::AUTOCOMPLETE_SELECTED_BG,
                                );
                            }
                            text::draw(&mut *s, 
                                name,
                                pop_x + 12,
                                pop_y + (i as i32) * item_h + 2,
                                line_font_size,
                                ui::TEXT,
                            );
                        }
                    }
                    drop(autocomplete);

                    // Slash-command palette popup, styled like the autocomplete
                    // popup since it solves the same "pick one of several"
                    // problem, just for commands instead of note names.
                    let palette = crate::editor::command::COMMAND_PALETTE.read().unwrap();
                    if palette.active && !palette.matches.is_empty() {
                        let item_h = config::editor_scaled_size(config::AUTOCOMPLETE_ITEM_HEIGHT);
                        let mut box_w = 140;
                        for (name, _) in palette
                            .matches
                            .iter()
                            .take(config::AUTOCOMPLETE_MAX_VISIBLE)
                        {
                            let w = text::measure(&*s, name, line_font_size) + 24;
                            if w > box_w {
                                box_w = w;
                            }
                        }
                        let count = palette.matches.len().min(config::AUTOCOMPLETE_MAX_VISIBLE);
                        let box_h = (count as i32) * item_h;

                        let mut pop_x = cursor_x_abs.min(content_x0 + content_w - box_w - padding);
                        let mut pop_y = cursor_y_abs + line_font_size + config::editor_padding();
                        if pop_y + box_h > editor_bottom - padding {
                            pop_y = pop_y - box_h - line_font_size - config::editor_padding();
                        }
                        pop_x = pop_x.max(content_x0 + padding);
                        pop_y = pop_y.max(content_y);
                        if pop_y + box_h > editor_bottom {
                            pop_y = (editor_bottom - box_h).max(content_y);
                        }

                        *hit_test::COMMAND_RECT.lock().unwrap() = Some((pop_x, pop_y, box_w, box_h));

                        ui::panel(
                            &mut *s,
                            Rectangle::new(
                                pop_x as f32,
                                pop_y as f32,
                                box_w as f32,
                                box_h as f32,
                            ),
                            0.14,
                        );

                        for (i, (name, _)) in palette
                            .matches
                            .iter()
                            .enumerate()
                            .take(config::AUTOCOMPLETE_MAX_VISIBLE)
                        {
                            if i == palette.selected {
                                ui::row_pill(
                                    &mut *s,
                                    Rectangle::new(
                                        (pop_x + 3) as f32,
                                        (pop_y + (i as i32) * item_h + 1) as f32,
                                        (box_w - 6) as f32,
                                        (item_h - 2) as f32,
                                    ),
                                    config::AUTOCOMPLETE_SELECTED_BG,
                                );
                            }
                            text::draw(&mut *s,
                                name,
                                pop_x + 12,
                                pop_y + (i as i32) * item_h + 2,
                                line_font_size,
                                ui::TEXT,
                            );
                        }
                    }
                    drop(palette);
                }

                let is_quote = matches!(kind, blocks::LineKind::Blockquote);

                // Accumulate the quote rail across contiguous quote visual lines
                // so a block reads as one continuous vertical bar. The rail is
                // hidden where the cursor is editing (raw markers are shown).
                // It runs in the same reference frame as the text: starting at
                // the glyph top (`draw_top + padding/2`, where every line's
                // ink is placed), not the raw band top, so the bar sits flush
                // with the quoted glyphs instead of floating over the band's
                // top padding.
                if is_quote && !editing_line {
                    let (_, _, h) = quote_rail
                        .get_or_insert((content_x0 + padding, draw_top + padding / 2, 0));
                    *h += advance + config::line_spacing();
                } else {
                    if let Some((x, top, h)) = quote_rail.take() {
                        // Every quoted row also counted the trailing line
                        // spacing; trim one so the rail stops exactly under
                        // the closing glyph row.
                        s.draw_rectangle(
                            x,
                            top,
                            3,
                            h - config::line_spacing(),
                            config::EDITOR_BLOCKQUOTE_BAR,
                        );
                    }
                }

                let list_marker = if !editing_line && line.start == 0 {
                    markdown::list_marker_display(&buf[line.line])
                } else {
                    None
                };

                if let Some((path, iw, ih)) = &image {
                    // A whole-line image link is drawn as its image. Any leading
                    // list marker is drawn first, then the image is scaled down
                    // to fit the available width and max image height.
                    let mut img_x = content_x;
                    if let Some(marker) = &list_marker {
                        img_x += text::measure(&*s, &marker.indent, line_font_size);
                        text::draw(
                            &mut *s,
                            &marker.draw,
                            img_x,
                            draw_top + padding / 2,
                            line_font_size,
                            config::EDITOR_LIST_MARKER_COLOR,
                        );
                        img_x += text::measure(&*s, &marker.marker, line_font_size);
                    }
                    crate::editor::images::draw(
                        &mut *s,
                        path,
                        img_x,
                        draw_top + padding / 2,
                        (content_x0 + padding + max_width - img_x).max(1),
                        config::EDITOR_IMAGE_MAX_HEIGHT,
                    );
                    let _ = (*iw, *ih);
                } else if !matches!(kind, blocks::LineKind::FenceDelimiter) || editing_line {
                    // A fence's opening/closing "```" markers are only part of
                    // the source: view mode hides them (the line still reserves
                    // its height) so a code block reads as plain code. The
                    // editing view shows the raw markers.
                    let slice_text = buf[line.line][line.start..line.end].to_string();

                    // A heading nested inside a list/quote item (`- ## hi`,
                    // `> ## hi`) keeps its display-only markers out of the
                    // rendered text: once the leading quote/list markers are
                    // accounted for, the "#..."+space before the content is
                    // stripped so it renders heading-sized text (see
                    // line_layout). Editing view shows the raw source instead.
                    let view_text = if !editing_line && !is_fence && line.start == 0 {
                        if let Some((_, full_skip)) = markdown::heading_after_markers(&buf[line.line])
                        {
                            let off = markdown::marker_content_skip(&buf[line.line]);
                            let heading_skip = full_skip.saturating_sub(off);
                            if heading_skip > 0 {
                                let take = off.min(slice_text.len());
                                format!(
                                    "{}{}",
                                    &slice_text[..take],
                                    &slice_text[(off + heading_skip).min(slice_text.len())..]
                                )
                            } else {
                                slice_text.clone()
                            }
                        } else {
                            slice_text.clone()
                        }
                    } else {
                        slice_text.clone()
                    };

                    let fence_color = if is_fence {
                        Some(config::EDITOR_CODE_COLOR)
                    } else {
                        None
                    };

                    // Headings draw a step brighter than the body so the
                    // hierarchy reads even under a family with no bold cut. A
                    // heading nested after list/quote markers still counts.
                    let heading_view = !editing_line
                        && !is_fence
                        && markdown::parse_prefix(&buf[line.line]).heading_level().is_some();

                    let segments = markdown::render_line(&view_text, format);
                    let mut seg_x = content_x;

                    for (si, seg) in segments.iter().enumerate() {
                        let mut text = seg.text.as_str();
                        if si == 0 {
                            // Quotes: the whole marker prefix (`>`, optionally
                            // preceded by spaces) is display-only in view mode;
                            // the rail replaces it and the text keeps its
                            // indent. The prefix is compared in its expanded
                            // form because render_line expands tabs.
                            if is_quote && !editing_line && line.start == 0 {
                                if let Some(exp) =
                                    markdown::blockquote_marker_expanded(&buf[line.line])
                                {
                                    if text.len() >= exp.len()
                                        && text.as_bytes().starts_with(exp.as_bytes())
                                    {
                                        text = &text[exp.len()..];
                                    }
                                }
                            }
                            if let Some(marker) = &list_marker {
                                // The expanded leading region (indent + marker)
                                // is replaced by the marker display, so it is
                                // stripped from the segment text and its
                                // measured width used as the advance.
                                let strip = marker.indent.len() + marker.marker.len();
                                if text.len() >= strip
                                    && text.as_bytes().starts_with(marker.indent.as_bytes())
                                    && text.as_bytes()[marker.indent.len()..]
                                        .starts_with(marker.marker.as_bytes())
                                {
                                    seg_x += text::measure(&*s, &marker.indent, line_font_size);
                                    text::draw(
                                        &mut *s,
                                        &marker.draw,
                                        seg_x,
                                        draw_top + padding / 2,
                                        line_font_size,
                                        config::EDITOR_LIST_MARKER_COLOR,
                                    );
                                    seg_x += text::measure(&*s, &marker.marker, line_font_size);
                                    text = &text[strip..];
                                }
                            }
                        }
                        let color = match seg.style {
                            markdown::SegmentStyle::Plain
                            | markdown::SegmentStyle::Bold
                            | markdown::SegmentStyle::Italic => {
                                if let Some(fc) = fence_color {
                                    fc
                                } else if heading_view {
                                    config::EDITOR_HEADING_COLOR
                                } else if is_quote {
                                    config::EDITOR_BLOCKQUOTE_COLOR
                                } else {
                                    font_color
                                }
                            }
                            markdown::SegmentStyle::Link => config::EDITOR_LINK_COLOR,
                            markdown::SegmentStyle::Code => config::EDITOR_CODE_COLOR,
                        };
                        let seg_w = text::measure(&*s, text, line_font_size);

                        // Rendered links (both [[wikilinks]] and [text]([[target]])) are
                        // interactive: record their screen rect for the input
                        // handler and, when the mouse is over one, back and
                        // underline it so it reads as a clickable affordance.
                        if seg.style == markdown::SegmentStyle::Link {
                            let hit = hit_test::LinkHit {
                                x: seg_x,
                                y: draw_top + padding / 2,
                                w: seg_w,
                                h: line_font_size,
                                target: seg.target.clone().unwrap_or_default(),
                                anchor: seg.anchor.clone(),
                            };
                            let m = s.get_mouse_position();
                            if m.x as i32 >= hit.x
                                && m.x as i32 <= hit.x + hit.w
                                && m.y as i32 >= hit.y
                                && m.y as i32 <= hit.y + hit.h
                            {
                                s.draw_rectangle(
                                    hit.x,
                                    hit.y,
                                    hit.w,
                                    hit.h,
                                    Color::new(255, 255, 255, 22),
                                );
                                s.draw_line(
                                    hit.x,
                                    hit.y + hit.h,
                                    hit.x + hit.w,
                                    hit.y + hit.h,
                                    config::EDITOR_LINK_COLOR,
                                );
                            }
                            link_hits.push(hit);
                        }

                        if seg.style == markdown::SegmentStyle::Code {
                            let ipad = config::scaled_size(config::EDITOR_INLINE_CODE_PAD_X);
                            s.draw_rectangle_rounded(
                                Rectangle::new(
                                    (seg_x - ipad) as f32,
                                    (draw_top + padding / 2 - 2) as f32,
                                    (seg_w + 2 * ipad) as f32,
                                    (line_font_size + 4) as f32,
                                ),
                                0.3,
                                8,
                                config::EDITOR_CODE_BG,
                            );
                        }

                        // Emphasis (bold/italic) renders through the family's
                        // style atlas so "*word*" shows a real slanted cut and
                        // "**word**" a real heavy one.
                        text::draw_styled(
                            &mut *s,
                            text,
                            seg_x,
                            draw_top + padding / 2,
                            line_font_size,
                            color,
                            seg.style,
                        );
                        seg_x += seg_w;
                    }
                }

                line_y += advance + config::line_spacing();
            }

            // Flush any indent-guide runs still open at the end of the content.
            for r in guide_runs.drain(..) {
                s.draw_line(r.x, r.y, r.x, r.y + r.h, config::EDITOR_INDENT_GUIDE);
            }

            if let Some((x, top, h)) = quote_rail.take() {
                // Same trailing-line-spacing trim as the in-loop flush.
                s.draw_rectangle(
                    x,
                    top,
                    3,
                    h - config::line_spacing(),
                    config::EDITOR_BLOCKQUOTE_BAR,
                );
            }
        });

        // Publish this frame's fold carets for the input handler.
        *hit_test::FOLD_MARKERS.lock().unwrap() = fold_markers;

        // Publish this frame's rendered [[wikilink]] rects for the input
        // handler (a click inside one opens the target note).
        *hit_test::LINK_HITS.lock().unwrap() = link_hits;

        // Diagnose fold rendering/hit-testing. Run with FOLD_DEBUG=1, fold a
        // block closed then open it again, and paste the printed lines:
        // heads = foldable source lines, folded = collapsed ones, markers =
        // carets published this frame (empty means the click goes nowhere).
        if std::env::var("FOLD_DEBUG").is_ok() {
            let line = format!(
                "heads={} folded={:?} markers={}",
                folds.len(),
                *crate::editor::FOLDED_LINES.read().unwrap(),
                hit_test::FOLD_MARKERS.lock().unwrap().len()
            );
            let mut last = debug::DEBUG_FOLD_LINE.lock().unwrap();
            if *last != line {
                *last = line.clone();
                eprintln!("[fold] {}", line);
            }
        }

        // Follow the cursor only when it has moved since the last frame (arrow key,
// typing, opening a file...). A wheel scroll leaves the cursor put, so the
// view stays where the user scrolled instead of snapping back. Persist the
// cursor marker and the (clamped) scroll offset.
        let cursor_moved = {
            let mut last = buffer::LAST_CURSOR.write().unwrap();
            let cur = (*cursor_x, *cursor_y);
            let moved = *last != cur;
            *last = cur;
            moved
        };
        if !dragging_bar && cursor_moved {
            if let (Some(top), Some(bottom)) = (cursor_line_top, cursor_line_bottom) {
                if top < scroll {
                    scroll = top;
                } else if bottom > scroll + viewport_h {
                    scroll = bottom - viewport_h;
                }
            }
        }
        scroll = scroll.clamp(0, max_scroll);
        *buffer::SCROLL_Y.write().unwrap() = scroll;

        // Hairline frame, drawn last so every strip and popup is enclosed by
        // one continuous rounded surface.
        if !fullscreen {
            d.draw_rectangle_rounded_lines_ex(
                Rectangle::new(
                    editor_x as f32,
                    editor_y as f32,
                    editor_width as f32,
                    editor_height as f32,
                ),
                0.035,
                12,
                1.0,
                ui::BORDER_STRONG,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocks::LineKind;

    #[test]
    fn title_owns_twenty_percent_of_editor_height() {
        assert_eq!(title_height(1000), 200);
        assert_eq!(title_height(800), 160);
        assert_eq!(title_height(1), 0);
    }

    #[test]
    fn horizontal_rule_sits_on_the_glyph_frame() {
        assert_eq!(horizontal_rule_y(100, 20, 24), 122);
    }

    #[test]
    fn block_gaps_separate_blocks_but_not_their_own_rows() {
        // block_gap scales with the process-wide EDITOR_ZOOM, so serialize
        // against the other tests that write it and pin it to 1.0 for exact
        // comparisons.
        let _guard = config::CONFIG_TEST_LOCK.lock().unwrap();
        *config::EDITOR_ZOOM.write().unwrap() = 1.0;

        let p = LineKind::Paragraph;
        let h1 = LineKind::Heading { level: 1 };
        let code = LineKind::FencedCode;
        let fence = LineKind::FenceDelimiter;
        let q = LineKind::Blockquote;
        let hr = LineKind::HorizontalRule;

        // A heading opens with the large gap; the line after it takes the small one.
        assert_eq!(
            block_gap(Some(p), h1),
            config::EDITOR_HEADING_SPACE_BEFORE
        );
        assert_eq!(
            block_gap(Some(h1), p),
            config::EDITOR_HEADING_SPACE_AFTER
        );
        // A fenced block is buffered on both sides, but never between its own rows.
        assert_eq!(block_gap(Some(p), fence), config::EDITOR_CODE_SPACE);
        assert_eq!(block_gap(Some(fence), code), 0);
        assert_eq!(block_gap(Some(code), fence), 0);
        assert_eq!(block_gap(Some(fence), p), config::EDITOR_CODE_SPACE);
        // A blockquote is buffered where it starts and ends, not within.
        assert_eq!(block_gap(Some(p), q), config::EDITOR_QUOTE_SPACE);
        assert_eq!(block_gap(Some(q), q), 0);
        assert_eq!(block_gap(Some(q), p), config::EDITOR_QUOTE_SPACE);
        // A horizontal rule gets air before and after.
        assert_eq!(block_gap(Some(p), hr), config::EDITOR_HR_SPACE);
        assert_eq!(block_gap(Some(hr), p), config::EDITOR_HR_SPACE);
        // Plain lines get nothing beyond the uniform line spacing.
        assert_eq!(block_gap(Some(p), p), 0);
        assert_eq!(block_gap(None, p), 0);

        *config::EDITOR_ZOOM.write().unwrap() = 1.0;
    }
}