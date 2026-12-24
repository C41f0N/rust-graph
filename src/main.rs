use raylib::prelude::*;
use std::path::{Path, PathBuf};

mod app_config;
mod config;
mod dialog;
mod editor;
mod filesystem;
mod fonts;
mod frontmatter;
mod global_palette;
mod graph;
mod helpbar;
mod journal;
mod notice;
mod sidebar;
mod startup;
#[cfg(target_os = "linux")]
mod stylus;
#[cfg(not(target_os = "linux"))]
mod stylus {
    pub fn pressure() -> f32 {
        1.0
    }

    pub fn eraser_active() -> bool {
        false
    }

    pub fn eraser_selected() -> bool {
        false
    }

    pub fn pen_present() -> bool {
        false
    }

    pub fn pressure_sensitivity() -> f32 {
        1.0
    }

    pub fn set_pressure_sensitivity(_value: f32) {}
}
mod ui;

use graph::processing::*;

// Navigate the graph into the sub-graph folder of the note currently active
// in the editor. Mirrors double-clicking a sub-graph node, so the breadcrumb
// stack, node set and camera all update identically. Keyed on the active tab's
// document name (path-derived), not a node index: node indices go stale on
// every graph regeneration, the folder on disk never lies.
fn open_editing_subgraph() {
    let name = crate::editor::tabs::active_name();
    if let Some(name) = name {
        let dir = DIR_PATH.read().unwrap();
        if crate::filesystem::is_dir(&dir.join(&name)) {
            drop(dir);
            navigate_into(&name);
            generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
        }
    }
}

fn main() {
    // The global appdata config supplies the initial window size (and, once
    // the window exists, the zoom/font/force settings); missing file = the
    // defaults below.
    let startup = app_config::load();
    let height = startup.window.1.max(config::MIN_WINDOW_H);
    let width = startup.window.0.max(config::MIN_WINDOW_W);

    // Parse CLI arg for the directory
    let args: Vec<String> = std::env::args().collect();

    // Dev-time bake tool: `rust-sandbox --dump-font-sdf <in.ttf> <out.bin>`
    // rasterizes a font's charset into the serialized SDF-atlas cache that the
    // packed-font catalog embeds (editor::text::serialize_sdf_font_cache).
    // Entirely CPU-side (stb_truetype), so it runs before the window exists.
    if args.len() > 1 && args[1] == "--dump-font-sdf" {
        let (Some(ttf), Some(out)) = (args.get(2), args.get(3)) else {
            eprintln!("Usage: {} --dump-font-sdf <in.ttf> <out.bin>", args[0]);
            std::process::exit(1);
        };
        let bytes = match std::fs::read(ttf) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Error: cannot read '{}': {e}", ttf);
                std::process::exit(1);
            }
        };
        let Some(sdf) = editor::text::rasterize_sdf_atlas(&bytes) else {
            eprintln!("Error: '{}' is not a rasterizable font", ttf);
            std::process::exit(1);
        };
        let cache = editor::text::serialize_sdf_font_cache(&sdf);
        if let Err(e) = std::fs::write(out, &cache) {
            eprintln!("Error: cannot write '{}': {e}", out);
            std::process::exit(1);
        }
        println!(
            "wrote {} ({}x{} SDF atlas, {} glyphs, {} bytes)",
            out,
            sdf.width,
            sdf.height,
            sdf.codepoints.len(),
            cache.len()
        );
        std::process::exit(0);
    }

    let dir_path = match args.get(1) {
        Some(p) => PathBuf::from(p),
        None => PathBuf::new(),
    };

    // A missing (or non-existent) folder lands on the first-launch picker:
    // the app asks where to open a notes folder or creates a brand-new one
    // seeded with tutorial notes. With a valid folder the vault loads now and
    // the picker never shows.
    if !dir_path.as_os_str().is_empty() && dir_path.is_dir() {
        *DIR_PATH.write().unwrap() = dir_path.clone();
        startup::VAULT_READY.store(true, std::sync::atomic::Ordering::Relaxed);
    } else if !dir_path.as_os_str().is_empty() {
        eprintln!(
            "Warning: '{}' is not a directory; opening the folder picker.",
            dir_path.display()
        );
    }
    let vault_ready = startup::VAULT_READY.load(std::sync::atomic::Ordering::Relaxed);

    let mut editor_open = false;
    // Panel size is recomputed every frame from the fullscreen toggle; only
    // ever read after the first assignment inside the loop.
    let mut editor_dimentions;

    // 1. Initialize the Raylib window and context
    #[cfg(target_os = "linux")]
    stylus::pre_init();
    let (mut rl, thread) = raylib::init()
        .size(width, height)
        .title("Raylib Nodes")
        .resizable()
        .msaa_4x()
        .build();
    rl.set_exit_key(Some(KeyboardKey::KEY_NULL));

    rl.set_target_fps(60);

    // Capture raylib's built-in font so node labels can be drawn at subpixel
    // positions even before the user picks a custom font in the settings, and
    // compile the SDF field-text shader used by every loaded font.
    editor::text::init_text(&mut rl, &thread);

    // On the first launch (no global config yet), import the legacy
    // per-folder `.graph-params` file so previously dialled-in values
    // aren't lost. The global file is written once during the import
    // and the old file is deleted from the folder. Skipped entirely on
    // the picker path, which has no folder to import from yet.
    let cfg = if vault_ready {
        if app_config::has_global_config() {
            startup
        } else {
            app_config::import_legacy_graph_params(&dir_path).unwrap_or(startup)
        }
    } else {
        startup
    };
    // Enumerate system fonts for the settings dialog's font picker.
    graph::settings::build_font_list();
    // Apply first so the (re)written global file reflects the live settings.
    // The font family rides along: apply() points the picker at the persisted
    // name and queues the load, which the loop fulfils on the first frame.
    cfg.apply();
    app_config::save();
    startup::init();

    if vault_ready {
        generate_nodes_from_directory(&dir_path);
    }

    let mut editor_was_open = false;
    // Autosave fires when the buffer has edits and no input has happened for
    // this many milliseconds (a "typing pause").
    let autosave_pause_ms: u64 = 2000;

    // 2. The Main Game Loop
    while !rl.window_should_close() {
        // Track the live window size so every layout function reads geometry
        // that matches the real (resizable) window. When the window actually
        // reshaped, re-centre the camera offset so the world point under the
        // viewport centre stays put (target is untouched by resizes).
        let (sw, sh) = (rl.get_screen_width(), rl.get_screen_height());
        *config::SCREEN_SIZE.write().unwrap() = (sw, sh);
        if rl.is_window_resized() {
            let mut cam = graph::renderer::CAMERA.write().unwrap();
            cam.offset.x = sw as f32 / 2.0;
            cam.offset.y = sh as f32 / 2.0;
            // The gravity centre moved with the window, so a settled layout no
            // longer reflects the new size: wake the sim to re-balance.
            wake_simulation();
        }

        // GLFW has no touch/tablet backend, so stylus taps never reach raylib's
        // mouse state. Fold them in before any view reads input; every click,
        // drag and hover path then sees them as ordinary mouse events.
        #[cfg(target_os = "linux")]
        stylus::apply(&mut rl);

        // Process a font selection from the settings dialog: load (or clear)
        // the active custom font. Needs the raylib handle, so it happens here
        // between input and drawing on the GL context thread. Runs before the
        // first-launch guard: the picker draws text too, so the font queued at
        // startup must be fulfilled there as well (otherwise the picker would
        // render with raylib's built-in fallback font).
        let font_request = *graph::settings::REQUEST_LOAD_FONT.read().unwrap();
        if let Some(idx) = font_request {
            let fonts = graph::settings::FONTS.read().unwrap();
            if let Some(fam) = fonts.get(idx) {
                // Every catalog row carries pre-baked serialized SDF atlas bytes
                // for the style cuts it ships, so a font switch is a parse +
                // texture upload with no rasterization. Any cut without baked
                // bytes stays empty and the editor falls back to the upright
                // font (and that failing too falls back to the built-in font).
                let load = |src: &Option<graph::settings::FontStyleSource>| {
                    src.as_ref()
                        .and_then(|s| s.data.as_deref())
                        .and_then(editor::text::load_sdf_font_from_bytes)
                };
                let regular = fam
                    .data
                    .as_deref()
                    .and_then(editor::text::load_sdf_font_from_bytes);
                let bold = load(&fam.bold);
                let italic = load(&fam.italic);
                editor::text::set_active_fonts(editor::text::LoadedFontSet {
                    regular,
                    bold,
                    italic,
                });
                *graph::settings::SELECTED_FONT.write().unwrap() = Some(idx);
            }
            *graph::settings::REQUEST_LOAD_FONT.write().unwrap() = None;
        }

        // First-launch picker: until a folder is chosen the graph, editor and
        // their chrome are all gated off; this screen owns the whole frame.
        if !startup::VAULT_READY.load(std::sync::atomic::Ordering::Relaxed) {
            startup::handle_input(&mut rl);
            let mut d = rl.begin_drawing(&thread);
            startup::draw(&mut d);
            continue;
        }

        // Capture editor state BEFORE input handling
        let was_open = editor_was_open;

        // Read user input. The Ctrl+K node palette runs first: when it is
        // open it is modal and its keystrokes must never reach the sidebar or
        // the active view. A click landing on the view-switcher bar consumes
        // the frame: nothing behind it (editor caret/buttons, graph camera,
        // node drag) gets that press.
        let palette_consumed = global_palette::handle_input(&mut rl, &mut editor_open);
        let bar_consumed = sidebar::handle_input(&mut rl, &mut editor_open);
        if !bar_consumed && !palette_consumed {
            if editor_open {
                editor::input_handler::handle_input(&mut rl);
            }

            // A click on a rendered [[wikilink]] only queued the target while
            // the editor input handler held the buffer lock; the tab actually
            // opens here, once the lock is released.
            let mut deferred_open_ok = true;
            if let Some((path, name)) = editor::OPEN_NOTE_REQUESTED.write().unwrap().take() {
                // A different document is coming into view; the attached board
                // belongs to the old one.
                editor::board::close();
                deferred_open_ok = editor::tabs::open(&path, &name).is_ok();
            }

            // A graph "Whiteboard" action: open the note, then show (and on
            // first use create) its `.board.json` sidecar.
            if let Some((path, name)) = editor::OPEN_BOARD_REQUESTED.write().unwrap().take() {
                if editor::tabs::open(&path, &name).is_ok() && editor::board::open(&path) {
                    editor_open = true;
                }
            }

            // A `[[note#heading]]` click carried an anchor: jump to it once the
            // target note (or the current one for `[[#heading]]`) is active.
            // A refused open drops the anchor instead of moving an unrelated
            // document.
            let pending_anchor = editor::PENDING_ANCHOR.write().unwrap().take();
            if deferred_open_ok {
                if let Some(anchor) = pending_anchor {
                    editor::buffer::scroll_to_anchor(&anchor);
                }
            }

            // A deferred journal open that found no file asked to start a
            // fresh entry: the open above loaded it in nav mode, so drop
            // straight into edit mode for a brand-new date. A refused open
            // must not flip the still-active document into edit mode.
            if editor::NAV_EDIT_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed)
                && deferred_open_ok
            {
                editor::NAV_MODE.store(false, std::sync::atomic::Ordering::Relaxed);
            }

            // Preview paging is deferred for the same reason as a deferred
            // open: the editor input handler still holds the buffer lock.
            let preview_page =
                editor::PREVIEW_PAGE_REQUEST.swap(0, std::sync::atomic::Ordering::Relaxed);
            if preview_page != 0 {
                editor::tabs::preview_step(preview_page);
            }

            // Alt+1..9: switch to the tab at that position. Same deferral as
            // the close above, and a no-op when the tab is already active so
            // the live (possibly unsaved) buffer is never reloaded.
            let requested_tab =
                editor::ACTIVATE_TAB_REQUEST.swap(-1, std::sync::atomic::Ordering::Relaxed);
            if requested_tab >= 0
                && editor::tabs::active_index() != Some(requested_tab as usize)
            {
                editor::tabs::activate(requested_tab as usize, editor::panel_bounds().2);
            }

            // Ctrl+W / Ctrl+Shift+T: close the active tab. Closing the last
            // tab exits the editor view, exactly like its X button.
            if editor::CLOSE_TAB_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
                if editor::tabs::close_active() {
                    editor_open = false;
                }
            }

            // Close button in the editor heading bar
            if editor::CLOSE_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
                editor_open = false;
            }

            // "Open sub-graph" button in the editor heading bar: navigate the
            // graph into the note's companion folder and close the editor.
            if editor::OPEN_SUBGRAPH_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
                open_editing_subgraph();
                editor_open = false;
            }

            graph::input_handler::handle_input(&mut rl, &mut editor_open);
        }

        // Leaving the editor (X, Esc, G to graph, last tab closed) also leaves
        // the attached board view; close() flushes any in-flight stroke.
        if !editor_open {
            editor::board::close();
        }

        // The Ctrl+K palette consumes its frames, so advance the graph's focus
        // glide here: the camera behind the overlay keeps moving while the
        // highlighted row changes.
        if let Some(target) = graph::kb_nav::advance_focus_pan(rl.get_frame_time()) {
            graph::renderer::CAMERA.write().unwrap().target = target;
        }

        // Ctrl + =/+ and Ctrl + - zoom the global text scale (editor body text
        // and the graph UI text share one factor, so the shortcut works in both
        // views). Ctrl+Shift + =/+ and + - zoom only the editor's document text:
        // the font sizes, line heights and wrap measurements stay in sync, but
        // the UI chrome (tabs bar, header, popups, settings dialog, graph view)
        // never moves. `=` covers `+` on decimal keyboards (they share a key),
        // numpad rows are handled too. When the editor is open and the scale
        // changed, force the caret to stay visible: the new layout regenerates
        // next frame, so the renderer needs a nudge to re-follow it.
        let ctrl = rl.is_key_down(KeyboardKey::KEY_LEFT_CONTROL)
            || rl.is_key_down(KeyboardKey::KEY_RIGHT_CONTROL);
        let shift = rl.is_key_down(KeyboardKey::KEY_LEFT_SHIFT)
            || rl.is_key_down(KeyboardKey::KEY_RIGHT_SHIFT);
        if ctrl {
            let zoom_in = rl.is_key_pressed(KeyboardKey::KEY_EQUAL)
                || rl.is_key_pressed_repeat(KeyboardKey::KEY_EQUAL)
                || rl.is_key_pressed(KeyboardKey::KEY_KP_ADD)
                || rl.is_key_pressed_repeat(KeyboardKey::KEY_KP_ADD);
            let zoom_out = rl.is_key_pressed(KeyboardKey::KEY_MINUS)
                || rl.is_key_pressed_repeat(KeyboardKey::KEY_MINUS)
                || rl.is_key_pressed(KeyboardKey::KEY_KP_SUBTRACT)
                || rl.is_key_pressed_repeat(KeyboardKey::KEY_KP_SUBTRACT);
            if zoom_in || zoom_out {
                if shift {
                    let mut z = config::EDITOR_ZOOM.write().unwrap();
                    *z = if zoom_in {
                        (*z + config::TEXT_ZOOM_STEP).min(config::TEXT_ZOOM_MAX)
                    } else {
                        (*z - config::TEXT_ZOOM_STEP).max(config::TEXT_ZOOM_MIN)
                    };
                } else {
                    let mut z = config::TEXT_ZOOM.write().unwrap();
                    *z = if zoom_in {
                        (*z + config::TEXT_ZOOM_STEP).min(config::TEXT_ZOOM_MAX)
                    } else {
                        (*z - config::TEXT_ZOOM_STEP).max(config::TEXT_ZOOM_MIN)
                    };
                }
                editor::buffer::force_follow_caret();
            }
        }

        // A finished header-picker dialog (background thread) left a result: copy the
// chosen file into the note's own assets/ folder and write it into the note's
// frontmatter header. Runs here, on the main thread, because both the file
// ops and the GL texture load must not race the render loop. The target is the
// *note's* directory (stored relative to it): for a root-level note that is
// the project root (unchanged behaviour), while a note folded into a
// sub-graph folder keeps its header image inside `<name>/assets/` where it
// travels with the fold. resolve_header_path is note-relative-first, so the
// stored `assets/...` target resolves either way.
if let Some((idx, src)) = HEADER_PICK_RESULT.write().unwrap().take() {
    let note_dir = NODES.read().unwrap().get(idx).map(|n| n.path.parent().unwrap_or(Path::new("")).to_path_buf());
    if let Some(note_dir) = note_dir {
        if let Some(dst) = filesystem::copy_file_unique(&src, &note_dir.join("assets")) {
            if let Ok(rel) = dst.strip_prefix(&note_dir) {
                let header_rel = rel.to_string_lossy().to_string();
                if attach_header(idx, &format!("[[{}]]", header_rel)) {
                    editor::images::request_full(&dst);
                }
            }
        }
    }
}

// A "Set Header Image" click: spawn the (blocking) native file dialog on a
// background thread so the app keeps redrawing; the chosen path comes back
// through HEADER_PICK_RESULT above.
if let Some(idx) = HEADER_PICK_REQUEST.write().unwrap().take() {
    if !HEADER_PICK_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        std::thread::spawn(move || {
            let chosen = rfd::FileDialog::new()
                .set_title("Select header file")
                .add_filter(
                    "Images",
                    &["png", "jpg", "jpeg", "gif", "bmp", "tga", "ico"],
                )
                .pick_file();
            *HEADER_PICK_RESULT.write().unwrap() = chosen.map(|p| (idx, p));
            HEADER_PICK_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }
}

        // A finished asset-import dialog (background thread) left a result: copy the
// chosen file into the active note's own assets/ folder and hand the relative
// target to the editor, which inserts `[[assets/...]]` as a new line below the
// caret. Root-level notes land in the project assets/ as before; a note
// packed into a sub-graph folder keeps its new assets inside `<name>/assets/`.
if let Some(src) = editor::command::ASSET_PICK_RESULT.write().unwrap().take() {
    let note_dir = editor::tabs::active_path()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(project_root);
    if let Some(dst) = filesystem::copy_file_unique(&src, &note_dir.join("assets")) {
        if let Ok(rel) = dst.strip_prefix(&note_dir) {
            *editor::command::ASSET_INSERT.write().unwrap() =
                Some(rel.to_string_lossy().to_string());
        }
    }
}

// An "Add asset" command in the editor: spawn the (blocking) native file
// dialog on a background thread so the app keeps redrawing; the chosen path
// comes back through ASSET_PICK_RESULT above. Any file type is allowed.
if editor::command::ASSET_PICK_REQUEST.swap(false, std::sync::atomic::Ordering::Relaxed) {
    if !editor::command::ASSET_PICK_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        std::thread::spawn(move || {
            let chosen = rfd::FileDialog::new()
                .set_title("Select asset")
                .pick_file();
            *editor::command::ASSET_PICK_RESULT.write().unwrap() = chosen;
            editor::command::ASSET_PICK_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }
}

        // Ctrl+S = save the open editor buffer immediately. A read-only
        // preview page has no save path at all.
        if editor_open
            && !editor::tabs::active_is_preview()
            && (rl.is_key_down(KeyboardKey::KEY_LEFT_CONTROL)
                || rl.is_key_down(KeyboardKey::KEY_RIGHT_CONTROL))
            && rl.is_key_pressed(KeyboardKey::KEY_S)
        {
            if let Some(path) = editor::tabs::active_path() {
                editor::buffer::save_to_file(&path);
                refresh_saved_node(&path);
            }
        }

        // Autosave: after a typing pause, save every dirty tab (not just the
        // active one) so a tab can never be left behind.
        if editor_open && editor::DIRTY.load(std::sync::atomic::Ordering::Relaxed) {
            let now_ms = (rl.get_time() * 1000.0) as u64;
            let last_edit =
                editor::LAST_EDIT_MILLIS.load(std::sync::atomic::Ordering::Relaxed);
            if last_edit > 0 && now_ms.saturating_sub(last_edit) >= autosave_pause_ms {
                for path in editor::tabs::save_all_dirty() {
                    refresh_saved_node(&path);
                }
            }
        }

        update_forces(&mut rl);

        // Detect transitions AFTER all input has been processed. The editor's tab
        // system loads documents itself (on open/activate), so the open
        // transition needs nothing else here: the loaded document decides the
        // mode (navigation mode, until the user asks to edit).

        if !editor_open && was_open {
            // Leaving the editor: snapshot the active tab (saving it if it
            // was edited) so reopen resumes exactly where we left off.
            editor::tabs::deactivate_current();
            // A placeholder "Create New Node" prompt must not survive the
            // editor closing (its state has no node behind it anymore).
            editor::CREATING_NODE.store(false, std::sync::atomic::Ordering::Relaxed);
            *editor::NEW_NODE_NAME.write().unwrap() = String::new();
        }

        editor_was_open = editor_open;

        // Preload images referenced by the note the editor is showing, but
        // only on lines the user can actually see (the renderer records which
        // source lines it drew last frame). A two-line margin keeps images
        // decoded before they scroll into view. Needs the raylib handle, so it
        // happens here before drawing on the GL context thread.
        if editor_open {
            let range = *editor::buffer::DRAW_LINE_RANGE.read().unwrap();
            let buf = editor::buffer::BUFFER.read().unwrap();
            if let Some((start, end)) = editor::buffer::clamp_line_range(
                range.0.saturating_sub(2),
                range.1.saturating_add(2),
                buf.len(),
            ) {
                for line in &buf[start..=end] {
                    for target in filesystem::parse_links(line) {
                        if editor::images::is_image_target(&target) {
                            if let Some(path) = editor::images::resolve_path(&target) {
                                editor::images::request_full(&path);
                            }
                        }
                    }
                }
            }
        }

        // Preload node header images (frontmatter `header:` targets) for the
        // graph, but only for nodes inside the camera's viewport plus a small
        // margin, so panning through a large graph never decodes offscreen
        // images. Requests are non-blocking: the background loader decodes and
        // the worker hands back ready images (thumbnail or full-resolution)
        // which the sync() below uploads on this thread. Headers render from
        // small thumbnails; once generated this is just a 256px PNG decode.
        if !editor_open {
            let bounds = graph::renderer::world_view_bounds();
            let nodes = NODES.read().unwrap();
            for node in nodes.iter() {
                if !graph::renderer::circle_intersects_rect(node.position, node.radius, bounds) {
                    continue;
                }
                if let Some(header) = &node.header {
                    if editor::images::is_image_target(header) {
                        if let Some(path) = resolve_header_path(&node.path, header) {
                            editor::images::request_thumb(&path);
                        }
                    }
                }
            }
        }

        // Upload whatever the background loader finished since the last frame.
        editor::images::sync(&mut rl, &thread);

        // The fullscreen toggle resizes the editor panel; recompute it here so
        // the renderer and its heading bar always agree with the flag.
        let (_, _, panel_w, panel_h) = editor::panel_bounds();
        editor_dimentions = Vector2::new(
            panel_w as f32 / config::width() as f32,
            panel_h as f32 / config::height() as f32,
        );

        let mut d = rl.begin_drawing(&thread);

        graph::renderer::draw(&mut d, editor_open);

        editor::renderer::draw(&mut d, editor_open, editor_dimentions);

        // The view-switcher bar is drawn last so it stays on top of both views.
        sidebar::draw(&mut d, editor_open);

        // The shortcut-helper bar sits on top of both views too, showing the
        // keys for whatever state the input handlers are in right now.
        helpbar::draw(&mut d, editor_open);

        // The Ctrl+K palette overlays everything, dimming both views.
        global_palette::draw(&mut d);

        // Refusals/errors are shown above every view (including the graph, so
        // a refused open from the graph is not swallowed by a closed editor).
        notice::draw(&mut d);

        // Delete/create dialogs are modal and sit above every other surface,
        // including notices, so their buttons can never be covered.
        dialog::draw_active(&mut d);
    }

    // The window closed mid-edit: flush every tab so anything typed within the
    // autosave pause is not lost on quit.
    let _ = editor::tabs::save_all_dirty();

    // Persist the current settings (window size, zoom, font, force values) to
    // the global appdata config so everything survives a restart.
    app_config::save();
}

