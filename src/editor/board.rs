// An attached, vector whiteboard: freehand strokes stored as a small JSON
// sidecar next to the note (`note.md` -> `note.board.json`).
//
// The board is lazy: nothing exists on disk until the user asks for one from
// the graph context menu or opens an existing board from the editor header.
// Coordinates are logical canvas units, so the drawing is independent of the
// panel size and stays crisp at any zoom.

use raylib::ffi;
use raylib::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};

use crate::config;
use crate::editor::text;
use crate::ui;

// Logical canvas size. Fixed so a stroke's coordinates never shift when the
// panel is resized; the whole canvas is scaled to fit the visible area.
pub const CANVAS_W: u32 = 2000;
pub const CANVAS_H: u32 = 1500;

const DEFAULT_COLOR: [u8; 3] = [17, 17, 17];
// Widths are logical canvas units. At the fit scale (about 0.3 px/unit) 10 is
// a 3 px pen and 60 is an 18 px eraser.
const DEFAULT_WIDTH: f32 = 10.0;
const DEFAULT_ERASER_WIDTH: f32 = 60.0;
const PEN_MIN: f32 = 2.0;
const PEN_MAX: f32 = 48.0;
const ERASER_MIN: f32 = 8.0;
const ERASER_MAX: f32 = 140.0;
const SIZE_STEP: f32 = 2.0;

// Board zoom is separate from text zoom. 1.0 is fit-to-panel.
const ZOOM_MIN: f32 = 0.25;
const ZOOM_MAX: f32 = 8.0;
const ZOOM_STEP: f32 = 1.25;

// Logical distance between rendered/erased samples. Small enough for smooth
// ink at fit scale, large enough that grain does not flood the frame.
const SAMPLE_STEP: f32 = 6.0;

// Toolbar metrics in base UI pixels (scaled by the global text zoom).
const TOOLBAR_H: i32 = 42;
const BUTTON_H: i32 = 26;
const BUTTON_GAP: i32 = 8;
const SIDE_PAD: i32 = 14;
const SIDE_BAR_W: i32 = 78;
const SIDE_GAP: i32 = 12;
const PEN_W: i32 = 54;
const ERASER_W: i32 = 64;
const CLEAR_W: i32 = 54;
const SWATCH: i32 = 24;

// Palette offered by v1. The first entry is the default ink.
const COLORS: [[u8; 3]; 4] = [DEFAULT_COLOR, [206, 68, 58], [38, 110, 214], [44, 154, 88]];

// Paper colours. Changing one is an undoable edit like any stroke.
const BACKGROUNDS: [[u8; 3]; 4] = [[255, 255, 255], [247, 243, 231], [34, 36, 42], [42, 55, 68]];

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
    // Per-point pressure, aligned with `points`. Old boards omit it; empty
    // means uniform width, so v1 files stay readable without migration.
    #[serde(default)]
    pub pressures: Vec<f32>,
}

impl Stroke {
    pub fn pressure_at(&self, index: usize) -> f32 {
        self.pressures
            .get(index)
            .copied()
            .unwrap_or(1.0)
            .clamp(0.05, 1.0)
    }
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
    // Erasing splits/removes earlier strokes, so the whole stroke list is the
    // cheapest reliable inverse. Boards are small and history is capped.
    Strokes {
        before: Vec<Stroke>,
        after: Vec<Stroke>,
    },
    Clear(Vec<Stroke>),
    Background {
        before: [u8; 3],
        after: [u8; 3],
    },
}

static OPEN: RwLock<Option<OpenBoard>> = RwLock::new(None);
static TOOL: RwLock<Tool> = RwLock::new(Tool::Pen);
static COLOR: RwLock<[u8; 3]> = RwLock::new(DEFAULT_COLOR);
static PEN_SIZE: RwLock<f32> = RwLock::new(DEFAULT_WIDTH);
static ERASER_SIZE: RwLock<f32> = RwLock::new(DEFAULT_ERASER_WIDTH);
static ZOOM: RwLock<f32> = RwLock::new(1.0);
static PAN: RwLock<[f32; 2]> = RwLock::new([0.0, 0.0]);
static ZOOM_DRAG: AtomicBool = AtomicBool::new(false);
static PAN_LAST: Mutex<Option<[f32; 2]>> = Mutex::new(None);
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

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
    set_custom_cursor(false);
    ZOOM_DRAG.store(false, Ordering::Relaxed);
    *PAN_LAST.lock().unwrap() = None;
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

// Drawable area below the toolbar. Strokes, zoom and the custom cursor are
// clipped to this rect; the side bar sits inside its left edge.
fn view_rect(rect: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    let top = rect.1 + toolbar_h();
    (rect.0, top, rect.2, (rect.3 - toolbar_h()).max(1))
}

// The vertical control rail: pen size, eraser size and the zoom slider.
fn side_bar_rect(rect: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    let pad = config::scaled_size(10);
    let w = config::scaled_size(SIDE_BAR_W);
    let view = view_rect(rect);
    (view.0 + pad, view.1 + pad, w, (view.3 - 2 * pad).max(1))
}

// Drawing area left of the control rail, below the toolbar.
fn view_area(rect: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    let pad = config::scaled_size(16);
    let bar = side_bar_rect(rect);
    let left = bar.0 + bar.2 + config::scaled_size(SIDE_GAP);
    let top = rect.1 + toolbar_h() + pad;
    (
        left,
        top,
        (rect.0 + rect.2 - pad - left).max(1),
        (rect.3 - toolbar_h() - 2 * pad).max(1),
    )
}

fn base_scale(rect: (i32, i32, i32, i32), width: u32, height: u32) -> f32 {
    let (_, _, avail_w, avail_h) = view_area(rect);
    (avail_w as f32 / width.max(1) as f32).min(avail_h as f32 / height.max(1) as f32)
}

// Fit the logical canvas into the area left of the control rail, then apply
// board zoom/pan around that fitted centre. Returns screen pixels.
fn canvas_rect(rect: (i32, i32, i32, i32), width: u32, height: u32) -> (i32, i32, i32, i32) {
    let (left, top, avail_w, avail_h) = view_area(rect);
    let fit = base_scale(rect, width, height);
    let zoom = *ZOOM.read().unwrap();
    let scale = fit * zoom;
    let w = (width.max(1) as f32 * scale).round().max(1.0) as i32;
    let h = (height.max(1) as f32 * scale).round().max(1.0) as i32;
    let base_w = (width.max(1) as f32 * fit).round().max(1.0) as i32;
    let base_h = (height.max(1) as f32 * fit).round().max(1.0) as i32;
    let pan = *PAN.read().unwrap();
    let x = left + avail_w / 2 - base_w / 2 + pan[0].round() as i32;
    let y = top + avail_h / 2 - base_h / 2 + pan[1].round() as i32;
    (x, y, w, h)
}

// Scale + origin of the logical canvas inside its fitted screen rectangle.
fn transform(canvas: (i32, i32, i32, i32), width: u32) -> (f32, f32, f32) {
    let scale = canvas.2 as f32 / width.max(1) as f32;
    (canvas.0 as f32, canvas.1 as f32, scale)
}

fn to_canvas(px: i32, py: i32, width: u32, height: u32) -> Option<[f32; 2]> {
    let rect = content_rect();
    if !hit(view_rect(rect), px, py) || hit(side_bar_rect(rect), px, py) {
        return None;
    }
    let canvas = canvas_rect(rect, width, height);
    if px < canvas.0 || px > canvas.0 + canvas.2 || py < canvas.1 || py > canvas.1 + canvas.3 {
        return None;
    }
    let (ox, oy, scale) = transform(canvas, width);
    Some([(px as f32 - ox) / scale, (py as f32 - oy) / scale])
}

fn zoom_to_t(zoom: f32) -> f32 {
    (zoom.clamp(ZOOM_MIN, ZOOM_MAX).ln() - ZOOM_MIN.ln()) / (ZOOM_MAX.ln() - ZOOM_MIN.ln())
}

fn t_to_zoom(t: f32) -> f32 {
    ZOOM_MIN * (ZOOM_MAX / ZOOM_MIN).powf(t.clamp(0.0, 1.0))
}

// Keep at least a sliver of the canvas on screen after a zoom or pan.
fn clamp_pan() {
    let guard = OPEN.read().unwrap();
    let Some(board) = guard.as_ref().map(|open| &open.board) else {
        return;
    };
    let rect = content_rect();
    let (_, _, avail_w, avail_h) = view_area(rect);
    let zoom = *ZOOM.read().unwrap();
    let fit = base_scale(rect, board.width, board.height);
    let cw = board.width as f32 * fit * zoom;
    let ch = board.height as f32 * fit * zoom;
    let margin = config::scaled_size(24) as f32;
    let max_x = ((cw - avail_w as f32) / 2.0).max(0.0) + margin;
    let max_y = ((ch - avail_h as f32) / 2.0).max(0.0) + margin;
    let mut pan = PAN.write().unwrap();
    pan[0] = pan[0].clamp(-max_x, max_x);
    pan[1] = pan[1].clamp(-max_y, max_y);
}

fn set_zoom(value: f32) {
    *ZOOM.write().unwrap() = value.clamp(ZOOM_MIN, ZOOM_MAX);
    clamp_pan();
}

fn pan_by(dx: f32, dy: f32) {
    let mut pan = PAN.write().unwrap();
    pan[0] += dx;
    pan[1] += dy;
    drop(pan);
    clamp_pan();
}

fn reset_view() {
    *PAN.write().unwrap() = [0.0, 0.0];
    set_zoom(1.0);
}

fn clamp_pen(value: f32) -> f32 {
    value.clamp(PEN_MIN, PEN_MAX)
}

fn clamp_eraser(value: f32) -> f32 {
    value.clamp(ERASER_MIN, ERASER_MAX)
}

fn effective_tool() -> Tool {
    if crate::stylus::eraser_active() {
        Tool::Eraser
    } else {
        *TOOL.read().unwrap()
    }
}

// Hover uses the last pen end seen; drawing only erases while the nib is down.
fn cursor_tool() -> Tool {
    if crate::stylus::eraser_selected() {
        Tool::Eraser
    } else {
        *TOOL.read().unwrap()
    }
}

fn tool_width(tool: Tool) -> f32 {
    if tool == Tool::Eraser {
        *ERASER_SIZE.read().unwrap()
    } else {
        *PEN_SIZE.read().unwrap()
    }
}

fn set_custom_cursor(show: bool) {
    let was_hidden = CURSOR_HIDDEN.swap(show, Ordering::Relaxed);
    if show && !was_hidden {
        unsafe { ffi::HideCursor() };
    } else if !show && was_hidden {
        unsafe { ffi::ShowCursor() };
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SideControl {
    PenLess,
    PenMore,
    EraserLess,
    EraserMore,
    ZoomLess,
    ZoomMore,
    ZoomReset,
    ZoomTrack,
}

// Left rail: two size steppers over a zoom slider with discrete +/- and reset.
fn side_controls(rect: (i32, i32, i32, i32)) -> Vec<(SideControl, (i32, i32, i32, i32))> {
    let bar = side_bar_rect(rect);
    let pad = config::scaled_size(8);
    let x = bar.0 + pad;
    let w = (bar.2 - 2 * pad).max(1);
    let btn = config::scaled_size(22);
    let gap = config::scaled_size(6);
    let half = (w - gap) / 2;
    let label_h = config::scaled_size(14);
    let mut y = bar.1 + pad + label_h;

    let mut out = Vec::new();
    out.push((SideControl::PenLess, (x, y, half, btn)));
    out.push((SideControl::PenMore, (x + half + gap, y, half, btn)));
    y += btn + config::scaled_size(18) + label_h;

    out.push((SideControl::EraserLess, (x, y, half, btn)));
    out.push((SideControl::EraserMore, (x + half + gap, y, half, btn)));
    y += btn + config::scaled_size(18) + label_h;

    out.push((SideControl::ZoomLess, (x, y, half, btn)));
    out.push((SideControl::ZoomMore, (x + half + gap, y, half, btn)));
    y += btn + gap;
    out.push((SideControl::ZoomReset, (x, y, w, btn)));
    y += btn + gap + config::scaled_size(8);

    let track_w = config::scaled_size(10);
    let track_h = (bar.1 + bar.3 - pad - y).max(config::scaled_size(40));
    out.push((
        SideControl::ZoomTrack,
        (x + (w - track_w) / 2, y, track_w, track_h),
    ));
    out
}

fn zoom_from_track(track: (i32, i32, i32, i32), my: i32) -> f32 {
    // Top of the track is high zoom, bottom is low zoom.
    let t = 1.0 - (my - track.1) as f32 / track.3.max(1) as f32;
    t_to_zoom(t)
}

fn apply_side(control: SideControl, track: (i32, i32, i32, i32), my: i32) {
    match control {
        SideControl::PenLess => {
            let value = *PEN_SIZE.read().unwrap() - SIZE_STEP;
            *PEN_SIZE.write().unwrap() = clamp_pen(value);
        }
        SideControl::PenMore => {
            let value = *PEN_SIZE.read().unwrap() + SIZE_STEP;
            *PEN_SIZE.write().unwrap() = clamp_pen(value);
        }
        SideControl::EraserLess => {
            let value = *ERASER_SIZE.read().unwrap() - SIZE_STEP * 2.0;
            *ERASER_SIZE.write().unwrap() = clamp_eraser(value);
        }
        SideControl::EraserMore => {
            let value = *ERASER_SIZE.read().unwrap() + SIZE_STEP * 2.0;
            *ERASER_SIZE.write().unwrap() = clamp_eraser(value);
        }
        SideControl::ZoomLess => set_zoom(*ZOOM.read().unwrap() / ZOOM_STEP),
        SideControl::ZoomMore => set_zoom(*ZOOM.read().unwrap() * ZOOM_STEP),
        SideControl::ZoomReset => reset_view(),
        SideControl::ZoomTrack => {
            ZOOM_DRAG.store(true, Ordering::Relaxed);
            set_zoom(zoom_from_track(track, my));
        }
    }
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
        Edit::Strokes { before, after } => {
            board.strokes = if forward {
                after.clone()
            } else {
                before.clone()
            };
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
// Erasing: cut the eraser path out of earlier pen strokes.
// --------------------------------------------------------------------------

fn distance_to_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 <= f32::EPSILON {
        return ((p[0] - a[0]).powi(2) + (p[1] - a[1]).powi(2)).sqrt();
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0);
    let cx = a[0] + t * dx;
    let cy = a[1] + t * dy;
    ((p[0] - cx).powi(2) + (p[1] - cy).powi(2)).sqrt()
}

// Resample a stroke so erasure can cut anywhere along a segment, not just at
// the original points. Pressure is interpolated with the position.
fn sampled_points(stroke: &Stroke) -> Vec<([f32; 2], f32)> {
    if stroke.points.len() == 1 {
        return vec![(stroke.points[0], stroke.pressure_at(0))];
    }
    let mut out = Vec::new();
    for (i, pair) in stroke.points.windows(2).enumerate() {
        let dx = pair[1][0] - pair[0][0];
        let dy = pair[1][1] - pair[0][1];
        let steps = ((dx * dx + dy * dy).sqrt() / SAMPLE_STEP).ceil().max(1.0) as usize;
        let p0 = stroke.pressure_at(i);
        let p1 = stroke.pressure_at(i + 1);
        for step in 0..steps {
            let t = step as f32 / steps as f32;
            out.push((
                [pair[0][0] + t * dx, pair[0][1] + t * dy],
                p0 + (p1 - p0) * t,
            ));
        }
    }
    let last = stroke.points.len() - 1;
    out.push((stroke.points[last], stroke.pressure_at(last)));
    out
}

fn point_erased(point: [f32; 2], ink_half_width: f32, eraser: &Stroke) -> bool {
    let mut erased = false;
    if eraser.points.len() == 1 {
        let radius = ink_half_width + 0.5 * eraser.width * eraser.pressure_at(0);
        erased = distance_to_segment(point, eraser.points[0], eraser.points[0]) <= radius;
    } else {
        for (i, pair) in eraser.points.windows(2).enumerate() {
            let radius = ink_half_width + 0.5 * eraser.width * eraser.pressure_at(i);
            if distance_to_segment(point, pair[0], pair[1]) <= radius {
                erased = true;
                break;
            }
        }
    }
    erased
}

fn piece(stroke: &Stroke, samples: &[([f32; 2], f32)]) -> Stroke {
    Stroke {
        tool: stroke.tool,
        color: stroke.color,
        width: stroke.width,
        points: samples.iter().map(|sample| sample.0).collect(),
        pressures: samples.iter().map(|sample| sample.1).collect(),
    }
}

fn split_by_eraser(stroke: &Stroke, eraser: &Stroke) -> Vec<Stroke> {
    if stroke.tool == Tool::Eraser {
        return vec![stroke.clone()];
    }
    let samples = sampled_points(stroke);
    let erased = |point: [f32; 2], pressure: f32| {
        let ink_half_width = 0.5 * stroke.width.max(1.0) * pressure.max(0.2);
        point_erased(point, ink_half_width, eraser)
    };
    if !samples
        .iter()
        .any(|(point, pressure)| erased(*point, *pressure))
    {
        return vec![stroke.clone()];
    }

    let mut pieces = Vec::new();
    let mut kept: Vec<([f32; 2], f32)> = Vec::new();
    for (point, pressure) in samples {
        if erased(point, pressure) {
            if !kept.is_empty() {
                pieces.push(piece(stroke, &kept));
                kept.clear();
            }
        } else {
            kept.push((point, pressure));
        }
    }
    if !kept.is_empty() {
        pieces.push(piece(stroke, &kept));
    }
    pieces
}

// Returns the pre-erase stroke list when anything was actually removed, so the
// caller can record one reversible edit.
fn erase_strokes(board: &mut Board, eraser: &Stroke) -> Option<Vec<Stroke>> {
    let before = board.strokes.clone();
    let mut after = Vec::new();
    for stroke in &before {
        after.extend(split_by_eraser(stroke, eraser));
    }
    if after == before {
        return None;
    }
    board.strokes = after;
    Some(before)
}

// --------------------------------------------------------------------------
// Ink rendering. A stroke is a chain of soft, pressure-sized dabs with a
// deterministic tooth, not a hard polygon of flat-coloured segments.
// --------------------------------------------------------------------------

fn color_of(rgb: [u8; 3]) -> Color {
    Color::new(rgb[0], rgb[1], rgb[2], 255)
}

// Small hash used only for repeatable grain. A stroke must look the same every
// frame, so no time- or pointer-dependent randomness.
fn grain(seed: u32) -> f32 {
    let mut x = seed.wrapping_mul(0x9e37_79b9) ^ 0x85eb_ca6b;
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x as f32 / u32::MAX as f32
}

fn taper(index: usize, count: usize) -> f32 {
    if count <= 1 {
        return 1.0;
    }
    let band = ((count as f32 * 0.12).round() as usize).max(2);
    let edge = (index.min(count - 1 - index) + 1) as f32 / (band as f32 + 1.0);
    let t = edge.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn draw_ink(
    d: &mut impl RaylibDraw,
    stroke: &Stroke,
    origin: (f32, f32),
    scale: f32,
    stroke_index: usize,
    background: [u8; 3],
) {
    let samples = sampled_points(stroke);
    let count = samples.len();
    for (i, (point, pressure)) in samples.iter().enumerate() {
        let x = origin.0 + point[0] * scale;
        let y = origin.1 + point[1] * scale;
        let radius = ((stroke.width * scale * 0.5)
            * pressure.clamp(0.12, 1.0)
            * (0.35 + 0.65 * taper(i, count)))
        .max(0.45);
        let seed = (stroke_index as u32).wrapping_mul(7919) ^ (i as u32).wrapping_mul(131);
        let center = Vector2::new(x, y);

        d.draw_circle_v(
            center,
            radius,
            Color::new(stroke.color[0], stroke.color[1], stroke.color[2], 155),
        );

        // One dark fleck per dab, plus a paper-tooth gap on alternate dabs.
        // Grain is cheap, but drawing it for every pixel of a long stroke is
        // what made the pointer feel laggy, so keep the dab count moderate.
        if radius > 1.0 {
            let s = seed ^ 0x517c_c1d7;
            let angle = grain(s) * std::f32::consts::TAU;
            let distance = grain(s + 1) * radius * 0.85;
            let dot = 0.35 + grain(s + 2) * radius * 0.22;
            let offset = Vector2::new(x + angle.cos() * distance, y + angle.sin() * distance);
            let alpha = 30 + (grain(s + 3) * 55.0) as u8;
            d.draw_circle_v(
                offset,
                dot,
                Color::new(stroke.color[0], stroke.color[1], stroke.color[2], alpha),
            );
        }
        if radius > 1.2 && i % 2 == 0 {
            let s = seed ^ 0xa5a5_a5a5;
            let angle = grain(s) * std::f32::consts::TAU;
            let distance = grain(s + 1) * radius * 0.55;
            let dot = 0.4 + grain(s + 2) * radius * 0.16;
            let offset = Vector2::new(x + angle.cos() * distance, y + angle.sin() * distance);
            let alpha = 25 + (grain(s + 3) * 35.0) as u8;
            d.draw_circle_v(
                offset,
                dot,
                Color::new(background[0], background[1], background[2], alpha),
            );
        }
    }
}

fn draw_flat_stroke(
    d: &mut impl RaylibDraw,
    stroke: &Stroke,
    origin: (f32, f32),
    scale: f32,
    color: Color,
) {
    let thickness = (stroke.width * scale).max(1.0);
    let point = |p: &[f32; 2]| Vector2::new(origin.0 + p[0] * scale, origin.1 + p[1] * scale);
    if stroke.points.len() == 1 {
        d.draw_circle_v(point(&stroke.points[0]), thickness / 2.0, color);
        return;
    }
    for pair in stroke.points.windows(2) {
        d.draw_line_ex(point(&pair[0]), point(&pair[1]), thickness, color);
    }
}

// Contrast for the custom cursor and its size label on any paper colour.
fn cursor_color(background: [u8; 3]) -> Color {
    let luminance = 0.2126 * background[0] as f32
        + 0.7152 * background[1] as f32
        + 0.0722 * background[2] as f32;
    if luminance > 140.0 {
        Color::new(30, 30, 30, 230)
    } else {
        Color::new(240, 240, 240, 230)
    }
}

pub fn draw(d: &mut RaylibDrawHandle) {
    let rect = content_rect();
    let open = OPEN.read().unwrap();
    let Some(open) = open.as_ref() else {
        set_custom_cursor(false);
        return;
    };
    let board = &open.board;
    let canvas = canvas_rect(rect, board.width, board.height);
    let view = view_rect(rect);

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

    let tool = cursor_tool();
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
                    if active {
                        ui::ACCENT
                    } else {
                        ui::BORDER_STRONG
                    },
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

    let mouse = unsafe { ffi::GetMousePosition() };
    let mx = mouse.x as i32;
    let my = mouse.y as i32;
    let over_canvas = to_canvas(mx, my, board.width, board.height).is_some();

    // Ink, chrome and the custom cursor all clip to the board viewport.
    d.draw_scissor_mode(view.0, view.1, view.2, view.3, |mut d| {
        d.draw_rectangle(
            canvas.0,
            canvas.1,
            canvas.2,
            canvas.3,
            color_of(board.background),
        );
        d.draw_rectangle_lines(canvas.0, canvas.1, canvas.2, canvas.3, ui::BORDER_STRONG);

        let origin = (canvas.0 as f32, canvas.1 as f32);
        let scale = canvas.2 as f32 / board.width.max(1) as f32;
        for (index, stroke) in board.strokes.iter().enumerate() {
            if stroke.tool == Tool::Eraser {
                // Boards saved before true erasing stored paint-over strokes.
                draw_flat_stroke(&mut d, stroke, origin, scale, color_of(board.background));
            } else {
                draw_ink(&mut d, stroke, origin, scale, index, board.background);
            }
        }
        if let Some(current) = open.current.as_ref() {
            if current.tool == Tool::Eraser {
                draw_flat_stroke(&mut d, current, origin, scale, color_of(board.background));
            } else {
                draw_ink(
                    &mut d,
                    current,
                    origin,
                    scale,
                    board.strokes.len(),
                    board.background,
                );
            }
        }

        // Left rail: two size steppers, zoom buttons/reset, then the slider.
        let bar = side_bar_rect(rect);
        let bar_rect = Rectangle::new(bar.0 as f32, bar.1 as f32, bar.2 as f32, bar.3 as f32);
        ui::surface(&mut d, bar_rect, 0.18, ui::SURFACE);
        ui::border(&mut d, bar_rect, 0.18, ui::BORDER);

        let controls = side_controls(rect);
        let small = config::scaled_size(11);
        let find = |control| {
            controls
                .iter()
                .find(|(candidate, _)| *candidate == control)
                .map(|(_, r)| *r)
                .expect("side control exists")
        };
        let (pen_less, pen_more) = (find(SideControl::PenLess), find(SideControl::PenMore));
        let (erase_less, erase_more) =
            (find(SideControl::EraserLess), find(SideControl::EraserMore));
        let (zoom_less, zoom_more) = (find(SideControl::ZoomLess), find(SideControl::ZoomMore));
        let center_of = |a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)| (a.0 + b.0 + b.2) / 2;

        let label = format!("Pen {}", PEN_SIZE.read().unwrap().round() as i32);
        let cx = center_of(pen_less, pen_more);
        let tw = text::measure(&d, &label, small);
        text::draw(
            &mut d,
            &label,
            cx - tw / 2,
            pen_less.1 - small - 2,
            small,
            ui::TEXT_SECONDARY,
        );
        let label = format!("Erase {}", ERASER_SIZE.read().unwrap().round() as i32);
        let cx = center_of(erase_less, erase_more);
        let tw = text::measure(&d, &label, small);
        text::draw(
            &mut d,
            &label,
            cx - tw / 2,
            erase_less.1 - small - 2,
            small,
            ui::TEXT_SECONDARY,
        );
        let zoom = *ZOOM.read().unwrap();
        let label = format!("Zoom {:.0}%", zoom * 100.0);
        let cx = center_of(zoom_less, zoom_more);
        let tw = text::measure(&d, &label, small);
        text::draw(
            &mut d,
            &label,
            cx - tw / 2,
            zoom_less.1 - small - 2,
            small,
            ui::TEXT_SECONDARY,
        );

        for (control, r) in controls {
            if control == SideControl::ZoomTrack {
                let track = Rectangle::new(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32);
                ui::surface(&mut d, track, 0.5, ui::PANEL_SOLID);
                ui::border(&mut d, track, 0.5, ui::BORDER);
                let thumb_h = (r.3 as f32 * 0.18).max(8.0).min(r.3 as f32) as i32;
                let thumb_y =
                    r.1 + ((1.0 - zoom_to_t(zoom)) * (r.3 - thumb_h) as f32).round() as i32;
                let thumb = Rectangle::new(
                    (r.0 - 3) as f32,
                    thumb_y as f32,
                    (r.2 + 6) as f32,
                    thumb_h as f32,
                );
                ui::surface(&mut d, thumb, 0.45, ui::ACCENT);
                continue;
            }
            let pill = Rectangle::new(r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32);
            ui::surface(&mut d, pill, 0.24, ui::SURFACE_RAISED);
            ui::border(&mut d, pill, 0.24, ui::BORDER);
            let label = match control {
                SideControl::PenLess | SideControl::EraserLess | SideControl::ZoomLess => "-",
                SideControl::PenMore | SideControl::EraserMore | SideControl::ZoomMore => "+",
                SideControl::ZoomReset => "Fit",
                SideControl::ZoomTrack => unreachable!(),
            };
            let tw = text::measure(&d, label, small);
            text::draw(
                &mut d,
                label,
                r.0 + (r.2 - tw) / 2,
                r.1 + (r.3 - small) / 2,
                small,
                ui::TEXT,
            );
        }

        // A ring sized to the current tool replaces the arrow over the canvas.
        if over_canvas {
            let ring_tool = cursor_tool();
            let size = tool_width(ring_tool);
            let radius = (size * scale * 0.5).max(3.0);
            let ink = cursor_color(board.background);
            d.draw_circle_lines(mx, my, radius, ink);
            d.draw_circle_lines(mx, my, 2.0, ink);
            let label = format!(
                "{} {}",
                if ring_tool == Tool::Pen { "P" } else { "E" },
                size.round() as i32
            );
            text::draw(
                &mut d,
                &label,
                mx + radius as i32 + 6,
                my - small / 2,
                small,
                ink,
            );
        }
    });

    set_custom_cursor(over_canvas);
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
    let shift =
        rl.is_key_down(KeyboardKey::KEY_LEFT_SHIFT) || rl.is_key_down(KeyboardKey::KEY_RIGHT_SHIFT);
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
    let view = view_rect(rect);
    let mouse = rl.get_mouse_position();
    let mx = mouse.x as i32;
    let my = mouse.y as i32;
    let pressed = rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT);
    let down = rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT);
    let released = rl.is_mouse_button_released(MouseButton::MOUSE_BUTTON_LEFT);
    let over_canvas = hit(view, mx, my) && !hit(side_bar_rect(rect), mx, my);

    if pressed {
        for (action, r) in action_rects(rect) {
            if hit(r, mx, my) {
                apply(action);
                return;
            }
        }
        let controls = side_controls(rect);
        let track = controls
            .iter()
            .find(|(control, _)| *control == SideControl::ZoomTrack)
            .map(|(_, r)| *r)
            .expect("zoom track exists");
        for (control, r) in controls {
            if hit(r, mx, my) {
                apply_side(control, track, my);
                return;
            }
        }
    }

    // A left drag on the slider owns the pointer until release.
    if ZOOM_DRAG.load(Ordering::Relaxed) {
        if down {
            let track = side_controls(rect)
                .into_iter()
                .find(|(control, _)| *control == SideControl::ZoomTrack)
                .map(|(_, r)| r)
                .expect("zoom track exists");
            set_zoom(zoom_from_track(track, my));
            return;
        }
        if released {
            ZOOM_DRAG.store(false, Ordering::Relaxed);
            return;
        }
    }

    // Wheel zooms the canvas; right-drag pans it. Left stays drawing.
    let wheel = rl.get_mouse_wheel_move();
    if wheel != 0.0 && over_canvas {
        let factor = ZOOM_STEP.powf(wheel as f32);
        set_zoom(*ZOOM.read().unwrap() * factor);
    }
    if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_RIGHT) && over_canvas {
        *PAN_LAST.lock().unwrap() = Some([mouse.x, mouse.y]);
    }
    if rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_RIGHT) {
        let mut last = PAN_LAST.lock().unwrap();
        if let Some(last) = last.as_mut() {
            let dx = mouse.x - last[0];
            let dy = mouse.y - last[1];
            if dx != 0.0 || dy != 0.0 {
                *last = [mouse.x, mouse.y];
                pan_by(dx, dy);
            }
        }
    }
    if rl.is_mouse_button_released(MouseButton::MOUSE_BUTTON_RIGHT) {
        *PAN_LAST.lock().unwrap() = None;
    }

    // Start a stroke on a canvas press. Eraser pressure uses the same sensor.
    if pressed {
        if let Some(point) = canvas_point(mx, my) {
            let tool = effective_tool();
            let color = *COLOR.read().unwrap();
            let pressure = crate::stylus::pressure();
            let mut open = OPEN.write().unwrap();
            if let Some(open) = open.as_mut() {
                open.current = Some(Stroke {
                    tool,
                    color,
                    width: tool_width(tool),
                    points: vec![point],
                    pressures: vec![pressure],
                });
            }
        }
    }

    // Extend the stroke while the button stays down.
    if down {
        if let Some(point) = canvas_point(mx, my) {
            let pressure = crate::stylus::pressure();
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
                        current.pressures.push(pressure);
                    }
                }
            }
        }
    }

    // Commit the finished stroke. Pen strokes are kept; eraser strokes cut
    // earlier ink and are recorded as a reversible whole-list edit.
    if released {
        let changed = {
            let mut open = OPEN.write().unwrap();
            let Some(open) = open.as_mut() else {
                return;
            };
            let Some(stroke) = open.current.take() else {
                return;
            };
            if stroke.tool == Tool::Eraser {
                match erase_strokes(&mut open.board, &stroke) {
                    Some(before) => {
                        let after = open.board.strokes.clone();
                        record(open, Edit::Strokes { before, after });
                        open.dirty = true;
                        true
                    }
                    None => false,
                }
            } else {
                record(open, Edit::Stroke(stroke.clone()));
                open.board.strokes.push(stroke);
                open.dirty = true;
                true
            }
        };
        if changed {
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
                pressures: vec![0.8, 1.0],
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
    fn old_boards_without_pressure_still_load() {
        let json = r#"{
            "version": 1,
            "width": 2000,
            "height": 1500,
            "background": [255, 255, 255],
            "strokes": [{
                "tool": "pen",
                "color": [0, 0, 0],
                "width": 4.0,
                "points": [[1.0, 2.0], [3.0, 4.0]]
            }]
        }"#;
        let board: Board = serde_json::from_str(json).unwrap();
        assert!(board.strokes[0].pressures.is_empty());
        assert_eq!(board.strokes[0].pressure_at(0), 1.0);
    }

    #[test]
    fn zoom_band_maps_both_ways() {
        for zoom in [ZOOM_MIN, 0.5, 1.0, 2.0, ZOOM_MAX] {
            assert!((t_to_zoom(zoom_to_t(zoom)) - zoom).abs() < 0.001);
        }
    }

    #[test]
    fn eraser_cuts_ink_and_is_undoable() {
        let _guard = LOCK.lock().unwrap();
        let root = temp_root("erase");
        let note = root.join("note.md");
        std::fs::write(&note, "x").unwrap();
        assert!(open(&note));

        let ink = Stroke {
            tool: Tool::Pen,
            color: DEFAULT_COLOR,
            width: 10.0,
            points: vec![[0.0, 0.0], [100.0, 0.0]],
            pressures: vec![1.0, 1.0],
        };
        let eraser = Stroke {
            tool: Tool::Eraser,
            color: DEFAULT_COLOR,
            width: 20.0,
            points: vec![[50.0, 0.0]],
            pressures: vec![1.0],
        };
        {
            let mut state = OPEN.write().unwrap();
            let state = state.as_mut().unwrap();
            state.board.strokes.push(ink.clone());
            let before = erase_strokes(&mut state.board, &eraser).unwrap();
            let after = state.board.strokes.clone();
            record(state, Edit::Strokes { before, after });
        }
        let guard = OPEN.read().unwrap();
        let after = &guard.as_ref().unwrap().board.strokes;
        assert_eq!(after.len(), 2, "eraser splits the stroke in two");
        drop(guard);

        undo();
        let guard = OPEN.read().unwrap();
        let restored = &guard.as_ref().unwrap().board.strokes;
        assert_eq!(restored, &vec![ink]);
        drop(guard);

        close();
        let _ = std::fs::remove_dir_all(&root);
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
                pressures: vec![1.0, 1.0],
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
                    pressures: vec![1.0, 1.0],
                }),
            );
            open.board.strokes.push(Stroke {
                tool: Tool::Pen,
                color: DEFAULT_COLOR,
                width: DEFAULT_WIDTH,
                points: vec![[1.0, 2.0], [3.0, 4.0]],
                pressures: vec![1.0, 1.0],
            });
            open.dirty = true;
        }
        assert_eq!(
            OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(),
            1
        );

        undo();
        assert_eq!(
            OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(),
            0
        );

        redo();
        assert_eq!(
            OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(),
            1
        );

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
                    pressures: vec![1.0],
                }),
            );
            open.board.strokes.push(Stroke {
                tool: Tool::Pen,
                color: DEFAULT_COLOR,
                width: DEFAULT_WIDTH,
                points: vec![[0.0, 0.0]],
                pressures: vec![1.0],
            });
            open.dirty = true;
        }
        clear_board();
        assert!(
            OPEN.read()
                .unwrap()
                .as_ref()
                .unwrap()
                .board
                .strokes
                .is_empty()
        );

        undo();
        assert_eq!(
            OPEN.read().unwrap().as_ref().unwrap().board.strokes.len(),
            1
        );

        close();
        let _ = std::fs::remove_dir_all(&root);
    }
}
