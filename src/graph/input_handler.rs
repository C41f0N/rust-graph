use crate::config;
use crate::graph::kb_nav::{
    advance_zoom, cancel_focus_pan, frame_dt, pan_velocity_step, queue_wheel_zoom, reset_motion,
    reticle_world, step_wheel_zoom, target_for_center, zoom_velocity_step, PAN_VELOCITY,
    RETICLE_ACTIVE, SHIFT_SPEED_MULTIPLIER, ZOOM_TWEEN, ZOOM_VELOCITY,
};
use crate::graph::hover_popup::{self, HoverAction};
use crate::graph::processing::*;
use crate::graph::renderer::*;
use crate::graph::settings;
use raylib::prelude::*;
use std::cell::Cell;

thread_local! {
    static LAST_CLICK_TIME: Cell<f64> = Cell::new(0.0);
    static LAST_CLICK_NODE: Cell<Option<usize>> = Cell::new(None);
    // A press on a node arms a possible drag; it only becomes a real drag once
    // the pointer moves past DRAG_THRESHOLD screen pixels, so a plain click
    // (select/double-click-open) never wakes the settled layout.
    static PRESS_NODE: Cell<Option<usize>> = Cell::new(None);
    static PRESS_SCREEN_POS: Cell<Vector2> = Cell::new(Vector2::zero());
    // True while a left-button drag that started on empty canvas is panning the
    // camera. A press on a node or a UI widget never arms this, so node drags
    // and the zoom scale keep their own gestures.
    static LEFT_PAN_ARMED: Cell<bool> = Cell::new(false);
}

// Screen-pixel distance the pointer must travel after pressing a node before
// the press is treated as a drag (and the force sim is reheated).
const DRAG_THRESHOLD: f32 = 4.0;

pub fn handle_input(rl: &mut RaylibHandle, editor_open: &mut bool) {
    let mut nodes = NODES.write().unwrap();
    let mut dragging_node = DRAGGING_NODE.write().unwrap();
    let mut hover_node = HOVER_NODE.write().unwrap();
    let mut selected_node = SELECTED_NODE.write().unwrap();
    let mut delete_pending = DELETE_PENDING.write().unwrap();
    let editing_node = EDITING_NODE.write().unwrap();
    let mut adding_note = ADDING_NOTE.write().unwrap();
    let mut adding_name = ADDING_NAME.write().unwrap();
    let mut context_node = CONTEXT_NODE.write().unwrap();
    let mut context_empty = CONTEXT_EMPTY.write().unwrap();
    let mut context_pos = CONTEXT_POS.write().unwrap();
    let mut renaming = RENAMING.write().unwrap();
    let mut rename_name = RENAME_NAME.write().unwrap();
    let dir_path = DIR_PATH.read().unwrap();
    let camera = CAMERA.read().unwrap();

    let mouse_pos = rl.get_screen_to_world2D(rl.get_mouse_position(), *camera);

    drop(camera);

    // Any modal overlay owns the frame and hides the hover popup. Clearing it
    // here, before the early returns below, keeps a popup from reappearing
    // stale the instant the modal closes.
    let popup_modal = *renaming
        || *adding_note
        || *delete_pending
        || context_node.is_some()
        || *context_empty
        || *settings::SETTINGS_OPEN.read().unwrap()
        || *SHOW_FORCE_PANEL.read().unwrap();
    if popup_modal {
        hover_popup::clear();
    }

    // ------------------------------------------------------------
    // While the editor is open the graph is inert: the editor owns all
    // keyboard, wheel and click input, so nothing behind it can be selected,
    // dragged or toggled. The one exception is a left click OUTSIDE the
    // editor panel, which dismisses the editor (main.rs saves the buffer on
    // the resulting open->closed transition). Clicks inside the panel are
    // for the editor and never reach the graph.
    // ------------------------------------------------------------

    if *editor_open {
        if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
            let (ex, ey, ew, eh) = crate::editor::panel_bounds();
            let m = rl.get_mouse_position();
            let inside = m.x as i32 >= ex
                && m.x as i32 <= ex + ew
                && m.y as i32 >= ey
                && m.y as i32 <= ey + eh;
            if !inside {
                *editor_open = false;
            }
        }
        // The zoom scale belongs to the graph: never linger over the editor.
        *ZOOM_SCALE_HOVER.write().unwrap() = false;
        *ZOOM_SCALE_DRAGGING.write().unwrap() = false;
        // The keyboard reticle belongs to the graph too.
        *RETICLE_ACTIVE.write().unwrap() = false;
        hover_popup::clear();
        reset_motion();
        return;
    }

    // The editor's G was a "back to graph" request and main has already
    // closed the editor this frame. Consume the latch so the graph's own G
    // binding does not immediately reopen it with the same key press.
    if crate::editor::G_TO_GRAPH_LATCH.swap(false, std::sync::atomic::Ordering::Relaxed) {
        return;
    }

    // ------------------------------------------------------------
    // Vertical zoom scale: hover state is refreshed every frame (including
    // modal overlays like delete prompts) so the fade-out can never strand it
    // on screen; the drag itself is driven at the end of the frame.
    // ------------------------------------------------------------
    *ZOOM_SCALE_HOVER.write().unwrap() = {
        let (zx, ztop, zw, zh) = zoom_scale_band();
        let hover_m = rl.get_mouse_position();
        hover_m.x as i32 >= zx
            && hover_m.x as i32 <= zx + zw
            && hover_m.y as i32 >= ztop
            && hover_m.y as i32 <= ztop + zh
    };

    // ------------------------------------------------------------
    // Rename-note name prompt mode
    // ------------------------------------------------------------

    if *renaming && !*editor_open {
        // Char input appends to the name
        while let Some(ch) = rl.get_char_pressed() {
            let c = char::from_u32(ch as u32).unwrap();
            if !c.is_control() {
                rename_name.push(c);
            }
        }

        // Backspace removes last char
        if rl.is_key_pressed(KeyboardKey::KEY_BACKSPACE)
            || rl.is_key_pressed_repeat(KeyboardKey::KEY_BACKSPACE)
        {
            rename_name.pop();
        }

        // Enter confirms and renames the note
        if rl.is_key_pressed(KeyboardKey::KEY_ENTER)
            || rl.is_key_pressed_repeat(KeyboardKey::KEY_ENTER)
        {
            let mut index = None;
            if let Some(idx) = *context_node {
                index = Some(idx);
            }
            let name = rename_name.clone();
            if let Some(idx) = index {
                drop(nodes);
                drop(dragging_node);
                drop(hover_node);
                drop(selected_node);
                drop(delete_pending);
                drop(editing_node);
                drop(adding_note);
                drop(adding_name);
                drop(context_node);
                drop(context_pos);
                drop(renaming);
                drop(rename_name);
                drop(dir_path);
                drop(context_empty);
                if rename_node(idx, &name) {
                    *SELECTED_NODE.write().unwrap() = Some(idx);
                }
                // Reset menu state
                *CONTEXT_NODE.write().unwrap() = None;
                *RENAMING.write().unwrap() = false;
                *RENAME_NAME.write().unwrap() = String::new();
                return;
            }
            *renaming = false;
            *rename_name = String::new();
            *context_node = None;
        }

        // Escape cancels the rename
        if rl.is_key_pressed(KeyboardKey::KEY_ESCAPE) {
            *renaming = false;
            *rename_name = String::new();
            *context_node = None;
        }

        return;
    }

    // ------------------------------------------------------------
    // Add-note name dialog
    // ------------------------------------------------------------

    if *adding_note && !*editor_open {
        // Char input appends to the name
        while let Some(ch) = rl.get_char_pressed() {
            let c = char::from_u32(ch as u32).unwrap();
            if !c.is_control() {
                adding_name.push(c);
            }
        }

        // Backspace removes last char
        if rl.is_key_pressed(KeyboardKey::KEY_BACKSPACE)
            || rl.is_key_pressed_repeat(KeyboardKey::KEY_BACKSPACE)
        {
            adding_name.pop();
        }

        let layout = crate::dialog::DialogLayout::input();
        let clicked = if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
            crate::dialog::action_at(&layout, rl.get_mouse_position())
        } else {
            None
        };
        let confirm = rl.is_key_pressed(KeyboardKey::KEY_ENTER)
            || rl.is_key_pressed(KeyboardKey::KEY_KP_ENTER)
            || clicked == Some(crate::dialog::Action::Confirm);
        let cancel = rl.is_key_pressed(KeyboardKey::KEY_ESCAPE)
            || clicked == Some(crate::dialog::Action::Cancel);

        // Create (Enter or the Create button)
        if confirm {
            let name = adding_name.clone();
            let name = if name.trim().is_empty() {
                "untitled".to_string()
            } else {
                name.trim().to_string()
            };

            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            let idx = add_node(&dir_path, &name);
            let mut selected_node = SELECTED_NODE.write().unwrap();
            let mut adding_note = ADDING_NOTE.write().unwrap();
            let mut adding_name = ADDING_NAME.write().unwrap();
            *adding_name = String::new();
            *adding_note = false;
            *selected_node = Some(idx);
            return;
        }

        // Cancel (Esc, the Cancel button, or a click on the scrim)
        if cancel {
            *adding_name = String::new();
            *adding_note = false;
        }

        return;
    }

    // ------------------------------------------------------------
    // Settings dialog mode (modal, blocks graph interaction)
    // ------------------------------------------------------------

    let settings_open = *settings::SETTINGS_OPEN.read().unwrap();
    if settings_open && !*editor_open {
        if rl.is_key_pressed(KeyboardKey::KEY_ESCAPE) {
            *settings::SETTINGS_OPEN.write().unwrap() = false;
            return;
        }

        let fonts_len = settings::FONTS.read().unwrap().len();

        // Mouse wheel scrolls the font list.
        let wheel = rl.get_mouse_wheel_move();
        if wheel != 0.0 {
            let max_scroll = fonts_len.saturating_sub(settings::SETTINGS_VISIBLE_ROWS);
            let mut scroll = settings::SETTINGS_SCROLL.write().unwrap();
            *scroll = (*scroll as i32 - wheel as i32).clamp(0, max_scroll as i32) as usize;
            return;
        }

        let mouse = rl.get_mouse_position();
        if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
            let (px, py) = (settings::panel_x(), settings::panel_y());
            let (pw, ph) = (settings::panel_w(), settings::panel_h());
            let rh = settings::row_h();
            let inside = mouse.x as i32 >= px
                && mouse.x as i32 <= px + pw
                && mouse.y as i32 >= py
                && mouse.y as i32 <= py + ph;
            if inside {
                // A press on an option stepper adjusts that setting (and
                // persists it) instead of picking a font. Checked before the
                // font rows, which start lower down anyway.
                let mut handled = false;
                for row in 0..settings::OPTION_ROWS {
                    let (minus, plus) = settings::stepper_rects(row);
                    for (rect, up) in [(minus, true), (plus, false)] {
                        let hit = mouse.x as i32 >= rect.x as i32
                            && mouse.x as i32 <= (rect.x + rect.width) as i32
                            && mouse.y as i32 >= rect.y as i32
                            && mouse.y as i32 <= (rect.y + rect.height) as i32;
                        if hit {
                            settings::nudge_option(row, up);
                            handled = true;
                        }
                    }
                }
                if handled {
                    return;
                }

                // Click on a row picks that font; main.rs loads it next frame.
                let list_top = settings::font_list_top();
                let row = (mouse.y as i32 - list_top) / rh;
                let idx = *settings::SETTINGS_SCROLL.read().unwrap() as i32 + row;
                if row >= 0 && idx >= 0 && (idx as usize) < fonts_len {
                    *settings::SELECTED_FONT.write().unwrap() = Some(idx as usize);
                    *settings::REQUEST_LOAD_FONT.write().unwrap() = Some(idx as usize);
                }
            } else {
                *settings::SETTINGS_OPEN.write().unwrap() = false;
            }
            return;
        }

        return;
    }

    // ------------------------------------------------------------
    // Force debug panel: F toggles it; slider/toggle interaction
    // ------------------------------------------------------------

    // F key shows or hides the panel. Runs even when the panel is behind other
    // overlays so it can always be dismissed.
    if rl.is_key_pressed(KeyboardKey::KEY_F) {
        let mut show = SHOW_FORCE_PANEL.write().unwrap();
        *show = !*show;
        if !*show {
            *ACTIVE_SLIDER.write().unwrap() = None;
        }
    }

    // Escape dismisses the panel (when no other modal owns Escape).
    if *SHOW_FORCE_PANEL.read().unwrap() && rl.is_key_pressed(KeyboardKey::KEY_ESCAPE) {
        *SHOW_FORCE_PANEL.write().unwrap() = false;
        *ACTIVE_SLIDER.write().unwrap() = None;
        return;
    }

    // While the panel is open, clicks/drags on its controls are consumed here
    // and never reach node selection below. Graphic clicks outside the panel
    // fall through untouched.
    if *SHOW_FORCE_PANEL.read().unwrap() {
        let mx = rl.get_mouse_position().x;
        let my = rl.get_mouse_position().y;

        // Stray release clears an active drag.
        if rl.is_mouse_button_released(MouseButton::MOUSE_BUTTON_LEFT) {
            *ACTIVE_SLIDER.write().unwrap() = None;
        }

        // Drag: while the left button is held on an active slider, keep
        // tracking the pointer and consume the frame.
        if rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT) {
            let active = *ACTIVE_SLIDER.read().unwrap();
            if let Some(idx) = active {
                update_slider_from_mouse(idx, mx, &mut nodes);
                return;
            }
        }

        // Press: start a slider drag or flip the alpha-cooldown switch.
        if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
            if let Some(idx) = hit_test_slider(mx, my) {
                *ACTIVE_SLIDER.write().unwrap() = Some(idx);
                update_slider_from_mouse(idx, mx, &mut nodes);
                return;
            } else if hit_test_alpha_toggle(mx, my) {
                let mut enabled = ALPHA_COOLING_ENABLED.write().unwrap();
                *enabled = !*enabled;
                drop(enabled);
                // Reheat so a graph that was frozen mid-cooldown (or running
                // at full steam) picks up the new setting immediately.
                wake_simulation();
                return;
            } else if hit_test_reset_button(mx, my) {
                // Restore the d3 defaults in place (no respawn): force values,
                // cooldown switch and disc radii change, sim reheats. Needs no
                // guard drops - it only writes the param statics plus the
                // already-locked node slice.
                reset_graph_tweaks(&mut nodes);
                *ACTIVE_SLIDER.write().unwrap() = None;
                return;
            } else if hit_test_respawn_button(mx, my) {
                // Regenerate lays nodes out from scratch and re-locks every
                // graph static, so release the guards held at the top of this
                // function before calling it.
                drop(nodes);
                drop(dragging_node);
                drop(hover_node);
                drop(selected_node);
                drop(delete_pending);
                drop(editing_node);
                drop(adding_note);
                drop(adding_name);
                drop(context_node);
                drop(context_empty);
                drop(context_pos);
                drop(renaming);
                drop(rename_name);
                drop(dir_path);
                respawn_graph();
                return;
            }
        }
    }

    // ------------------------------------------------------------
    // Delete confirmation dialog
    // ------------------------------------------------------------

    if *delete_pending && !*editor_open {
        let layout = crate::dialog::DialogLayout::confirm();
        let clicked = if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
            crate::dialog::action_at(&layout, rl.get_mouse_position())
        } else {
            None
        };
        // Enter confirms; there is no more Y/N. A click on the white Delete
        // button is the mouse equivalent, and Cancel/Esc/the scrim dismiss.
        let confirm = rl.is_key_pressed(KeyboardKey::KEY_ENTER)
            || rl.is_key_pressed(KeyboardKey::KEY_KP_ENTER)
            || clicked == Some(crate::dialog::Action::Confirm);
        let cancel = rl.is_key_pressed(KeyboardKey::KEY_ESCAPE)
            || clicked == Some(crate::dialog::Action::Cancel);

        if confirm {
            if let Some(idx) = *selected_node {
                drop(nodes);
                drop(dragging_node);
                drop(hover_node);
                drop(selected_node);
                drop(delete_pending);
                drop(editing_node);
                drop(dir_path);
                drop(context_empty);
                remove_node(idx);
                // Re-acquire to clean up
                let mut selected_node = SELECTED_NODE.write().unwrap();
                let mut delete_pending = DELETE_PENDING.write().unwrap();
                *selected_node = None;
                *delete_pending = false;
                return;
            }
            *selected_node = None;
            *delete_pending = false;
        } else if cancel {
            *delete_pending = false;
        }
        return;
    }

    // ------------------------------------------------------------
    // Delete key = start delete confirmation
    // ------------------------------------------------------------

    // The hover popup advertises Del for the node under the pointer, so while
    // it is open the hovered node is the delete target even though hovering
    // does not select. Otherwise Del keeps acting on the selected node.
    let delete_target = match hover_popup::visible_index(&nodes) {
        Some(idx) => Some(idx),
        None => *selected_node,
    };
    if !*editor_open
        && delete_target.is_some()
        && (rl.is_key_pressed(KeyboardKey::KEY_DELETE)
            || rl.is_key_pressed_repeat(KeyboardKey::KEY_DELETE))
    {
        *selected_node = delete_target;
        *delete_pending = true;
        return;
    }

    // ------------------------------------------------------------
    // N key = start add-note name prompt
    // ------------------------------------------------------------

    if !*editor_open && rl.is_key_pressed(KeyboardKey::KEY_N) {
        *adding_name = String::new();
        *adding_note = true;
        return;
    }

    // ------------------------------------------------------------
    // J key = open (or create) today's journal note. The journal flow writes
    // NODES (ensure_node_path) and swaps the editor's buffer on the returned
    // frame, so every guard held here must go first.
    // ------------------------------------------------------------

    if !*editor_open && rl.is_key_pressed(KeyboardKey::KEY_J) {
        drop(nodes);
        drop(dragging_node);
        drop(hover_node);
        drop(selected_node);
        drop(delete_pending);
        drop(editing_node);
        drop(adding_note);
        drop(adding_name);
        drop(context_node);
        drop(context_pos);
        drop(renaming);
        drop(rename_name);
        drop(dir_path);
        drop(context_empty);
        // A refused journal open leaves the view exactly where it was (the
        // refusal toast is drawn over the graph); only a real open switches.
        if let Some(pending) = crate::journal::open_today() {
            // A brand-new day has no file yet: leave the read/nav default and
            // start typing at once, like creating a note.
            if pending {
                crate::editor::NAV_MODE.store(false, std::sync::atomic::Ordering::Relaxed);
            }
            *editor_open = true;
        }
        *crate::graph::processing::CONTEXT_NODE.write().unwrap() = None;
        return;
    }

    // ------------------------------------------------------------
    // Ctrl+C / Ctrl+X / Ctrl+V — copy, cut and paste notes. Copy/Cut grab the
    // selected (else hovered) note into the node clipboard; paste drops it
    // into the folder this graph level is showing (e.g. the sub-graph you
    // navigated into). Both clipboard fns lock NODES, so every guard drops
    // first, exactly like the J journal block above.
    // ------------------------------------------------------------

    let ctrl =
        rl.is_key_down(KeyboardKey::KEY_LEFT_CONTROL) || rl.is_key_down(KeyboardKey::KEY_RIGHT_CONTROL);
    if !*editor_open && ctrl {
        let grab_target = (*selected_node).or(*hover_node);
        let wants_grab = rl.is_key_pressed(KeyboardKey::KEY_C) || rl.is_key_pressed(KeyboardKey::KEY_X);
        if wants_grab && grab_target.is_some() {
            let idx = grab_target.unwrap();
            let kind = if rl.is_key_pressed(KeyboardKey::KEY_C) {
                ClipKind::Copy
            } else {
                ClipKind::Cut
            };
            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            drop(context_node);
            drop(context_pos);
            drop(renaming);
            drop(rename_name);
            drop(dir_path);
            drop(context_empty);
            crate::graph::processing::clipboard_grab(idx, kind);
            return;
        }
        if rl.is_key_pressed(KeyboardKey::KEY_V) {
            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            drop(context_node);
            drop(context_pos);
            drop(renaming);
            drop(rename_name);
            drop(dir_path);
            drop(context_empty);
            if let Some(idx) = crate::graph::processing::clipboard_paste() {
                *SELECTED_NODE.write().unwrap() = Some(idx);
            }
            return;
        }
    }

    // Escape dismisses the hover popup before the graph's other Esc behaviour.
    if rl.is_key_pressed(KeyboardKey::KEY_ESCAPE) && hover_popup::is_visible(&nodes) {
        hover_popup::clear();
        return;
    }

    // Escape dismisses an open context menu
    if (context_node.is_some() || *context_empty) && rl.is_key_pressed(KeyboardKey::KEY_ESCAPE) {
        *context_node = None;
        *context_empty = false;
        return;
    }

    // ------------------------------------------------------------
    // Keyboard navigation of the open context menu
    // ------------------------------------------------------------

    let menu_open = context_node.is_some() || *context_empty;
    let mut menu_activate: Option<usize> = None;
    if menu_open && !*editor_open {
        let row_count = if *context_empty {
            if CLIPBOARD.read().unwrap().is_some() {
                2
            } else {
                1
            }
        } else {
            context_menu_rows(*context_node, &nodes).len()
        };

        if row_count > 0 {
            let mut focus = CONTEXT_FOCUS.write().unwrap();
            let mut idx = focus.unwrap_or(0).min(row_count - 1);

            let up = rl.is_key_pressed(KeyboardKey::KEY_UP)
                || rl.is_key_pressed(KeyboardKey::KEY_W);
            let down = rl.is_key_pressed(KeyboardKey::KEY_DOWN)
                || rl.is_key_pressed(KeyboardKey::KEY_S);
            let left = rl.is_key_pressed(KeyboardKey::KEY_LEFT)
                || rl.is_key_pressed(KeyboardKey::KEY_A);
            let right = rl.is_key_pressed(KeyboardKey::KEY_RIGHT)
                || rl.is_key_pressed(KeyboardKey::KEY_D);
            let navigated = up || down || left || right;

            if up || left {
                idx = idx.saturating_sub(1);
            }
            if down || right {
                idx = (idx + 1).min(row_count - 1);
            }

            // Moving the pointer takes the highlight with it; keyboard
            // navigation owns it otherwise. This keeps exactly one row lit.
            let delta = rl.get_mouse_delta();
            if !navigated && (delta.x.abs() > 0.01 || delta.y.abs() > 0.01) {
                let (mx, my) = *context_pos;
                let mw = config::scaled_size(config::CONTEXT_MENU_W);
                let mh = config::scaled_size(config::CONTEXT_MENU_ITEM_H);
                let m = rl.get_mouse_position();
                if m.x >= mx as f32
                    && m.x <= (mx + mw) as f32
                    && m.y >= my as f32
                    && m.y <= (my + row_count as i32 * mh) as f32
                {
                    let row = (m.y as i32 - my) / mh;
                    if row >= 0 && (row as usize) < row_count {
                        idx = row as usize;
                    }
                }
            }

            *focus = Some(idx);

            // Enter/Space run the focused row. The existing mouse dispatch
            // below handles the actual action, so both paths share one
            // implementation.
            if rl.is_key_pressed(KeyboardKey::KEY_ENTER)
                || rl.is_key_pressed(KeyboardKey::KEY_KP_ENTER)
                || rl.is_key_pressed(KeyboardKey::KEY_SPACE)
            {
                menu_activate = Some(idx);
            }
        }
    }

    // G toggles to the editor view: reopen the last active tab, or the
    // selected node when no tab exists yet. Mirrors the sidebar editor button.
    // Ctrl+G is left alone, and an open context menu owns the keyboard.
    if rl.is_key_pressed(KeyboardKey::KEY_G)
        && !ctrl
        && context_node.is_none()
        && !*context_empty
    {
        drop(nodes);
        drop(dragging_node);
        drop(hover_node);
        drop(selected_node);
        drop(delete_pending);
        drop(editing_node);
        drop(adding_note);
        drop(adding_name);
        drop(context_node);
        drop(context_pos);
        drop(renaming);
        drop(rename_name);
        drop(dir_path);
        drop(context_empty);
        crate::sidebar::open_editor(editor_open);
        return;
    }

    // Alt + left arrow leaves the current sub-graph for its parent, mirroring
    // the Alt + left-click breadcrumb shortcut below for keyboard users. At
    // the root the stack is empty, so this is a no-op.
    if (rl.is_key_down(KeyboardKey::KEY_LEFT_ALT) || rl.is_key_down(KeyboardKey::KEY_RIGHT_ALT))
        && rl.is_key_pressed(KeyboardKey::KEY_LEFT)
    {
        let parent = {
            let stack = NAV_STACK.read().unwrap();
            stack.len().checked_sub(1)
        };
        if let Some(level) = parent {
            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            drop(context_node);
            drop(context_pos);
            drop(renaming);
            drop(rename_name);
            drop(dir_path);
            drop(context_empty);
            navigate_to_level(level);
            generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
        }
        return;
    }

    // ------------------------------------------------------------
    // Hover action popup
    // ------------------------------------------------------------

    let popup_camera = *CAMERA.read().unwrap();
    let popup_mouse = rl.get_mouse_position();
    let popup_press = rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT)
        || rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_RIGHT)
        || rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_MIDDLE);

    if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) {
        if let Some((idx, action)) = hover_popup::hit_test(&nodes, &popup_camera, popup_mouse) {
            let path = nodes[idx].path.clone();
            let name = nodes[idx].name.clone();
            let has_subgraph = nodes[idx].has_subgraph;
            hover_popup::clear();
            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            drop(context_node);
            drop(context_pos);
            drop(renaming);
            drop(rename_name);
            drop(dir_path);
            drop(context_empty);

            // A click on the popup is a mouse interaction; hand the pointer
            // back from the keyboard reticle and stop any camera glide.
            *RETICLE_ACTIVE.write().unwrap() = false;
            reset_motion();

            // The popup is a button surface for the same actions the keyboard
            // and context menu expose. Reuse their state changes instead of
            // introducing a second implementation.
            match action {
                HoverAction::Open => {
                    if crate::editor::tabs::open(&path, &name).is_ok() {
                        *editor_open = true;
                    }
                    *CONTEXT_NODE.write().unwrap() = None;
                }
                HoverAction::OpenSubGraph => {
                    if has_subgraph {
                        navigate_into(&name);
                        // Regenerate nodes/edges (also resets camera + zoom).
                        generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
                    }
                }
                HoverAction::Delete => {
                    // Arm the existing Y/N confirmation instead of deleting
                    // straight from a click.
                    *SELECTED_NODE.write().unwrap() = Some(idx);
                    *DELETE_PENDING.write().unwrap() = true;
                    *CONTEXT_NODE.write().unwrap() = None;
                }
                HoverAction::More => {
                    // Hand off to the full context menu at the pointer.
                    *SELECTED_NODE.write().unwrap() = Some(idx);
                    *CONTEXT_NODE.write().unwrap() = Some(idx);
                    *CONTEXT_POS
                        .write()
                        .unwrap() = (popup_mouse.x as i32, popup_mouse.y as i32);
                    *RENAMING.write().unwrap() = false;
                    *CONTEXT_EMPTY.write().unwrap() = false;
                }
            }
            return;
        }
    }

    // Any other press dismisses the popup but still reaches the graph, so one
    // click both closes the menu and selects/pans as usual.
    if popup_press {
        hover_popup::clear();
    }

    // Keyboard navigation hovers with the reticle, so the popup follows
    // whichever pointer owns the frame: the reticle when keyboard mode is
    // active, the mouse otherwise.
    let popup_reticle_on = *RETICLE_ACTIVE.read().unwrap();
    let popup_point = if popup_reticle_on {
        reticle_world(&popup_camera)
    } else {
        mouse_pos
    };
    let popup_candidate = nodes
        .iter()
        .position(|n| (n.position - popup_point).length() <= n.radius);
    let popup_suppressed = popup_modal
        || dragging_node.is_some()
        || rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT)
        || rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_MIDDLE)
        || rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_RIGHT)
        || rl.get_mouse_wheel_move() != 0.0
        || rl.is_key_down(KeyboardKey::KEY_W)
        || rl.is_key_down(KeyboardKey::KEY_A)
        || rl.is_key_down(KeyboardKey::KEY_S)
        || rl.is_key_down(KeyboardKey::KEY_D)
        || rl.is_key_down(KeyboardKey::KEY_UP)
        || rl.is_key_down(KeyboardKey::KEY_DOWN)
        || rl.is_key_down(KeyboardKey::KEY_LEFT)
        || rl.is_key_down(KeyboardKey::KEY_RIGHT)
        || rl.is_key_down(KeyboardKey::KEY_Q)
        || rl.is_key_down(KeyboardKey::KEY_E);
    hover_popup::update(
        &nodes,
        &popup_camera,
        popup_candidate,
        popup_mouse,
        popup_suppressed,
        frame_dt(rl.get_frame_time()),
    );

    // ------------------------------------------------------------
    // Mouse click handling
    // ------------------------------------------------------------

    let screen_mouse = rl.get_mouse_position();

    // Right-click: open the context menu for a node under the cursor, or an
    // empty-space menu (Add Node) when the cursor is over nothing.
    if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_RIGHT) {
        let mut clicked: Option<usize> = None;
        for (i, node) in nodes.iter().enumerate() {
            if (node.position - mouse_pos).length() <= node.radius {
                clicked = Some(i);
                break;
            }
        }
        if let Some(i) = clicked {
            *selected_node = Some(i);
            *context_node = Some(i);
            *context_pos = (screen_mouse.x as i32, screen_mouse.y as i32);
            *renaming = false;
            *context_empty = false;
        } else {
            *context_node = None;
            *context_empty = true;
            *context_pos = (screen_mouse.x as i32, screen_mouse.y as i32);
        }
        // A mouse-opened menu starts on its first row, then the pointer or
        // WASD/arrows can move the highlight.
        *CONTEXT_FOCUS.write().unwrap() = Some(0);
    }

    // Middle-click on a node that owns a sub-graph navigates into it.
    if context_node.is_none()
        && !*context_empty
        && rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_MIDDLE)
    {
        let mut nav_name: Option<String> = None;
        for node in nodes.iter() {
            if (node.position - mouse_pos).length() <= node.radius {
                if node.has_subgraph {
                    nav_name = Some(node.name.clone());
                }
                break;
            }
        }
        if let Some(name) = nav_name {
            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            drop(context_node);
            drop(context_pos);
            drop(renaming);
            drop(rename_name);
            drop(dir_path);
            drop(context_empty);
            navigate_into(&name);
            // Regenerate nodes/edges (also resets camera + zoom).
            generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
            return;
        }
    }

    // Alt + left click leaves the current sub-graph for its parent.
    if (rl.is_key_down(KeyboardKey::KEY_LEFT_ALT) || rl.is_key_down(KeyboardKey::KEY_RIGHT_ALT))
        && rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT)
    {
        let parent = {
            let stack = NAV_STACK.read().unwrap();
            stack.len().checked_sub(1)
        };
        if let Some(level) = parent {
            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            drop(context_node);
            drop(context_pos);
            drop(renaming);
            drop(rename_name);
            drop(dir_path);
            drop(context_empty);
            navigate_to_level(level);
            generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
        }
        return;
    }

    // While a context menu is open, a left click or Enter/Space either picks
    // an item or dismisses the menu (a click that isn't on the menu closes it).
    let menu_click = rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT);
    if menu_open && (menu_click || menu_activate.is_some()) {
        let (mx, my) = *context_pos;
        let mw = config::scaled_size(config::CONTEXT_MENU_W);
        let mh = config::scaled_size(config::CONTEXT_MENU_ITEM_H);

        if *context_empty {
            // Empty-space menu: Add Node, plus Paste when the clipboard holds
            // a note (both rows mirror the renderer's empty menu exactly).
            let has_clip = crate::graph::processing::CLIPBOARD.read().unwrap().is_some();
            let activated = menu_activate.or_else(|| {
                if !menu_click {
                    return None;
                }
                let click = rl.get_mouse_position();
                let clicked = |r: i32| {
                    click.x as i32 >= mx
                        && click.x as i32 <= mx + mw
                        && click.y as i32 >= my + r * mh
                        && click.y as i32 <= my + r * mh + mh
                };
                if clicked(0) {
                    Some(0)
                } else if has_clip && clicked(1) {
                    Some(1)
                } else {
                    None
                }
            });
            if activated == Some(0) {
                *adding_name = String::new();
                *adding_note = true;
            } else if has_clip && activated == Some(1) {
                drop(nodes);
                drop(dragging_node);
                drop(hover_node);
                drop(selected_node);
                drop(delete_pending);
                drop(editing_node);
                drop(adding_note);
                drop(adding_name);
                drop(context_node);
                drop(context_pos);
                drop(renaming);
                drop(rename_name);
                drop(dir_path);
                drop(context_empty);
                *CONTEXT_NODE.write().unwrap() = None;
                *CONTEXT_EMPTY.write().unwrap() = false;
                if let Some(idx) = crate::graph::processing::clipboard_paste() {
                    *SELECTED_NODE.write().unwrap() = Some(idx);
                }
                return;
            }
            *context_node = None;
            *context_empty = false;
            return;
        }

        // Keyboard activation picks the focused row; otherwise hit-test the
        // same row list the renderer draws, so a click always targets the
        // exact row under the cursor.
        let rows: Vec<ContextRow> = context_menu_rows(*context_node, &nodes);
        let clicked_row = if let Some(i) = menu_activate {
            rows.get(i).copied()
        } else {
            let mut clicked_row: Option<ContextRow> = None;
            for (i, row) in rows.iter().copied().enumerate() {
                let y = my + i as i32 * mh;
                if screen_mouse.x as i32 >= mx
                    && screen_mouse.x as i32 <= mx + mw
                    && screen_mouse.y as i32 >= y
                    && screen_mouse.y as i32 <= y + mh
                {
                    clicked_row = Some(row);
                    break;
                }
            }
            clicked_row
        };

        match clicked_row {
            Some(ContextRow::Rename) => {
                let idx = *context_node;
                if let Some(idx) = idx {
                    if let Some(node) = nodes.get(idx) {
                        *rename_name = node.name.clone();
                    }
                }
                *renaming = true;
                return;
            }
            Some(ContextRow::Delete) => {
                if let Some(idx) = *context_node {
                    *selected_node = Some(idx);
                    *delete_pending = true;
                }
                *context_node = None;
                return;
            }
            Some(ContextRow::Copy) => {
                let idx = *context_node;
                *context_node = None;
                if let Some(idx) = idx {
                    drop(nodes);
                    drop(dragging_node);
                    drop(hover_node);
                    drop(selected_node);
                    drop(delete_pending);
                    drop(editing_node);
                    drop(adding_note);
                    drop(adding_name);
                    drop(context_node);
                    drop(context_pos);
                    drop(renaming);
                    drop(rename_name);
                    drop(dir_path);
                    drop(context_empty);
                    crate::graph::processing::clipboard_grab(idx, ClipKind::Copy);
                }
                return;
            }
            Some(ContextRow::Cut) => {
                let idx = *context_node;
                *context_node = None;
                if let Some(idx) = idx {
                    drop(nodes);
                    drop(dragging_node);
                    drop(hover_node);
                    drop(selected_node);
                    drop(delete_pending);
                    drop(editing_node);
                    drop(adding_note);
                    drop(adding_name);
                    drop(context_node);
                    drop(context_pos);
                    drop(renaming);
                    drop(rename_name);
                    drop(dir_path);
                    drop(context_empty);
                    crate::graph::processing::clipboard_grab(idx, ClipKind::Cut);
                }
                return;
            }
            Some(ContextRow::OpenSubGraph) => {
                // Navigate into the sub-graph folder immediately.
                let idx = *context_node;
                *context_node = None;
                if let Some(idx) = idx {
                    let name = nodes.get(idx).map(|n| n.name.clone()).unwrap_or_default();
                    drop(nodes);
                    drop(dragging_node);
                    drop(hover_node);
                    drop(selected_node);
                    drop(delete_pending);
                    drop(editing_node);
                    drop(adding_note);
                    drop(adding_name);
                    drop(context_node);
                    drop(context_pos);
                    drop(renaming);
                    drop(rename_name);
                    drop(dir_path);
                    drop(context_empty);
                    if !name.is_empty() {
                        navigate_into(&name);
                        // Regenerate nodes/edges (also resets camera + zoom).
                        generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
                    }
                }
                return;
            }
            Some(ContextRow::FoldSubGraph) => {
                // Pack the node's reachable chain into its companion folder
                // (see processing::fold_node); the in-place refresh the fold
                // performs removes the packed notes without respawning the
                // graph.
                let idx = *context_node;
                *context_node = None;
                if let Some(idx) = idx {
                    drop(nodes);
                    drop(dragging_node);
                    drop(hover_node);
                    drop(selected_node);
                    drop(delete_pending);
                    drop(editing_node);
                    drop(adding_note);
                    drop(adding_name);
                    drop(context_node);
                    drop(context_pos);
                    drop(renaming);
                    drop(rename_name);
                    drop(dir_path);
                    drop(context_empty);
                    let dir = DIR_PATH.read().unwrap().clone();
                    fold_node(&dir, idx);
                }
                return;
            }
            Some(ContextRow::UnwrapSubGraph) => {
                // Expand a fold-created sub-graph back into this directory; the
                // in-place refresh re-seeds only the returning children.
                let idx = *context_node;
                *context_node = None;
                if let Some(idx) = idx {
                    drop(nodes);
                    drop(dragging_node);
                    drop(hover_node);
                    drop(selected_node);
                    drop(delete_pending);
                    drop(editing_node);
                    drop(adding_note);
                    drop(adding_name);
                    drop(context_node);
                    drop(context_pos);
                    drop(renaming);
                    drop(rename_name);
                    drop(dir_path);
                    drop(context_empty);
                    let dir = DIR_PATH.read().unwrap().clone();
                    unwrap_node(&dir, idx);
                }
                return;
            }
            Some(ContextRow::Board) => {
                // Defer to main: opening the note and creating/loading the
                // JSON sidecar must happen after the graph's locks are
                // released (same pattern as SetHeader).
                let idx = *context_node;
                *context_node = None;
                if let Some(idx) = idx {
                    let target = nodes.get(idx).map(|n| (n.path.clone(), n.name.clone()));
                    drop(nodes);
                    drop(dragging_node);
                    drop(hover_node);
                    drop(selected_node);
                    drop(delete_pending);
                    drop(editing_node);
                    drop(adding_note);
                    drop(adding_name);
                    drop(context_node);
                    drop(context_pos);
                    drop(renaming);
                    drop(rename_name);
                    drop(dir_path);
                    drop(context_empty);
                    if let Some((path, name)) = target {
                        *crate::editor::OPEN_BOARD_REQUESTED.write().unwrap() = Some((path, name));
                    }
                }
                return;
            }
            Some(ContextRow::SetHeader) => {
                // Defer to main.rs: it spawns the native file dialog on a worker
                // thread, then copies the pick into assets/ and attaches it as
                // the note header. Skip if a dialog is already in flight.
                if let Some(idx) = *context_node {
                    *selected_node = Some(idx);
                    if !HEADER_PICK_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
                        *HEADER_PICK_REQUEST.write().unwrap() = Some(idx);
                    }
                }
                *context_node = None;
                return;
            }
            None => {
                // Click anywhere else dismisses the menu.
                *context_node = None;
                return;
            }
        }
    }

    // A left press on the vertical zoom scale belongs to it alone: don't let
    // it select nodes, arm drags or toggle anything. The drag block at the end
    // of the frame drives the camera from the pointer instead.
    let zoom_band_press = {
        let (zx, ztop, zw, zh) = zoom_scale_band();
        let click = rl.get_mouse_position();
        click.x as i32 >= zx
            && click.x as i32 <= zx + zw
            && click.y as i32 >= ztop
            && click.y as i32 <= ztop + zh
    };

    if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) && !zoom_band_press {
        let click = rl.get_mouse_position();

        // Settings button (screen space, top-left) toggles the dialog.
        if click.x as i32 >= settings::settings_button_x()
            && click.x as i32 <= settings::settings_button_x() + config::scaled_size(settings::SETTINGS_BUTTON_W)
            && click.y as i32 >= settings::SETTINGS_BUTTON_Y
            && click.y as i32 <= settings::SETTINGS_BUTTON_Y + config::scaled_size(settings::SETTINGS_BUTTON_H)
        {
            let mut open = settings::SETTINGS_OPEN.write().unwrap();
            *open = !*open;
            return;
        }

        // Breadcrumb trail click: set by the renderer in the same frame
        // where it draws the breadcrumb (it has text::measure access).
        let bc_click = BREADCRUMB_CLICK.write().unwrap().take();
        if let Some(level) = bc_click {
            drop(nodes);
            drop(dragging_node);
            drop(hover_node);
            drop(selected_node);
            drop(delete_pending);
            drop(editing_node);
            drop(adding_note);
            drop(adding_name);
            drop(context_node);
            drop(context_pos);
            drop(renaming);
            drop(rename_name);
            drop(dir_path);
                drop(context_empty);
            navigate_to_level(level);
            // Regenerate nodes/edges (also resets camera + zoom).
            generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
            return;
        }

        let current_time = rl.get_time();
        let mut clicked_node: Option<usize> = None;

        for (i, node) in nodes.iter().enumerate() {
            let dist = (node.position - mouse_pos).length();
            if dist <= node.radius {
                clicked_node = Some(i);
                break;
            }
        }

        if let Some(i) = clicked_node {
            let last_node = LAST_CLICK_NODE.get();
            let last_time = LAST_CLICK_TIME.get();

            if last_node == Some(i) && (current_time - last_time) < 0.3 {
                // Double-click: open the node in the editor as a tab
                // (deduplicated by path).
                let (path, name) = {
                    let n = &nodes[i];
                    (n.path.clone(), n.name.clone())
                };
                if crate::editor::tabs::open(&path, &name).is_ok() {
                    *editor_open = true;
                }
                *context_node = None;
                LAST_CLICK_NODE.set(None);
            } else {
                // Single click: select + arm a drag. The drag (and the sim
                // wake) is held until the pointer actually moves past
                // DRAG_THRESHOLD, so merely clicking to select or open a note
                // leaves the settled layout alone instead of relaying it out.
                *selected_node = Some(i);
                *delete_pending = false;
                PRESS_NODE.set(Some(i));
                PRESS_SCREEN_POS.set(rl.get_mouse_position());
                LAST_CLICK_TIME.set(current_time);
                LAST_CLICK_NODE.set(Some(i));
                LEFT_PAN_ARMED.set(false);
            }
        } else {
            // Click on empty space: deselect and arm a canvas pan for as long
            // as the button stays down.
            *selected_node = None;
            *delete_pending = false;
            LEFT_PAN_ARMED.set(true);
        }
    }

    // A press on a node armed a possible drag; promote it (and heat the sim to
    // the gentle drag level) only once the pointer has really moved. Tracked in
    // screen pixels, so the threshold behaves the same at every zoom.
    if rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT) {
        if let Some(i) = PRESS_NODE.get() {
            let m = rl.get_mouse_position();
            if (m - PRESS_SCREEN_POS.get()).length() >= DRAG_THRESHOLD {
                PRESS_NODE.set(None);
                *dragging_node = Some(i);
                crate::graph::processing::reheat_drag();
            }
        }
    }

    if rl.is_mouse_button_released(MouseButton::MOUSE_BUTTON_LEFT) {
        *dragging_node = None;
        PRESS_NODE.set(None);
        LEFT_PAN_ARMED.set(false);
    }

    if let Some(i) = *dragging_node {
        nodes[i].position = mouse_pos;
        nodes[i].velocity = Vector2::zero();
    }

    // ------------------------------------------------------------
    // Keyboard navigation: a reticle pinned to the centre of the view stands
    // in for the pointer. W/A/S/D or the arrow keys pan the graph under it,
    // holding Q zooms in and E zooms out (continuous, anchored on the
    // reticle), and Space / V / R act on the node under it. Esc or a mouse
    // press hands the pointer back and hides the reticle; merely moving the
    // mouse leaves keyboard navigation on.
    // ------------------------------------------------------------

    let nav_x = (rl.is_key_down(KeyboardKey::KEY_D)
        || rl.is_key_down(KeyboardKey::KEY_RIGHT)) as i32
        - (rl.is_key_down(KeyboardKey::KEY_A) || rl.is_key_down(KeyboardKey::KEY_LEFT)) as i32;
    let nav_y = (rl.is_key_down(KeyboardKey::KEY_S)
        || rl.is_key_down(KeyboardKey::KEY_DOWN)) as i32
        - (rl.is_key_down(KeyboardKey::KEY_W) || rl.is_key_down(KeyboardKey::KEY_UP)) as i32;
    // E zooms in, Q zooms out. Both held cancels out.
    let zoom_dir =
        (rl.is_key_down(KeyboardKey::KEY_E) as i32 - rl.is_key_down(KeyboardKey::KEY_Q) as i32)
            as f32;
    let zoom_held = !ctrl && zoom_dir != 0.0;
    // Shift doubles WASD/arrow and Q/E speed. The accel scales with it, so the
    // ramp stays the same length and only the sustained speed changes.
    let boost = if rl.is_key_down(KeyboardKey::KEY_LEFT_SHIFT)
        || rl.is_key_down(KeyboardKey::KEY_RIGHT_SHIFT)
    {
        SHIFT_SPEED_MULTIPLIER
    } else {
        1.0
    };

    // Only a deliberate click hands the pointer back. Moving the mouse no
    // longer interrupts keyboard movement: the reticle stays put (and WASD/arrow/QE
    // keep working) until a button is actually pressed.
    let handoff_input = rl.is_key_pressed(KeyboardKey::KEY_ESCAPE)
        || rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT)
        || rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_RIGHT)
        || rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_MIDDLE);
    let handed_off = {
        let mut reticle = RETICLE_ACTIVE.write().unwrap();
        // WASD/arrow movement or holding a zoom key engages keyboard navigation,
        // unless an open menu owns those keys for row navigation.
        if !menu_open && (nav_x != 0 || nav_y != 0 || zoom_held) {
            *reticle = true;
        }
        let was_active = *reticle;
        // Esc or a mouse press hands the pointer back. Passive mouse motion
        // does not, so nudging the mouse never stops a WASD/arrow/QE glide.
        if handoff_input {
            *reticle = false;
        }
        was_active && handoff_input
    };
    if handed_off {
        reset_motion();
    }
    let reticle_on = *RETICLE_ACTIVE.read().unwrap();

    // Hover node code. With keyboard navigation active the reticle (screen
    // centre) is the pointer; otherwise the mouse is.
    *hover_node = None;
    let hover_point = if reticle_on {
        let cam = CAMERA.read().unwrap();
        reticle_world(&cam)
    } else {
        mouse_pos
    };

    for (i, node) in nodes.iter().enumerate() {
        let dist = (node.position - hover_point).length();
        if dist <= node.radius {
            *hover_node = Some(i);
            break;
        }
    }

    // Reticle actions, aimed at the hovered note (else the selected one).
    // Skipped while a context menu is open — that menu owns the keyboard.
    let menu_open = context_node.is_some() || *context_empty;
    // While the popup is open its node stays the key target even if the
    // pointer has moved onto the popup itself (where it is no longer over the
    // disc). This keeps the advertised Space/V/R chips truthful.
    let action_target = hover_popup::visible_index(&nodes)
        .or(*hover_node)
        .or(*selected_node);
    if !*editor_open && !menu_open {
        // Space opens the note in the editor, like a double-click.
        if rl.is_key_pressed(KeyboardKey::KEY_SPACE) {
            if let Some(i) = action_target {
                let (path, name) = {
                    let n = &nodes[i];
                    (n.path.clone(), n.name.clone())
                };
                if crate::editor::tabs::open(&path, &name).is_ok() {
                    *editor_open = true;
                }
                *context_node = None;
            }
            return;
        }

        // V enters the note's sub-graph, like a middle-click (folder nodes
        // only). Ctrl+V stays paste, so require no modifier.
        if rl.is_key_pressed(KeyboardKey::KEY_V) && !ctrl {
            let mut nav_name: Option<String> = None;
            if let Some(i) = action_target {
                if nodes[i].has_subgraph {
                    nav_name = Some(nodes[i].name.clone());
                }
            }
            if let Some(name) = nav_name {
                drop(nodes);
                drop(dragging_node);
                drop(hover_node);
                drop(selected_node);
                drop(delete_pending);
                drop(editing_node);
                drop(adding_note);
                drop(adding_name);
                drop(context_node);
                drop(context_pos);
                drop(renaming);
                drop(rename_name);
                drop(dir_path);
                drop(context_empty);
                navigate_into(&name);
                // Regenerate nodes/edges (also resets camera + zoom).
                generate_nodes_from_directory(&*DIR_PATH.read().unwrap());
                return;
            }
        }

        // R opens the note's context menu at the reticle (the mouse then takes
        // over to pick an item). With no target it opens the empty-space menu,
        // mirroring a right-click on blank canvas.
        if rl.is_key_pressed(KeyboardKey::KEY_R) && !ctrl {
            let (mw, mh) = (
                config::scaled_size(config::CONTEXT_MENU_W),
                config::scaled_size(config::CONTEXT_MENU_ITEM_H),
            );
            let rows = match action_target {
                Some(i) => context_menu_rows(Some(i), &nodes).len() as i32,
                None => {
                    let has_clip = CLIPBOARD.read().unwrap().is_some();
                    if has_clip {
                        2
                    } else {
                        1
                    }
                }
            };
            match action_target {
                Some(i) => {
                    *selected_node = Some(i);
                    *context_node = Some(i);
                    *renaming = false;
                    *context_empty = false;
                }
                None => {
                    *context_node = None;
                    *context_empty = true;
                }
            }
            *context_pos = (
                config::width() / 2 - mw / 2,
                config::height() / 2 - rows * mh / 2,
            );
            // R puts the keyboard focus on the freshly opened menu. Release
            // the reticle so WASD/arrows drive the menu instead of the camera.
            *CONTEXT_FOCUS.write().unwrap() = Some(0);
            *RETICLE_ACTIVE.write().unwrap() = false;
            reset_motion();
            return;
        }
    }

    let wheel = rl.get_mouse_wheel_move();
    let dt = frame_dt(rl.get_frame_time());
    // Both middle-drag and left-drag pan the camera. Left-drag only counts when
    // it started on empty canvas, so dragging a node or a UI control still owns
    // the gesture.
    let middle_pan = rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_MIDDLE);
    let left_pan = rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT) && LEFT_PAN_ARMED.get();
    let camera_drag = middle_pan || left_pan;

    // Ease the keyboard pan velocity toward the held direction (or zero on
    // release). This runs before the camera lock so a coasting camera keeps
    // moving for a few frames after the key lets go.
    let motion_allowed = reticle_on && !*editor_open && !menu_open;
    let pan_dir = if motion_allowed {
        Vector2::new(nav_x as f32, nav_y as f32)
    } else {
        Vector2::zero()
    };
    {
        let mut pan = PAN_VELOCITY.write().unwrap();
        *pan = pan_velocity_step(*pan, pan_dir, dt, boost);
    }
    let pan_velocity = *PAN_VELOCITY.read().unwrap();

    let mut camera = CAMERA.write().unwrap();

    // Any manual camera input takes over from a Ctrl+K focus glide.
    if camera_drag || wheel != 0.0 || nav_x != 0 || nav_y != 0 || zoom_held {
        cancel_focus_pan();
    }

    // Wheel zoom: one notch scales the destination by a fixed factor, and the
    // camera eases in-out to the cumulative destination. Starting from the live
    // zoom keeps the restart smooth when rapid notches retarget the tween.
    if wheel != 0.0 && !*editor_open {
        queue_wheel_zoom(camera.zoom, wheel);
    }

    let zoom_input = if motion_allowed && zoom_held { zoom_dir } else { 0.0 };
    // Holding Q/E takes over from a wheel glide.
    if zoom_input != 0.0 {
        *ZOOM_TWEEN.write().unwrap() = None;
    }

    if let Some(next_zoom) = step_wheel_zoom(dt) {
        camera.zoom = next_zoom;
    } else {
        // Keyboard zoom (or its release glide), anchored on the reticle so the
        // node under it stays put while the camera rescales.
        let mut zoom = ZOOM_VELOCITY.write().unwrap();
        *zoom = zoom_velocity_step(*zoom, zoom_input, dt, boost);
        let zoom_velocity = *zoom;
        drop(zoom);
        if motion_allowed && zoom_velocity != 0.0 {
            let world = reticle_world(&camera);
            let (next_zoom, saturated) = advance_zoom(camera.zoom, zoom_velocity, dt);
            camera.zoom = next_zoom;
            camera.target = target_for_center(world, &camera);
            if saturated {
                *ZOOM_VELOCITY.write().unwrap() = 0.0;
            }
        }
    }

    // Keyboard pan, anchored on the reticle.
    if motion_allowed {
        if !camera_drag {
            camera.target.x += pan_velocity.x * dt / camera.zoom;
            camera.target.y += pan_velocity.y * dt / camera.zoom;
        } else {
            // A mouse drag owns the pan; drop the keyboard glide.
            *PAN_VELOCITY.write().unwrap() = Vector2::zero();
        }
    }

    // Mouse pan: middle-drag anywhere, or left-drag that started on empty
    // canvas. Direct manipulation stays immediate (no easing).
    if camera_drag {
        let delta = rl.get_mouse_delta();

        camera.target.x -= delta.x / camera.zoom;
        camera.target.y -= delta.y / camera.zoom;
    }

    // Vertical zoom scale drag: pressing the band grabs it (hover was set up
    // top), the pointer then drives the zoom clamped to the band, and a
    // release drops it. Same 0.1..10 camera range as the wheel.
    {
        let (_zx, ztop, _zw, zh) = zoom_scale_band();
        let m = rl.get_mouse_position();
        if rl.is_mouse_button_pressed(MouseButton::MOUSE_BUTTON_LEFT) && *ZOOM_SCALE_HOVER.read().unwrap() {
            *ZOOM_SCALE_DRAGGING.write().unwrap() = true;
        }
        if !rl.is_mouse_button_down(MouseButton::MOUSE_BUTTON_LEFT) {
            *ZOOM_SCALE_DRAGGING.write().unwrap() = false;
        }
        if *ZOOM_SCALE_DRAGGING.read().unwrap() {
            let t = 1.0 - ((m.y as i32 - ztop) as f32 / zh as f32).clamp(0.0, 1.0);
            camera.zoom = t_to_zoom(t);
            *ZOOM_TWEEN.write().unwrap() = None;
            *ZOOM_VELOCITY.write().unwrap() = 0.0;
        }
    }

    drop(camera);
}
