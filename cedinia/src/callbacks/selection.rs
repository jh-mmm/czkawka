use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{
    ActiveTool, AppState, ConfirmPopupAction, FileEntry, MainWindow, SimilarGroupCard, SimilarImageItem,
    callbacks::selection_ops::{
        select_all_except_highest_resolution, select_all_except_largest, select_all_except_lowest_resolution,
        select_all_except_smallest, select_except_one_per_group, select_highest_resolution_per_group,
        select_largest_per_group, select_lowest_resolution_per_group, select_smallest_per_group, set_all_checked,
        vm_of,
    },
    file_actions::{
        DeleteEvent, delete_path, execute_clean_exif_selected, execute_delete_selected, execute_rename_bad_names,
        execute_rename_selected,
    },
    model::{count_checked, toggle_row},
};

macro_rules! wire_select {
    ($window:expr, $setter:ident, $action:expr) => {{
        let weak = $window.as_weak();
        $window.global::<AppState>().$setter(move || {
            let win = weak
                .upgrade()
                .expect(concat!("MainWindow dropped in ", stringify!($setter)));
            let tool = win.global::<AppState>().get_active_tool();
            let model = get_model_for_tool(&win, tool);
            let action = $action;
            action(&model);
            sync_gallery_if_similar(&win, tool);
            win.global::<AppState>().set_selected_count(count_checked(&model));
        });
    }};
}

pub(crate) fn wire_selection(
    window: &MainWindow,
    delete_tx: std::sync::mpsc::Sender<DeleteEvent>,
    delete_stop: Rc<std::cell::RefCell<Arc<AtomicBool>>>,
) {
    {
        let weak = window.as_weak();
        let tx = delete_tx.clone();
        window.global::<AppState>().on_clean_exif_selected(move || {
            let win = weak.upgrade().expect("MainWindow dropped in on_clean_exif_selected");
            let model = win.get_exif_remover_model();
            let n = count_checked(&model);
            if n == 0 {
                return;
            }
            let state = win.global::<AppState>();
            state.set_confirm_popup_message(slint::SharedString::from(crate::flc!("confirm_clean_exif", n = n)));
            state.set_confirm_popup_action(ConfirmPopupAction::CleanExif);
            state.set_confirm_popup_visible(true);
            let _ = tx.clone();
        });
    }
    {
        let weak = window.as_weak();
        let tx = delete_tx.clone();
        window.global::<AppState>().on_delete_selected(move || {
            let win = weak.upgrade().expect("MainWindow dropped in on_delete_selected");
            let tool = win.global::<AppState>().get_active_tool();
            let model = get_model_for_tool(&win, tool);
            let n = count_checked(&model);
            if n == 0 {
                return;
            }
            let message = if tool == ActiveTool::SimilarImages {
                let (total_images, total_groups, unsafe_groups) = similar_delete_stats(&win);
                let mut msg = crate::flc!(
                    "gallery_confirm_delete_msg",
                    total_images = total_images,
                    total_groups = total_groups
                );
                if unsafe_groups > 0 {
                    msg.push_str("\n\n");
                    msg.push_str(&crate::flc!(
                        "gallery_confirm_delete_warning",
                        unsafe_groups = unsafe_groups
                    ));
                }
                msg
            } else {
                crate::flc!("confirm_delete_items", n = n)
            };
            let state = win.global::<AppState>();
            state.set_confirm_popup_message(slint::SharedString::from(message));
            state.set_confirm_popup_action(ConfirmPopupAction::Delete);
            state.set_confirm_popup_visible(true);
            let _ = tx.clone();
        });
    }
    wire_select!(window, on_select_all, |m: &ModelRc<FileEntry>| set_all_checked(m, true));
    wire_select!(window, on_deselect_all, |m: &ModelRc<FileEntry>| set_all_checked(
        m, false
    ));
    wire_select!(window, on_select_all_except_one, |m: &ModelRc<FileEntry>| {
        select_except_one_per_group(m, true);
    });
    wire_select!(window, on_deselect_all_except_one, |m: &ModelRc<FileEntry>| {
        select_except_one_per_group(m, false);
    });
    wire_select!(window, on_invert_selection, |m: &ModelRc<FileEntry>| {
        let vm = vm_of(m);
        let mut items: Vec<FileEntry> = vm.iter().collect::<Vec<_>>();
        for e in &mut items {
            if !e.is_header && !e.is_reference {
                e.checked = !e.checked;
            }
        }
        vm.set_vec(items);
    });
    wire_select!(window, on_select_largest_per_group, select_largest_per_group);
    wire_select!(window, on_select_all_except_largest, select_all_except_largest);
    wire_select!(window, on_select_smallest_per_group, select_smallest_per_group);
    wire_select!(window, on_select_all_except_smallest, select_all_except_smallest);
    wire_select!(
        window,
        on_select_highest_resolution_per_group,
        select_highest_resolution_per_group
    );
    wire_select!(
        window,
        on_select_all_except_highest_resolution,
        select_all_except_highest_resolution
    );
    wire_select!(
        window,
        on_select_lowest_resolution_per_group,
        select_lowest_resolution_per_group
    );
    wire_select!(
        window,
        on_select_all_except_lowest_resolution,
        select_all_except_lowest_resolution
    );
    {
        let weak = window.as_weak();
        window.global::<AppState>().on_toggle_file_checked(move |idx| {
            let win = weak.upgrade().expect("MainWindow dropped in on_toggle_file_checked");
            let tool = win.global::<AppState>().get_active_tool();
            let model = get_model_for_tool(&win, tool);
            toggle_row(&model, idx as usize);
            if tool == ActiveTool::SimilarImages {
                sync_gallery_checked_from_flat(&win);
            }
            win.global::<AppState>().set_selected_count(count_checked(&model));
        });
    }
    {
        let weak = window.as_weak();
        window
            .global::<AppState>()
            .on_toggle_gallery_item_checked(move |group_idx, item_idx, flat_idx| {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let (Ok(g_idx), Ok(i_idx), Ok(f_idx)) = (
                    usize::try_from(group_idx),
                    usize::try_from(item_idx),
                    usize::try_from(flat_idx),
                ) else {
                    return;
                };
                let flat_model = win.get_similar_images_model();
                let Some(mut flat_entry) = flat_model.row_data(f_idx) else {
                    return;
                };
                if flat_entry.is_header || flat_entry.is_reference {
                    return;
                }
                let new_checked = !flat_entry.checked;
                flat_entry.checked = new_checked;
                flat_model.set_row_data(f_idx, flat_entry);

                let groups = win.get_similar_images_groups();
                if let Some(group) = groups.row_data(g_idx)
                    && let Some(mut item) = group.items.row_data(i_idx)
                    && item.flat_idx == flat_idx
                {
                    item.checked = new_checked;
                    group.items.set_row_data(i_idx, item);
                } else {
                    sync_gallery_checked_from_flat(&win);
                }

                let state = win.global::<AppState>();
                let delta: i64 = if new_checked { 1 } else { -1 };
                let cur = (i64::from(state.get_selected_count()) + delta).max(0) as i32;
                state.set_selected_count(cur);
            });
    }
    {
        let weak = window.as_weak();
        window.global::<AppState>().on_request_gallery_delete(move || {
            let win = weak.upgrade().expect("MainWindow dropped in on_request_gallery_delete");
            let (total_images, total_groups, unsafe_groups) = similar_delete_stats(&win);

            if total_images == 0 {
                return;
            }

            let msg = slint::SharedString::from(crate::flc!(
                "gallery_confirm_delete_msg",
                total_images = total_images,
                total_groups = total_groups
            ));
            let warn = if unsafe_groups > 0 {
                slint::SharedString::from(crate::flc!(
                    "gallery_confirm_delete_warning",
                    unsafe_groups = unsafe_groups
                ))
            } else {
                slint::SharedString::default()
            };

            let state = win.global::<AppState>();
            state.set_gallery_delete_message(msg);
            state.set_gallery_delete_warning(warn);
            state.set_gallery_delete_popup_visible(true);
        });
    }
    {
        let weak = window.as_weak();
        let tx = delete_tx.clone();
        let stop_cell = Rc::clone(&delete_stop);
        window.global::<AppState>().on_confirm_gallery_delete(move || {
            let win = weak.upgrade().expect("MainWindow dropped in on_confirm_gallery_delete");

            let files: Vec<String> = win
                .get_similar_images_groups()
                .iter()
                .flat_map(|g: SimilarGroupCard| {
                    g.items
                        .iter()
                        .filter(|it: &SimilarImageItem| it.checked && !it.is_reference)
                        .map(|it: SimilarImageItem| it.full_path.to_string())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();

            if files.is_empty() {
                win.global::<AppState>().set_gallery_delete_popup_visible(false);
                return;
            }

            let new_stop = Arc::new(AtomicBool::new(false));
            *stop_cell.borrow_mut() = new_stop.clone();

            let state = win.global::<AppState>();
            state.set_gallery_delete_popup_visible(false);
            state.set_delete_running(true);
            state.set_delete_progress_text(slint::SharedString::from(format!("0 / {}", files.len())));

            let tx = tx.clone();
            let total = files.len();
            std::thread::spawn(move || {
                let mut deleted: Vec<String> = Vec::new();
                let mut errors: Vec<String> = Vec::new();

                for (i, path) in files.iter().enumerate() {
                    if new_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match delete_path(path) {
                        Ok(()) => deleted.push(path.clone()),
                        Err(e) => errors.push(format!("{path}\n  {e}")),
                    }
                    if i % 5 == 4 || i + 1 == total {
                        let _ = tx.send(DeleteEvent::Progress(i + 1, total));
                    }
                }
                let _ = tx.send(DeleteEvent::Finished(deleted, errors));
            });
        });
    }
    {
        let stop_cell_cancel = Rc::clone(&delete_stop);
        window.global::<AppState>().on_delete_stop_requested(move || {
            stop_cell_cancel.borrow().store(true, Ordering::Relaxed);
        });
    }
    {
        let weak = window.as_weak();
        let tx = delete_tx.clone();
        window.global::<AppState>().on_rename_selected(move || {
            let win = weak.upgrade().expect("MainWindow dropped in on_rename_selected");
            let tool = win.global::<AppState>().get_active_tool();
            let model = get_model_for_tool(&win, tool);
            let n = count_checked(&model);
            if n == 0 {
                return;
            }
            let state = win.global::<AppState>();
            state.set_confirm_popup_message(slint::SharedString::from(crate::flc!("confirm_rename_items", n = n)));
            let action = if tool == ActiveTool::BadNames {
                ConfirmPopupAction::RenameBadNames
            } else {
                ConfirmPopupAction::Rename
            };
            state.set_confirm_popup_action(action);
            state.set_confirm_popup_visible(true);
            let _ = tx.clone();
        });
    }
    {
        let weak = window.as_weak();
        let tx_confirm = delete_tx;
        let stop_cell_list = Rc::clone(&delete_stop);
        window.global::<AppState>().on_confirm_popup_ok(move || {
            let win = weak.upgrade().expect("MainWindow dropped in on_confirm_popup_ok");
            let action = win.global::<AppState>().get_confirm_popup_action();
            win.global::<AppState>().set_confirm_popup_visible(false);
            match action {
                ConfirmPopupAction::Delete => {
                    let new_stop = Arc::new(AtomicBool::new(false));
                    *stop_cell_list.borrow_mut() = Arc::clone(&new_stop);
                    execute_delete_selected(&win, tx_confirm.clone(), new_stop);
                }
                ConfirmPopupAction::Rename => execute_rename_selected(&win, tx_confirm.clone()),
                ConfirmPopupAction::RenameBadNames => execute_rename_bad_names(&win, tx_confirm.clone()),
                ConfirmPopupAction::CleanExif => execute_clean_exif_selected(&win, tx_confirm.clone()),
                ConfirmPopupAction::None => {}
            }
        });
    }
    {
        let weak = window.as_weak();
        window.global::<AppState>().on_confirm_popup_cancel(move || {
            weak.upgrade()
                .expect("MainWindow dropped in on_confirm_popup_cancel")
                .global::<AppState>()
                .set_confirm_popup_visible(false);
        });
    }
}

fn similar_delete_stats(win: &MainWindow) -> (i32, i32, i32) {
    let groups = win.get_similar_images_groups();
    let mut total_images = 0i32;
    let mut total_groups = 0i32;
    let mut unsafe_groups = 0i32;

    for gi in 0..groups.row_count() {
        let Some(group) = groups.row_data(gi) else {
            continue;
        };
        let mut group_len = 0usize;
        let mut checked = 0usize;
        for ii in 0..group.items.row_count() {
            if let Some(it) = group.items.row_data(ii) {
                group_len += 1;
                if it.checked && !it.is_reference {
                    checked += 1;
                }
            }
        }
        if checked > 0 {
            total_groups += 1;
            total_images += checked as i32;
            if checked == group_len {
                unsafe_groups += 1;
            }
        }
    }

    (total_images, total_groups, unsafe_groups)
}

pub(crate) fn get_model_for_tool(win: &MainWindow, tool: ActiveTool) -> ModelRc<FileEntry> {
    match tool {
        ActiveTool::DuplicateFiles => win.get_duplicate_files_model(),
        ActiveTool::EmptyFolders => win.get_empty_folder_model(),
        ActiveTool::SimilarImages => win.get_similar_images_model(),
        ActiveTool::EmptyFiles => win.get_empty_files_model(),
        ActiveTool::TemporaryFiles => win.get_temporary_files_model(),
        ActiveTool::BigFiles => win.get_big_files_model(),
        ActiveTool::BrokenFiles => win.get_broken_files_model(),
        ActiveTool::BadExtensions => win.get_bad_extensions_model(),
        ActiveTool::SameMusic => win.get_same_music_model(),
        ActiveTool::BadNames => win.get_bad_names_model(),
        ActiveTool::ExifRemover => win.get_exif_remover_model(),
        ActiveTool::SimilarVideos => win.get_similar_videos_model(),
        ActiveTool::Home
        | ActiveTool::DiskUsage
        | ActiveTool::FileSearch
        | ActiveTool::Directories
        | ActiveTool::Settings => ModelRc::new(VecModel::from(Vec::new())),
    }
}

fn sync_gallery_if_similar(win: &MainWindow, tool: ActiveTool) {
    if tool == ActiveTool::SimilarImages {
        sync_gallery_checked_from_flat(win);
    }
}

pub(crate) fn sync_gallery_checked_from_flat(win: &MainWindow) {
    let flat = win.get_similar_images_model();
    let groups = win.get_similar_images_groups();

    for gi in 0..groups.row_count() {
        let Some(group) = groups.row_data(gi) else {
            continue;
        };
        for ii in 0..group.items.row_count() {
            let Some(mut item) = group.items.row_data(ii) else {
                continue;
            };
            if let Ok(f_idx) = usize::try_from(item.flat_idx)
                && let Some(entry) = flat.row_data(f_idx)
                && item.checked != entry.checked
            {
                item.checked = entry.checked;
                group.items.set_row_data(ii, item);
            }
        }
    }
}
