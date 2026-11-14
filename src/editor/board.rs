// An attached, vector whiteboard: freehand strokes stored as a small JSON
// sidecar next to the note (`note.md` -> `note.board.json`).
//
// The board is lazy: nothing exists on disk until the user asks for one from
// the graph context menu or opens an existing board from the editor header.
// Coordinates are logical canvas units, so the drawing is independent of the
// panel size and stays crisp at any zoom.

use raylib::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use crate::config;
use crate::editor::text;
use crate::ui;

// Logical canvas size. Fixed so a stroke's coordinates never shift when the
// panel is resized; the whole canvas is scaled to fit the visible area.
pub const CANVAS_W: u32 = 2000;
pub const CANVAS_H: u32 = 1500;

const DEFAULT_COLOR: [u8; 3] = [17, 17, 17];
const DEFAULT_WIDTH: f32 = 3.0;
const ERASER_WIDTH: f32 = 22.0;

// Toolbar metrics in base UI pixels (scaled by the global text zoom).
const TOOLBAR_H: i32 = 42;
const BUTTON_H: i32 = 26;
const BUTTON_GAP: i32 = 8;
const SIDE_PAD: i32 = 14;
const PEN_W: i32 = 54;
const ERASER_W: i32 = 64;
const CLEAR_W: i32 = 54;
const SWATCH: i32 = 24;

// Palette offered by v1. The first entry is the default ink.
const COLORS: [[u8; 3]; 4] = [DEFAULT_COLOR, [206, 68, 58], [38, 110, 214], [44, 154, 88]];

// Paper colours. Changing one is an undoable edit like any stroke.
const BACKGROUNDS: [[u8; 3]; 4] = [
    [255, 255, 255],
    [247, 243, 231],
    [34, 36, 42],
    [42, 55, 68],
];

// Bound the in-memory history so a long drawing session cannot grow without
// limit. The oldest edit falls off first.
const HISTORY_LIMIT: usize = 200;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    Pen,
    Eraser,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Stroke {
    pub tool: Tool,
    pub color: [u8; 3],
    pub width: f32,
    pub points: Vec<[f32; 2]>,
}

// Versioned document. `version` is written now so a future schema can migrate
// old files instead of guessing from their shape.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Board {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub background: [u8; 3],
    #[serde(default)]
    pub strokes: Vec<Stroke>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            version: 1,
            width: CANVAS_W,
            height: CANVAS_H,
            background: [255, 255, 255],
            strokes: Vec::new(),
        }
    }
}

struct OpenBoard {
    board_path: PathBuf,
    board: Board,
    dirty: bool,
    current: Option<Stroke>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

// One reversible edit. Storing the inverse payload (rather than whole-board
// snapshots) keeps history cheap even when a board has many strokes.
#[derive(Clone, Debug)]
enum Edit {
    Stroke(Stroke),
    Clear(Vec<Stroke>),
    Background { before: [u8; 3], after: [u8; 3] },
}

static OPEN: RwLock<Option<OpenBoard>> = RwLock::new(None);
static TOOL: RwLock<Tool> = RwLock::new(Tool::Pen);
static COLOR: RwLock<[u8; 3]> = RwLock::new(DEFAULT_COLOR);
static WIDTH: RwLock<f32> = RwLock::new(DEFAULT_WIDTH);

// --------------------------------------------------------------------------
// Paths, load and save
// --------------------------------------------------------------------------

// `note.md` -> `note.board.json` in the same directory. The note's stem is the
// sidecar's stem, so the whiteboard is named after the Markdown file.
pub fn path_for(note_path: &Path) -> PathBuf {
    crate::filesystem::board_path(note_path)
}

pub fn has_board(note_path: &Path) -> bool {
    path_for(note_path).is_file()
}

// Open the board attached to `note_path`, creating an empty one on first use.
// Returns false only when the file exists but cannot be parsed: a corrupt board
// must not be silently overwritten with an empty canvas.
pub fn open(note_path: &Path) -> bool {
    let board_path = path_for(note_path);
    if is_open_for(note_path) {
        return true;
    }
    close();

    let board = if board_path.is_file() {
        match load(&board_path) {
            Ok(board) => board,
            Err(error) => {
                crate::notice::push("Cannot open whiteboard", error);
                return false;
            }
        }
    } else {
        let board = Board::default();
        if let Err(error) = write(&board_path, &board) {
            crate::notice::push("Cannot create whiteboard", error);
            return false;
        }
        board
    };

    *OPEN.write().unwrap() = Some(OpenBoard {
        board_path,
        board,
        dirty: false,
        current: None,
        undo: Vec::new(),
        redo: Vec::new(),
    });
    true
}

pub fn close() {
    save();
    *OPEN.write().unwrap() = None;
}

pub fn toggle(note_path: &Path) {
    if is_open_for(note_path) {
        close();
    } else {
        open(note_path);
    }
}

pub fn is_open() -> bool {
    OPEN.read().unwrap().is_some()
}

pub fn is_open_for(note_path: &Path) -> bool {
    OPEN.read()
        .unwrap()
        .as_ref()
        .map(|open| open.board_path == path_for(note_path))
        .unwrap_or(false)
}

// Flush an edited board to disk. A no-op when nothing changed.
pub fn save() {
    let mut open = OPEN.write().unwrap();
    let Some(open) = open.as_mut() else {
        return;
    };
    if !open.dirty {
        return;
    }
    match write(&open.board_path, &open.board) {
        Ok(()) => open.dirty = false,
        Err(error) => crate::notice::push("Cannot save whiteboard", error),
    }
}

fn load(path: &Path) -> Result<Board, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
}

fn write(path: &Path, board: &Board) -> Result<(), String> {
    let text = serde_json::to_string_pretty(board)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    std::fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

// --------------------------------------------------------------------------
// Geometry
// --------------------------------------------------------------------------

pub fn toolbar_h() -> i32 {
    config::scaled_size(TOOLBAR_H)
}

// The full board surface: below the heading bar, tab strip and preview banner.
// Both the renderer and the input handler derive their geometry from this, so
// the hit boxes can never disagree with what is drawn.
pub fn content_rect() -> (i32, i32, i32, i32) {
    let (x, y, w, h) = crate::editor::content_bounds();
    let top = y
        + config::EDITOR_HEADER_HEIGHT
        + crate::editor::tabs::tabs_h()
        + crate::editor::preview_banner_height();
    (x, top, w, (y + h - top).max(1))
}

// Fit the logical canvas into the area below the toolbar, preserving its
// aspect ratio. Returns (left, top, width, height) in screen pixels.
fn canvas_rect(rect: (i32, i32, i32, i32), width: u32, height: u32) -> (i32, i32, i32, i32) {
    let pad = config::scaled_size(16);
    let top = rect.1 + toolbar_h();
    let avail_w = (rect.2 - 2 * pad).max(1);
    let avail_h = (rect.3 - toolbar_h() - 2 * pad).max(1);
    let scale = (avail_w as f32 / width.max(1) as f32).min(avail_h as f32 / height.max(1) as f32);
    let w = (width.max(1) as f32 * scale).round() as i32;
    let h = (height.max(1) as f32 * scale).round() as i32;
    let x = rect.0 + (rect.2 - w) / 2;
    let y = top + (rect.3 - toolbar_h() - h) / 2;
    (x.max(rect.0), y.max(top), w.max(1), h.max(1))
}

// Scale + origin of the logical canvas inside its fitted screen rectangle.
fn transform(canvas: (i32, i32, i32, i32), width: u32) -> (f32, f32, f32) {
    let scale = canvas.2 as f32 / width.max(1) as f32;
    (canvas.0 as f32, canvas.1 as f32, scale)
}

fn to_canvas(px: i32, py: i32, width: u32, height: u32) -> Option<[f32; 2]> {
    let canvas = canvas_rect(content_rect(), width, height);
    if px < canvas.0 || px > canvas.0 + canvas.2 || py < canvas.1 || py > canvas.1 + canvas.3 {
        return None;
    }
    let (ox, oy, scale) = transform(canvas, width);
    Some([(px as f32 - ox) / scale, (py as f32 - oy) / scale])
}

// --------------------------------------------------------------------------
// Toolbar
// --------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Pen,
    Eraser,
    Clear,
    Undo,
    Redo,
    Color([u8; 3]),
    Background([u8; 3]),
}

// (action, base width, extra gap before this control)
const UNDO_W: i32 = 54;
const REDO_W: i32 = 54;

fn actions() -> Vec<(Action, i32, bool)> {
    let mut out = vec![
        (Action::Pen, PEN_W, false),
        (Action::Eraser, ERASER_W, false),
        (Action::Clear, CLEAR_W, false),
        (Action::Undo, UNDO_W, true),
        (Action::Redo, REDO_W, false),
    ];
    for (i, color) in COLORS.into_iter().enumerate() {
        out.push((Action::Color(color), SWATCH, i == 0));
    }
    for (i, color) in BACKGROUNDS.into_iter().enumerate() {
        out.push((Action::Background(color), SWATCH, i == 0));
    }
    out
}

fn action_rects(rect: (i32, i32, i32, i32)) -> Vec<(Action, (i32, i32, i32, i32))> {
    let gap = config::scaled_size(BUTTON_GAP);
    let bh = config::scaled_size(BUTTON_H);
    let y = rect.1 + (toolbar_h() - bh) / 2;
    let mut x = rect.0 + config::scaled_size(SIDE_PAD);
    let mut out = Vec::new();
    for (action, width, gap_before) in actions() {
        if gap_before {
            // A small visual gap between toolbar groups.
            x += config::scaled_size(8);
        }
        let w = config::scaled_size(width);
        out.push((action, (x, y, w, bh)));
        x += w + gap;
    }
    out
}

fn hit(rect: (i32, i32, i32, i32), mx: i32, my: i32) -> bool {
    mx >= rect.0 && mx <= rect.0 + rect.2 && my >= rect.1 && my <= rect.1 + rect.3
}

fn apply(action: Action) {
    match action {
        Action::Pen => *TOOL.write().unwrap() = Tool::Pen,
        Action::Eraser => *TOOL.write().unwrap() = Tool::Eraser,
        Action::Color(color) => {
            *COLOR.write().unwrap() = color;
            // Choosing ink is an implicit "I want to draw" gesture.
            *TOOL.write().unwrap() = Tool::Pen;
        }
        Action::Clear => clear_board(),
        Action::Undo => undo(),
        Action::Redo => redo(),
        Action::Background(color) => set_background(color),
    }
}

// Record a new edit, discarding the redo branch.
fn record(open: &mut OpenBoard, edit: Edit) {
    if open.undo.len() >= HISTORY_LIMIT {
        open.undo.remove(0);
    }
    open.undo.push(edit);
    open.redo.clear();
}

// Apply an edit forward (redo) or backward (undo).
fn apply_edit(board: &mut Board, edit: &Edit, forward: bool) {
    match edit {
        Edit::Stroke(stroke) => {
            if forward {
                board.strokes.push(stroke.clone());
            } else {
                board.strokes.pop();
            }
        }
        Edit::Clear(removed) => {
            if forward {
                board.strokes.clear();
            } else {
                board.strokes = removed.clone();
            }
        }
        Edit::Background { before, after } => {
            board.background = if forward { *after } else { *before };
        }
    }
}

fn undo() {
    let changed = {
        let mut open = OPEN.write().unwrap();
        let Some(open) = open.as_mut() else {
            return;
        };
        let Some(edit) = open.undo.pop() else {
            return;
        };
        apply_edit(&mut open.board, &edit, false);
        open.redo.push(edit);
        open.current = None;
        open.dirty = true;
        true
    };
    if changed {
        save();
    }
}

fn redo() {
    let changed = {
        let mut open = OPEN.write().unwrap();
        let Some(open) = open.as_mut() else {
            return;
        };
        let Some(edit) = open.redo.pop() else {
            return;
        };
        apply_edit(&mut open.board, &edit, true);
        if open.undo.len() >= HISTORY_LIMIT {
            open.undo.remove(0);
        }
        open.undo.push(edit);
        open.current = None;
        open.dirty = true;
        true
    };
    if changed {
        save();
    }
}

fn clear_board() {
    let changed = {
        let mut open = OPEN.write().unwrap();
        let Some(open) = open.as_mut() else {
            return;
        };
        if open.board.strokes.is_empty() {
            false
        } else {
            let removed = std::mem::take(&mut open.board.strokes);
            record(open, Edit::Clear(removed));
            open.current = None;
            open.dirty = true;
            true
        }
    };
    if changed {
        save();
    }
}

fn set_background(color: [u8; 3]) {
    let changed = {
        let mut open = OPEN.write().unwrap();
        let Some(open) = open.as_mut() else {
            return;
        };
        let before = open.board.background;
        if before == color {
            false
        } else {
            open.board.background = color;
            record(
                open,
                Edit::Background {
                    before,
                    after: color,
                },
            );
            open.dirty = true;
            true
        }
    };
    if changed {
        save();
    }
}

// --------------------------------------------------------------------------
// Rendering
// --------------------------------------------------------------------------

fn color_of(rgb: [u8; 3]) -> Color {
    Color::new(rgb[0], rgb[1], rgb[2], 255)
}

pub fn draw(d: &mut RaylibDrawHandle) {
    let rect = content_rect();
    let open = OPEN.read().unwrap();
    let Some(open) = open.as_ref() else {
        return;
    };
    let board = &open.board;
    let canvas = canvas_rect(rect, board.width, board.height);

    // Workspace behind the canvas.
    d.draw_rectangle(rect.0, rect.1, rect.2, rect.3, ui::SURFACE);

    // Toolbar strip.
    let bar_h = toolbar_h();
    d.draw_rectangle(rect.0, rect.1, rect.2, bar_h, ui::SURFACE_RAISED);
    d.draw_line(
        rect.0,
        rect.1 + bar_h,
        rect.0 + rect.2,
        rect.1 + bar_h,
        ui::BORDER,
    );

    let tool = *TOOL.read().unwrap();
    let selected_color = *COLOR.read().unwrap();
    let font = config::scaled_size(14);
    let label_y = rect.1 + (bar_h - font) / 2;

    for (action, r) in action_rects(rect) {
        let active = match action {
            Action::Pen => tool == Tool::Pen,
            Action::Eraser => tool == Tool::Eraser,
            Action::Clear | Action::Undo | Action::Redo => false,
            Action::Color(color) => tool == Tool::Pen && color == selected_color,
            Action::Background(color) => board.background == color,
        };
        let pill = Rectangle::new(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32);
        match action {
            Action::Color(color) => {
                d.draw_rectangle(r.0, r.1, r.2, r.3, color_of(color));
                if active {
                    d.draw_rectangle_lines(r.0 - 2, r.1 - 2, r.2 + 4, r.3 + 4, ui::ACCENT);
                } else {
                    d.draw_rectangle_lines(r.0, r.1, r.2, r.3, ui::BORDER_STRONG);
                }
            }
            Action::Background(color) => {
                // Background swatches are round so they never read as ink.
                let cx = r.0 + r.2 / 2;
                let cy = r.1 + r.3 / 2;
                let radius = (r.2.min(r.3) as f32 / 2.0).max(2.0);
                d.draw_circle(cx, cy, radius, color_of(color));
                d.draw_circle_lines(
                    cx,
                    cy,
                    radius,
                    if active { ui::ACCENT } else { ui::BORDER_STRONG },
                );
                if active {
                    d.draw_circle_lines(cx, cy, radius + 2.0, ui::ACCENT);
                }
            }
            _ => {
                ui::surface(
                    d,
                    pill,
                    0.24,
                    if active {
                        ui::ACCENT_SOFT
                    } else {
                        ui::SURFACE_HOVER
                    },
                );
                ui::border(d, pill, 0.24, if active { ui::ACCENT } else { ui::BORDER });
                let label = match action {
                    Action::Pen => "Pen",
                    Action::Eraser => "Eraser",
                    Action::Clear => "Clear",
                    Action::Undo => "Undo",
                    Action::Redo => "Redo",
                    Action::Color(_) | Action::Background(_) => "",
                };
                let tw = text::measure(d, label, font);
                text::draw(
                    d,
                    label,
                    r.0 + (r.2 - tw) / 2,
                    label_y,
                    font,
                    if active { ui::TEXT } else { ui::TEXT_SECONDARY },
                );
            }
        }
    }

    // The canvas itself.
    d.draw_rectangle(
        canvas.0,
        canvas.1,
        canvas.2,
        canvas.3,
        color_of(board.background),
    );
    d.draw_rectangle_lines(canvas.0, canvas.1, canvas.2, canvas.3, ui::BORDER_STRONG);

    let (ox, oy, scale) = transform(canvas, board.width);
    let draw_stroke = |d: &mut RaylibDrawHandle, stroke: &Stroke| {
        let color = if stroke.tool == Tool::Eraser {
            color_of(board.background)
        } else {
            color_of(stroke.color)
        };
        let thickness = (stroke.width * scale).max(1.0);
        let point = |p: &[f32; 2]| Vector2::new(ox + p[0] * scale, oy + p[1] * scale);
        if stroke.points.len() == 1 {
            d.draw_circle_v(point(&stroke.points[0]), thickness / 2.0, color);
            return;
        }
        for pair in stroke.points.windows(2) {
            d.draw_line_ex(point(&pair[0]), point(&pair[1]), thickness, color);
        }
    };

    for stroke in &board.strokes {
        draw_stroke(d, stroke);
    }
    if let Some(current) = open.current.as_ref() {
        draw_stroke(d, current);
    }
}

// --------------------------------------------------------------------------
// Input
// --------------------------------------------------------------------------

pub fn handle_input(rl: &mut RaylibHandle) {
    if rl.is_key_pressed(KeyboardKey::KEY_ESCAPE) {
        close();
        return;
    }

    let ctrl = rl.is_key_down(KeyboardKey::KEY_LEFT_CONTROL)
        || rl.is_key_down(KeyboardKey::KEY_RIGHT_CONTROL);
    let shift = rl.is_key_down(KeyboardKey::KEY_LEFT_SHIFT)
        || rl.is_key_down(KeyboardKey::KEY_RIGHT_SHIFT);
    if ctrl && rl.is_key_pressed(KeyboardKey::KEY_Z) {
        if shift {
            redo();
        } else {
            undo();
        }
        return;
    }
    if ctrl && rl.is_key_pressed(KeyboardKey::KEY_Y) {
        redo();
        return;
    }
    if ctrl && rl.is_key_pressed(KeyboardKey::KEY_S) {
        save();
        return;
    }
    if ctrl && rl.is_key_pressed(KeyboardKey::KEY_W) {
        crate::editor::CLOSE_TAB_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
        return;
    }

    let rect = content_rect();
    let mouse = rl.get_mouse_position();
    let mx = mouse.x as i32;
    let my = mouse.y as i32;
    let pressed = rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT);
    let down = rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT);
    let released = rl.is_mouse_button_released(MouseButton::MOUSE_BUTTON_LEFT);

    if pressed {
        for (action, r) in action_rects(rect) {
            if hit(r, mx, my) {
                apply(action);
                return;
            }
        }
    }

    // Start a stroke on a canvas press.
    if pressed {
        if let Some(point) = canvas_point(mx, my) {
            let tool = *TOOL.read().unwrap();
            let color = *COLOR.read().unwrap();
            let width = if tool == Tool::Eraser {
                ERASER_WIDTH
            } else {
                *WIDTH.read().unwrap()
            };
            let mut open = OPEN.write().unwrap();
            if let Some(open) = open.as_mut() {
                open.current = Some(Stroke {
                    tool,
                    color,
                    width,
                    points: vec![point],
                });
            }
        }
    }

    // Extend the stroke while the button stays down.
    if down {
        if let Some(point) = canvas_point(mx, my) {
            let mut open = OPEN.write().unwrap();
            if let Some(open) = open.as_mut() {
                if let Some(current) = open.current.as_mut() {
                    let last = *current.points.last().unwrap();
                    let dx = point[0] - last[0];
                    let dy = point[1] - last[1];
                    // Drop micro-movements so a slow drag does not balloon the
                    // JSON with thousands of nearly identical points.
                    if dx * dx + dy * dy >= 4.0 {
                        current.points.push(point);
                    }
                }
            }
        }
    }

    // Commit the finished stroke (even a single click leaves a dot).
    if released {
        let finished = {
            let mut open = OPEN.write().unwrap();
            open.as_mut().and_then(|open| {
                let stroke = open.current.take()?;
                record(open, Edit::Stroke(stroke.clone()));
                open.board.strokes.push(stroke);
                open.dirty = true;
                Some(())
            })
        };
        if finished.is_some() {
            save();
        }
    }
}

fn canvas_point(px: i32, py: i32) -> Option<[f32; 2]> {
    let open = OPEN.read().unwrap();
    let board = &open.as_ref()?.board;
    to_canvas(px, py, board.width, board.height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // The board state is process-wide, so tests that open/close it must not
    // interleave with each other.
    static LOCK: Mutex<()> = Mutex::new(());

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rg_board_{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn sidecar_is_named_after_the_markdown_file() {
        let note = Path::new("/tmp/notes/My Note.md");
        assert_eq!(
            path_for(note),
            PathBuf::from("/tmp/notes/My Note.board.json")
        );
    }

    #[test]
    fn document_round_trips_as_json() {
        let board = Board {
            strokes: vec![Stroke {
                tool: Tool::Pen,
                color: [10, 20, 30],
                width: 4.5,
                points: vec![[1.0, 2.0], [3.5, 4.5]],
            }],
            ..Board::default()
        };
        let json = serde_json::to_string_pretty(&board).unwrap();
        let back: Board = serde_json::from_str(&json).unwrap();
        assert_eq!(back, board);
        assert!(json.contains("\"tool\": \"pen\""));
        assert!(json.contains("\"version\": 1"));
    }

    #[test]
    fn open_creates_and_saves_a_board() {
        let _guard = LOCK.lock().unwrap();
        let root = temp_root("open");
        let note = root.join("note.md");
        std::fs::write(&note, "hello").unwrap();

        assert!(!has_board(&note));
        assert!(open(&note));
        assert!(has_board(&note), "first open creates the sidecar");

        // A stroke made through the model persists on close.
        {
            let mut open = OPEN.write().unwrap();
            let open = open.as_mut().unwrap();
            open.board.strokes.push(Stroke {
                tool: Tool::Pen,
                color: DEFAULT_COLOR,
                width: DEFAULT_WIDTH,
                points: vec![[10.0, 10.0], [20.0, 20.0]],
            });
            open.dirty = true;
        }
        close();

        let saved = load(&path_for(&note)).unwrap();
        assert_eq!(saved.strokes.len(), 1);
        assert_eq!(saved.strokes[0].points.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_board_is_not_overwritten() {
        let _guard = LOCK.lock().unwrap();
        let root = temp_root("corrupt");
        let note = root.join("note.md");
        std::fs::write(&note, "hello").unwrap();
        std::fs::write(path_for(&note), "not json").unwrap();

        assert!(!open(&note), "a broken board must refuse to open");
        assert!(!is_open());
        assert_eq!(
            std::fs::read_to_string(path_for(&note)).unwrap(),
            "not json"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn undo_and_redo_track_strokes() {
        let _guard = LOCK.lock().unwrap();
        let root = temp_root("undo");
        let note = root.join("note.md");
        std::fs::write(&note, "x").unwrap();

        assert!(open(&note));
        {
            let mut open = OPEN.write().unwrap();
            let open = open.as_mut().unwrap();
            record(
                open,
                Edit::Stroke(Stroke {
                    tool: Tool::Pen,
                    color: DEFAULT_COLOR,
                    width: DEFAULT_WIDTH,
                    points: vec![[1.0, 2.0], [3.0, 4.0]],
                }),
            );
            open.board.strokes.push(Stroke {
                tool: Tool::Pen,
                color: DEFAULT_COLOR,
                width: DEFAULT_WIDTH,
                points: vec![[1.0, 2.0], [3.0, 4.0]],
            });
            open.dirty = true;
        }
        assert_eq!(OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(), 1);

        undo();
        assert_eq!(OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(), 0);

        redo();
        assert_eq!(OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(), 1);

        close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn background_change_is_undoable() {
        let _guard = LOCK.lock().unwrap();
        let root = temp_root("bg");
        let note = root.join("note.md");
        std::fs::write(&note, "x").unwrap();

        assert!(open(&note));
        let original = OPEN.read().unwrap().as_ref().unwrap().board.background;
        set_background([34, 36, 42]);
        assert_eq!(
            OPEN.read().unwrap().as_ref().unwrap().board.background,
            [34, 36, 42]
        );

        undo();
        assert_eq!(
            OPEN.read().unwrap().as_ref().unwrap().board.background,
            original
        );

        redo();
        assert_eq!(
            OPEN.read().unwrap().as_ref().unwrap().board.background,
            [34, 36, 42]
        );

        close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_board_is_undoable() {
        let _guard = LOCK.lock().unwrap();
        let root = temp_root("clear");
        let note = root.join("note.md");
        std::fs::write(&note, "x").unwrap();

        assert!(open(&note));
        {
            let mut open = OPEN.write().unwrap();
            let open = open.as_mut().unwrap();
            record(
                open,
                Edit::Stroke(Stroke {
                    tool: Tool::Pen,
                    color: DEFAULT_COLOR,
                    width: DEFAULT_WIDTH,
                    points: vec![[0.0, 0.0]],
                }),
            );
            open.board.strokes.push(Stroke {
                tool: Tool::Pen,
                color: DEFAULT_COLOR,
                width: DEFAULT_WIDTH,
                points: vec![[0.0, 0.0]],
            });
            open.dirty = true;
        }
        clear_board();
        assert!(OPEN.read().unwrap().as_ref().unwrap().board.strokes.is_empty());

        undo();
        assert_eq!(OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(), 1);

        close();
        let _ = std::fs::remove_dir_all(&root);
    }
}

