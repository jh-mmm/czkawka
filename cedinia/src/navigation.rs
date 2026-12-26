use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Model, ModelRc, VecModel, Weak};

use crate::{
    ActiveTool, AppState, DiagConfirm, DiskUsageState, FileSearchState, MainWindow, ScanState, SelectionSheet,
    VolumeEntry,
};

const CROSS_SOURCE_DEDUP_WINDOW: Duration = Duration::from_millis(250);

thread_local! {
    static NAV_WINDOW: RefCell<Option<Weak<MainWindow>>> = const { RefCell::new(None) };
    static CURRENT_TOOL: Cell<ActiveTool> = const { Cell::new(ActiveTool::Home) };
    static NAV_HISTORY: RefCell<Vec<ActiveTool>> = const { RefCell::new(Vec::new()) };
    static LAST_BACK_EVENT: Cell<Option<(Instant, bool)>> = const { Cell::new(None) };
}

pub(crate) fn wire_navigation(window: &MainWindow) {
    NAV_WINDOW.with(|slot| *slot.borrow_mut() = Some(window.as_weak()));
    CURRENT_TOOL.with(|cur| cur.set(window.global::<AppState>().get_active_tool()));
    NAV_HISTORY.with(|hist| hist.borrow_mut().clear());
    LAST_BACK_EVENT.with(|last| last.set(None));

    let weak_key = window.as_weak();
    window.global::<AppState>().on_handle_back_key(move || {
        let Some(win) = weak_key.upgrade() else {
            return false;
        };
        handle_back_action(&win, false)
    });

    let weak_btn = window.as_weak();
    window.global::<AppState>().on_navigate_back(move || {
        if let Some(win) = weak_btn.upgrade() {
            let _ = handle_back_action(&win, false);
        }
    });
}

/// Records a forward navigation to `next` (from UI clicks on Home cards or `BottomNavBar`)
/// and clears any transient screen-local sheets left behind on the previous screen.
pub(crate) fn on_tool_changed(win: &MainWindow, next: ActiveTool) {
    let prev = CURRENT_TOOL.with(|cur| cur.replace(next));
    if prev != next {
        NAV_HISTORY.with(|hist| {
            push_tool_transition(&mut hist.borrow_mut(), prev, next);
        });
        dismiss_transient_overlays(win);
        win.invoke_restore_focus();
    }
}

pub(crate) fn dismiss_transient_overlays(win: &MainWindow) {
    let state = win.global::<AppState>();
    state.set_results_ctx_visible(false);
    state.set_results_menu_state(SelectionSheet::None);
    state.set_diag_confirm_action(DiagConfirm::None);
    state.set_custom_paths_popup_visible(false);
    state.set_path_edit_popup_visible(false);
    if state.get_dirs_check_popup_visible() {
        state.invoke_stop_dirs_check();
        state.set_dirs_check_popup_visible(false);
    }
    if state.get_storage_volumes().row_count() > 0 {
        state.set_storage_volumes(ModelRc::new(VecModel::<VolumeEntry>::default()));
    }

    let du = win.global::<DiskUsageState>();
    du.set_menu_visible(false);
    du.set_confirm_visible(false);

    let fs = win.global::<FileSearchState>();
    fs.set_menu_visible(false);
    if fs.get_confirm_visible() {
        fs.invoke_cancel_delete();
    }
}

#[cfg(target_os = "android")]
pub(crate) fn on_back_started(swipe_edge: i32) {
    with_window(|win| {
        let state = win.global::<AppState>();
        if state.get_scan_state() == ScanState::Stopping || state.get_delete_running() {
            return;
        }
        state.set_back_gesture_edge(swipe_edge);
        state.set_back_gesture_progress(0.0);
        state.set_back_gesture_active(true);
    });
}

#[cfg(target_os = "android")]
pub(crate) fn on_back_progressed(progress: f32, swipe_edge: i32) {
    with_window(|win| {
        let state = win.global::<AppState>();
        if state.get_scan_state() == ScanState::Stopping || state.get_delete_running() {
            state.set_back_gesture_active(false);
            state.set_back_gesture_progress(0.0);
            return;
        }
        state.set_back_gesture_edge(swipe_edge);
        state.set_back_gesture_progress(progress.clamp(0.0, 1.0));
        state.set_back_gesture_active(true);
    });
}

#[cfg(target_os = "android")]
pub(crate) fn on_back_cancelled() {
    with_window(|win| {
        let state = win.global::<AppState>();
        state.set_back_gesture_active(false);
        state.set_back_gesture_progress(0.0);
    });
}

#[cfg(target_os = "android")]
pub(crate) fn on_back_invoked() {
    with_window(|win| {
        let _ = handle_back_action(win, true);
    });
}

#[cfg(target_os = "android")]
fn with_window(f: impl FnOnce(&MainWindow)) {
    let weak = NAV_WINDOW.with(|slot| slot.borrow().clone());
    if let Some(win) = weak.and_then(|w| w.upgrade()) {
        f(&win);
    }
}

/// Executes one step of back navigation in strict topmost-layer-first order.
/// Returns `true` when the event was consumed (including backgrounding the app on Android),
/// or `false` on desktop when already at the root screen.
pub(crate) fn handle_back_action(win: &MainWindow, from_gesture: bool) -> bool {
    let state = win.global::<AppState>();
    state.set_back_gesture_active(false);
    state.set_back_gesture_progress(0.0);

    // Guard against Android 16 (API 36) delivering both KEYCODE_BACK and OnBackInvokedCallback
    // for the same single button press (upstream slint#15380).
    let now = Instant::now();
    let is_cross_source_dup = LAST_BACK_EVENT.with(|last| {
        last.get().is_some_and(|(ts, prev_source)| {
            prev_source != from_gesture && now.duration_since(ts) < CROSS_SOURCE_DEDUP_WINDOW
        })
    });
    if is_cross_source_dup {
        return true;
    }
    LAST_BACK_EVENT.with(|last| last.set(Some((now, from_gesture))));

    // 1. Non-dismissible blocking operations in progress.
    if state.get_scan_state() == ScanState::Stopping || state.get_delete_running() {
        return true;
    }

    // 2. Global modal popups (highest z-index first).
    if state.get_show_permission_popup() {
        state.set_show_permission_popup(false);
        win.invoke_restore_focus();
        return true;
    }
    if state.get_delete_errors_visible() {
        state.set_delete_errors_visible(false);
        win.invoke_restore_focus();
        return true;
    }
    if state.get_confirm_popup_visible() {
        state.invoke_confirm_popup_cancel();
        win.invoke_restore_focus();
        return true;
    }
    if state.get_gallery_delete_popup_visible() {
        state.set_gallery_delete_popup_visible(false);
        win.invoke_restore_focus();
        return true;
    }

    // 3. Full-screen Image Compare overlay.
    if state.get_compare_visible() {
        crate::compare::close_compare(win);
        win.invoke_restore_focus();
        return true;
    }

    // 4. Screen-specific overlays, dialogs, sheets, and sub-levels.
    let active = state.get_active_tool();
    match active {
        ActiveTool::Settings => {
            if state.get_licenses_popup_visible() {
                state.set_licenses_popup_visible(false);
                win.invoke_restore_focus();
                return true;
            }
            if state.get_diag_confirm_action() != DiagConfirm::None {
                state.set_diag_confirm_action(DiagConfirm::None);
                win.invoke_restore_focus();
                return true;
            }
            if state.get_collect_test_done() {
                state.set_collect_test_done(false);
                win.invoke_restore_focus();
                return true;
            }
            if state.get_log_export_done() {
                state.set_log_export_done(false);
                win.invoke_restore_focus();
                return true;
            }
        }
        ActiveTool::Directories => {
            if state.get_dirs_check_popup_visible() {
                state.invoke_stop_dirs_check();
                state.set_dirs_check_popup_visible(false);
                win.invoke_restore_focus();
                return true;
            }
            if state.get_path_edit_popup_visible() {
                state.set_path_edit_popup_visible(false);
                win.invoke_restore_focus();
                return true;
            }
            if state.get_custom_paths_popup_visible() {
                state.set_custom_paths_popup_visible(false);
                state.set_storage_volumes(ModelRc::new(VecModel::<VolumeEntry>::default()));
                win.invoke_restore_focus();
                return true;
            }
            if state.get_storage_volumes().row_count() > 0 {
                state.set_storage_volumes(ModelRc::new(VecModel::<VolumeEntry>::default()));
                win.invoke_restore_focus();
                return true;
            }
        }
        ActiveTool::DiskUsage => {
            let du = win.global::<DiskUsageState>();
            if du.get_confirm_visible() {
                du.set_confirm_visible(false);
                win.invoke_restore_focus();
                return true;
            }
            if du.get_menu_visible() {
                du.set_menu_visible(false);
                win.invoke_restore_focus();
                return true;
            }
            let depth = du.get_breadcrumb().row_count();
            if du.get_has_results() && depth > 1 {
                du.invoke_breadcrumb_tapped(depth as i32 - 2);
                win.invoke_restore_focus();
                return true;
            }
        }
        ActiveTool::FileSearch => {
            let fs = win.global::<FileSearchState>();
            if fs.get_confirm_visible() {
                fs.invoke_cancel_delete();
                win.invoke_restore_focus();
                return true;
            }
            if fs.get_menu_visible() {
                fs.set_menu_visible(false);
                win.invoke_restore_focus();
                return true;
            }
            if fs.get_options_open() {
                fs.set_options_open(false);
                win.invoke_restore_focus();
                return true;
            }
        }
        ActiveTool::Home => {}
        _ => {
            if state.get_results_ctx_visible() {
                state.set_results_ctx_visible(false);
                win.invoke_restore_focus();
                return true;
            }
            if state.get_results_menu_state() != SelectionSheet::None {
                state.set_results_menu_state(SelectionSheet::None);
                win.invoke_restore_focus();
                return true;
            }
        }
    }

    // 5. Pop screen navigation history stack (falls back to Home).
    if active != ActiveTool::Home {
        let target = NAV_HISTORY.with(|hist| hist.borrow_mut().pop().unwrap_or(ActiveTool::Home));
        CURRENT_TOOL.with(|cur| cur.set(target));
        dismiss_transient_overlays(win);
        state.set_active_tool(target);
        crate::callbacks::sync_tool_ui_state(win, target);
        win.invoke_restore_focus();
        return true;
    }

    // 6. Root screen (Home) with no open overlays: move task to background on Android.
    #[cfg(target_os = "android")]
    {
        crate::file_picker_android::move_task_to_background();
        true
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

fn push_tool_transition(stack: &mut Vec<ActiveTool>, prev: ActiveTool, next: ActiveTool) {
    if prev == next {
        return;
    }
    if next == ActiveTool::Home {
        stack.clear();
    } else {
        stack.retain(|&t| t != next && t != prev);
        if prev != ActiveTool::Home {
            stack.push(prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_stack_tracks_unique_parent_screens_and_resets_at_home() {
        let mut stack = Vec::new();
        push_tool_transition(&mut stack, ActiveTool::Home, ActiveTool::SimilarImages);
        assert!(stack.is_empty());

        push_tool_transition(&mut stack, ActiveTool::SimilarImages, ActiveTool::Settings);
        assert_eq!(stack, vec![ActiveTool::SimilarImages]);

        push_tool_transition(&mut stack, ActiveTool::Settings, ActiveTool::Directories);
        assert_eq!(stack, vec![ActiveTool::SimilarImages, ActiveTool::Settings]);

        // Revisiting SimilarImages moves it out of the stack instead of creating a loop.
        push_tool_transition(&mut stack, ActiveTool::Directories, ActiveTool::SimilarImages);
        assert_eq!(stack, vec![ActiveTool::Settings, ActiveTool::Directories]);

        // Returning to Home clears the stack.
        push_tool_transition(&mut stack, ActiveTool::SimilarImages, ActiveTool::Home);
        assert!(stack.is_empty());
    }
}
