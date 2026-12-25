use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{AppState, FileEntry, MainWindow, SimilarGroupCard, SimilarImageItem, scan_runner::FileItem};

pub fn make_file_model(items: Vec<FileItem>) -> ModelRc<FileEntry> {
    let entries: Vec<FileEntry> = items
        .into_iter()
        .map(|item| {
            let val_str: Vec<SharedString> = item.val_str.into_iter().map(SharedString::from).collect();
            let val_int: Vec<i32> = item.val_int;
            FileEntry {
                checked: false,
                is_header: item.is_header,
                is_reference: item.is_reference,
                val_str: ModelRc::new(VecModel::from(val_str)),
                val_int: ModelRc::new(VecModel::from(val_int)),
            }
        })
        .collect();

    ModelRc::new(VecModel::from(entries))
}

pub fn toggle_row(model: &ModelRc<FileEntry>, index: usize) {
    let mut entry = model.row_data(index).unwrap_or_else(|| {
        panic!(
            "toggle_row: index {index} out of bounds (row_count={})",
            model.row_count()
        )
    });
    if !entry.is_header && !entry.is_reference {
        entry.checked = !entry.checked;
        model.set_row_data(index, entry);
    }
}

pub fn count_checked(model: &ModelRc<FileEntry>) -> i32 {
    model.iter().filter(|e: &FileEntry| e.checked).count() as i32
}

pub(crate) fn build_gallery_groups(items: &[FileItem], placeholder: &slint::Image) -> Vec<SimilarGroupCard> {
    use slint::{ModelRc, SharedString, VecModel};

    use crate::common::{STR_IDX_NAME, STR_IDX_PATH, STR_IDX_SIZE};
    let mut groups: Vec<SimilarGroupCard> = Vec::new();
    let mut cur_label = String::new();
    let mut cur_items: Vec<SimilarImageItem> = Vec::new();

    for (flat_idx, item) in items.iter().enumerate() {
        if item.is_header {
            if !cur_items.is_empty() {
                groups.push(SimilarGroupCard {
                    label: SharedString::from(&cur_label),
                    items: ModelRc::new(VecModel::from(std::mem::take(&mut cur_items))),
                });
            }
            cur_label = item.val_str[STR_IDX_NAME].clone();
        } else {
            let name = &item.val_str[STR_IDX_NAME];
            let path = &item.val_str[STR_IDX_PATH];
            let size = &item.val_str[STR_IDX_SIZE];
            let full_path = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}/{name}")
            };
            cur_items.push(SimilarImageItem {
                full_path: SharedString::from(full_path),
                name: SharedString::from(name),
                size: SharedString::from(size),
                val_str: ModelRc::new(VecModel::from(
                    item.val_str
                        .iter()
                        .map(|s| SharedString::from(s.as_str()))
                        .collect::<Vec<_>>(),
                )),
                flat_idx: flat_idx as i32,
                thumbnail: placeholder.clone(),
                checked: false,
                is_reference: item.is_reference,
            });
        }
    }
    if !cur_items.is_empty() {
        groups.push(SimilarGroupCard {
            label: SharedString::from(&cur_label),
            items: ModelRc::new(VecModel::from(cur_items)),
        });
    }
    groups
}

pub(crate) fn rebuild_similar_images_after_delete(win: &MainWindow, deleted: &std::collections::HashSet<String>) {
    use crate::common::{IntDataSimilarImages, StrDataSimilarImages};

    let groups_rc = win.get_similar_images_groups();
    let flat_rc = win.get_similar_images_model();

    let (Some(groups_vm), Some(flat_vm)) = (
        groups_rc.as_any().downcast_ref::<VecModel<SimilarGroupCard>>(),
        flat_rc.as_any().downcast_ref::<VecModel<FileEntry>>(),
    ) else {
        return;
    };

    let mut gi = 0usize;
    let mut flat_cursor = 0usize;

    // Mutate `groups_vm` and `flat_vm` in place so ListView preserves the user's scroll position.
    while gi < groups_vm.row_count() {
        let Some(mut group) = groups_vm.row_data(gi) else {
            gi += 1;
            continue;
        };
        let old_count = group.items.row_count();
        let mut any_deleted = false;
        let mut anchor_deleted = false;
        let mut surviving_indices: Vec<usize> = Vec::with_capacity(old_count);

        for ii in 0..old_count {
            if let Some(item) = group.items.row_data(ii) {
                if deleted.contains(item.full_path.as_str()) {
                    any_deleted = true;
                    if ii == 0 {
                        anchor_deleted = true;
                    }
                } else {
                    surviving_indices.push(ii);
                }
            }
        }

        if !any_deleted {
            // Shift `flat_idx` if earlier groups shrank, and clear checked flags in place.
            for ii in 0..old_count {
                let target_flat = flat_cursor + 1 + ii;
                if let Some(mut item) = group.items.row_data(ii) {
                    let needs_update = item.checked || item.flat_idx != target_flat as i32;
                    if needs_update {
                        item.checked = false;
                        item.flat_idx = target_flat as i32;
                        group.items.set_row_data(ii, item);
                    }
                }
                if let Some(mut fe) = flat_vm.row_data(target_flat)
                    && fe.checked
                {
                    fe.checked = false;
                    flat_vm.set_row_data(target_flat, fe);
                }
            }
            flat_cursor += 1 + old_count;
            gi += 1;
            continue;
        }

        let all_ref = surviving_indices
            .iter()
            .all(|&ii| group.items.row_data(ii).is_some_and(|it| it.is_reference));

        if surviving_indices.len() < 2 || all_ref {
            groups_vm.remove(gi);
            let remove_len = 1 + old_count;
            for _ in 0..remove_len {
                if flat_cursor < flat_vm.row_count() {
                    flat_vm.remove(flat_cursor);
                }
            }
            continue;
        }

        // Remove deleted entries from `group.items` and `flat_vm` from back to front so indices stay valid.
        if let Some(items_vm) = group.items.as_any().downcast_ref::<VecModel<SimilarImageItem>>() {
            for ii in (0..old_count).rev() {
                let is_del = items_vm
                    .row_data(ii)
                    .is_some_and(|it| deleted.contains(it.full_path.as_str()));
                if is_del {
                    items_vm.remove(ii);
                    let flat_row = flat_cursor + 1 + ii;
                    if flat_row < flat_vm.row_count() {
                        flat_vm.remove(flat_row);
                    }
                }
            }
        }

        let new_count = group.items.row_count();
        let updated_label = SharedString::from(crate::flc!("similar_images_group_header", count = new_count));
        group.label = updated_label.clone();

        // Update header label in flat_vm.
        if let Some(mut header_fe) = flat_vm.row_data(flat_cursor) {
            if let Some(str_vm) = header_fe.val_str.as_any().downcast_ref::<VecModel<SharedString>>()
                && str_vm.row_count() > 0
            {
                str_vm.set_row_data(0, updated_label);
            } else {
                header_fe.val_str = ModelRc::new(VecModel::from(vec![
                    updated_label,
                    SharedString::default(),
                    SharedString::default(),
                    SharedString::default(),
                ]));
                flat_vm.set_row_data(flat_cursor, header_fe);
            }
        }

        // If the previous anchor image was deleted, recompute displayed distances relative to the
        // new anchor at index 0 using the retained hashes from the latest scan.
        let new_anchor_path = if anchor_deleted {
            group.items.row_data(0).map(|it| it.full_path.to_string())
        } else {
            None
        };

        for ii in 0..new_count {
            let target_flat = flat_cursor + 1 + ii;
            if let Some(mut item) = group.items.row_data(ii) {
                item.checked = false;
                item.flat_idx = target_flat as i32;
                if let Some(ref anchor_p) = new_anchor_path
                    && let Some((diff, total_bits)) =
                        crate::scanners::cached_hash_distance(anchor_p, item.full_path.as_str())
                    && let Some(fe) = flat_vm.row_data(target_flat)
                {
                    let w = fe
                        .val_int
                        .row_data(IntDataSimilarImages::Width as usize)
                        .unwrap_or(0) as u32;
                    let h = fe
                        .val_int
                        .row_data(IntDataSimilarImages::Height as usize)
                        .unwrap_or(0) as u32;
                    let dims = crate::scanners::format_similar_dims_display(w, h, diff, total_bits, ii == 0);
                    let dims_ss = SharedString::from(dims);
                    item.val_str
                        .set_row_data(StrDataSimilarImages::DimsDisplay as usize, dims_ss.clone());
                    fe.val_str
                        .set_row_data(StrDataSimilarImages::DimsDisplay as usize, dims_ss);
                    fe.val_int
                        .set_row_data(IntDataSimilarImages::Diff as usize, diff as i32);
                }
                group.items.set_row_data(ii, item);
            }
            if let Some(mut fe) = flat_vm.row_data(target_flat)
                && fe.checked
            {
                fe.checked = false;
                flat_vm.set_row_data(target_flat, fe);
            }
        }

        groups_vm.set_row_data(gi, group);
        flat_cursor += 1 + new_count;
        gi += 1;
    }

    crate::ignored_similar_images::clear_undo_buffer();
    let state = win.global::<AppState>();
    state.set_selected_count(0);
    state.set_ignore_undo_visible(false);
    if state.get_compare_visible() {
        crate::compare::close_compare(win);
    }
}

#[cfg(test)]
mod tests {
    use slint::Model;

    use super::*;
    use crate::scan_runner::FileItem;

    fn make_entry(checked: bool, is_header: bool, is_reference: bool) -> FileEntry {
        FileEntry {
            checked,
            is_header,
            is_reference,
            val_str: ModelRc::new(VecModel::from(vec![SharedString::from("test")])),
            val_int: ModelRc::new(VecModel::from(Vec::new())),
        }
    }

    fn make_model(entries: Vec<FileEntry>) -> ModelRc<FileEntry> {
        ModelRc::new(VecModel::from(entries))
    }

    #[test]
    fn count_checked_empty_model() {
        assert_eq!(count_checked(&make_model(Vec::new())), 0);
    }

    #[test]
    fn count_checked_none_selected() {
        let model = make_model(vec![make_entry(false, false, false), make_entry(false, false, false)]);
        assert_eq!(count_checked(&model), 0);
    }

    #[test]
    fn count_checked_some_selected() {
        let model = make_model(vec![
            make_entry(true, false, false),
            make_entry(false, false, false),
            make_entry(true, false, false),
        ]);
        assert_eq!(count_checked(&model), 2);
    }

    #[test]
    fn count_checked_headers_are_included_if_checked() {
        let model = make_model(vec![make_entry(true, true, false), make_entry(true, false, false)]);
        assert_eq!(count_checked(&model), 2);
    }

    #[test]
    fn toggle_row_checks_unchecked_entry() {
        let model = make_model(vec![make_entry(false, false, false)]);
        toggle_row(&model, 0);
        assert!(
            model
                .as_any()
                .downcast_ref::<VecModel<FileEntry>>()
                .unwrap()
                .row_data(0)
                .unwrap()
                .checked
        );
    }

    #[test]
    fn toggle_row_unchecks_checked_entry() {
        let model = make_model(vec![make_entry(true, false, false)]);
        toggle_row(&model, 0);
        assert!(
            !model
                .as_any()
                .downcast_ref::<VecModel<FileEntry>>()
                .unwrap()
                .row_data(0)
                .unwrap()
                .checked
        );
    }

    #[test]
    fn toggle_row_skips_header() {
        let model = make_model(vec![make_entry(false, true, false)]);
        toggle_row(&model, 0);
        assert!(
            !model
                .as_any()
                .downcast_ref::<VecModel<FileEntry>>()
                .unwrap()
                .row_data(0)
                .unwrap()
                .checked
        );
    }

    #[test]
    fn toggle_row_skips_reference() {
        let model = make_model(vec![make_entry(false, false, true)]);
        toggle_row(&model, 0);
        assert!(
            !model
                .as_any()
                .downcast_ref::<VecModel<FileEntry>>()
                .unwrap()
                .row_data(0)
                .unwrap()
                .checked
        );
    }

    #[test]
    #[should_panic(expected = "toggle_row: index 99 out of bounds")]
    fn toggle_row_out_of_bounds_panics() {
        let model = make_model(vec![make_entry(false, false, false)]);
        toggle_row(&model, 99);
    }

    #[test]
    fn make_file_model_converts_items_correctly() {
        let items = vec![
            FileItem {
                is_header: true,
                is_reference: false,
                val_str: vec!["Group 1".to_string()],
                val_int: Vec::new(),
            },
            FileItem {
                is_header: false,
                is_reference: false,
                val_str: vec!["file.txt".to_string(), "/home/user".to_string()],
                val_int: vec![42],
            },
        ];
        let model = make_file_model(items);
        assert_eq!(model.row_count(), 2);
        let header = model.row_data(0).unwrap();
        assert!(header.is_header);
        assert!(!header.checked);
        let file = model.row_data(1).unwrap();
        assert!(!file.is_header);
        assert!(!file.checked);
        assert_eq!(file.val_str.row_data(0).unwrap().as_str(), "file.txt");
        assert_eq!(file.val_int.row_data(0).unwrap(), 42);
    }
}
