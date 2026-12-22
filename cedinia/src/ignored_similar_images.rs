use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
    time::UNIX_EPOCH,
};

use czkawka_core::{
    common::config_cache_path::get_config_cache_path,
    tools::similar_images::ImagesEntry,
};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    AppState, FileEntry, MainWindow, SimilarGroupCard, SimilarImageItem, SimilarImagesSettings,
    common::{INT_IDX_MOD_HI, INT_IDX_MOD_LO, INT_IDX_SIZE_HI, INT_IDX_SIZE_LO, IntDataSimilarImages},
};

const IGNORED_FILE_NAME: &str = "cedinia_ignored_similar_images.json";

static LAST_HASH_CONFIG: Mutex<String> = Mutex::new(String::new());
static STORE_LOCK: Mutex<()> = Mutex::new(());

struct UndoIgnoredGroup {
    group_idx: usize,
    label: SharedString,
    items: Vec<SimilarImageItem>,
    val_ints: Vec<ModelRc<i32>>,
    stored_paths: HashSet<String>,
}

thread_local! {
    static LAST_UNDO: RefCell<Option<UndoIgnoredGroup>> = const { RefCell::new(None) };
}

pub fn clear_undo_buffer() {
    LAST_UNDO.with(|u| *u.borrow_mut() = None);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoredImageMember {
    pub path: String,
    pub size: u64,
    pub modified_date: u64,
    pub hash_signature: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoredSimilarGroup {
    pub members: Vec<IgnoredImageMember>,
    #[serde(default)]
    pub hash_config: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IgnoredSimilarStore {
    #[serde(default)]
    pub groups: Vec<IgnoredSimilarGroup>,
}

pub fn set_last_hash_config(config: String) {
    if let Ok(mut guard) = LAST_HASH_CONFIG.lock() {
        *guard = config;
    }
}

pub fn get_last_hash_config() -> String {
    LAST_HASH_CONFIG
        .lock()
        .map_or_else(|_| String::new(), |g| g.clone())
}

fn get_ignored_file() -> Option<PathBuf> {
    get_config_cache_path().map(|p| p.config_folder.join(IGNORED_FILE_NAME))
}

fn load_store_unlocked() -> IgnoredSimilarStore {
    let Some(path) = get_ignored_file() else {
        return IgnoredSimilarStore::default();
    };
    if !path.exists() {
        return IgnoredSimilarStore::default();
    }
    match std::fs::read_to_string(&path) {
        Ok(content) => match serde_json::from_str::<IgnoredSimilarStore>(&content) {
            Ok(store) => store,
            Err(e) => {
                error!("Failed to parse ignored similar images {}: {e}", path.display());
                IgnoredSimilarStore::default()
            }
        },
        Err(e) => {
            error!("Failed to read ignored similar images {}: {e}", path.display());
            IgnoredSimilarStore::default()
        }
    }
}

pub fn load_store() -> IgnoredSimilarStore {
    let _guard = STORE_LOCK.lock();
    load_store_unlocked()
}

fn save_store_unlocked(store: &IgnoredSimilarStore) {
    let Some(path) = get_ignored_file() else {
        warn!("Config path unavailable; cannot save ignored similar images");
        return;
    };
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        error!("Failed to create config dir {}: {e}", parent.display());
        return;
    }
    match serde_json::to_string_pretty(store) {
        Ok(json) => {
            let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
            if let Err(e) = std::fs::write(&tmp, &json) {
                error!("Failed to write temp ignored file {}: {e}", tmp.display());
                return;
            }
            if let Err(e) = std::fs::rename(&tmp, &path) {
                error!("Failed to rename temp ignored file {}: {e}", path.display());
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Err(e) => error!("Failed to serialize ignored similar images: {e}"),
    }
}

pub fn save_store(store: &IgnoredSimilarStore) {
    let _guard = STORE_LOCK.lock();
    save_store_unlocked(store);
}

pub fn ignored_groups_count() -> i32 {
    load_store().groups.len() as i32
}

pub fn clear_ignored_groups() {
    save_store(&IgnoredSimilarStore::default());
    clear_undo_buffer();
    info!("Cleared all ignored similar image groups");
}

fn canonicalize_members(mut members: Vec<IgnoredImageMember>) -> Vec<IgnoredImageMember> {
    members.sort_by(|a, b| a.path.cmp(&b.path));
    members.dedup_by(|a, b| a.path == b.path);
    members
}

fn members_from_scan_group(ref_img: Option<&ImagesEntry>, dup_imgs: &[ImagesEntry]) -> Vec<IgnoredImageMember> {
    let mut members = Vec::with_capacity(dup_imgs.len() + usize::from(ref_img.is_some()));
    if let Some(r) = ref_img {
        members.push(IgnoredImageMember {
            path: r.path.to_string_lossy().into_owned(),
            size: r.size,
            modified_date: r.modified_date,
            hash_signature: r.hash_signature,
        });
    }
    for img in dup_imgs {
        members.push(IgnoredImageMember {
            path: img.path.to_string_lossy().into_owned(),
            size: img.size,
            modified_date: img.modified_date,
            hash_signature: img.hash_signature,
        });
    }
    canonicalize_members(members)
}

fn is_stored_member_changed_on_disk(member: &IgnoredImageMember) -> bool {
    match std::fs::metadata(Path::new(&member.path)) {
        Ok(meta) => {
            if meta.len() != member.size {
                return true;
            }
            if let Ok(mtime) = meta.modified()
                && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
                && dur.as_secs() != member.modified_date
            {
                return true;
            }
            false
        }
        Err(e) => e.kind() == ErrorKind::NotFound,
    }
}

fn hash_configs_compatible(stored_cfg: &str, scan_cfg: &str) -> bool {
    stored_cfg.is_empty() || scan_cfg.is_empty() || stored_cfg == scan_cfg
}

fn member_changed_from_stored(stored: &IgnoredImageMember, scanned: &IgnoredImageMember, same_hash_config: bool) -> bool {
    if stored.size != scanned.size || stored.modified_date != scanned.modified_date {
        return true;
    }
    same_hash_config
        && stored.hash_signature != 0
        && scanned.hash_signature != 0
        && stored.hash_signature != scanned.hash_signature
}

fn canonical_path_key(path: &str, cache: &mut HashMap<String, String>) -> String {
    if let Some(cached) = cache.get(path) {
        return cached.clone();
    }
    let resolved = std::fs::canonicalize(Path::new(path))
        .map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned());
    cache.insert(path.to_string(), resolved.clone());
    resolved
}

fn groups_match_unchanged(
    stored_keys: &HashMap<String, usize>,
    stored: &IgnoredSimilarGroup,
    scan_by_key: &HashMap<String, &IgnoredImageMember>,
    scan_hash_config: &str,
) -> bool {
    if stored_keys.len() != scan_by_key.len() || stored.members.len() != scan_by_key.len() {
        return false;
    }
    let same_hash_config = hash_configs_compatible(&stored.hash_config, scan_hash_config);

    scan_by_key.iter().all(|(key, scanned)| {
        stored_keys
            .get(key)
            .and_then(|&mi| stored.members.get(mi))
            .is_some_and(|s| !member_changed_from_stored(s, scanned, same_hash_config))
    })
}

fn overlapping_member_changed(
    stored_keys: &HashMap<String, usize>,
    stored: &IgnoredSimilarGroup,
    scan_by_key: &HashMap<String, &IgnoredImageMember>,
    scan_hash_config: &str,
) -> bool {
    let same_hash_config = hash_configs_compatible(&stored.hash_config, scan_hash_config);
    for (key, scanned) in scan_by_key {
        if let Some(s) = stored_keys.get(key).and_then(|&mi| stored.members.get(mi))
            && member_changed_from_stored(s, scanned, same_hash_config)
        {
            return true;
        }
    }
    false
}

fn scan_is_unchanged_subset_of_stored(
    stored_keys: &HashMap<String, usize>,
    stored: &IgnoredSimilarGroup,
    scan_by_key: &HashMap<String, &IgnoredImageMember>,
    scan_hash_config: &str,
) -> bool {
    let same_hash_config = hash_configs_compatible(&stored.hash_config, scan_hash_config);
    scan_by_key.iter().all(|(key, scanned)| {
        stored_keys
            .get(key)
            .and_then(|&mi| stored.members.get(mi))
            .is_some_and(|s| !member_changed_from_stored(s, scanned, same_hash_config))
    })
}

fn member_in_scanned_dirs(
    member: &IgnoredImageMember,
    scanned_dirs: &[PathBuf],
    canon_cache: &mut HashMap<String, String>,
) -> bool {
    if scanned_dirs.is_empty() {
        return true;
    }
    let member_path = Path::new(&member.path);
    if scanned_dirs.iter().any(|dir| member_path.starts_with(dir)) {
        return true;
    }
    let canon_key = canonical_path_key(&member.path, canon_cache);
    let canon_path = Path::new(&canon_key);
    scanned_dirs.iter().any(|dir| canon_path.starts_with(dir))
}

/// Filters out previously ignored similar-image groups that have not changed,
/// and automatically cancels (removes) any ignored group whose files (within
/// `scanned_dirs`) were added, removed, modified, or whose cached hashes changed.
pub fn filter_and_update_ignored_groups(
    groups: Vec<(Option<ImagesEntry>, Vec<ImagesEntry>)>,
    hash_config: &str,
    scanned_dirs: &[PathBuf],
) -> Vec<(Option<ImagesEntry>, Vec<ImagesEntry>)> {
    let _guard = STORE_LOCK.lock();
    let mut store = load_store_unlocked();
    if store.groups.is_empty() {
        return groups;
    }

    // Include both original and canonicalized scan roots so symlinked Android paths
    // (e.g. /sdcard vs /storage/emulated/0) match stored member paths reliably.
    let mut effective_dirs: Vec<PathBuf> = Vec::with_capacity(scanned_dirs.len() * 2);
    for dir in scanned_dirs {
        effective_dirs.push(dir.clone());
        if let Ok(canon) = std::fs::canonicalize(dir)
            && canon != *dir
        {
            effective_dirs.push(canon);
        }
    }

    let mut canon_cache: HashMap<String, String> = HashMap::new();
    let mut indices_to_remove: HashSet<usize> = HashSet::new();
    let mut store_dirty = false;

    // 1. Automatically un-ignore any group whose in-scope member file was deleted or modified
    //    on disk. Members on unmounted/unscanned volumes (e.g. removed SD card) are not treated
    //    as missing so cross-volume ignore records are preserved.
    for (idx, record) in store.groups.iter().enumerate() {
        if record.members.len() < 2 {
            indices_to_remove.insert(idx);
            continue;
        }
        let any_in_scope_changed = record
            .members
            .iter()
            .any(|m| member_in_scanned_dirs(m, &effective_dirs, &mut canon_cache) && is_stored_member_changed_on_disk(m));
        if any_in_scope_changed {
            indices_to_remove.insert(idx);
        }
    }

    // Build canonical path -> member-index maps and an inverted path -> record-indices table so
    // matching runs in O((scanned + ignored) * group_size) instead of scanning every ignored group
    // for every scanned group.
    let mut record_key_maps: Vec<HashMap<String, usize>> = vec![HashMap::new(); store.groups.len()];
    let mut path_to_records: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, record) in store.groups.iter().enumerate() {
        if indices_to_remove.contains(&idx) {
            continue;
        }
        let Some(key_map) = record_key_maps.get_mut(idx) else {
            continue;
        };
        key_map.reserve(record.members.len());
        for (mi, member) in record.members.iter().enumerate() {
            let key = canonical_path_key(&member.path, &mut canon_cache);
            if key_map.insert(key.clone(), mi).is_none() {
                path_to_records.entry(key).or_default().push(idx);
            }
        }
    }

    let mut kept_groups = Vec::with_capacity(groups.len());
    let mut candidate_indices: Vec<usize> = Vec::new();

    // 2. Match scanned groups against remaining valid ignored records via the inverted index.
    for (ref_img, dup_imgs) in groups {
        let scan_members = members_from_scan_group(ref_img.as_ref(), &dup_imgs);
        let mut scan_by_key: HashMap<String, &IgnoredImageMember> = HashMap::with_capacity(scan_members.len());
        candidate_indices.clear();
        for m in &scan_members {
            let key = canonical_path_key(&m.path, &mut canon_cache);
            if let Some(records) = path_to_records.get(&key) {
                candidate_indices.extend_from_slice(records);
            }
            scan_by_key.insert(key, m);
        }
        candidate_indices.sort_unstable();
        candidate_indices.dedup();

        let mut matched_idx: Option<usize> = None;
        let mut hidden_by_superset = false;
        for &idx in &candidate_indices {
            if indices_to_remove.contains(&idx) {
                continue;
            }
            let (Some(record), Some(stored_keys)) = (store.groups.get(idx), record_key_maps.get(idx)) else {
                continue;
            };
            if groups_match_unchanged(stored_keys, record, &scan_by_key, hash_config) {
                matched_idx = Some(idx);
            } else if overlapping_member_changed(stored_keys, record, &scan_by_key, hash_config) {
                // An actual file's metadata or hash changed -> cancel ignore so it reappears.
                indices_to_remove.insert(idx);
            } else if scan_is_unchanged_subset_of_stored(stored_keys, record, &scan_by_key, hash_config) {
                // Sub-group of an unchanged ignored group (e.g. tighter tolerance or subfolder scan):
                // keep it hidden without erasing the full stored ignore record.
                hidden_by_superset = true;
            }
            // Otherwise (e.g. tolerance loosened so [A, B] expanded to [A, B, C] while A and B are
            // unchanged): keep the stored ignore record intact and let the new group appear for review.
        }

        if let Some(idx) = matched_idx {
            // If hash config changed while files are unchanged, refresh stored hash signature.
            if let Some(record) = store.groups.get_mut(idx)
                && record.hash_config != hash_config
            {
                record.members = scan_members;
                record.hash_config = hash_config.to_string();
                store_dirty = true;
            }
        } else if !hidden_by_superset {
            kept_groups.push((ref_img, dup_imgs));
        }
    }

    if !indices_to_remove.is_empty() {
        let mut idx = 0usize;
        store.groups.retain(|_| {
            let keep = !indices_to_remove.contains(&idx);
            idx += 1;
            keep
        });
        store_dirty = true;
        info!(
            "Auto-cancelled {} changed ignored similar-image group(s)",
            indices_to_remove.len()
        );
    }

    if store_dirty {
        save_store_unlocked(&store);
    }

    kept_groups
}

pub fn add_ignored_group(members: Vec<IgnoredImageMember>, hash_config: String) -> usize {
    let _guard = STORE_LOCK.lock();
    let members = canonicalize_members(members);
    if members.len() < 2 {
        return load_store_unlocked().groups.len();
    }
    let mut canon_cache: HashMap<String, String> = HashMap::new();
    let new_paths: HashSet<String> = members
        .iter()
        .map(|m| canonical_path_key(&m.path, &mut canon_cache))
        .collect();
    let mut store = load_store_unlocked();
    // Replace any older overlapping ignored group to keep the store clean.
    store.groups.retain(|g| {
        !g.members
            .iter()
            .any(|m| new_paths.contains(&canonical_path_key(&m.path, &mut canon_cache)))
    });
    store.groups.push(IgnoredSimilarGroup { members, hash_config });
    save_store_unlocked(&store);
    store.groups.len()
}

pub fn remove_ignored_group_by_paths(paths: &HashSet<String>) -> usize {
    let _guard = STORE_LOCK.lock();
    let mut canon_cache: HashMap<String, String> = HashMap::new();
    let target_keys: HashSet<String> = paths
        .iter()
        .map(|p| canonical_path_key(p, &mut canon_cache))
        .collect();
    let mut store = load_store_unlocked();
    let before = store.groups.len();
    store.groups.retain(|g| {
        !g.members
            .iter()
            .any(|m| target_keys.contains(&canonical_path_key(&m.path, &mut canon_cache)))
    });
    if store.groups.len() != before {
        save_store_unlocked(&store);
    }
    store.groups.len()
}

fn hi_lo_to_u64(hi: i32, lo: i32) -> u64 {
    (u64::from(hi.cast_unsigned()) << 32) | u64::from(lo.cast_unsigned())
}

fn extract_member_from_ui(item: &SimilarImageItem, flat_model: &ModelRc<FileEntry>) -> IgnoredImageMember {
    let path = item.full_path.to_string();
    let mut size = 0u64;
    let mut modified_date = 0u64;
    let mut hash_signature = 0u64;

    if let Ok(flat_idx) = usize::try_from(item.flat_idx)
        && let Some(entry) = flat_model.row_data(flat_idx)
    {
        if let (Some(mod_hi), Some(mod_lo)) = (
            entry.val_int.row_data(INT_IDX_MOD_HI),
            entry.val_int.row_data(INT_IDX_MOD_LO),
        ) {
            modified_date = hi_lo_to_u64(mod_hi, mod_lo);
        }
        if let (Some(size_hi), Some(size_lo)) = (
            entry.val_int.row_data(INT_IDX_SIZE_HI),
            entry.val_int.row_data(INT_IDX_SIZE_LO),
        ) {
            size = hi_lo_to_u64(size_hi, size_lo);
        }
        if let (Some(h_hi), Some(h_lo)) = (
            entry.val_int.row_data(IntDataSimilarImages::HashSigHi as usize),
            entry.val_int.row_data(IntDataSimilarImages::HashSigLo as usize),
        ) {
            hash_signature = hi_lo_to_u64(h_hi, h_lo);
        }
    }

    // Fall back to filesystem metadata if val_int was unavailable.
    if (size == 0 || modified_date == 0)
        && let Ok(meta) = std::fs::metadata(Path::new(&path))
    {
        if size == 0 {
            size = meta.len();
        }
        if modified_date == 0
            && let Ok(mtime) = meta.modified()
            && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
        {
            modified_date = dur.as_secs();
        }
    }

    IgnoredImageMember {
        path,
        size,
        modified_date,
        hash_signature,
    }
}

pub fn remove_group_from_ui(win: &MainWindow, remove_group_idx: usize) {
    let old_groups = win.get_similar_images_groups();
    let old_flat = win.get_similar_images_model();

    let mut new_groups: Vec<SimilarGroupCard> = Vec::with_capacity(old_groups.row_count().saturating_sub(1));
    let mut new_flat: Vec<FileEntry> = Vec::new();
    let mut selected_count: i32 = 0;

    for gi in 0..old_groups.row_count() {
        if gi == remove_group_idx {
            continue;
        }
        let Some(group) = old_groups.row_data(gi) else {
            continue;
        };

        new_flat.push(FileEntry {
            checked: false,
            is_header: true,
            is_reference: false,
            val_str: ModelRc::new(VecModel::from(vec![
                group.label.clone(),
                SharedString::default(),
                SharedString::default(),
                SharedString::default(),
            ])),
            val_int: ModelRc::new(VecModel::from(Vec::new())),
        });

        let mut rebuilt_items: Vec<SimilarImageItem> = Vec::with_capacity(group.items.row_count());
        for ii in 0..group.items.row_count() {
            let Some(mut item) = group.items.row_data(ii) else {
                continue;
            };
            let old_val_int = usize::try_from(item.flat_idx)
                .ok()
                .and_then(|idx| old_flat.row_data(idx))
                .map_or_else(|| ModelRc::new(VecModel::from(Vec::new())), |e| e.val_int);

            if item.checked && !item.is_reference {
                selected_count += 1;
            } else {
                item.checked = false;
            }
            item.flat_idx = new_flat.len() as i32;
            new_flat.push(FileEntry {
                checked: item.checked,
                is_header: false,
                is_reference: item.is_reference,
                val_str: item.val_str.clone(),
                val_int: old_val_int,
            });
            rebuilt_items.push(item);
        }

        new_groups.push(SimilarGroupCard {
            label: group.label,
            items: ModelRc::new(VecModel::from(rebuilt_items)),
        });
    }

    win.set_similar_images_model(ModelRc::new(VecModel::from(new_flat)));
    win.set_similar_images_groups(ModelRc::new(VecModel::from(new_groups)));
    win.global::<AppState>().set_selected_count(selected_count);
}

fn restore_group_to_ui(win: &MainWindow, undo: UndoIgnoredGroup) {
    let old_groups = win.get_similar_images_groups();
    let old_flat = win.get_similar_images_model();

    let insert_at = undo.group_idx.min(old_groups.row_count());
    let mut new_groups: Vec<SimilarGroupCard> = Vec::with_capacity(old_groups.row_count() + 1);
    let mut new_flat: Vec<FileEntry> = Vec::new();
    let mut selected_count: i32 = 0;

    let push_restored =
        |new_flat: &mut Vec<FileEntry>, new_groups: &mut Vec<SimilarGroupCard>, selected_count: &mut i32| {
            new_flat.push(FileEntry {
                checked: false,
                is_header: true,
                is_reference: false,
                val_str: ModelRc::new(VecModel::from(vec![
                    undo.label.clone(),
                    SharedString::default(),
                    SharedString::default(),
                    SharedString::default(),
                ])),
                val_int: ModelRc::new(VecModel::from(Vec::new())),
            });
            let mut rebuilt_items: Vec<SimilarImageItem> = Vec::with_capacity(undo.items.len());
            for (mut item, val_int) in undo.items.iter().cloned().zip(undo.val_ints.iter().cloned()) {
                if item.checked && !item.is_reference {
                    *selected_count += 1;
                } else {
                    item.checked = false;
                }
                item.flat_idx = new_flat.len() as i32;
                new_flat.push(FileEntry {
                    checked: item.checked,
                    is_header: false,
                    is_reference: item.is_reference,
                    val_str: item.val_str.clone(),
                    val_int,
                });
                rebuilt_items.push(item);
            }
            new_groups.push(SimilarGroupCard {
                label: undo.label.clone(),
                items: ModelRc::new(VecModel::from(rebuilt_items)),
            });
        };

    for gi in 0..=old_groups.row_count() {
        if gi == insert_at {
            push_restored(&mut new_flat, &mut new_groups, &mut selected_count);
        }
        if gi == old_groups.row_count() {
            break;
        }
        let Some(group) = old_groups.row_data(gi) else {
            continue;
        };

        new_flat.push(FileEntry {
            checked: false,
            is_header: true,
            is_reference: false,
            val_str: ModelRc::new(VecModel::from(vec![
                group.label.clone(),
                SharedString::default(),
                SharedString::default(),
                SharedString::default(),
            ])),
            val_int: ModelRc::new(VecModel::from(Vec::new())),
        });

        let mut rebuilt_items: Vec<SimilarImageItem> = Vec::with_capacity(group.items.row_count());
        for ii in 0..group.items.row_count() {
            let Some(mut item) = group.items.row_data(ii) else {
                continue;
            };
            let old_val_int = usize::try_from(item.flat_idx)
                .ok()
                .and_then(|idx| old_flat.row_data(idx))
                .map_or_else(|| ModelRc::new(VecModel::from(Vec::new())), |e| e.val_int);

            if item.checked && !item.is_reference {
                selected_count += 1;
            }
            item.flat_idx = new_flat.len() as i32;
            new_flat.push(FileEntry {
                checked: item.checked,
                is_header: false,
                is_reference: item.is_reference,
                val_str: item.val_str.clone(),
                val_int: old_val_int,
            });
            rebuilt_items.push(item);
        }

        new_groups.push(SimilarGroupCard {
            label: group.label,
            items: ModelRc::new(VecModel::from(rebuilt_items)),
        });
    }

    win.set_similar_images_model(ModelRc::new(VecModel::from(new_flat)));
    win.set_similar_images_groups(ModelRc::new(VecModel::from(new_groups)));
    win.global::<AppState>().set_selected_count(selected_count);
}

pub fn group_index_for_flat_header(flat_model: &ModelRc<FileEntry>, header_flat_idx: usize) -> Option<usize> {
    let entry = flat_model.row_data(header_flat_idx)?;
    if !entry.is_header {
        return None;
    }
    let mut group_idx = 0usize;
    for i in 0..header_flat_idx {
        if flat_model.row_data(i).is_some_and(|e| e.is_header) {
            group_idx += 1;
        }
    }
    Some(group_idx)
}

fn ignore_group_at(win: &MainWindow, g_idx: usize) {
    let groups = win.get_similar_images_groups();
    let Some(group) = groups.row_data(g_idx) else {
        return;
    };
    let flat_model = win.get_similar_images_model();

    let mut ui_items: Vec<SimilarImageItem> = Vec::with_capacity(group.items.row_count());
    let mut val_ints: Vec<ModelRc<i32>> = Vec::with_capacity(group.items.row_count());
    let mut members: Vec<IgnoredImageMember> = Vec::with_capacity(group.items.row_count());
    let mut stored_paths: HashSet<String> = HashSet::with_capacity(group.items.row_count());

    for ii in 0..group.items.row_count() {
        let Some(item) = group.items.row_data(ii) else {
            continue;
        };
        let val_int = usize::try_from(item.flat_idx)
            .ok()
            .and_then(|idx| flat_model.row_data(idx))
            .map_or_else(|| ModelRc::new(VecModel::from(Vec::new())), |e| e.val_int);
        let member = extract_member_from_ui(&item, &flat_model);
        stored_paths.insert(member.path.clone());
        members.push(member);
        ui_items.push(item);
        val_ints.push(val_int);
    }

    let new_count = add_ignored_group(members, get_last_hash_config());
    LAST_UNDO.with(|u| {
        *u.borrow_mut() = Some(UndoIgnoredGroup {
            group_idx: g_idx,
            label: group.label,
            items: ui_items,
            val_ints,
            stored_paths,
        });
    });

    remove_group_from_ui(win, g_idx);

    win.global::<SimilarImagesSettings>()
        .set_ignored_groups_count(new_count as i32);

    let state = win.global::<AppState>();
    state.set_ignore_undo_visible(true);

    if state.get_compare_visible() {
        let remaining = win.get_similar_images_groups().row_count();
        if remaining == 0 {
            crate::compare::close_compare(win);
        } else {
            let next_idx = g_idx.min(remaining - 1);
            crate::compare::open_group(win, next_idx);
        }
    }
}

pub fn wire_ignore_similar_group(app: &MainWindow) {
    app.global::<SimilarImagesSettings>()
        .set_ignored_groups_count(ignored_groups_count());

    let weak = app.as_weak();
    app.global::<AppState>().on_ignore_similar_group(move |group_idx| {
        let Some(win) = weak.upgrade() else {
            return;
        };
        let Ok(g_idx) = usize::try_from(group_idx) else {
            return;
        };
        ignore_group_at(&win, g_idx);
    });

    let weak_flat = app.as_weak();
    app.global::<AppState>().on_ignore_similar_group_by_flat_idx(move |flat_idx| {
        let Some(win) = weak_flat.upgrade() else {
            return;
        };
        let Ok(idx) = usize::try_from(flat_idx) else {
            return;
        };
        let flat_model = win.get_similar_images_model();
        if let Some(g_idx) = group_index_for_flat_header(&flat_model, idx) {
            ignore_group_at(&win, g_idx);
        }
    });

    let weak_undo = app.as_weak();
    app.global::<AppState>().on_undo_ignore_similar_group(move || {
        let Some(win) = weak_undo.upgrade() else {
            return;
        };
        let undo = LAST_UNDO.with(|u| u.borrow_mut().take());
        win.global::<AppState>().set_ignore_undo_visible(false);
        if let Some(undo) = undo {
            let new_count = remove_ignored_group_by_paths(&undo.stored_paths);
            restore_group_to_ui(&win, undo);
            win.global::<SimilarImagesSettings>()
                .set_ignored_groups_count(new_count as i32);
        }
    });

    let weak_clear = app.as_weak();
    app.global::<AppState>().on_clear_ignored_similar_groups(move || {
        clear_ignored_groups();
        if let Some(win) = weak_clear.upgrade() {
            win.global::<SimilarImagesSettings>().set_ignored_groups_count(0);
            win.global::<AppState>().set_ignore_undo_visible(false);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_member(path: &str, size: u64, modified_date: u64, hash_signature: u64) -> IgnoredImageMember {
        IgnoredImageMember {
            path: path.to_string(),
            size,
            modified_date,
            hash_signature,
        }
    }

    fn key_map_for(group: &IgnoredSimilarGroup, cache: &mut HashMap<String, String>) -> HashMap<String, usize> {
        let mut map = HashMap::new();
        for (idx, m) in group.members.iter().enumerate() {
            map.insert(canonical_path_key(&m.path, cache), idx);
        }
        map
    }

    #[test]
    fn match_helpers_handle_exact_subset_and_changed_members() {
        let mut cache = HashMap::new();
        let stored = IgnoredSimilarGroup {
            members: vec![
                mk_member("/virtual/a.jpg", 100, 10, 1),
                mk_member("/virtual/b.jpg", 200, 20, 2),
                mk_member("/virtual/c.jpg", 300, 30, 3),
            ],
            hash_config: "cfg_v1".to_string(),
        };
        let keys = key_map_for(&stored, &mut cache);

        let same_members = stored.members.clone();
        let same_map: HashMap<String, &IgnoredImageMember> = same_members
            .iter()
            .map(|m| (canonical_path_key(&m.path, &mut cache), m))
            .collect();
        assert!(groups_match_unchanged(&keys, &stored, &same_map, "cfg_v1"));
        assert!(!overlapping_member_changed(&keys, &stored, &same_map, "cfg_v1"));

        let subset_members = vec![
            mk_member("/virtual/a.jpg", 100, 10, 1),
            mk_member("/virtual/b.jpg", 200, 20, 2),
        ];
        let subset_map: HashMap<String, &IgnoredImageMember> = subset_members
            .iter()
            .map(|m| (canonical_path_key(&m.path, &mut cache), m))
            .collect();
        assert!(!groups_match_unchanged(&keys, &stored, &subset_map, "cfg_v1"));
        assert!(scan_is_unchanged_subset_of_stored(&keys, &stored, &subset_map, "cfg_v1"));

        let changed_members = vec![
            mk_member("/virtual/a.jpg", 100, 10, 999),
            mk_member("/virtual/b.jpg", 200, 20, 2),
        ];
        let changed_map: HashMap<String, &IgnoredImageMember> = changed_members
            .iter()
            .map(|m| (canonical_path_key(&m.path, &mut cache), m))
            .collect();
        assert!(overlapping_member_changed(&keys, &stored, &changed_map, "cfg_v1"));
        assert!(!overlapping_member_changed(&keys, &stored, &changed_map, "cfg_v2"));
    }

    #[cfg(unix)]
    #[test]
    fn canonical_path_key_matches_across_symlinks() {
        let dir = std::env::temp_dir().join(format!("cedinia_symlink_test_{}", std::process::id()));
        let real_dir = dir.join("real");
        let link_dir = dir.join("link");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&real_dir).unwrap();
        let file = real_dir.join("img.jpg");
        std::fs::write(&file, b"abc").unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let mut cache = HashMap::new();
        let k_real = canonical_path_key(&file.to_string_lossy(), &mut cache);
        let k_link = canonical_path_key(&link_dir.join("img.jpg").to_string_lossy(), &mut cache);
        assert_eq!(k_real, k_link);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
