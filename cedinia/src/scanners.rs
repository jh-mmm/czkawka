use std::{
    cmp::Reverse,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use czkawka_core::common::{tool_data::CommonData, traits::Search};

use crate::{
    common::{
        INT_BASE_COUNT, INT_IDX_SIZE_HI, INT_IDX_SIZE_LO, MAX_INT_DATA_EXIF_REMOVER, MAX_INT_DATA_SIMILAR_IMAGES,
        MAX_STR_DATA_BAD_EXTENSIONS, MAX_STR_DATA_BAD_NAMES, MAX_STR_DATA_BROKEN_FILES, MAX_STR_DATA_SAME_MUSIC,
        MAX_STR_DATA_SIMILAR_IMAGES, MAX_STR_DATA_SIMILAR_VIDEOS, STR_BASE_COUNT, STR_IDX_NAME, STR_IDX_PATH,
    },
    scan_runner::{
        CommonFilters, FileItem, ScanResultHandler, apply_filters, file_name, fmt_date, fmt_size, parent_str,
        size_to_hi_lo, spawn_progress_forwarder,
    },
};

fn base_item(
    name: String,
    path: String,
    size_str: String,
    modified_str: String,
    mod_secs: u64,
    size_bytes: u64,
) -> FileItem {
    let (mod_hi, mod_lo) = size_to_hi_lo(mod_secs);
    let (size_hi, size_lo) = size_to_hi_lo(size_bytes);
    let val_str: [String; STR_BASE_COUNT] = [name, path, size_str, modified_str];
    let val_int: [i32; INT_BASE_COUNT] = [mod_hi, mod_lo, size_hi, size_lo];
    FileItem {
        is_header: false,
        is_reference: false,
        val_str: val_str.into(),
        val_int: val_int.into(),
    }
}

fn ref_base_item(
    name: String,
    path: String,
    size_str: String,
    modified_str: String,
    mod_secs: u64,
    size_bytes: u64,
) -> FileItem {
    FileItem {
        is_reference: true,
        ..base_item(name, path, size_str, modified_str, mod_secs, size_bytes)
    }
}

fn header_item(label: String) -> FileItem {
    let val_str: [String; STR_BASE_COUNT] = [label, String::new(), String::new(), String::new()];
    let val_int: [i32; INT_BASE_COUNT] = [0, 0, 0, 0];
    FileItem {
        is_header: true,
        is_reference: false,
        val_str: val_str.into(),
        val_int: val_int.into(),
    }
}

fn item_name(item: &FileItem) -> &str {
    &item.val_str[STR_IDX_NAME]
}

fn item_path(item: &FileItem) -> &str {
    &item.val_str[STR_IDX_PATH]
}

fn item_size_u64(item: &FileItem) -> u64 {
    let hi = item.val_int[INT_IDX_SIZE_HI] as u64;
    let lo = item.val_int[INT_IDX_SIZE_LO] as u64;
    (hi << 32) | (lo & 0xFFFF_FFFF)
}

pub(crate) fn scan_duplicate_files<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    check_method: czkawka_core::common::model::CheckingMethod,
    hash_type: czkawka_core::common::model::HashType,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::{
        common::model::CheckingMethod,
        tools::duplicate::{DuplicateEntry, DuplicateFinder, DuplicateFinderParameters},
    };
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = DuplicateFinderParameters::new(check_method, hash_type, filters.use_cache, 8 * 1024, 0, false);
    let mut tool = DuplicateFinder::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");

    let use_ref = tool.get_use_reference();

    let mut groups: Vec<(Option<DuplicateEntry>, Vec<DuplicateEntry>)> = if use_ref {
        match check_method {
            CheckingMethod::Hash => tool
                .get_files_with_identical_hashes_referenced()
                .values()
                .flatten()
                .cloned()
                .map(|(orig, others)| (Some(orig), others))
                .collect(),
            CheckingMethod::Name => tool
                .get_files_with_identical_name_referenced()
                .values()
                .cloned()
                .map(|(orig, others)| (Some(orig), others))
                .collect(),
            CheckingMethod::Size => tool
                .get_files_with_identical_size_referenced()
                .values()
                .cloned()
                .map(|(orig, others)| (Some(orig), others))
                .collect(),
            CheckingMethod::SizeName => tool
                .get_files_with_identical_size_names_referenced()
                .values()
                .cloned()
                .map(|(orig, others)| (Some(orig), others))
                .collect(),
            _ => Vec::new(),
        }
    } else {
        match check_method {
            CheckingMethod::Hash => tool
                .get_files_sorted_by_hash()
                .values()
                .flatten()
                .cloned()
                .map(|group| (None, group))
                .collect(),
            CheckingMethod::Name => tool
                .get_files_sorted_by_names()
                .values()
                .cloned()
                .map(|group| (None, group))
                .collect(),
            CheckingMethod::Size => tool
                .get_files_sorted_by_size()
                .values()
                .cloned()
                .map(|group| (None, group))
                .collect(),
            CheckingMethod::SizeName => tool
                .get_files_sorted_by_size_name()
                .values()
                .cloned()
                .map(|group| (None, group))
                .collect(),
            _ => Vec::new(),
        }
    };

    groups.sort_by_key(|(ref_f, dups)| {
        let total: u64 = dups.iter().map(|f| f.size).sum::<u64>() + ref_f.as_ref().map_or(0, |f| f.size);
        Reverse(total)
    });

    let mut items: Vec<FileItem> = Vec::new();
    for (ref_file, dup_files) in groups {
        let group_len = dup_files.len() + usize::from(ref_file.is_some());
        if group_len < 2 {
            continue;
        }
        let file_size = ref_file
            .as_ref()
            .map(|f| f.size)
            .or_else(|| dup_files.first().map(|f| f.size))
            .unwrap_or(0);
        let total = fmt_size(file_size * group_len as u64);
        let per = fmt_size(file_size);
        items.push(header_item(crate::flc!(
            "duplicates_group_header",
            count = group_len,
            per_file = per.as_str(),
            total = total.as_str()
        )));
        if let Some(ref_fe) = ref_file {
            items.push(ref_base_item(
                file_name(&ref_fe.path),
                parent_str(&ref_fe.path),
                fmt_size(ref_fe.size),
                fmt_date(ref_fe.modified_date),
                ref_fe.modified_date,
                ref_fe.size,
            ));
        }
        for fe in &dup_files {
            items.push(base_item(
                file_name(&fe.path),
                parent_str(&fe.path),
                fmt_size(fe.size),
                fmt_date(fe.modified_date),
                fe.modified_date,
                fe.size,
            ));
        }
    }
    items
}

pub(crate) fn scan_empty_folders<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::empty_folder::EmptyFolder;
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let mut tool = EmptyFolder::new();
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    let mut items: Vec<FileItem> = tool
        .get_empty_folder_list()
        .values()
        .map(|fe| {
            base_item(
                file_name(&fe.path),
                parent_str(&fe.path),
                String::new(),
                fmt_date(fe.modified_date),
                fe.modified_date,
                0,
            )
        })
        .collect();
    items.sort_by(|a, b| item_path(a).cmp(item_path(b)).then(item_name(a).cmp(item_name(b))));
    items
}

struct SimilarScanHashCache {
    hashes_by_path: std::collections::HashMap<PathBuf, Vec<Vec<u8>>>,
    total_bits: u32,
}

static LAST_SIMILAR_HASHES: std::sync::Mutex<Option<SimilarScanHashCache>> = std::sync::Mutex::new(None);

pub(crate) fn store_similar_scan_hashes(
    hashes_by_path: std::collections::HashMap<PathBuf, Vec<Vec<u8>>>,
    total_bits: u32,
) {
    if let Ok(mut guard) = LAST_SIMILAR_HASHES.lock() {
        *guard = Some(SimilarScanHashCache {
            hashes_by_path,
            total_bits,
        });
    }
}

pub(crate) fn clear_similar_scan_hashes() {
    if let Ok(mut guard) = LAST_SIMILAR_HASHES.lock() {
        *guard = None;
    }
}

/// Computes `(difference, total_bits)` between two paths using retained hashes from the latest
/// `SimilarImages` scan, if available.
pub(crate) fn cached_hash_distance(anchor_path: &str, other_path: &str) -> Option<(u32, u32)> {
    let guard = LAST_SIMILAR_HASHES.lock().ok()?;
    let cache = guard.as_ref()?;
    if anchor_path == other_path {
        return Some((0, cache.total_bits));
    }
    let a = cache.hashes_by_path.get(std::path::Path::new(anchor_path))?;
    let b = cache.hashes_by_path.get(std::path::Path::new(other_path))?;
    let dist = czkawka_core::tools::similar_images::min_symmetric_hash_distance(a, b);
    Some((dist, cache.total_bits))
}

/// Formats the dimensions + similarity badge string for a similar image row/card.
pub(crate) fn format_similar_dims_display(
    width: u32,
    height: u32,
    diff: u32,
    total_bits: u32,
    is_anchor: bool,
) -> String {
    let sim_pct = perceptual_similarity_pct(diff, total_bits);
    if is_anchor {
        format!(
            "{width}x{height} · {sim_pct}% (Δ{diff} · {})",
            crate::flc!("similar_images_anchor_tag")
        )
    } else {
        format!("{width}x{height} · {sim_pct}% (Δ{diff})")
    }
}

/// Maps Hamming distance in a balanced perceptual-hash space to an intuitive 0..=100%
/// similarity score where distance 0 is 100% and distance `total_bits / 2` (expected
/// distance between two unrelated random images) maps to 0%.
pub(crate) fn perceptual_similarity_pct(diff: u32, total_bits: u32) -> u32 {
    let half_bits = (total_bits / 2).max(1);
    (half_bits.saturating_sub(diff) * 100 + half_bits / 2) / half_bits
}

pub(crate) fn scan_similar_images<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    similarity_preset: czkawka_core::tools::similar_images::SimilarityPreset,
    hash_size: u8,
    hash_alg: czkawka_core::re_exported::HashAlg,
    use_dct: bool,
    image_filter: czkawka_core::re_exported::FilterType,
    geometric_invariance: czkawka_core::tools::similar_images::GeometricInvariance,
    ignore_same_size: bool,
    ignore_same_resolution: bool,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::similar_images::{
        ImagesEntry, SimilarImages, SimilarImagesParameters,
        core::get_similar_images_cache_file_with_dct, return_similarity_from_similarity_preset,
    };
    let hash_config = get_similar_images_cache_file_with_dct(
        hash_size,
        hash_alg,
        image_filter,
        geometric_invariance,
        use_dct,
    );
    crate::ignored_similar_images::set_last_hash_config(hash_config.clone());

    let max_diff = return_similarity_from_similarity_preset(similarity_preset, hash_size);
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = SimilarImagesParameters::new(
        max_diff,
        hash_size,
        hash_alg,
        image_filter,
        ignore_same_size,
        ignore_same_resolution,
        geometric_invariance,
    )
    .with_dct(use_dct);
    let mut tool = SimilarImages::new(params);
    tool.set_included_paths(dirs.clone());
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");

    let use_ref = tool.get_use_reference();
    let mut groups: Vec<(Option<_>, Vec<_>)> = if use_ref {
        tool.get_similar_images_referenced()
            .iter()
            .cloned()
            .map(|(orig, others)| (Some(orig), others))
            .collect()
    } else {
        tool.get_similar_images().iter().cloned().map(|g| (None, g)).collect()
    };

    groups = crate::ignored_similar_images::filter_and_update_ignored_groups(groups, &hash_config, &dirs);

    let retained_hashes = tool.take_group_hashes();
    let total_bits = (u32::from(hash_size) * u32::from(hash_size)).max(1);

    // Sort items inside each group so the largest / highest-resolution image is shown first,
    // then recompute each item's displayed distance relative to the group anchor (reference
    // image if present, otherwise the largest-file image at index 0) without cloning full
    // `ImagesEntry` vectors.
    let min_hash_dist = |a: &ImagesEntry, b: &ImagesEntry| -> u32 {
        if a.path == b.path {
            return 0;
        }
        match (retained_hashes.get(&a.path), retained_hashes.get(&b.path)) {
            (Some(ah), Some(bh)) => czkawka_core::tools::similar_images::min_symmetric_hash_distance(ah, bh),
            _ => b.difference,
        }
    };

    for (ref_img, dup_imgs) in &mut groups {
        dup_imgs.sort_by(|a, b| {
            let res_a = u64::from(a.width) * u64::from(a.height);
            let res_b = u64::from(b.width) * u64::from(b.height);
            b.size
                .cmp(&a.size)
                .then_with(|| res_b.cmp(&res_a))
                .then_with(|| a.difference.cmp(&b.difference))
                .then_with(|| a.path.cmp(&b.path))
        });
        if let Some(anchor) = ref_img.as_mut() {
            anchor.difference = 0;
            for other in dup_imgs.iter_mut() {
                other.difference = min_hash_dist(anchor, other);
                if other.difference > max_diff {
                    log::debug!(
                        "similar_images reference group member \"{}\" exceeds max_diff ({} > {max_diff}) relative to \"{}\"",
                        other.path.display(),
                        other.difference,
                        anchor.path.display()
                    );
                }
            }
        } else if !dup_imgs.is_empty() {
            // Prefer the largest-file image as anchor when all peers remain within
            // `max_diff`. Otherwise fall back to the core cluster anchor (or the member
            // minimizing max distance) so triangle-inequality drift never displays Δ > max_diff.
            let max_dist_for = |idx: usize, items: &[ImagesEntry]| -> u32 {
                let Some(anchor) = items.get(idx) else {
                    return u32::MAX;
                };
                items
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != idx)
                    .map(|(_, peer)| min_hash_dist(anchor, peer))
                    .max()
                    .unwrap_or(0)
            };
            let mut chosen_idx = 0usize;
            let first_max = max_dist_for(0, dup_imgs);
            if first_max > max_diff {
                let mut lowest_max = first_max;
                let mut candidates: Vec<usize> = (1..dup_imgs.len()).collect();
                candidates.sort_by_key(|&i| dup_imgs.get(i).is_none_or(|e| e.difference != 0));
                for ci in candidates {
                    let m = max_dist_for(ci, dup_imgs);
                    if m < lowest_max {
                        lowest_max = m;
                        chosen_idx = ci;
                        if m <= max_diff {
                            break;
                        }
                    }
                }
            }
            if chosen_idx != 0 {
                let anchor = dup_imgs.remove(chosen_idx);
                dup_imgs.insert(0, anchor);
            }
            if let Some((anchor, rest)) = dup_imgs.split_first_mut() {
                anchor.difference = 0;
                for other in rest.iter_mut() {
                    other.difference = min_hash_dist(anchor, other);
                }
            }
        }
    }

    store_similar_scan_hashes(retained_hashes, total_bits);

    groups.sort_by_key(|(ref_img, imgs)| {
        let total: u64 = imgs.iter().map(|i| i.size).sum::<u64>() + ref_img.as_ref().map_or(0, |i| i.size);
        Reverse(total)
    });

    let mut items: Vec<FileItem> = Vec::new();
    for (ref_img, dup_imgs) in groups {
        let group_len = dup_imgs.len() + usize::from(ref_img.is_some());
        if group_len < 2 {
            continue;
        }
        items.push(header_item(crate::flc!(
            "similar_images_group_header",
            count = group_len
        )));

        let make_img_item = |img: &ImagesEntry, is_reference: bool, is_anchor: bool| {
            let dims = format_similar_dims_display(img.width, img.height, img.difference, total_bits, is_anchor);
            let (mod_hi, mod_lo) = size_to_hi_lo(img.modified_date);
            let (size_hi, size_lo) = size_to_hi_lo(img.size);
            let (hash_hi, hash_lo) = size_to_hi_lo(img.hash_signature);
            let val_str: [String; MAX_STR_DATA_SIMILAR_IMAGES] = [
                file_name(&img.path),
                parent_str(&img.path),
                fmt_size(img.size),
                fmt_date(img.modified_date),
                dims,
            ];
            let val_int: [i32; MAX_INT_DATA_SIMILAR_IMAGES] = [
                mod_hi,
                mod_lo,
                size_hi,
                size_lo,
                img.width as i32,
                img.height as i32,
                img.difference as i32,
                hash_hi,
                hash_lo,
            ];
            FileItem {
                is_header: false,
                is_reference,
                val_str: val_str.into(),
                val_int: val_int.into(),
            }
        };

        let has_ref = ref_img.is_some();
        if let Some(ref_i) = ref_img.as_ref() {
            items.push(make_img_item(ref_i, true, true));
        }
        for (idx, img) in dup_imgs.iter().enumerate() {
            let is_anchor = !has_ref && idx == 0;
            items.push(make_img_item(img, false, is_anchor));
        }
    }
    items
}

pub(crate) fn scan_empty_files<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::empty_files::EmptyFiles;
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let mut tool = EmptyFiles::default();
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    let mut items: Vec<FileItem> = tool
        .get_empty_files()
        .iter()
        .map(|fe| {
            base_item(
                file_name(&fe.path),
                parent_str(&fe.path),
                fmt_size(fe.size),
                fmt_date(fe.modified_date),
                fe.modified_date,
                fe.size,
            )
        })
        .collect();
    items.sort_by(|a, b| item_path(a).cmp(item_path(b)).then(item_name(a).cmp(item_name(b))));
    items
}

pub(crate) fn scan_temporary_files<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    extensions: Vec<String>,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::temporary::{Temporary, TemporaryParameters};
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let mut tool = Temporary::new(TemporaryParameters { extensions });
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    let mut items: Vec<FileItem> = tool
        .get_temporary_files()
        .iter()
        .map(|fe| {
            base_item(
                file_name(&fe.path),
                parent_str(&fe.path),
                fmt_size(fe.size),
                fmt_date(fe.modified_date),
                fe.modified_date,
                fe.size,
            )
        })
        .collect();
    items.sort_by(|a, b| item_path(a).cmp(item_path(b)).then(item_name(a).cmp(item_name(b))));
    items
}

pub(crate) fn scan_big_files<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    search_mode: czkawka_core::tools::big_file::SearchMode,
    count: usize,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::big_file::{BigFile, BigFileParameters};
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = BigFileParameters::new(count, search_mode);
    let mut tool = BigFile::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    tool.get_big_files()
        .iter()
        .map(|fe| {
            base_item(
                file_name(&fe.path),
                parent_str(&fe.path),
                fmt_size(fe.size),
                fmt_date(fe.modified_date),
                fe.modified_date,
                fe.size,
            )
        })
        .collect()
}

pub(crate) fn scan_broken_files<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    checked_types: u32,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::broken_files::{BrokenFiles, BrokenFilesParameters, CheckedTypes};
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = BrokenFilesParameters::new(CheckedTypes::from_bits_truncate(checked_types));
    let mut tool = BrokenFiles::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    let mut items: Vec<FileItem> = tool
        .get_broken_files()
        .iter()
        .map(|be| {
            let (mod_hi, mod_lo) = size_to_hi_lo(be.modified_date);
            let val_str: [String; MAX_STR_DATA_BROKEN_FILES] = [
                file_name(&be.path),
                parent_str(&be.path),
                fmt_size(be.size),
                fmt_date(be.modified_date),
                be.get_error_string(),
            ];
            let val_int: [i32; INT_BASE_COUNT] = [mod_hi, mod_lo, 0, 0];
            FileItem {
                is_header: false,
                is_reference: false,
                val_str: val_str.into(),
                val_int: val_int.into(),
            }
        })
        .collect();
    items.sort_by(|a, b| item_path(a).cmp(item_path(b)).then(item_name(a).cmp(item_name(b))));
    items
}

pub(crate) fn scan_bad_extensions<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::bad_extensions::{BadExtensions, BadExtensionsParameters};
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = BadExtensionsParameters::new();
    let mut tool = BadExtensions::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    let mut items: Vec<FileItem> = tool
        .get_bad_extensions_files()
        .iter()
        .map(|be| {
            let (mod_hi, mod_lo) = size_to_hi_lo(be.modified_date);
            let (size_hi, size_lo) = size_to_hi_lo(be.size);
            let val_str: [String; MAX_STR_DATA_BAD_EXTENSIONS] = [
                file_name(&be.path),
                parent_str(&be.path),
                fmt_size(be.size),
                fmt_date(be.modified_date),
                format!(".{} → .{}", be.current_extension, be.proper_extension),
                be.proper_extension.clone(),
            ];
            let val_int: [i32; INT_BASE_COUNT] = [mod_hi, mod_lo, size_hi, size_lo];
            FileItem {
                is_header: false,
                is_reference: false,
                val_str: val_str.into(),
                val_int: val_int.into(),
            }
        })
        .collect();
    items.sort_by(|a, b| {
        item_size_u64(b)
            .cmp(&item_size_u64(a))
            .then(item_path(a).cmp(item_path(b)))
            .then(item_name(a).cmp(item_name(b)))
    });
    items
}

pub(crate) fn scan_bad_names<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
    uppercase_extension: bool,
    emoji_used: bool,
    space_at_start_or_end: bool,
    non_ascii_graphical: bool,
    remove_duplicated_non_alpha: bool,
) -> Vec<FileItem> {
    use czkawka_core::tools::bad_names::{BadNames, BadNamesParameters, NameIssues};
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = BadNamesParameters::new(NameIssues {
        uppercase_extension,
        emoji_used,
        space_at_start_or_end,
        non_ascii_graphical,
        restricted_charset_allowed: if non_ascii_graphical {
            Some(vec!['_', '-', ' ', '.'])
        } else {
            None
        },
        remove_duplicated_non_alphanumeric: remove_duplicated_non_alpha,
    });
    let mut tool = BadNames::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    let mut items: Vec<FileItem> = tool
        .get_bad_names_files()
        .iter()
        .map(|bn| {
            let (mod_hi, mod_lo) = size_to_hi_lo(bn.modified_date);
            let val_str: [String; MAX_STR_DATA_BAD_NAMES] = [
                file_name(&bn.path),
                parent_str(&bn.path),
                fmt_size(bn.size),
                fmt_date(bn.modified_date),
                bn.new_name.clone(),
            ];
            let val_int: [i32; INT_BASE_COUNT] = [mod_hi, mod_lo, 0, 0];
            FileItem {
                is_header: false,
                is_reference: false,
                val_str: val_str.into(),
                val_int: val_int.into(),
            }
        })
        .collect();
    items.sort_by(|a, b| item_path(a).cmp(item_path(b)).then(item_name(a).cmp(item_name(b))));
    items
}

pub(crate) fn scan_exif_remover<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::exif_remover::{ExifRemover, ExifRemoverParameters};
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = ExifRemoverParameters::new(Vec::new());
    let mut tool = ExifRemover::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    let mut items: Vec<(u64, FileItem)> = tool
        .get_exif_files()
        .iter()
        .map(|ee| {
            let (mod_hi, mod_lo) = size_to_hi_lo(ee.modified_date);
            let (size_hi, size_lo) = size_to_hi_lo(ee.size);
            let val_str: [String; STR_BASE_COUNT] = [
                file_name(&ee.path),
                parent_str(&ee.path),
                fmt_size(ee.size),
                fmt_date(ee.modified_date),
            ];
            let val_int: [i32; MAX_INT_DATA_EXIF_REMOVER] =
                [mod_hi, mod_lo, size_hi, size_lo, ee.exif_tags.len() as i32];
            (
                ee.size,
                FileItem {
                    is_header: false,
                    is_reference: false,
                    val_str: val_str.into(),
                    val_int: val_int.into(),
                },
            )
        })
        .collect();
    items.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    items.into_iter().map(|(_, item)| item).collect()
}

pub(crate) fn scan_same_music<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    music_similarity: u32,
    approximate: bool,
    check_method: czkawka_core::common::model::CheckingMethod,
    filters: &CommonFilters,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::same_music::{MusicSimilarity, SameMusic, SameMusicParameters};
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = SameMusicParameters::new(
        MusicSimilarity::from_bits_truncate(music_similarity),
        approximate,
        check_method,
        0.0,
        0.0,
        false,
    );
    let mut tool = SameMusic::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");
    use czkawka_core::tools::same_music::MusicEntry;
    let use_ref = tool.get_use_reference();
    let mut groups: Vec<(Option<MusicEntry>, Vec<MusicEntry>)> = if use_ref {
        tool.get_similar_music_referenced()
            .iter()
            .cloned()
            .map(|(orig, others)| (Some(orig), others))
            .collect()
    } else {
        tool.get_duplicated_music_entries()
            .iter()
            .cloned()
            .map(|items| (None, items))
            .collect()
    };

    groups.sort_by_key(|(ref_me, dups)| {
        let total: u64 = dups.iter().map(|me| me.size).sum::<u64>() + ref_me.as_ref().map_or(0, |me| me.size);
        Reverse(total)
    });

    let make_music_item = |me: &MusicEntry, is_reference: bool| {
        let artist = if me.track_artist.is_empty() {
            "?"
        } else {
            &me.track_artist
        };
        let title = if me.track_title.is_empty() {
            "?"
        } else {
            &me.track_title
        };
        let (mod_hi, mod_lo) = size_to_hi_lo(me.modified_date);
        let (size_hi, size_lo) = size_to_hi_lo(me.size);
        let val_str: [String; MAX_STR_DATA_SAME_MUSIC] = [
            file_name(&me.path),
            parent_str(&me.path),
            fmt_size(me.size),
            fmt_date(me.modified_date),
            format!("{artist} - {title}"),
            title.to_string(),
        ];
        let val_int: [i32; INT_BASE_COUNT] = [mod_hi, mod_lo, size_hi, size_lo];
        FileItem {
            is_header: false,
            is_reference,
            val_str: val_str.into(),
            val_int: val_int.into(),
        }
    };

    let mut items: Vec<FileItem> = Vec::new();
    for (ref_me, dup_mes) in &groups {
        let group_len = dup_mes.len() + usize::from(ref_me.is_some());
        if group_len < 2 {
            continue;
        }
        items.push(header_item(crate::flc!("same_music_group_header", count = group_len)));
        if let Some(ref_m) = ref_me.as_ref() {
            items.push(make_music_item(ref_m, true));
        }
        for me in dup_mes {
            items.push(make_music_item(me, false));
        }
    }
    items
}

pub(crate) fn scan_similar_videos<H: ScanResultHandler>(
    dirs: Vec<PathBuf>,
    filters: &CommonFilters,
    audio_similarity_percent: f64,
    audio_maximum_difference: f64,
    audio_length_ratio: f64,
    audio_min_duration_seconds: u32,
    stop: &Arc<AtomicBool>,
    handler: &Arc<H>,
    scan_id: u32,
) -> Vec<FileItem> {
    use czkawka_core::tools::similar_videos::{
        DEFAULT_CROP_DETECT, DEFAULT_DURATION_TOLERANCE_PCT, DEFAULT_MIN_MATCHING_WINDOWS, DEFAULT_SKIP_FORWARD_AMOUNT,
        DEFAULT_SUBCLIP_MIN_MATCH, DEFAULT_VID_HASH_DURATION, DEFAULT_WINDOW_COUNT, SimilarVideos,
        SimilarVideosParameters, VideosEntry,
    };
    let (ptx, fwd) = spawn_progress_forwarder(Arc::clone(handler), scan_id);
    let params = SimilarVideosParameters::new(
        10,    // tolerance (not used in audio mode)
        false, // exclude_videos_with_same_size
        false, // exclude_videos_with_same_resolution
        DEFAULT_SKIP_FORWARD_AMOUNT,
        DEFAULT_VID_HASH_DURATION,
        DEFAULT_CROP_DETECT,
        DEFAULT_WINDOW_COUNT,
        DEFAULT_DURATION_TOLERANCE_PCT,
        DEFAULT_MIN_MATCHING_WINDOWS,
        DEFAULT_SUBCLIP_MIN_MATCH,
        false, // generate_thumbnails
        10,    // thumbnail_video_percentage_from_start
        false, // generate_thumbnail_grid_instead_of_single
        2,     // thumbnail_grid_tiles_per_side
        true,  // check_audio_content - audio-only mode, no FFmpeg needed
        audio_similarity_percent,
        audio_maximum_difference,
        audio_length_ratio,
        audio_min_duration_seconds,
    );
    let mut tool = SimilarVideos::new(params);
    tool.set_included_paths(dirs);
    apply_filters(&mut tool, filters);
    tool.search(stop, Some(&ptx));
    drop(ptx);
    fwd.join().expect("Failed to join progress forwarder thread");

    let use_ref = tool.get_use_reference();
    let mut groups: Vec<(Option<VideosEntry>, Vec<VideosEntry>)> = if use_ref {
        tool.get_similar_videos_referenced()
            .iter()
            .cloned()
            .map(|(orig, others)| (Some(orig), others))
            .collect()
    } else {
        tool.get_similar_videos().iter().cloned().map(|g| (None, g)).collect()
    };

    groups.sort_by_key(|(ref_v, vs)| {
        let total: u64 = vs.iter().map(|v| v.size).sum::<u64>() + ref_v.as_ref().map_or(0, |v| v.size);
        Reverse(total)
    });

    fn fmt_duration(secs: Option<f64>) -> String {
        match secs {
            Some(s) if s >= 60.0 => {
                let mins = (s / 60.0) as u64;
                let rem = s as u64 % 60;
                format!("{mins}:{rem:02}")
            }
            Some(s) => format!("{s:.0} s"),
            None => String::new(),
        }
    }

    let make_video_item = |v: &VideosEntry, is_reference: bool| {
        let (mod_hi, mod_lo) = size_to_hi_lo(v.modified_date);
        let (size_hi, size_lo) = size_to_hi_lo(v.size);
        let val_str: [String; MAX_STR_DATA_SIMILAR_VIDEOS] = [
            file_name(&v.path),
            parent_str(&v.path),
            fmt_size(v.size),
            fmt_date(v.modified_date),
            fmt_duration(v.duration),
        ];
        let val_int: [i32; INT_BASE_COUNT] = [mod_hi, mod_lo, size_hi, size_lo];
        FileItem {
            is_header: false,
            is_reference,
            val_str: val_str.into(),
            val_int: val_int.into(),
        }
    };

    let mut items: Vec<FileItem> = Vec::new();
    for (ref_v, dup_vs) in groups {
        let group_len = dup_vs.len() + usize::from(ref_v.is_some());
        if group_len < 2 {
            continue;
        }
        items.push(header_item(crate::flc!(
            "similar_videos_group_header",
            count = group_len
        )));
        if let Some(ref_video) = ref_v.as_ref() {
            items.push(make_video_item(ref_video, true));
        }
        for v in &dup_vs {
            items.push(make_video_item(v, false));
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::perceptual_similarity_pct;

    #[test]
    fn perceptual_similarity_pct_scales_against_random_baseline() {
        assert_eq!(perceptual_similarity_pct(0, 64), 100);
        assert_eq!(perceptual_similarity_pct(1, 64), 97);
        assert_eq!(perceptual_similarity_pct(4, 64), 88);
        assert_eq!(perceptual_similarity_pct(16, 64), 50);
        assert_eq!(perceptual_similarity_pct(24, 64), 25);
        assert_eq!(perceptual_similarity_pct(32, 64), 0);
        assert_eq!(perceptual_similarity_pct(48, 64), 0);
        assert_eq!(perceptual_similarity_pct(0, 256), 100);
        assert_eq!(perceptual_similarity_pct(64, 256), 50);
        assert_eq!(perceptual_similarity_pct(128, 256), 0);
    }
}
