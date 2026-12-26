use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    mem,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use crossbeam_channel::Sender;
use fun_time::fun_time;
use image_hasher::{FilterType, HashAlg, HasherConfig};
use indexmap::{IndexMap, IndexSet};
use log::{debug, error};
use rayon::prelude::*;

use crate::{
    common::{
        cache::{
            CACHE_IMAGE_VERSION, load_and_split_cache_generalized_by_path_with_removed,
            save_and_connect_cache_generalized_by_path,
        },
        dir_traversal::{DirTraversalBuilder, DirTraversalResult, inode, take_1_per_inode},
        image::{ImgResizeOptions, load_image_from_path},
        model::{ToolType, WorkContinueStatus},
        progress_data::{ProgressData, SimilarImagesStage, ToolStage},
        progress_stop_handler::{check_if_stop_received, prepare_thread_handler_common},
        tool_data::{CommonData, CommonToolData},
    },
    flc,
    tools::similar_images::{
        GeometricInvariance, ImHash, ImagesEntry, SIMILAR_VALUES, SimilarImages, SimilarImagesParameters,
        SimilarityPreset, search_index::HashSearchIndex,
    },
};

const NO_PARENT: u32 = u32::MAX;
const NOT_IN_PARENTS: u32 = u32::MAX;
const MAX_GLOBAL_EDGES: usize = 2_000_000; // ~16 MiB cap for OOM protection while keeping normal/large scans fully global and deterministic
const MAX_LONG_IMAGE_WORK_DIM: u32 = 4096;
const LOW_ENTROPY_LUMA_VARIANCE: f64 = 9.0; // stddev < 3.0 out of 255

impl SimilarImages {
    pub fn new(params: SimilarImagesParameters) -> Self {
        Self {
            common_data: CommonToolData::new(ToolType::SimilarImages),
            information: Default::default(),
            similar_vectors: Vec::new(),
            similar_referenced_vectors: Vec::new(),
            params,
            images_to_check: Default::default(),
            image_hashes: Default::default(),
            primary_hashes: Default::default(),
            primary_hash_by_path: Default::default(),
            group_hashes: Default::default(),
        }
    }

    #[fun_time(message = "check_for_similar_images", level = "debug")]
    pub(crate) fn check_for_similar_images(
        &mut self,
        stop_flag: &Arc<AtomicBool>,
        progress_sender: Option<&Sender<ProgressData>>,
    ) -> WorkContinueStatus {
        let result = DirTraversalBuilder::new()
            .group_by(inode)
            .stop_flag(stop_flag)
            .progress_sender(progress_sender)
            .common_data(&self.common_data)
            .build()
            .run();

        match result {
            DirTraversalResult::SuccessFiles {
                grouped_file_entries,
                warnings,
            } => {
                self.common_data.text_messages.warnings.extend(warnings);

                let progress_handler = prepare_thread_handler_common(
                    progress_sender,
                    ToolStage::SimilarImages(SimilarImagesStage::HidingHardLinks),
                    grouped_file_entries.len(),
                    0,
                );
                let hide_hard_links = self.get_hide_hard_links();
                self.images_to_check = grouped_file_entries
                    .into_par_iter()
                    .map(|(inode, fes)| {
                        if check_if_stop_received(stop_flag) {
                            return None;
                        }
                        progress_handler.increase_items(1);
                        Some((inode, fes))
                    })
                    .while_some()
                    .flat_map(if hide_hard_links {
                        take_1_per_inode
                    } else {
                        |(_, fes)| fes
                    })
                    .map(|fe| {
                        let fe_str = fe.path.to_string_lossy().to_string();
                        let image_entry = fe.into_images_entry();

                        (fe_str, image_entry)
                    })
                    .collect();

                progress_handler.join_thread();

                if check_if_stop_received(stop_flag) {
                    return WorkContinueStatus::Stop;
                }

                self.information.initial_found_files = self.images_to_check.len();

                debug!("check_files - Found {} image files.", self.images_to_check.len());
                WorkContinueStatus::Continue
            }

            DirTraversalResult::Stopped => WorkContinueStatus::Stop,
        }
    }

    #[fun_time(message = "hash_images_load_cache", level = "debug")]
    fn hash_images_load_cache(
        &mut self,
    ) -> (
        BTreeMap<String, ImagesEntry>,
        BTreeMap<String, ImagesEntry>,
        BTreeMap<String, ImagesEntry>,
        bool,
    ) {
        load_and_split_cache_generalized_by_path_with_removed(
            &get_similar_images_cache_file_with_dct(
                self.get_params().hash_size,
                self.get_params().hash_alg,
                self.get_params().image_filter,
                self.get_params().geometric_invariance,
                self.get_params().use_dct,
            ),
            mem::take(&mut self.images_to_check),
            self,
        )
    }

    #[fun_time(message = "save_to_cache", level = "debug")]
    fn save_to_cache(&mut self, vec_file_entry: &[ImagesEntry], loaded_hash_map: BTreeMap<String, ImagesEntry>) {
        save_and_connect_cache_generalized_by_path(
            &get_similar_images_cache_file_with_dct(
                self.get_params().hash_size,
                self.get_params().hash_alg,
                self.get_params().image_filter,
                self.get_params().geometric_invariance,
                self.get_params().use_dct,
            ),
            vec_file_entry,
            loaded_hash_map,
            self,
        );
    }

    #[fun_time(message = "hash_images", level = "debug")]
    pub(crate) fn hash_images(
        &mut self,
        stop_flag: &Arc<AtomicBool>,
        progress_sender: Option<&Sender<ProgressData>>,
    ) -> WorkContinueStatus {
        if self.images_to_check.is_empty() {
            return WorkContinueStatus::Continue;
        }

        let (loaded_hash_map, records_already_cached, non_cached_files_to_check, cache_cleaned) =
            self.hash_images_load_cache();

        let progress_handler = prepare_thread_handler_common(
            progress_sender,
            ToolStage::SimilarImages(SimilarImagesStage::CalculatingHashes),
            non_cached_files_to_check.len(),
            non_cached_files_to_check.values().map(|entry| entry.size).sum(),
        );

        debug!("hash_images - start hashing images");
        let params = self.params.clone();
        let (mut vec_file_entry, errors): (Vec<ImagesEntry>, Vec<String>) = non_cached_files_to_check
            .into_par_iter()
            .map_init(
                || Self::build_image_hasher(&params),
                |hasher, (_s, file_entry)| {
                    if check_if_stop_received(stop_flag) {
                        return None;
                    }
                    let size = file_entry.size;
                    let res = self.collect_image_file_entry(file_entry, hasher);
                    progress_handler.increase_items(1);
                    progress_handler.increase_size(size);

                    Some(res)
                },
            )
            .while_some()
            .partition_map(|res| match res {
                Ok(entry) => itertools::Either::Left(entry),
                Err(err) => itertools::Either::Right(err),
            });

        self.common_data.text_messages.errors.extend(errors);
        debug!("hash_images - end hashing {} images", vec_file_entry.len());

        progress_handler.join_thread();

        let has_new_entries = !vec_file_entry.is_empty();
        vec_file_entry.extend(records_already_cached.into_values());

        if has_new_entries || cache_cleaned {
            self.save_to_cache(&vec_file_entry, loaded_hash_map);
        }

        // Break if stop was clicked after saving newly hashed entries to cache
        if check_if_stop_received(stop_flag) {
            return WorkContinueStatus::Stop;
        }

        // Sort deterministically by path so Rayon scheduling and cache-hit split do not change
        // hash IDs, tie-breaking, cluster anchors, or size/resolution filtering results.
        vec_file_entry.sort_unstable_by(|a, b| a.path.cmp(&b.path));

        // All valid entries are used to create bktree used to check for hash similarity
        for file_entry in vec_file_entry {
            self.add_hashes_to_map(file_entry);
        }

        WorkContinueStatus::Continue
    }

    fn build_image_hasher(params: &SimilarImagesParameters) -> image_hasher::Hasher {
        let mut hasher_config = HasherConfig::new()
            .hash_size(u32::from(params.hash_size), u32::from(params.hash_size))
            .hash_alg(params.hash_alg)
            .resize_filter(params.image_filter);
        if params.use_dct {
            hasher_config = hasher_config.preproc_dct();
        }
        hasher_config.to_hasher()
    }

    /// Computes the bounding-box max dimension so that proportional resizing keeps the
    /// short side at least `min_required` (capped by `MAX_LONG_IMAGE_WORK_DIM` to avoid OOM
    /// on extreme aspect-ratio strips such as long screenshots).
    fn work_max_dim_for_aspect(orig_w: u32, orig_h: u32, min_required: u32, base_max: u32) -> u32 {
        let orig_min = orig_w.min(orig_h);
        let orig_max = orig_w.max(orig_h);
        if orig_min == 0 || orig_max <= base_max {
            return base_max;
        }
        let target_min = min_required.min(orig_min);
        let needed = (u64::from(orig_max) * u64::from(target_min))
            .div_ceil(u64::from(orig_min))
            .min(u64::from(MAX_LONG_IMAGE_WORK_DIM)) as u32;
        needed.max(base_max)
    }

    fn is_samples_low_entropy(samples: &[u8], channels: usize) -> bool {
        if channels == 0 || samples.len() < channels {
            return true;
        }
        let pixel_count = samples.len() / channels;
        // Odd stride avoids column aliasing on images whose width is a power of 2 / even.
        let step = (pixel_count / 4096).max(1) | 1;
        let mut count = 0u64;
        let mut sum = 0u64;
        let mut sum_sq = 0u64;
        for px in samples.chunks_exact(channels).step_by(step) {
            let luma = if let (Some(&r), Some(&g), Some(&b)) = (px.first(), px.get(1), px.get(2)) {
                // Fast integer Rec.601 luma approximation: (77*R + 150*G + 29*B) >> 8
                (77 * u64::from(r) + 150 * u64::from(g) + 29 * u64::from(b)) >> 8
            } else if let Some(&y) = px.first() {
                u64::from(y)
            } else {
                continue;
            };
            sum += luma;
            sum_sq += luma * luma;
            count += 1;
        }
        if count == 0 {
            return true;
        }
        let mean = sum as f64 / count as f64;
        let variance = (sum_sq as f64 / count as f64) - mean * mean;
        variance < LOW_ENTROPY_LUMA_VARIANCE
    }

    fn is_image_low_entropy(image: &imagia::Image) -> bool {
        if image.width() == 0 || image.height() == 0 {
            return true;
        }
        if let Some(samples) = image.as_u8() {
            let channels = match image.color() {
                imagia::ColorType::Gray => Some(1),
                imagia::ColorType::GrayAlpha => Some(2),
                imagia::ColorType::Rgb => Some(3),
                imagia::ColorType::Rgba => Some(4),
                _ => None,
            };
            if let Some(ch) = channels {
                return Self::is_samples_low_entropy(samples, ch);
            }
        }
        let rgba = image.clone().into_rgba8();
        Self::is_samples_low_entropy(&rgba, 4)
    }

    fn collect_image_file_entry(
        &self,
        mut file_entry: ImagesEntry,
        hasher: &image_hasher::Hasher,
    ) -> Result<ImagesEntry, String> {
        // Decode directly to the working resolution used for hashing/geometric transforms
        // (preserving original_width/original_height) to avoid redundant intermediate Lanczos3
        // resamples and multi-hundred-MB full-res decodes on mobile.
        let min_required = u32::from(self.params.hash_size) * 4;
        let max_dim = min_required.max(256);
        let path_str = file_entry.path.to_string_lossy();
        let initial_max_dim = crate::common::image::probe_header_dimensions(&path_str)
            .map_or(max_dim, |(orig_w, orig_h)| {
                Self::work_max_dim_for_aspect(orig_w, orig_h, min_required, max_dim)
            });
        let mut loaded = load_image_from_path(
            &path_str,
            Some(ImgResizeOptions {
                max_width: initial_max_dim,
                max_height: initial_max_dim,
            }),
        )?;

        // For ultra-tall or ultra-wide images whose container header could not be probed
        // (e.g. formats outside probe_header_dimensions), retry once with an aspect-aware box.
        let decoded_min = loaded.image.width().min(loaded.image.height());
        let orig_min = loaded.original_width.min(loaded.original_height);
        if decoded_min < min_required && orig_min > decoded_min {
            let retry_max = Self::work_max_dim_for_aspect(
                loaded.original_width,
                loaded.original_height,
                min_required,
                max_dim,
            );
            if retry_max > initial_max_dim
                && let Ok(reloaded) = load_image_from_path(
                    &path_str,
                    Some(ImgResizeOptions {
                        max_width: retry_max,
                        max_height: retry_max,
                    }),
                )
            {
                loaded = reloaded;
            }
        }

        file_entry.width = loaded.original_width;
        file_entry.height = loaded.original_height;
        file_entry.is_low_entropy = Self::is_image_low_entropy(&loaded.image);

        file_entry.hashes = self.compute_hashes_for_image(&loaded.image, hasher);

        Ok(file_entry)
    }

    fn compute_hash_signature(hashes: &[ImHash]) -> u64 {
        use std::hash::Hasher as _;
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        for hash in hashes {
            hasher.write(&(hash.len() as u64).to_le_bytes());
            hasher.write(hash);
        }
        hasher.finish()
    }

    fn add_hashes_to_map(&mut self, mut file_entry: ImagesEntry) {
        let hashes = mem::take(&mut file_entry.hashes);
        if hashes.is_empty() {
            return;
        }
        let hash_signature = Self::compute_hash_signature(&hashes);
        let entry_for_map = ImagesEntry {
            hashes: Vec::new(),
            hash_signature,
            ..file_entry
        };

        let record_primary = self.params.geometric_invariance != GeometricInvariance::Off;
        let mut recorded_primary = false;

        for hash in hashes {
            if !Self::is_hash_valid(&hash) {
                continue;
            }
            if record_primary && !recorded_primary {
                self.primary_hashes.insert(hash.clone());
                self.primary_hash_by_path
                    .insert(entry_for_map.path.clone(), hash.clone());
                recorded_primary = true;
            }
            let vec_entry = self.image_hashes.entry(hash).or_default();
            if vec_entry.iter().any(|entry| entry.path == entry_for_map.path) {
                continue;
            }
            vec_entry.push(entry_for_map.clone());
        }
    }

    fn compute_hashes_for_image(&self, image: &imagia::Image, hasher: &image_hasher::Hasher) -> Vec<ImHash> {
        // Keep the original-orientation hash at index 0 while deduplicating transformed hashes
        // (at most 8 entries, so linear scan is faster and smaller than a BTreeSet).
        let mut hashes: Vec<ImHash> = Vec::with_capacity(match self.get_params().geometric_invariance {
            GeometricInvariance::Off => 1,
            GeometricInvariance::MirrorFlip => 4,
            GeometricInvariance::MirrorFlipRotate90 => 8,
        });
        let mut push_hash = |img: &imagia::Image| {
            let bytes = hasher.hash_image(img).as_bytes().to_vec();
            if !hashes.contains(&bytes) {
                hashes.push(bytes);
            }
        };

        // When geometric invariance is enabled, shrink oversized fallback images once before
        // performing 3-7 flip/rotate copies. (Normal `thumbnail_file` loads are already <= work_dim.)
        let min_dim = u32::from(self.params.hash_size) * 4;
        let base_work_dim = min_dim.max(256);
        let work_dim = Self::work_max_dim_for_aspect(image.width(), image.height(), min_dim, base_work_dim);
        let resized_storage;
        let working_image = if self.params.geometric_invariance != GeometricInvariance::Off
            && (image.width() > work_dim || image.height() > work_dim)
        {
            let (w, h) = (image.width(), image.height());
            let (tw, th) = if w >= h {
                (work_dim, ((u64::from(h) * u64::from(work_dim)) / u64::from(w)).max(1) as u32)
            } else {
                (((u64::from(w) * u64::from(work_dim)) / u64::from(h)).max(1) as u32, work_dim)
            };
            resized_storage = image.resize(tw, th, imagia::ops::Filter::Lanczos3).ok();
            resized_storage.as_ref().unwrap_or(image)
        } else {
            image
        };

        push_hash(working_image);

        match self.get_params().geometric_invariance {
            GeometricInvariance::Off => {}
            GeometricInvariance::MirrorFlip => {
                push_hash(&working_image.flip_horizontal());
                push_hash(&working_image.flip_vertical());
                push_hash(&working_image.rotate180());
            }
            GeometricInvariance::MirrorFlipRotate90 => {
                {
                    let flipped = working_image.flip_horizontal();
                    push_hash(&flipped);
                    push_hash(&flipped.rotate90());
                    push_hash(&flipped.rotate270());
                }
                push_hash(&working_image.flip_vertical());
                push_hash(&working_image.rotate90());
                push_hash(&working_image.rotate180());
                push_hash(&working_image.rotate270());
            }
        }

        hashes
    }

    fn is_hash_valid(hash: &ImHash) -> bool {
        !(hash.is_empty() || hash.iter().all(|e| *e == 0) || hash.iter().all(|e| *e == 255))
    }

    /// Detects near-uniform / low-entropy hashes (e.g. popcount <= 2 or >= 62 for 64-bit hashes)
    /// that frequently cause false-positive clusters on dark photos or solid screenshots at
    /// Medium and looser tolerances.
    fn is_hash_low_entropy_for_tolerance(hash: &ImHash, tolerance: u32) -> bool {
        let total_bits = hash.len().saturating_mul(8);
        if total_bits < 64 {
            return false;
        }
        let min_tol = (total_bits / 16) as u32; // 4 for 64-bit (Medium preset)
        if tolerance < min_tol {
            return false;
        }
        let ones: usize = hash.iter().map(|b| b.count_ones() as usize).sum();
        let edge = total_bits / 32; // 2 for 64-bit
        ones <= edge || ones >= total_bits.saturating_sub(edge)
    }

    fn is_entry_low_entropy_for_tolerance(hash: &ImHash, entries: &[ImagesEntry], tolerance: u32) -> bool {
        if Self::is_hash_low_entropy_for_tolerance(hash, tolerance) {
            return true;
        }
        let total_bits = hash.len().saturating_mul(8);
        if total_bits < 64 {
            return false;
        }
        let min_tol = (total_bits / 16) as u32; // 4 for 64-bit (Medium preset)
        tolerance >= min_tol && !entries.is_empty() && entries.iter().all(|e| e.is_low_entropy)
    }

    fn insert_group_hash(&mut self, path: &std::path::Path, hash: &ImHash) {
        let is_true_primary = if let Some(own_primary) = self.primary_hash_by_path.get(path) {
            own_primary == hash
        } else {
            self.primary_hashes.is_empty() || self.primary_hashes.contains(hash)
        };
        let slot = self.group_hashes.entry(path.to_path_buf()).or_default();
        if is_true_primary {
            if let Some(pos) = slot.iter().position(|h| h == hash) {
                if pos != 0 {
                    let existing = slot.remove(pos);
                    slot.insert(0, existing);
                }
            } else {
                slot.insert(0, hash.clone());
            }
        } else if !slot.contains(hash) {
            slot.push(hash.clone());
        }
    }

    // Split hash IDs into base query IDs, indexed target IDs, and multi-image parent flags.
    #[fun_time(message = "split_hashes", level = "debug")]
    fn split_hashes_by_id(
        &self,
        hashes_by_id: &[ImHash],
        entries_by_id: &[Vec<ImagesEntry>],
        tolerance: u32,
    ) -> (Vec<u32>, Vec<u32>, Vec<bool>) {
        let n = entries_by_id.len();
        assert!(
            n < u32::MAX as usize,
            "SimilarImages cannot hold more than u32::MAX - 1 unique hashes"
        );
        let mut is_multi_image = vec![false; n];
        let mut base_ids = Vec::new();
        let mut indexed_ids = Vec::new();
        let filter_by_primary = !self.primary_hashes.is_empty();

        if self.common_data.use_reference_folders {
            for (idx, vec_file_entry) in entries_by_id.iter().enumerate() {
                let id = idx as u32;
                let hash = &hashes_by_id[idx];
                let skip_fuzzy =
                    tolerance > 0 && Self::is_entry_low_entropy_for_tolerance(hash, vec_file_entry, tolerance);
                let is_primary = !filter_by_primary || self.primary_hashes.contains(hash);

                let mut has_ref = false;
                let mut has_normal = false;
                for file_entry in vec_file_entry {
                    if self.common_data.directories.is_in_referenced_directory(&file_entry.path) {
                        has_ref = true;
                    } else {
                        has_normal = true;
                    }
                }
                let mut is_ref_multi = false;
                if has_ref {
                    if !skip_fuzzy {
                        base_ids.push(id);
                    }
                    // Only hashes containing a reference image (and at least one duplicate)
                    // should be pinned as multi-image parents; purely non-reference multi-image
                    // hashes must remain searchable by reference hashes in the search index.
                    if has_normal && vec_file_entry.len() >= 2 {
                        is_ref_multi = true;
                        if let Some(flag) = is_multi_image.get_mut(idx) {
                            *flag = true;
                        }
                    }
                }
                if has_normal && !is_ref_multi && is_primary && !skip_fuzzy {
                    indexed_ids.push(id);
                }
            }
        } else {
            base_ids.reserve(n);
            indexed_ids.reserve(n);
            for (idx, vec_file_entry) in entries_by_id.iter().enumerate() {
                let id = idx as u32;
                let hash = &hashes_by_id[idx];
                let skip_fuzzy =
                    tolerance > 0 && Self::is_entry_low_entropy_for_tolerance(hash, vec_file_entry, tolerance);
                let is_primary = !filter_by_primary || self.primary_hashes.contains(hash);

                if vec_file_entry.len() >= 2
                    && let Some(flag) = is_multi_image.get_mut(idx)
                {
                    *flag = true;
                }
                if !skip_fuzzy {
                    base_ids.push(id);
                    // Keep multi-image hashes in the index too so two multi-image groups within
                    // tolerance can discover and merge with each other.
                    if is_primary {
                        indexed_ids.push(id);
                    }
                }
            }
        }
        (base_ids, indexed_ids, is_multi_image)
    }

    #[fun_time(message = "collect_hash_compare_result", level = "debug")]
    fn collect_hash_compare_result_by_id(
        hashes_by_id: &[ImHash],
        parent_children_count: &[u32],
        is_multi_image: &[bool],
        child_of: &[(u32, u32)],
        multi_merge_edges: &mut [(u32, u32, u32)],
        entries_by_id: &mut [Vec<ImagesEntry>],
        collected_similar_images: &mut Vec<Vec<ImagesEntry>>,
        tolerance: u32,
    ) {
        let mut parent_to_group_idx: Vec<usize> = vec![usize::MAX; entries_by_id.len()];
        let mut group_hash_ids: Vec<u32> = Vec::new();
        let mut entry_hash_ids: Vec<Vec<u32>> = Vec::new();
        let track_entry_hashes = !multi_merge_edges.is_empty();

        for (id, (&child_count, &is_multi)) in parent_children_count.iter().zip(is_multi_image.iter()).enumerate() {
            // If hash has similar children OR multiple images share this exact hash
            if ((child_count != NOT_IN_PARENTS && child_count > 0) || is_multi)
                && let Some(entries) = entries_by_id.get_mut(id)
            {
                let group_idx = collected_similar_images.len();
                let group_entries = mem::take(entries);
                if track_entry_hashes {
                    entry_hash_ids.push(vec![id as u32; group_entries.len()]);
                }
                collected_similar_images.push(group_entries);
                group_hash_ids.push(id as u32);
                if let Some(slot) = parent_to_group_idx.get_mut(id) {
                    *slot = group_idx;
                }
            }
        }

        for (child_id, &(parent_id, similarity)) in child_of.iter().enumerate() {
            if parent_id == NO_PARENT {
                continue;
            }
            let group_idx = parent_to_group_idx
                .get(parent_id as usize)
                .copied()
                .unwrap_or(usize::MAX);
            if let (Some(group), Some(entries)) = (
                collected_similar_images.get_mut(group_idx),
                entries_by_id.get_mut(child_id),
            ) {
                let mut child_entries = mem::take(entries);
                if track_entry_hashes
                    && let Some(hid_vec) = entry_hash_ids.get_mut(group_idx)
                {
                    hid_vec.extend(std::iter::repeat_n(child_id as u32, child_entries.len()));
                }
                for fe in &mut child_entries {
                    fe.difference = similarity;
                }
                group.append(&mut child_entries);
            }
        }

        // Merge multi-image groups only when every member hash in the incoming cluster
        // stays within `tolerance` of the surviving root hash (prevents transitive chain drift
        // and keeps every reported `difference` exact).
        if !multi_merge_edges.is_empty() && !collected_similar_images.is_empty() {
            multi_merge_edges.sort_unstable();
            let group_count = collected_similar_images.len();
            let mut dsu = DisjointSet::new(group_count);
            let root_hash_id = group_hash_ids;
            let mut cluster_group_ids: Vec<Vec<usize>> = (0..group_count).map(|gi| vec![gi]).collect();

            for &(_sim, a, b) in multi_merge_edges.iter() {
                let ga = parent_to_group_idx.get(a as usize).copied().unwrap_or(usize::MAX);
                let gb = parent_to_group_idx.get(b as usize).copied().unwrap_or(usize::MAX);
                if ga == usize::MAX || gb == usize::MAX {
                    continue;
                }
                let (Some(ra), Some(rb)) = (dsu.find(ga), dsu.find(gb)) else {
                    continue;
                };
                if ra == rb {
                    continue;
                }
                let (keep, drop_root) = if ra < rb { (ra, rb) } else { (rb, ra) };
                let Some(keep_hash) = root_hash_id
                    .get(keep)
                    .and_then(|&hid| hashes_by_id.get(hid as usize))
                else {
                    continue;
                };
                let all_within_tol = cluster_group_ids.get(drop_root).is_some_and(|sgs| {
                    sgs.iter().all(|&sg| {
                        entry_hash_ids.get(sg).is_some_and(|hids| {
                            hids.iter().all(|&hid| {
                                hashes_by_id.get(hid as usize).is_some_and(|eh| {
                                    hamming_bitwise_fast::hamming_bitwise_fast(keep_hash, eh) <= tolerance
                                })
                            })
                        })
                    })
                });
                if !all_within_tol {
                    continue;
                }
                if let Some(parent_slot) = dsu.parent.get_mut(drop_root) {
                    *parent_slot = keep;
                }
                let moved = cluster_group_ids
                    .get_mut(drop_root)
                    .map(mem::take)
                    .unwrap_or_default();
                if let Some(dst) = cluster_group_ids.get_mut(keep) {
                    dst.extend(moved);
                }
            }

            let mut merged_groups: Vec<Vec<ImagesEntry>> = vec![Vec::new(); group_count];
            for gi in 0..group_count {
                let Some(slot) = collected_similar_images.get_mut(gi) else {
                    continue;
                };
                let mut entries = mem::take(slot);
                if entries.is_empty() {
                    continue;
                }
                let root = dsu.find(gi).unwrap_or(gi);
                if root != gi
                    && let Some(root_hash) = root_hash_id
                        .get(root)
                        .and_then(|&hid| hashes_by_id.get(hid as usize))
                    && let Some(hids) = entry_hash_ids.get(gi)
                {
                    for (fe, &hid) in entries.iter_mut().zip(hids.iter()) {
                        if let Some(eh) = hashes_by_id.get(hid as usize) {
                            fe.difference = hamming_bitwise_fast::hamming_bitwise_fast(root_hash, eh);
                        }
                    }
                }
                if let Some(dst) = merged_groups.get_mut(root) {
                    dst.append(&mut entries);
                }
            }
            collected_similar_images.clear();
            collected_similar_images.extend(merged_groups.into_iter().filter(|g| g.len() >= 2));
        }
    }

    #[fun_time(message = "compare_hashes_with_non_zero_tolerance", level = "debug")]
    fn compare_hashes_with_non_zero_tolerance(
        &mut self,
        hashes_by_id: &[ImHash],
        entries_by_id: &mut [Vec<ImagesEntry>],
        collected_similar_images: &mut Vec<Vec<ImagesEntry>>,
        progress_sender: Option<&Sender<ProgressData>>,
        stop_flag: &Arc<AtomicBool>,
        tolerance: u32,
    ) -> WorkContinueStatus {
        let (base_ids, indexed_ids, is_multi_image) = self.split_hashes_by_id(hashes_by_id, entries_by_id, tolerance);
        let search_index = HashSearchIndex::build(hashes_by_id, &indexed_ids, tolerance);

        let progress_handler = prepare_thread_handler_common(
            progress_sender,
            ToolStage::SimilarImages(SimilarImagesStage::ComparingHashes),
            base_ids.len(),
            0,
        );

        let n = entries_by_id.len();
        let mut parent_children_count: Vec<u32> = vec![NOT_IN_PARENTS; n];
        let mut child_of: Vec<(u32, u32)> = vec![(NO_PARENT, 0); n];
        let mut multi_merge_edges: Vec<(u32, u32, u32)> = Vec::new();
        let mut global_results: Vec<(u32, Vec<(u32, u32)>)> = Vec::new();
        let mut global_edge_count = 0usize;
        let allow_multi_merge = !self.common_data.use_reference_folders;
        let filter_by_primary = !self.primary_hashes.is_empty();

        // Collect edges globally (up to MAX_GLOBAL_EDGES) so parent assignment depends on true
        // global minimum distance rather than chunk boundaries.
        for chunk in base_ids.chunks(1000) {
            let chunk_out: Vec<(u32, Vec<(u32, u32)>, Vec<(u32, u32, u32)>, Vec<(u32, u32, u32)>)> = chunk
                .into_par_iter()
                .map_init(
                    || search_index.new_scratch(),
                    |scratch, &query_id| {
                        progress_handler.increase_items(1);

                        if check_if_stop_received(stop_flag) {
                            return None;
                        }
                        let query_is_multi = is_multi_image.get(query_id as usize).copied().unwrap_or(false);
                        let query_is_indexed = !filter_by_primary
                            || hashes_by_id
                                .get(query_id as usize)
                                .is_some_and(|h| self.primary_hashes.contains(h));
                        let mut found_items: Vec<(u32, u32)> = Vec::new();
                        let mut local_multi_edges: Vec<(u32, u32, u32)> = Vec::new();
                        let mut local_reverse_multi_edges: Vec<(u32, u32, u32)> = Vec::new();

                        search_index.find_into(query_id, tolerance, scratch, |similarity, compared_id| {
                            let compared_idx = compared_id as usize;
                            if similarity == 0 || compared_id == query_id {
                                return;
                            }
                            if is_multi_image.get(compared_idx).copied().unwrap_or(false) {
                                if allow_multi_merge {
                                    if query_is_multi {
                                        let (lo, hi) = if query_id < compared_id {
                                            (query_id, compared_id)
                                        } else {
                                            (compared_id, query_id)
                                        };
                                        local_multi_edges.push((similarity, lo, hi));
                                    } else if !query_is_indexed {
                                        // Under geometric invariance, non-primary query hashes are not
                                        // in the search index, so the multi-image group cannot see this
                                        // edge from its own query. Emit a reverse edge so the group
                                        // absorbs this single image instead of dropping the match.
                                        let can_attach = parent_children_count
                                            .get(query_id as usize)
                                            .copied()
                                            .unwrap_or(NOT_IN_PARENTS)
                                            == NOT_IN_PARENTS
                                            && child_of
                                                .get(query_id as usize)
                                                .is_none_or(|&(p, s)| p == NO_PARENT || similarity < s);
                                        if can_attach {
                                            local_reverse_multi_edges.push((compared_id, similarity, query_id));
                                        }
                                    }
                                }
                                return;
                            }
                            if parent_children_count
                                .get(compared_idx)
                                .copied()
                                .unwrap_or(NOT_IN_PARENTS)
                                != NOT_IN_PARENTS
                            {
                                return;
                            }
                            if let Some(&(other_parent, other_similarity_with_parent)) = child_of.get(compared_idx)
                                && other_parent != NO_PARENT
                                && similarity >= other_similarity_with_parent
                            {
                                return;
                            }
                            found_items.push((similarity, compared_id));
                        });

                        if found_items.is_empty() && local_multi_edges.is_empty() && local_reverse_multi_edges.is_empty()
                        {
                            return Some(None);
                        }

                        // Sort deterministically by (similarity, compared_id)
                        found_items.sort_unstable();
                        Some(Some((query_id, found_items, local_multi_edges, local_reverse_multi_edges)))
                    },
                )
                .while_some()
                .flatten()
                .collect();

            if check_if_stop_received(stop_flag) {
                progress_handler.join_thread();
                return WorkContinueStatus::Stop;
            }

            let mut reverse_by_parent: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
            for (query_id, found_items, local_multi_edges, local_reverse_multi_edges) in chunk_out {
                if !local_multi_edges.is_empty() {
                    multi_merge_edges.extend(local_multi_edges);
                }
                if !local_reverse_multi_edges.is_empty() {
                    global_edge_count = global_edge_count.saturating_add(local_reverse_multi_edges.len());
                    for (parent_multi_id, sim, child_query_id) in local_reverse_multi_edges {
                        reverse_by_parent
                            .entry(parent_multi_id)
                            .or_default()
                            .push((sim, child_query_id));
                    }
                }
                if !found_items.is_empty() {
                    global_edge_count = global_edge_count.saturating_add(found_items.len());
                    global_results.push((query_id, found_items));
                }
            }
            for (parent_multi_id, children) in reverse_by_parent {
                global_results.push((parent_multi_id, children));
            }

            if global_edge_count >= MAX_GLOBAL_EDGES {
                Self::connect_results_by_id(
                    mem::take(&mut global_results),
                    &mut parent_children_count,
                    &mut child_of,
                    &is_multi_image,
                );
                global_edge_count = 0;
            }
        }

        if !global_results.is_empty() {
            Self::connect_results_by_id(
                global_results,
                &mut parent_children_count,
                &mut child_of,
                &is_multi_image,
            );
        }

        // Ensure multi-image hashes with zero similar neighbors are still marked as parents.
        for (idx, &is_multi) in is_multi_image.iter().enumerate() {
            if is_multi
                && let Some(slot) = parent_children_count.get_mut(idx)
                && *slot == NOT_IN_PARENTS
            {
                *slot = 0;
            }
        }

        progress_handler.join_thread();

        // Retain hashes (with each image's true primary orientation at index 0) for entries in
        // surviving groups. When geometric invariance is enabled, retain ALL valid orientation
        // hashes for every surviving path — not just active parent/child IDs — so overlap merging
        // and anchor-based distance recomputation can always find the inverse transform hash.
        if self.params.geometric_invariance == GeometricInvariance::Off {
            for (id, (&child_count, &is_multi)) in parent_children_count.iter().zip(is_multi_image.iter()).enumerate() {
                let is_active_parent = (child_count != NOT_IN_PARENTS && child_count > 0) || is_multi;
                let is_active_child = child_of.get(id).is_some_and(|&(p, _)| p != NO_PARENT);
                if !is_active_parent && !is_active_child {
                    continue;
                }
                let Some(hash) = hashes_by_id.get(id) else {
                    continue;
                };
                if let Some(entries) = entries_by_id.get(id) {
                    for fe in entries {
                        self.insert_group_hash(&fe.path, hash);
                    }
                }
            }
        } else {
            let mut active_paths: HashSet<PathBuf> = HashSet::new();
            for (id, (&child_count, &is_multi)) in parent_children_count.iter().zip(is_multi_image.iter()).enumerate() {
                let is_active_parent = (child_count != NOT_IN_PARENTS && child_count > 0) || is_multi;
                let is_active_child = child_of.get(id).is_some_and(|&(p, _)| p != NO_PARENT);
                if (is_active_parent || is_active_child)
                    && let Some(entries) = entries_by_id.get(id)
                {
                    for fe in entries {
                        active_paths.insert(fe.path.clone());
                    }
                }
            }
            if !active_paths.is_empty() {
                for (hash, entries) in hashes_by_id.iter().zip(entries_by_id.iter()) {
                    for fe in entries {
                        if active_paths.contains(&fe.path) {
                            self.insert_group_hash(&fe.path, hash);
                        }
                    }
                }
            }
        }

        check_for_duplicated_things_by_id(
            self.get_params().geometric_invariance,
            &parent_children_count,
            &child_of,
            entries_by_id,
            "post-grouping",
        );
        Self::collect_hash_compare_result_by_id(
            hashes_by_id,
            &parent_children_count,
            &is_multi_image,
            &child_of,
            &mut multi_merge_edges,
            entries_by_id,
            collected_similar_images,
            tolerance,
        );

        WorkContinueStatus::Continue
    }

    fn connect_results_by_id(
        partial_results: Vec<(u32, Vec<(u32, u32)>)>,
        parent_children_count: &mut [u32],
        child_of: &mut [(u32, u32)],
        is_multi_image: &[bool],
    ) {
        let mut flattened_partial_results: Vec<(u32, (u32, u32))> = partial_results
            .into_iter()
            .filter_map(|(parent_id, similar)| {
                if similar.is_empty() {
                    debug_assert!(is_multi_image.get(parent_id as usize).copied().unwrap_or(false));
                    debug_assert_eq!(
                        parent_children_count
                            .get(parent_id as usize)
                            .copied()
                            .unwrap_or(NOT_IN_PARENTS),
                        NOT_IN_PARENTS
                    );
                    None
                } else {
                    Some(similar.into_iter().map(move |sim| (parent_id, sim)))
                }
            })
            .flatten()
            .collect();

        flattened_partial_results.sort_by_key(|(parent, (similarity, compared_id))| (*similarity, *parent, *compared_id));

        for (original_id, (similarity, compared_id)) in flattened_partial_results {
            let compared_idx = compared_id as usize;
            let original_idx = original_id as usize;

            if parent_children_count
                .get(compared_idx)
                .copied()
                .unwrap_or(NOT_IN_PARENTS)
                != NOT_IN_PARENTS
            {
                continue;
            }

            let compared_hash_parent = if let Some(&(other_parent_id, other_similarity)) = child_of.get(compared_idx)
                && other_parent_id != NO_PARENT
            {
                if other_similarity > similarity {
                    other_parent_id
                } else {
                    continue;
                }
            } else {
                NO_PARENT
            };

            if let Some(&(current_parent_id, current_similarity_with_parent)) = child_of.get(original_idx)
                && current_parent_id != NO_PARENT
            {
                if current_similarity_with_parent <= similarity {
                    continue;
                }

                if let Some(children_count) = parent_children_count.get_mut(current_parent_id as usize) {
                    debug_assert!(*children_count != NOT_IN_PARENTS && *children_count > 0);
                    *children_count -= 1;
                    if *children_count == 0
                        && !is_multi_image.get(current_parent_id as usize).copied().unwrap_or(false)
                    {
                        *children_count = NOT_IN_PARENTS;
                    }
                }
                if let Some(slot) = child_of.get_mut(original_idx) {
                    *slot = (NO_PARENT, 0);
                }
                if let Some(parent_slot) = parent_children_count.get_mut(original_idx) {
                    debug_assert_eq!(*parent_slot, NOT_IN_PARENTS, "Parent hash should not exist here");
                    *parent_slot = 1;
                }
            } else if let Some(parent_slot) = parent_children_count.get_mut(original_idx) {
                if *parent_slot == NOT_IN_PARENTS {
                    *parent_slot = 1;
                } else {
                    *parent_slot += 1;
                }
            }

            if let Some(slot) = child_of.get_mut(compared_idx) {
                *slot = (original_id, similarity);
            }

            if compared_hash_parent != NO_PARENT
                && let Some(old_count) = parent_children_count.get_mut(compared_hash_parent as usize)
                && *old_count != NOT_IN_PARENTS
            {
                *old_count -= 1;
                if *old_count == 0 && !is_multi_image.get(compared_hash_parent as usize).copied().unwrap_or(false) {
                    *old_count = NOT_IN_PARENTS;
                }
            }
        }
    }

    #[fun_time(message = "find_similar_hashes", level = "debug")]
    pub(crate) fn find_similar_hashes(
        &mut self,
        stop_flag: &Arc<AtomicBool>,
        progress_sender: Option<&Sender<ProgressData>>,
    ) -> WorkContinueStatus {
        if self.image_hashes.is_empty() {
            return WorkContinueStatus::Continue;
        }

        let tolerance = self.get_params().max_difference;
        let all_hashed_images = mem::take(&mut self.image_hashes);
        let mut collected_similar_images: Vec<Vec<ImagesEntry>> = Vec::new();

        // Checking entries with tolerance 0 is really easy and fast, because only entries with same hashes need to be checked
        self.group_hashes.clear();
        if tolerance == 0 {
            if self.params.geometric_invariance == GeometricInvariance::Off {
                for (hash, vec_file_entry) in all_hashed_images {
                    if vec_file_entry.len() >= 2 {
                        for fe in &vec_file_entry {
                            self.insert_group_hash(&fe.path, &hash);
                        }
                        collected_similar_images.push(vec_file_entry);
                    }
                }
            } else {
                // Only treat buckets backed by at least one primary hash as exact matches,
                // keeping tolerance == 0 consistent with search_index and min_symmetric_hash_distance.
                let filter_by_primary = !self.primary_hashes.is_empty();
                let mut active_paths: HashSet<PathBuf> = HashSet::new();
                for (hash, vec_file_entry) in &all_hashed_images {
                    if vec_file_entry.len() >= 2 && (!filter_by_primary || self.primary_hashes.contains(hash)) {
                        for fe in vec_file_entry {
                            active_paths.insert(fe.path.clone());
                        }
                    }
                }
                if !active_paths.is_empty() {
                    for (hash, vec_file_entry) in &all_hashed_images {
                        for fe in vec_file_entry {
                            if active_paths.contains(&fe.path) {
                                self.insert_group_hash(&fe.path, hash);
                            }
                        }
                    }
                }
                for (hash, vec_file_entry) in all_hashed_images {
                    if vec_file_entry.len() >= 2 && (!filter_by_primary || self.primary_hashes.contains(&hash)) {
                        collected_similar_images.push(vec_file_entry);
                    }
                }
            }
        } else {
            let mut hashes_by_id: Vec<ImHash> = Vec::with_capacity(all_hashed_images.len());
            let mut entries_by_id: Vec<Vec<ImagesEntry>> = Vec::with_capacity(all_hashed_images.len());
            for (hash, entries) in all_hashed_images {
                hashes_by_id.push(hash);
                entries_by_id.push(entries);
            }
            if self.compare_hashes_with_non_zero_tolerance(
                &hashes_by_id,
                &mut entries_by_id,
                &mut collected_similar_images,
                progress_sender,
                stop_flag,
                tolerance,
            ) == WorkContinueStatus::Stop
            {
                return WorkContinueStatus::Stop;
            }
        }

        // Info about hashes is not needed anymore, so we drop this info
        self.similar_vectors = collected_similar_images;
        self.merge_overlapping_groups();
        Self::verify_duplicated_items(&self.similar_vectors);

        // Select the single reference image per group BEFORE deduplicating by size/resolution,
        // otherwise a discarded reference image can evict the only valid non-reference duplicate.
        self.remove_multiple_records_from_reference_folders();
        self.exclude_items_with_same_size();
        self.exclude_items_with_same_resolution();

        if self.common_data.use_reference_folders {
            for (_fe, vector) in &self.similar_referenced_vectors {
                self.information.number_of_duplicates += vector.len();
                self.information.number_of_groups += 1;
            }
        } else {
            for vector in &self.similar_vectors {
                self.information.number_of_duplicates += vector.len() - 1;
                self.information.number_of_groups += 1;
            }
        }

        // Clean unused data to save ram
        self.image_hashes = Default::default();
        self.primary_hashes = Default::default();
        self.primary_hash_by_path = Default::default();
        self.images_to_check = Default::default();

        WorkContinueStatus::Continue
    }

    #[fun_time(message = "exclude_items_with_same_size", level = "debug")]
    fn exclude_items_with_same_size(&mut self) {
        if !self.get_params().exclude_images_with_same_size {
            return;
        }
        if self.common_data.use_reference_folders {
            for (ref_entry, normal_entries) in mem::take(&mut self.similar_referenced_vectors) {
                let mut bt_sizes: BTreeSet<u64> = Default::default();
                bt_sizes.insert(ref_entry.size);
                let kept_normals: Vec<ImagesEntry> = normal_entries
                    .into_iter()
                    .filter(|e| bt_sizes.insert(e.size))
                    .collect();
                if !kept_normals.is_empty() {
                    self.similar_referenced_vectors.push((ref_entry, kept_normals));
                }
            }
        } else {
            for vec_file_entry in mem::take(&mut self.similar_vectors) {
                let mut bt_sizes: BTreeSet<u64> = Default::default();
                let mut vec_values = Vec::new();
                for file_entry in vec_file_entry {
                    if bt_sizes.insert(file_entry.size) {
                        vec_values.push(file_entry);
                    }
                }
                if vec_values.len() > 1 {
                    self.similar_vectors.push(vec_values);
                }
            }
        }
    }

    #[fun_time(message = "exclude_items_with_same_resolution", level = "debug")]
    fn exclude_items_with_same_resolution(&mut self) {
        if !self.get_params().exclude_images_with_same_resolution {
            return;
        }
        if self.common_data.use_reference_folders {
            for (ref_entry, normal_entries) in mem::take(&mut self.similar_referenced_vectors) {
                let mut bt_resolutions: BTreeSet<(u32, u32)> = Default::default();
                bt_resolutions.insert((ref_entry.width, ref_entry.height));
                let kept_normals: Vec<ImagesEntry> = normal_entries
                    .into_iter()
                    .filter(|e| bt_resolutions.insert((e.width, e.height)))
                    .collect();
                if !kept_normals.is_empty() {
                    self.similar_referenced_vectors.push((ref_entry, kept_normals));
                }
            }
        } else {
            for vec_file_entry in mem::take(&mut self.similar_vectors) {
                let mut bt_resolutions: BTreeSet<(u32, u32)> = Default::default();
                let mut vec_values = Vec::new();
                for file_entry in vec_file_entry {
                    if bt_resolutions.insert((file_entry.width, file_entry.height)) {
                        vec_values.push(file_entry);
                    }
                }
                if vec_values.len() > 1 {
                    self.similar_vectors.push(vec_values);
                }
            }
        }
    }

    fn merge_overlapping_groups(&mut self) {
        let groups = mem::take(&mut self.similar_vectors);
        if groups.is_empty() {
            return;
        }

        let mut path_to_id: HashMap<PathBuf, usize> = HashMap::new();
        let mut entries_by_id: Vec<ImagesEntry> = Vec::new();
        let mut group_member_ids: Vec<Vec<usize>> = Vec::with_capacity(groups.len());
        let mut path_group_counts: Vec<usize> = Vec::new();

        for group in &groups {
            let mut ids = Vec::with_capacity(group.len());
            for entry in group {
                let id = if let Some(id) = path_to_id.get(&entry.path).copied() {
                    if let Some(existing_entry) = entries_by_id.get_mut(id) {
                        existing_entry.difference = existing_entry.difference.min(entry.difference);
                    }
                    id
                } else {
                    let id = entries_by_id.len();
                    path_to_id.insert(entry.path.clone(), id);
                    entries_by_id.push(entry.clone());
                    path_group_counts.push(0);
                    id
                };
                if !ids.contains(&id) {
                    ids.push(id);
                    path_group_counts[id] += 1;
                }
            }
            if ids.len() >= 2 {
                group_member_ids.push(ids);
            }
        }

        // Fast path: no overlapping paths across groups (always true when geometric invariance is Off).
        if path_group_counts.iter().all(|&c| c <= 1) {
            self.similar_vectors = group_member_ids
                .into_iter()
                .map(|ids| ids.into_iter().map(|id| entries_by_id[id].clone()).collect())
                .collect();
            return;
        }

        // When no retained hashes exist (e.g. unit tests calling merge_overlapping_groups directly),
        // fall back to unconstrained DSU merge.
        let use_hash_constraint = !self.group_hashes.is_empty();
        let tolerance = self.get_params().max_difference;
        let max_merge_dist = tolerance;

        let dist_between = |a_id: usize, b_id: usize| -> Option<u32> {
            let a_hashes = self.group_hashes.get(&entries_by_id[a_id].path)?;
            let b_hashes = self.group_hashes.get(&entries_by_id[b_id].path)?;
            Some(super::min_symmetric_hash_distance(a_hashes, b_hashes))
        };

        let num_groups = group_member_ids.len();
        let mut dsu = DisjointSet::new(num_groups);
        let mut cluster_members: Vec<Vec<usize>> = group_member_ids.clone();
        let mut cluster_anchors: Vec<usize> = group_member_ids.iter().map(|ids| ids[0]).collect();

        // Build list of groups touching each overlapping path.
        let mut path_to_groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for (gi, ids) in group_member_ids.iter().enumerate() {
            for &pid in ids {
                if path_group_counts[pid] >= 2 {
                    path_to_groups.entry(pid).or_default().push(gi);
                }
            }
        }

        let mut bridge_pairs: Vec<(usize, usize)> = Vec::new();
        for g_list in path_to_groups.values() {
            for i in 0..g_list.len() {
                for j in (i + 1)..g_list.len() {
                    let (a, b) = (g_list[i], g_list[j]);
                    bridge_pairs.push(if a < b { (a, b) } else { (b, a) });
                }
            }
        }
        bridge_pairs.sort_unstable();
        bridge_pairs.dedup();

        for (ga, gb) in bridge_pairs {
            let (Some(ra), Some(rb)) = (dsu.find(ga), dsu.find(gb)) else {
                continue;
            };
            if ra == rb {
                continue;
            }
            let (keep, merge_in) = if cluster_members[ra].len() >= cluster_members[rb].len() {
                (ra, rb)
            } else {
                (rb, ra)
            };
            if use_hash_constraint {
                let anchor = cluster_anchors[keep];
                let can_merge = cluster_members[merge_in]
                    .iter()
                    .all(|&mid| mid == anchor || dist_between(anchor, mid).is_some_and(|d| d <= max_merge_dist));
                if !can_merge {
                    continue;
                }
            }
            if let Some(parent_slot) = dsu.parent.get_mut(merge_in) {
                *parent_slot = keep;
            }
            let incoming = mem::take(&mut cluster_members[merge_in]);
            if cluster_members[keep].len().saturating_add(incoming.len()) > 32 {
                let mut seen: HashSet<usize> = cluster_members[keep].iter().copied().collect();
                for mid in incoming {
                    if seen.insert(mid) {
                        cluster_members[keep].push(mid);
                    }
                }
            } else {
                for mid in incoming {
                    if !cluster_members[keep].contains(&mid) {
                        cluster_members[keep].push(mid);
                    }
                }
            }
        }

        // Collect surviving non-empty clusters.
        let mut final_clusters: Vec<(usize, Vec<usize>)> = Vec::new();
        for gi in 0..num_groups {
            let members = mem::take(&mut cluster_members[gi]);
            if !members.is_empty() {
                final_clusters.push((cluster_anchors[gi], members));
            }
        }

        // If any merge was refused due to chain-drift protection, assign each shared path to
        // exactly one cluster (closest to its anchor) so no path appears in multiple groups.
        let mut assigned_cluster: HashMap<usize, (usize, u32)> = HashMap::new();
        for (ci, &(anchor, ref members)) in final_clusters.iter().enumerate() {
            let cluster_len = members.len();
            for &pid in members {
                let dist = if pid == anchor {
                    0
                } else {
                    dist_between(anchor, pid).unwrap_or(entries_by_id[pid].difference)
                };
                match assigned_cluster.get(&pid) {
                    None => {
                        assigned_cluster.insert(pid, (ci, dist));
                    }
                    Some(&(prev_ci, prev_dist)) => {
                        let prev_len = final_clusters[prev_ci].1.len();
                        if dist < prev_dist || (dist == prev_dist && cluster_len > prev_len) {
                            assigned_cluster.insert(pid, (ci, dist));
                        }
                    }
                }
            }
        }

        let mut result_groups: Vec<Vec<ImagesEntry>> = Vec::with_capacity(final_clusters.len());
        for (ci, (anchor, members)) in final_clusters.into_iter().enumerate() {
            let surviving_pids: Vec<usize> = members
                .into_iter()
                .filter(|&pid| assigned_cluster.get(&pid).is_some_and(|&(owner, _)| owner == ci))
                .collect();
            if surviving_pids.len() < 2 {
                continue;
            }

            // If the original anchor was reassigned to another cluster after refusing a merge,
            // pick a new deterministic anchor from the surviving members (preferring reference
            // entries when enabled, then maximizing in-range member count and minimizing
            // max/sum in-range distance) and drop any outlier exceeding `max_merge_dist`.
            let effective_anchor = if !use_hash_constraint || surviving_pids.contains(&anchor) {
                anchor
            } else {
                let ref_candidates: Vec<usize> = if self.common_data.use_reference_folders {
                    surviving_pids
                        .iter()
                        .copied()
                        .filter(|&pid| self.common_data.directories.is_in_referenced_directory(&entries_by_id[pid].path))
                        .collect()
                } else {
                    Vec::new()
                };
                let candidates: &[usize] = if ref_candidates.is_empty() {
                    &surviving_pids
                } else {
                    &ref_candidates
                };
                let Some(&first_pid) = candidates.first() else {
                    continue;
                };
                let mut best_pid = first_pid;
                let mut best_score = (0usize, std::cmp::Reverse(u32::MAX), std::cmp::Reverse(u64::MAX));
                for &cand in candidates {
                    let mut in_range_count = 0usize;
                    let mut max_in_range = 0u32;
                    let mut sum_in_range = 0u64;
                    for &m in &surviving_pids {
                        if m == cand {
                            continue;
                        }
                        if let Some(d) = dist_between(cand, m)
                            && d <= max_merge_dist
                        {
                            in_range_count += 1;
                            max_in_range = max_in_range.max(d);
                            sum_in_range = sum_in_range.saturating_add(u64::from(d));
                        }
                    }
                    let score = (in_range_count, std::cmp::Reverse(max_in_range), std::cmp::Reverse(sum_in_range));
                    if score > best_score
                        || (score == best_score && entries_by_id[cand].path < entries_by_id[best_pid].path)
                    {
                        best_score = score;
                        best_pid = cand;
                    }
                }
                best_pid
            };

            let mut out: Vec<ImagesEntry> = Vec::with_capacity(surviving_pids.len());
            if let Some(anchor_entry) = entries_by_id.get(effective_anchor)
                && surviving_pids.contains(&effective_anchor)
            {
                let mut ae = anchor_entry.clone();
                if use_hash_constraint {
                    ae.difference = 0;
                }
                out.push(ae);
            }
            for pid in surviving_pids {
                if pid == effective_anchor {
                    continue;
                }
                let Some(base_entry) = entries_by_id.get(pid) else {
                    continue;
                };
                let mut entry = base_entry.clone();
                if use_hash_constraint {
                    let dist = dist_between(effective_anchor, pid).unwrap_or(u32::MAX);
                    if dist > max_merge_dist {
                        continue;
                    }
                    entry.difference = dist;
                }
                out.push(entry);
            }
            if out.len() > 1 {
                result_groups.push(out);
            }
        }

        self.similar_vectors = result_groups;
    }

    #[fun_time(message = "remove_multiple_records_from_reference_folders", level = "debug")]
    fn remove_multiple_records_from_reference_folders(&mut self) {
        if !self.common_data.use_reference_folders {
            return;
        }
        let filtered = self.common_data.directories.filter_reference_folders_by(
            mem::take(&mut self.similar_vectors),
            |a, b| {
                let res_a = u64::from(a.width) * u64::from(a.height);
                let res_b = u64::from(b.width) * u64::from(b.height);
                a.difference
                    .cmp(&b.difference)
                    .then_with(|| res_b.cmp(&res_a))
                    .then_with(|| b.size.cmp(&a.size))
                    .then_with(|| a.path.cmp(&b.path))
            },
        );
        let max_diff = self.params.max_difference;
        let use_hashes = !self.group_hashes.is_empty();
        let mut results = Vec::with_capacity(filtered.len());
        for (mut ref_entry, mut normal_entries) in filtered {
            ref_entry.difference = 0;
            if use_hashes && let Some(ref_hashes) = self.group_hashes.get(&ref_entry.path) {
                normal_entries.retain_mut(|entry| {
                    if let Some(norm_hashes) = self.group_hashes.get(&entry.path) {
                        let dist = super::min_symmetric_hash_distance(ref_hashes, norm_hashes);
                        entry.difference = dist;
                        dist <= max_diff
                    } else {
                        true
                    }
                });
            }
            if !normal_entries.is_empty() {
                results.push((ref_entry, normal_entries));
            }
        }
        self.similar_referenced_vectors = results;
    }

    pub(crate) fn verify_duplicated_items(similar_vectors: &[Vec<ImagesEntry>]) {
        if !cfg!(debug_assertions) {
            return;
        }

        let mut all_paths: IndexSet<String> = Default::default();
        let mut found = false;

        for vec_file_entry in similar_vectors {
            if vec_file_entry.is_empty() {
                error!("Found Invalid entries - empty group");
                found = true;
                continue;
            }

            if vec_file_entry.len() == 1 {
                error!("Found singleton group {vec_file_entry:?}");
                found = true;
                continue;
            }

            let mut group_paths: IndexSet<String> = Default::default();
            for entry in vec_file_entry {
                let path_str = entry.path.to_string_lossy().to_string();

                if path_str.is_empty() {
                    error!("Found Invalid entries - entry with empty path in group");
                    found = true;
                    continue;
                }

                if !group_paths.insert(path_str.clone()) {
                    error!("Duplicated path within same group: {path_str}");
                    found = true;
                }

                if !all_paths.insert(path_str.clone()) {
                    error!("Path appears in multiple groups: {path_str}");
                    found = true;
                }
            }
        }

        assert!(
            !found,
            "Found Invalid entries - invariant violations detected - check error log above"
        );
    }
}

struct DisjointSet {
    parent: Vec<usize>,
}

impl DisjointSet {
    fn new(size: usize) -> Self {
        Self {
            parent: (0..size).collect(),
        }
    }

    fn find(&mut self, x: usize) -> Option<usize> {
        let mut root = x;
        loop {
            let parent = self.parent.get(root).copied()?;
            if parent == root {
                break;
            }
            root = parent;
        }

        let mut current = x;
        while current != root {
            let parent = self.parent.get(current).copied()?;
            *self.parent.get_mut(current)? = root;
            current = parent;
        }

        Some(root)
    }
}

#[expect(clippy::indexing_slicing)] // Because hash size is validated before
pub fn get_string_from_similarity(similarity: u32, hash_size: u8) -> String {
    let index_preset = match hash_size {
        8 => 0,
        16 => 1,
        32 => 2,
        64 => 3,
        _ => panic!("Invalid hash size {hash_size} (caller is responsible for validating this)"),
    };

    if similarity == 0 {
        flc!("core_similarity_original")
    } else if similarity <= SIMILAR_VALUES[index_preset][0] {
        flc!("core_similarity_very_high")
    } else if similarity <= SIMILAR_VALUES[index_preset][1] {
        flc!("core_similarity_high")
    } else if similarity <= SIMILAR_VALUES[index_preset][2] {
        flc!("core_similarity_medium")
    } else if similarity <= SIMILAR_VALUES[index_preset][3] {
        flc!("core_similarity_small")
    } else if similarity <= SIMILAR_VALUES[index_preset][4] {
        flc!("core_similarity_very_small")
    } else {
        flc!("core_similarity_minimal")
    }
}

#[expect(clippy::indexing_slicing)] // Because hash size is validated before
pub fn return_similarity_from_similarity_preset(similarity_preset: SimilarityPreset, hash_size: u8) -> u32 {
    let index_preset = match hash_size {
        8 => 0,
        16 => 1,
        32 => 2,
        64 => 3,
        _ => panic!("Invalid hash size {hash_size} (caller is responsible for validating this)"),
    };
    match similarity_preset {
        SimilarityPreset::Original => 0,
        SimilarityPreset::VeryHigh => SIMILAR_VALUES[index_preset][0],
        SimilarityPreset::High => SIMILAR_VALUES[index_preset][1],
        SimilarityPreset::Medium => SIMILAR_VALUES[index_preset][2],
        SimilarityPreset::Small => SIMILAR_VALUES[index_preset][3],
        SimilarityPreset::VerySmall => SIMILAR_VALUES[index_preset][4],
        SimilarityPreset::Minimal => SIMILAR_VALUES[index_preset][5],
        SimilarityPreset::None => panic!("Invalid similarity preset None (caller is responsible for validating this)"),
    }
}

pub(crate) fn convert_filters_to_string(image_filter: FilterType) -> String {
    match image_filter {
        FilterType::Lanczos3 => "Lanczos3",
        FilterType::Nearest => "Nearest",
        FilterType::Triangle => "Triangle",
        FilterType::Gaussian => "Gaussian",
        FilterType::CatmullRom => "CatmullRom",
    }
    .to_string()
}

pub(crate) fn convert_algorithm_to_string(hash_alg: HashAlg) -> String {
    match hash_alg {
        HashAlg::Mean => "Mean",
        HashAlg::Gradient => "Gradient",
        HashAlg::Blockhash => "Blockhash",
        HashAlg::VertGradient => "VertGradient",
        HashAlg::DoubleGradient => "DoubleGradient",
        HashAlg::Median => "Median",
    }
    .to_string()
}

// Verifies internal invariants on the parent/similarity tables in debug/test builds:
//   - no hash ID is both an active parent and a child
//   - no file path appears under more than one parent group, nor in both tables
//
// Only valid when geometric invariance is `Off`. With geometric invariance enabled a single
// image contributes multiple hashes (flips/rotations), so the same file path legitimately appears
// under several hashes/groups - the invariant does not hold and the check would false-positive.
fn check_for_duplicated_things_by_id(
    geometric_invariance: GeometricInvariance,
    parent_children_count: &[u32],
    child_of: &[(u32, u32)],
    entries_by_id: &[Vec<ImagesEntry>],
    phase: &str,
) {
    if !cfg!(debug_assertions) || geometric_invariance != GeometricInvariance::Off {
        return;
    }

    let mut found_broken_thing = false;
    let mut seen_ids = vec![false; entries_by_id.len()];
    let mut seen_names: IndexSet<String> = Default::default();

    for (id, &number_of_children) in parent_children_count.iter().enumerate() {
        if number_of_children != NOT_IN_PARENTS && number_of_children > 0 {
            if let Some(seen) = seen_ids.get_mut(id) {
                *seen = true;
            }
            if let Some(entries) = entries_by_id.get(id) {
                for entry in entries {
                    let name = entry.path.to_string_lossy().to_string();
                    if !seen_names.insert(name.clone()) {
                        error!("[{phase}] file path appears in more than one parent group: {name:?}");
                        found_broken_thing = true;
                    }
                }
            }
        }
    }

    for (id, &(parent_id, _)) in child_of.iter().enumerate() {
        if parent_id == NO_PARENT {
            continue;
        }
        if seen_ids.get(id).copied().unwrap_or(false) {
            error!(
                "[{phase}] hash ID {id} appears as both parent and child; images: {:?}",
                entries_by_id.get(id)
            );
            found_broken_thing = true;
        }
        if let Some(entries) = entries_by_id.get(id) {
            for entry in entries {
                let name = entry.path.to_string_lossy().to_string();
                if !seen_names.insert(name.clone()) {
                    error!("[{phase}] file path appears under both a parent group and the similarity map: {name:?}");
                    found_broken_thing = true;
                }
            }
        }
    }

    assert!(!found_broken_thing);
}

pub fn get_similar_images_cache_file(
    hash_size: u8,
    hash_alg: HashAlg,
    image_filter: FilterType,
    geometric_invariance: GeometricInvariance,
) -> String {
    get_similar_images_cache_file_with_dct(hash_size, hash_alg, image_filter, geometric_invariance, false)
}

pub fn get_similar_images_cache_file_with_dct(
    hash_size: u8,
    hash_alg: HashAlg,
    image_filter: FilterType,
    geometric_invariance: GeometricInvariance,
    use_dct: bool,
) -> String {
    let dct_suffix = if use_dct { "_dct" } else { "" };
    format!(
        "cache_similar_images_{hash_size}_{}{dct_suffix}_{}_{}_{}.bin",
        convert_algorithm_to_string(hash_alg),
        convert_filters_to_string(image_filter),
        geometric_invariance.as_cache_tag(),
        CACHE_IMAGE_VERSION,
    )
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use image_hasher::{FilterType, HashAlg};
    use indexmap::IndexMap;
    use rand::RngExt;

    use super::*;
    use crate::{
        common::{bk_tree::BKTree, tool_data::CommonData},
        tools::similar_images::{
            GeometricInvariance, Hamming, ImHash, ImagesEntry, SimilarImages, SimilarImagesParameters,
        },
    };

    fn get_default_parameters() -> SimilarImagesParameters {
        SimilarImagesParameters {
            hash_alg: HashAlg::Gradient,
            hash_size: 8,
            max_difference: 0,
            image_filter: FilterType::Lanczos3,
            exclude_images_with_same_size: false,
            exclude_images_with_same_resolution: false,
            geometric_invariance: GeometricInvariance::Off,
            use_dct: false,
        }
    }

    #[test]
    #[ignore = "Fuzzer tests"]
    fn test_fuzzer_basic() {
        let mut rng = rand::rng();

        for _ in 0..200 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = rng.random::<u32>() % 40;
            let mut similar_images = SimilarImages::new(parameters);

            let count = rng.random::<u32>() % 2000;
            for i in 0..count {
                let mut entry = vec![1u8; 8];
                for byte in entry.iter_mut().skip(1) {
                    if rng.random::<bool>() {
                        *byte = rng.random::<u8>();
                    }
                }
                add_hashes(
                    &mut similar_images.image_hashes,
                    vec![create_random_file_entry(entry, &format!("file_{i}.txt"))],
                );
            }

            similar_images.find_similar_hashes(&Arc::default(), None);
            SimilarImages::verify_duplicated_items(&similar_images.similar_vectors);
        }
    }

    #[test]
    #[ignore = "Fuzzer tests"]
    fn test_fuzzer_large() {
        let mut rng = rand::rng();

        for _ in 0..20 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = rng.random::<u32>() % 20;
            let mut similar_images = SimilarImages::new(parameters);

            let count = 1000 + rng.random::<u32>() % 4000;
            for i in 0..count {
                let hash: Vec<u8> = (0..8).map(|_| rng.random::<u8>()).collect();
                add_hashes(
                    &mut similar_images.image_hashes,
                    vec![create_random_file_entry(hash, &format!("large_{i}.jpg"))],
                );
            }

            similar_images.find_similar_hashes(&Arc::default(), None);
        }
    }

    #[test]
    #[ignore = "Fuzzer tests"]
    fn test_fuzzer_tolerance_zero_invariant() {
        let mut rng = rand::rng();

        for _ in 0..200 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 0;
            let mut similar_images = SimilarImages::new(parameters);

            let count = rng.random::<u32>() % 500;
            for i in 0..count {
                let hash = vec![rng.random::<u8>() % 4, 0, 0, 0, 0, 0, 0, 0];
                add_hashes(
                    &mut similar_images.image_hashes,
                    vec![create_random_file_entry(hash, &format!("t0_{i}.jpg"))],
                );
            }

            similar_images.find_similar_hashes(&Arc::default(), None);

            for group in similar_images.get_similar_images() {
                let first_hash = &group[0].hashes;
                for entry in group {
                    assert_eq!(
                        &entry.hashes, first_hash,
                        "tolerance-0 group contains entries with different hashes"
                    );
                }
                assert!(group.len() >= 2, "group must have at least 2 entries");
            }
        }
    }

    #[test]
    #[ignore = "Fuzzer tests"]
    fn test_fuzzer_reference_folders_invariant() {
        let mut rng = rand::rng();
        let ref_dir = PathBuf::from("/ref/");
        let non_ref_dir = PathBuf::from("/other/");

        for _ in 0..200 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 5 + rng.random::<u32>() % 10;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            similar_images.common_data.directories.reference_directories = vec![ref_dir.clone()];

            let count = rng.random::<u32>() % 300;
            for i in 0..count {
                let hash: Vec<u8> = (0..8).map(|_| rng.random::<u8>() % 8).collect();
                let dir = if rng.random::<bool>() { &ref_dir } else { &non_ref_dir };
                let path = dir.join(format!("img_{i}.jpg")).to_string_lossy().into_owned();
                add_hashes(
                    &mut similar_images.image_hashes,
                    vec![create_random_file_entry(hash, &path)],
                );
            }

            similar_images.find_similar_hashes(&Arc::default(), None);

            for (master, similars) in similar_images.get_similar_images_referenced() {
                assert!(
                    master.path.starts_with(&ref_dir),
                    "master {:?} is not in reference dir",
                    master.path
                );
                for s in similars {
                    assert!(
                        !s.path.starts_with(&ref_dir),
                        "similar {:?} must not be in reference dir",
                        s.path
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "Fuzzer tests"]
    fn test_fuzzer_determinism() {
        let mut rng = rand::rng();

        for _ in 0..50 {
            let tolerance = rng.random::<u32>() % 15;
            let count = rng.random::<u32>() % 300;

            let entries: Vec<ImagesEntry> = (0..count)
                .map(|i| {
                    let hash: Vec<u8> = (0..8).map(|_| rng.random::<u8>() % 16).collect();
                    create_random_file_entry(hash, &format!("det_{i}.jpg"))
                })
                .collect();

            let run_once = |entries: &[ImagesEntry]| {
                let mut parameters = get_default_parameters();
                parameters.max_difference = tolerance;
                let mut si = SimilarImages::new(parameters);
                for e in entries {
                    add_hashes(&mut si.image_hashes, vec![e.clone()]);
                }
                si.find_similar_hashes(&Arc::default(), None);
                let mut paths: Vec<Vec<String>> = si
                    .get_similar_images()
                    .iter()
                    .map(|g| {
                        let mut v: Vec<String> = g.iter().map(|e| e.path.to_string_lossy().into_owned()).collect();
                        v.sort();
                        v
                    })
                    .collect();
                paths.sort();
                paths
            };

            let result_a = run_once(&entries);
            let result_b = run_once(&entries);
            assert_eq!(
                result_a, result_b,
                "non-deterministic output for tolerance={tolerance} count={count}"
            );
        }
    }

    #[test]
    #[ignore = "Fuzzer tests"]
    fn test_fuzzer_no_false_negatives_tolerance_zero() {
        let mut rng = rand::rng();

        for _ in 0..200 {
            let hash: Vec<u8> = (0..8).map(|_| rng.random::<u8>()).collect();
            let fe1 = create_random_file_entry(hash.clone(), "a.jpg");
            let fe2 = create_random_file_entry(hash, "b.jpg");

            let mut parameters = get_default_parameters();
            parameters.max_difference = 0;
            let mut si = SimilarImages::new(parameters);
            add_hashes(&mut si.image_hashes, vec![fe1, fe2]);
            si.find_similar_hashes(&Arc::default(), None);

            let groups = si.get_similar_images();
            assert_eq!(groups.len(), 1, "identical hashes must produce exactly one group");
            assert_eq!(groups[0].len(), 2);
        }
    }

    #[test]
    fn test_compare_no_images() {
        use crate::common::traits::Search;
        for _ in 0..100 {
            let mut similar_images = SimilarImages::new(get_default_parameters());
            similar_images.search(&Arc::default(), None);
            assert_eq!(similar_images.get_similar_images().len(), 0);
        }
    }

    #[test]
    fn test_compare_tolerance_0_normal_mode() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 0;
            let mut similar_images = SimilarImages::new(parameters);

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "bcd.txt");
            let fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 2], "cde.txt");
            let fe4 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 2], "rrt.txt");
            let fe5 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 2], "bld.txt");

            add_hashes(
                &mut similar_images.image_hashes,
                vec![fe1.clone(), fe2.clone(), fe3.clone(), fe4.clone(), fe5.clone()],
            );

            similar_images.find_similar_hashes(&Arc::default(), None);
            assert_eq!(similar_images.get_similar_images().len(), 2);
            let first_group = similar_images.get_similar_images()[0]
                .iter()
                .map(|e| &e.path)
                .collect::<Vec<_>>();
            let second_group = similar_images.get_similar_images()[1]
                .iter()
                .map(|e| &e.path)
                .collect::<Vec<_>>();
            // Initial order is not guaranteed, so we need to check both options
            if first_group.contains(&&fe1.path) {
                assert_eq!(first_group, vec![&fe1.path, &fe2.path]);
                assert_eq!(second_group, vec![&fe3.path, &fe4.path, &fe5.path]);
            } else {
                assert_eq!(first_group, vec![&fe3.path, &fe4.path, &fe5.path]);
                assert_eq!(second_group, vec![&fe1.path, &fe2.path]);
            }
        }
    }

    #[test]
    fn test_merge_overlapping_groups_merges_transitive_matches_and_keeps_min_difference() {
        let mut similar_images = SimilarImages::new(get_default_parameters());

        let mut fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "abc.txt");
        let mut fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 2], "bcd.txt");
        let mut fe2_again = fe2.clone();
        let mut fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 3], "cde.txt");
        fe1.difference = 0;
        fe2.difference = 7;
        fe2_again.difference = 3;
        fe3.difference = 4;

        similar_images.similar_vectors = vec![vec![fe1, fe2], vec![fe2_again, fe3]];

        similar_images.merge_overlapping_groups();

        assert_eq!(similar_images.similar_vectors.len(), 1);
        assert_eq!(similar_images.similar_vectors[0].len(), 3);

        let mut paths = similar_images.similar_vectors[0]
            .iter()
            .map(|entry| entry.path.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(paths, vec!["abc.txt", "bcd.txt", "cde.txt"]);

        let bcd = similar_images.similar_vectors[0]
            .iter()
            .find(|entry| entry.path.as_path() == Path::new("bcd.txt"))
            .expect("bcd.txt should be present in merged group");
        assert_eq!(bcd.difference, 3);
    }

    #[test]
    fn test_verify_duplicated_items_accepts_valid_merged_overlaps() {
        let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "abc.txt");
        let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 2], "bcd.txt");

        SimilarImages::verify_duplicated_items(&[vec![fe1, fe2]]);
    }

    #[test]
    #[should_panic(expected = "Found Invalid entries")]
    fn test_verify_duplicated_items_rejects_duplicate_result_paths() {
        let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "abc.txt");
        let fe1_again = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 2], "abc.txt");

        SimilarImages::verify_duplicated_items(&[vec![fe1], vec![fe1_again]]);
    }

    #[test]
    fn test_normal_mode_merges_two_multi_image_groups() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 1;
        let mut similar_images = SimilarImages::new(parameters);

        // Group A shares hash H_A; Group B shares hash H_B with Hamming(H_A, H_B) == 1.
        let h_a = vec![1u8, 2, 3, 4, 5, 6, 7, 0b0000_0000];
        let h_b = vec![1u8, 2, 3, 4, 5, 6, 7, 0b0000_0001];

        add_hashes(
            &mut similar_images.image_hashes,
            vec![
                create_random_file_entry(h_a.clone(), "a1.jpg"),
                create_random_file_entry(h_a, "a2.jpg"),
                create_random_file_entry(h_b.clone(), "b1.jpg"),
                create_random_file_entry(h_b, "b2.jpg"),
            ],
        );

        similar_images.find_similar_hashes(&Arc::default(), None);
        let groups = similar_images.get_similar_images();
        SimilarImages::verify_duplicated_items(groups);
        assert_eq!(groups.len(), 1, "two multi-image groups within tolerance must merge");
        assert_eq!(groups[0].len(), 4);
    }

    #[test]
    fn test_primary_hashes_only_indexed_when_geometric_invariance_enabled() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 2;
        parameters.geometric_invariance = GeometricInvariance::MirrorFlipRotate90;
        let mut similar_images = SimilarImages::new(parameters);

        let mut e_a = create_random_file_entry(vec![], "a.jpg");
        let h_a_primary = vec![0xAA, 0x55, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        let h_a_rot90 = vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        e_a.hashes = vec![h_a_primary.clone(), h_a_rot90.clone()];
        similar_images.add_hashes_to_map(e_a);

        let mut e_b = create_random_file_entry(vec![], "b.jpg");
        // Within Hamming distance 1 of h_a_rot90 (simulating B being a slightly modified rotated copy of A).
        let h_b_primary = vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x89];
        e_b.hashes = vec![h_b_primary.clone()];
        similar_images.add_hashes_to_map(e_b);

        assert!(similar_images.primary_hashes.contains(&h_a_primary));
        assert!(similar_images.primary_hashes.contains(&h_b_primary));
        assert!(!similar_images.primary_hashes.contains(&h_a_rot90));

        let hashes_by_id: Vec<ImHash> = similar_images.image_hashes.keys().cloned().collect();
        let entries_by_id: Vec<Vec<ImagesEntry>> = similar_images.image_hashes.values().cloned().collect();
        let (base_ids, indexed_ids, _) = similar_images.split_hashes_by_id(&hashes_by_id, &entries_by_id, 2);
        assert_eq!(base_ids.len(), 3);
        assert_eq!(indexed_ids.len(), 2, "only primary hashes should enter search index");

        similar_images.find_similar_hashes(&Arc::default(), None);
        let groups = similar_images.get_similar_images();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 2);
    }

    #[test]
    fn test_merge_overlapping_groups_blocks_chain_drift() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 4;
        parameters.geometric_invariance = GeometricInvariance::MirrorFlipRotate90;
        let mut similar_images = SimilarImages::new(parameters);

        let h_a = vec![0b0000_0000, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00];
        let h_b = vec![0b0000_0111, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00]; // d(A,B)=3
        let h_c = vec![0b0011_1111, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00]; // d(B,C)=3, d(A,C)=6
        let h_d = vec![0b0011_1111, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0b0000_0111]; // d(C,D)=3, d(A,D)=9

        let fe_a = create_random_file_entry(h_a.clone(), "a.jpg");
        let fe_b = create_random_file_entry(h_b.clone(), "b.jpg");
        let fe_c = create_random_file_entry(h_c.clone(), "c.jpg");
        let fe_d = create_random_file_entry(h_d.clone(), "d.jpg");

        similar_images.group_hashes.insert(PathBuf::from("a.jpg"), vec![h_a]);
        similar_images.group_hashes.insert(PathBuf::from("b.jpg"), vec![h_b]);
        similar_images.group_hashes.insert(PathBuf::from("c.jpg"), vec![h_c]);
        similar_images.group_hashes.insert(PathBuf::from("d.jpg"), vec![h_d]);

        similar_images.similar_vectors = vec![
            vec![fe_a, fe_b.clone()],
            vec![fe_b, fe_c.clone()],
            vec![fe_c, fe_d],
        ];

        similar_images.merge_overlapping_groups();
        let groups = similar_images.get_similar_images();
        SimilarImages::verify_duplicated_items(groups);
        // max_merge_dist = 4 + 2 = 6; D has distance 9 from A so chain must be broken.
        assert!(
            groups.iter().all(|g| g.len() < 4),
            "chain A~B~C~D must not collapse into a single group: {groups:?}"
        );
    }

    #[test]
    fn test_low_entropy_hash_filtered_at_medium_tolerance() {
        let dark1 = vec![0u8, 0, 0, 0, 0, 0, 0, 0b0000_0001]; // popcount = 1
        let dark2 = vec![0u8, 0, 0, 0, 0, 0, 0, 0b0000_0010]; // popcount = 1, dist = 2
        assert!(SimilarImages::is_hash_low_entropy_for_tolerance(&dark1, 4));
        assert!(!SimilarImages::is_hash_low_entropy_for_tolerance(&dark1, 2));

        let mut parameters = get_default_parameters();
        parameters.max_difference = 4;
        let mut similar_images = SimilarImages::new(parameters);
        add_hashes(
            &mut similar_images.image_hashes,
            vec![
                create_random_file_entry(dark1, "dark1.jpg"),
                create_random_file_entry(dark2, "dark2.jpg"),
            ],
        );
        similar_images.find_similar_hashes(&Arc::default(), None);
        assert!(
            similar_images.get_similar_images().is_empty(),
            "low-entropy dark hashes must not fuzzily cluster at Medium tolerance"
        );
    }

    #[test]
    fn test_get_string_from_similarity_does_not_panic_above_preset_max() {
        for hash_size in [8u8, 16, 32, 64] {
            let max_val = return_similarity_from_similarity_preset(SimilarityPreset::Minimal, hash_size);
            let at_max = get_string_from_similarity(max_val, hash_size);
            let above_max = get_string_from_similarity(max_val.saturating_add(16), hash_size);
            assert_eq!(above_max, at_max);
        }
    }

    #[test]
    fn test_merge_overlapping_groups_keeps_difference_within_tolerance() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 4;
        parameters.geometric_invariance = GeometricInvariance::MirrorFlipRotate90;
        let mut similar_images = SimilarImages::new(parameters);

        let h_a = vec![0b0000_0000, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00];
        let h_b = vec![0b0000_0111, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00]; // d(A,B)=3
        let h_c = vec![0b0011_1111, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00]; // d(B,C)=3, d(A,C)=6 > 4

        let fe_a = create_random_file_entry(h_a.clone(), "a.jpg");
        let fe_b = create_random_file_entry(h_b.clone(), "b.jpg");
        let fe_c = create_random_file_entry(h_c.clone(), "c.jpg");

        similar_images.group_hashes.insert(PathBuf::from("a.jpg"), vec![h_a]);
        similar_images.group_hashes.insert(PathBuf::from("b.jpg"), vec![h_b]);
        similar_images.group_hashes.insert(PathBuf::from("c.jpg"), vec![h_c]);

        similar_images.similar_vectors = vec![vec![fe_a, fe_b.clone()], vec![fe_b, fe_c]];
        similar_images.merge_overlapping_groups();

        for group in similar_images.get_similar_images() {
            for entry in group {
                assert!(
                    entry.difference <= 4,
                    "merged difference {} exceeded tolerance 4",
                    entry.difference
                );
            }
        }
    }

    #[test]
    fn test_geometric_group_hashes_retains_inactive_orientations_and_true_primary() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 2;
        parameters.geometric_invariance = GeometricInvariance::MirrorFlipRotate90;
        let mut similar_images = SimilarImages::new(parameters);

        let h_a0 = vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let h_a_rot = vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x11, 0x22];
        let h_b0 = vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x11, 0x22]; // equals h_a_rot
        let h_b_inv = vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x81]; // dist 1 from h_a0 (inactive)
        let h_c0 = vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x82]; // dist 1 from h_a0, dist 2 from h_b_inv

        let mut e_a = create_random_file_entry(vec![], "a.jpg");
        e_a.hashes = vec![h_a0.clone(), h_a_rot];
        let mut e_b = create_random_file_entry(vec![], "b.jpg");
        e_b.hashes = vec![h_b0.clone(), h_b_inv.clone()];
        let mut e_c = create_random_file_entry(vec![], "c.jpg");
        e_c.hashes = vec![h_c0.clone()];

        similar_images.add_hashes_to_map(e_a);
        similar_images.add_hashes_to_map(e_b);
        similar_images.add_hashes_to_map(e_c);

        similar_images.find_similar_hashes(&Arc::default(), None);

        let a_hashes = similar_images
            .group_hashes
            .get(Path::new("a.jpg"))
            .expect("a.jpg hashes retained");
        let b_hashes = similar_images
            .group_hashes
            .get(Path::new("b.jpg"))
            .expect("b.jpg hashes retained");
        assert_eq!(a_hashes.first(), Some(&h_a0), "a.jpg true primary must be at index 0");
        assert_eq!(b_hashes.first(), Some(&h_b0), "b.jpg true primary must be at index 0");
        assert!(
            b_hashes.contains(&h_b_inv),
            "inactive orientation hash h_b_inv must be retained for anchor recomputation"
        );

        let anchor_b = create_random_file_entry(vec![], "b.jpg");
        let mut others = vec![create_random_file_entry(vec![], "c.jpg")];
        similar_images.recompute_difference_from_anchor(&anchor_b, &mut others);
        assert_eq!(
            others[0].difference, 2,
            "recompute from b.jpg must use retained h_b_inv to match h_c0"
        );
    }

    #[test]
    fn test_geometric_single_non_primary_hash_matches_multi_image_group() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 2;
        parameters.geometric_invariance = GeometricInvariance::MirrorFlipRotate90;
        let mut similar_images = SimilarImages::new(parameters);

        let h_g0 = vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x80];
        let h_g1_rot = vec![0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32, 0x10];
        let h_g2_rot = vec![0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF];
        let h_x0 = vec![0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22];
        let h_x_rot = vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x81]; // dist 1 from h_g0

        let mut g1 = create_random_file_entry(vec![], "g1.jpg");
        g1.hashes = vec![h_g0.clone(), h_g1_rot];
        let mut g2 = create_random_file_entry(vec![], "g2.jpg");
        g2.hashes = vec![h_g0, h_g2_rot];
        let mut x = create_random_file_entry(vec![], "x.jpg");
        x.hashes = vec![h_x0, h_x_rot];

        similar_images.add_hashes_to_map(g1);
        similar_images.add_hashes_to_map(g2);
        similar_images.add_hashes_to_map(x);

        similar_images.find_similar_hashes(&Arc::default(), None);
        let groups = similar_images.get_similar_images();
        SimilarImages::verify_duplicated_items(groups);
        assert_eq!(groups.len(), 1, "single image X must join multi-image group G");
        assert_eq!(groups[0].len(), 3);
    }

    #[test]
    fn test_is_samples_low_entropy_detects_noisy_flat_and_keeps_textured() {
        // Noisy dark image (values 0..=4) -> low entropy even when Median+DCT hash is balanced.
        let noisy_dark: Vec<u8> = (0..(64 * 64 * 3))
            .map(|i| ((i * 37) % 5) as u8)
            .collect();
        assert!(SimilarImages::is_samples_low_entropy(&noisy_dark, 3));

        // Dark-mode screenshot with a small fraction of white text pixels -> NOT low entropy.
        let mut dark_with_text = vec![18u8; 64 * 64];
        for px in dark_with_text.iter_mut().take(120) {
            *px = 235;
        }
        assert!(!SimilarImages::is_samples_low_entropy(&dark_with_text, 1));

        // Entry-level low-entropy flag blocks fuzzy match at Medium+ even with balanced popcount.
        let balanced1 = vec![0xAAu8; 8]; // popcount = 32
        let balanced2 = vec![0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAB]; // popcount = 33, dist = 1
        let mut e1 = create_random_file_entry(balanced1.clone(), "nd1.jpg");
        e1.is_low_entropy = true;
        let mut e2 = create_random_file_entry(balanced2, "nd2.jpg");
        e2.is_low_entropy = true;
        assert!(SimilarImages::is_entry_low_entropy_for_tolerance(&balanced1, &[e1.clone()], 4));
        assert!(!SimilarImages::is_entry_low_entropy_for_tolerance(&balanced1, &[e1.clone()], 2));

        let mut parameters = get_default_parameters();
        parameters.max_difference = 4;
        let mut similar_images = SimilarImages::new(parameters);
        add_hashes(&mut similar_images.image_hashes, vec![e1, e2]);
        similar_images.find_similar_hashes(&Arc::default(), None);
        assert!(similar_images.get_similar_images().is_empty());
    }

    #[test]
    fn test_work_max_dim_for_aspect_preserves_short_side_on_long_screenshots() {
        assert_eq!(SimilarImages::work_max_dim_for_aspect(4000, 3000, 32, 256), 256);
        assert_eq!(SimilarImages::work_max_dim_for_aspect(1080, 10800, 32, 256), 320);
        assert_eq!(SimilarImages::work_max_dim_for_aspect(1080, 10800, 64, 256), 640);
        assert_eq!(SimilarImages::work_max_dim_for_aspect(1080, 10800, 128, 256), 1280);
        assert_eq!(SimilarImages::work_max_dim_for_aspect(1, 100_000, 64, 256), 4096);
    }

    #[test]
    fn test_reference_selection_prefers_closest_then_highest_resolution() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 4;
        let mut similar_images = SimilarImages::new(parameters);
        similar_images.set_use_reference_folders(true);
        similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/ref/")];

        let mut r_low = create_random_file_entry(vec![], "/ref/low.jpg");
        r_low.width = 800;
        r_low.height = 600;
        r_low.size = 100;
        r_low.difference = 0;

        let mut r_high = create_random_file_entry(vec![], "/ref/high.jpg");
        r_high.width = 4000;
        r_high.height = 3000;
        r_high.size = 100;
        r_high.difference = 0;

        let mut r_far = create_random_file_entry(vec![], "/ref/far.jpg");
        r_far.width = 8000;
        r_far.height = 6000;
        r_far.size = 9999;
        r_far.difference = 3;

        let dup = create_random_file_entry(vec![], "/other/dup.jpg");
        similar_images.similar_vectors = vec![vec![r_far, r_low, dup, r_high]];
        similar_images.remove_multiple_records_from_reference_folders();

        let res = similar_images.get_similar_images_referenced();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.path, PathBuf::from("/ref/high.jpg"));
    }

    #[test]
    fn test_reference_mode_with_exclude_same_size_ignores_discarded_reference() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 2;
        parameters.exclude_images_with_same_size = true;
        let mut similar_images = SimilarImages::new(parameters);
        similar_images.set_use_reference_folders(true);
        similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/ref/")];

        let h = vec![0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55];
        let mut r1 = create_random_file_entry(h.clone(), "/ref/r1_best.jpg");
        r1.width = 4000;
        r1.height = 3000;
        r1.size = 100;

        let mut r2 = create_random_file_entry(h.clone(), "/ref/r2_discarded.jpg");
        r2.width = 800;
        r2.height = 600;
        r2.size = 200;

        let mut n1 = create_random_file_entry(h, "/other/n1.jpg");
        n1.width = 800;
        n1.height = 600;
        n1.size = 200;

        add_hashes(&mut similar_images.image_hashes, vec![r1, r2, n1]);
        similar_images.find_similar_hashes(&Arc::default(), None);

        let res = similar_images.get_similar_images_referenced();
        assert_eq!(res.len(), 1, "discarded ref r2 must not evict n1");
        assert_eq!(res[0].0.path, PathBuf::from("/ref/r1_best.jpg"));
        assert_eq!(res[0].1.len(), 1);
        assert_eq!(res[0].1[0].path, PathBuf::from("/other/n1.jpg"));
    }

    #[test]
    fn test_multi_image_groups_do_not_chain_merge_past_tolerance() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 2;
        let mut similar_images = SimilarImages::new(parameters);

        let h0 = vec![0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0b0000_0000];
        let h1 = vec![0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0b0000_0011]; // d(h0,h1) = 2
        let h2 = vec![0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0b0000_1111]; // d(h1,h2) = 2, d(h0,h2) = 4

        add_hashes(
            &mut similar_images.image_hashes,
            vec![
                create_random_file_entry(h0.clone(), "m0_a.jpg"),
                create_random_file_entry(h0, "m0_b.jpg"),
                create_random_file_entry(h1.clone(), "m1_a.jpg"),
                create_random_file_entry(h1, "m1_b.jpg"),
                create_random_file_entry(h2.clone(), "m2_a.jpg"),
                create_random_file_entry(h2, "m2_b.jpg"),
            ],
        );

        similar_images.find_similar_hashes(&Arc::default(), None);
        let groups = similar_images.get_similar_images();
        SimilarImages::verify_duplicated_items(groups);
        assert!(groups.len() >= 2, "chain M0~M1~M2 must not collapse into 1 group");
        for g in groups {
            for e in g {
                assert!(e.difference <= 2, "difference {} exceeded tolerance 2", e.difference);
            }
        }
    }

    #[test]
    fn test_merge_overlapping_groups_reselects_anchor_when_stolen() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 4;
        parameters.geometric_invariance = GeometricInvariance::MirrorFlipRotate90;
        let mut similar_images = SimilarImages::new(parameters);

        let h_a = vec![0b0000_0000, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00];
        let h_b = vec![0b0000_0001, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00]; // d(A,B)=1
        let h_c = vec![0b0000_0111, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00]; // d(A,C)=3
        let h_d = vec![0b0001_1111, 0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55, 0x00]; // d(A,D)=5 (>4), d(C,D)=2

        let fe_a = create_random_file_entry(h_a.clone(), "a.jpg");
        let fe_a2 = create_random_file_entry(h_a.clone(), "a2.jpg");
        let fe_a3 = create_random_file_entry(h_a.clone(), "a3.jpg");
        let fe_b = create_random_file_entry(h_b.clone(), "b.jpg");
        let fe_c = create_random_file_entry(h_c.clone(), "c.jpg");
        let fe_d = create_random_file_entry(h_d.clone(), "d.jpg");

        similar_images.group_hashes.insert(PathBuf::from("a.jpg"), vec![h_a.clone()]);
        similar_images.group_hashes.insert(PathBuf::from("a2.jpg"), vec![h_a.clone()]);
        similar_images.group_hashes.insert(PathBuf::from("a3.jpg"), vec![h_a]);
        similar_images.group_hashes.insert(PathBuf::from("b.jpg"), vec![h_b]);
        similar_images.group_hashes.insert(PathBuf::from("c.jpg"), vec![h_c]);
        similar_images.group_hashes.insert(PathBuf::from("d.jpg"), vec![h_d]);

        // Group 0 (len 4) and Group 1 (len 3) both have anchor A.
        // Merge is refused because d(A, D) = 5 > 4. Group 0 keeps A (tie broken by size 4 > 3),
        // so Group 1 loses its anchor and must re-select C as anchor for [C, D].
        similar_images.similar_vectors = vec![
            vec![fe_a.clone(), fe_a2, fe_a3, fe_b],
            vec![fe_a, fe_c, fe_d],
        ];

        similar_images.merge_overlapping_groups();
        let groups = similar_images.get_similar_images();
        SimilarImages::verify_duplicated_items(groups);
        assert_eq!(groups.len(), 2);
        for g in groups {
            assert!(
                g.iter().any(|e| e.difference == 0),
                "each surviving group must have a difference==0 anchor: {g:?}"
            );
            assert!(
                g.iter().all(|e| e.difference <= 4),
                "each surviving member must stay within tolerance 4: {g:?}"
            );
        }
    }

    #[test]
    fn test_simple_normal_one_group() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 1;
            let mut similar_images = SimilarImages::new(parameters);

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "bcd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            assert_eq!(similar_images.get_similar_images().len(), 1);
        }
    }

    #[test]
    fn test_2000_hashes() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 10;
        let mut similar_images = SimilarImages::new(parameters);

        for i in 0..2000 {
            let mut entry = vec![1u8; 8];
            entry[7] = (i as u32 % 256) as u8;
            entry[6] = (i as u32 / 256 % 256) as u8;
            entry[5] = (i as u32 / 256 / 256 % 256) as u8;
            let fe = create_random_file_entry(entry, &format!("file_{i}.txt"));
            add_hashes(&mut similar_images.image_hashes, vec![fe]);
        }

        similar_images.find_similar_hashes(&Arc::default(), None);
        assert!(!similar_images.get_similar_images().is_empty());
    }

    #[test]
    fn test_simple_normal_one_group_extended() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 2;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(false);

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "bcd.txt");
            let fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 2], "rrd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2, fe3]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            assert_eq!(similar_images.get_similar_images().len(), 1);
            assert_eq!(similar_images.get_similar_images()[0].len(), 3);
        }
    }

    #[test]
    fn test_simple_normal_one_group_extended2() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 222222;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(false);

            let fe1 = create_random_file_entry(vec![59, 41, 53, 27, 19, 143, 228, 228], "abc.txt");
            let fe2 = create_random_file_entry(vec![57, 41, 60, 155, 51, 173, 204, 228], "bcd.txt");
            let fe3 = create_random_file_entry(vec![28, 222, 206, 192, 203, 157, 25, 24], "rrd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2, fe3]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            assert_eq!(similar_images.get_similar_images().len(), 1);
            assert_eq!(similar_images.get_similar_images()[0].len(), 3);
        }
    }

    #[test]
    fn test_simple_referenced_same_group() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 0;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/rr/bcd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            assert_eq!(similar_images.get_similar_images().len(), 0);
        }
    }

    #[test]
    fn test_simple_referenced_group_extended() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 0;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/kk/bcd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            assert_eq!(similar_images.get_similar_images_referenced().len(), 1);
            assert_eq!(similar_images.get_similar_images_referenced()[0].1.len(), 1);
        }
    }

    #[test]
    fn test_simple_referenced_group_extended2() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 0;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/rr/abc2.txt");
            let fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/kk/bcd.txt");
            let fe4 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/kk/bcd2.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2, fe3, fe4]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images_referenced();
            assert_eq!(res.len(), 1);
            assert_eq!(res[0].1.len(), 2);
            assert!(res[0].1.iter().all(|e| e.path.starts_with("/home/kk/")));
        }
    }

    #[test]
    fn test_simple_normal_too_small_similarity() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 1;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(false);

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b00001], "abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b00100], "bcd.txt");
            let fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b10000], "rrd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2, fe3]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images();
            assert!(res.is_empty());
        }
    }

    #[test]
    fn test_simple_normal_union_of_similarity() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 4;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(false);

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0000_0001], "abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0000_1111], "bcd.txt");
            let fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0111_1111], "rrd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2, fe3]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images();
            assert_eq!(res.len(), 1);
            let mut path = res[0]
                .iter()
                .map(|e| e.path.to_string_lossy().to_string())
                .collect::<Vec<_>>();
            path.sort();
            if res[0].len() == 3 {
                assert_eq!(
                    path,
                    vec!["abc.txt".to_string(), "bcd.txt".to_string(), "rrd.txt".to_string()]
                );
            } else if res[0].len() == 2 {
                assert!(
                    path == vec!["abc.txt".to_string(), "bcd.txt".to_string()]
                        || path == vec!["bcd.txt".to_string(), "rrd.txt".to_string()]
                );
            } else {
                panic!("Invalid number of items");
            }
        }
    }

    #[test]
    fn test_reference_similarity_only_one() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 1;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0001], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0011], "/home/kk/bcd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images_referenced();
            assert_eq!(res.len(), 1);
            assert_eq!(res[0].1.len(), 1);
            assert_eq!(res[0].0.path, PathBuf::from("/home/rr/abc.txt"));
            assert_eq!(res[0].1[0].path, PathBuf::from("/home/kk/bcd.txt"));
        }
    }

    #[test]
    fn test_reference_too_small_similarity() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 1;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0001], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0010], "/home/kk/bcd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images_referenced();
            assert_eq!(res.len(), 0);
        }
    }

    #[test]
    fn test_reference_minimal() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 1;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0001], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0011], "/home/kk/bcd.txt");
            let fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0100], "/home/kk/bcd2.txt");
            let fe4 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b1100], "/home/rr/krkr.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2, fe3, fe4]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images_referenced();
            assert_eq!(res.len(), 2);
            assert_eq!(res[0].1.len(), 1);
            assert_eq!(res[1].1.len(), 1);
            #[allow(clippy::allow_attributes)]
            #[allow(clippy::cmp_owned)] // Bug in nightly versions of clippy
            if res[0].1[0].path == PathBuf::from("/home/kk/bcd.txt") {
                assert_eq!(res[0].0.path, PathBuf::from("/home/rr/abc.txt"));
                assert_eq!(res[1].0.path, PathBuf::from("/home/rr/krkr.txt"));
            } else if res[0].1[0].path == PathBuf::from("/home/kk/bcd2.txt") {
                assert_eq!(res[0].0.path, PathBuf::from("/home/rr/krkr.txt"));
                assert_eq!(res[1].0.path, PathBuf::from("/home/rr/abc.txt"));
            }
        }
    }

    #[test]
    fn test_reference_same() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 1;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 1], "/home/kk/bcd.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe1, fe2]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images_referenced();
            assert_eq!(res.len(), 1);
            assert_eq!(res[0].1.len(), 1);
        }
    }

    #[test]
    fn test_reference_union() {
        for _ in 0..100 {
            let mut parameters = get_default_parameters();
            parameters.max_difference = 10;
            let mut similar_images = SimilarImages::new(parameters);
            similar_images.set_use_reference_folders(true);
            // Not using special method, because it validates if path exists
            similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

            let fe0 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b1000], "/home/rr/abc2.txt");
            let fe1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0001], "/home/rr/abc.txt");
            let fe2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b1110], "/home/kk/bcd.txt");
            let fe3 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0100], "/home/kk/bcd2.txt");
            let fe4 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b1100], "/home/rr/krkr.txt");

            add_hashes(&mut similar_images.image_hashes, vec![fe0, fe1, fe2, fe3, fe4]);

            similar_images.find_similar_hashes(&Arc::default(), None);
            let res = similar_images.get_similar_images_referenced();
            assert_eq!(res.len(), 1);
            assert_eq!(res[0].1.len(), 2);
            assert_eq!(res[0].0.path, PathBuf::from("/home/rr/krkr.txt"));
        }
    }

    #[test]
    fn test_reference_matches_multiple_identical_normal_images() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 1;
        let mut similar_images = SimilarImages::new(parameters);
        similar_images.set_use_reference_folders(true);
        similar_images.common_data.directories.reference_directories = vec![PathBuf::from("/home/rr/")];

        let ref_img = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0001], "/home/rr/ref.jpg");
        let dup1 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0011], "/home/kk/dup1.jpg");
        let dup2 = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0011], "/home/kk/dup2.jpg");

        add_hashes(&mut similar_images.image_hashes, vec![ref_img, dup1, dup2]);
        similar_images.find_similar_hashes(&Arc::default(), None);

        let res = similar_images.get_similar_images_referenced();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.path, PathBuf::from("/home/rr/ref.jpg"));
        assert_eq!(res[0].1.len(), 2);
    }

    #[test]
    fn test_reference_single_file_path_is_recognized() {
        let mut parameters = get_default_parameters();
        parameters.max_difference = 1;
        let mut similar_images = SimilarImages::new(parameters);
        similar_images.set_use_reference_folders(true);
        similar_images.common_data.directories.reference_files = vec![PathBuf::from("/home/rr/ref.jpg")];

        let ref_img = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0001], "/home/rr/ref.jpg");
        let dup = create_random_file_entry(vec![1, 1, 1, 1, 1, 1, 1, 0b0011], "/home/kk/dup.jpg");

        add_hashes(&mut similar_images.image_hashes, vec![ref_img, dup]);
        similar_images.find_similar_hashes(&Arc::default(), None);

        let res = similar_images.get_similar_images_referenced();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.path, PathBuf::from("/home/rr/ref.jpg"));
        assert_eq!(res[0].1.len(), 1);
    }

    #[test]
    fn test_tolerance() {
        // This test not really tests anything, but shows that current hamming distance works
        // in bits instead of bytes
        // I tried to make it work in bytes, but it was terrible, so Hamming should be really Ok

        let fe1 = vec![1, 1, 1, 1, 1, 1, 1, 1];
        let fe2 = vec![1, 1, 1, 1, 1, 1, 1, 2];
        let mut bktree = BKTree::new(Hamming);
        bktree.add(fe1);
        let (similarity, _hash) = bktree.find(&fe2, 100).next().expect("No similar images found");
        assert_eq!(similarity, 2);

        let fe1 = vec![1, 1, 1, 1, 1, 1, 1, 1];
        let fe2 = vec![1, 1, 1, 1, 1, 1, 1, 3];
        let mut bktree = BKTree::new(Hamming);
        bktree.add(fe1);
        let (similarity, _hash) = bktree.find(&fe2, 100).next().expect("No similar images found");
        assert_eq!(similarity, 1);

        let fe1 = vec![1, 1, 1, 1, 1, 1, 1, 0b0000_0000];
        let fe2 = vec![1, 1, 1, 1, 1, 1, 1, 0b0000_1000];
        let mut bktree = BKTree::new(Hamming);
        bktree.add(fe1);
        let (similarity, _hash) = bktree.find(&fe2, 100).next().expect("No similar images found");
        assert_eq!(similarity, 1);
    }

    #[test]
    fn test_grouping_of_clustered_hashes_invariants_and_determinism() {
        use rand::{SeedableRng, rngs::StdRng};

        let cases = [
            (8usize, 3u32, 1u64),
            (8, 4, 11),
            (8, 7, 12),
            (8, 8, 2),
            (8, 11, 13),
            (8, 16, 14),
            (32, 5, 3),
            (32, 20, 4),
            (128, 10, 5),
        ];
        for (byte_size, tolerance, seed) in cases {
            let run_once = || {
                let mut rng = StdRng::seed_from_u64(seed);
                let mut parameters = get_default_parameters();
                parameters.max_difference = tolerance;
                let mut similar_images = SimilarImages::new(parameters);
                let mut file_number = 0;
                while file_number < 4000 {
                    let base: Vec<u8> = (0..byte_size).map(|_| rng.random_range(0..4u8) * 0x55).collect();
                    for _ in 0..rng.random_range(1..6) {
                        let mut hash = base.clone();
                        for _ in 0..rng.random_range(0..(tolerance as usize + 2)) {
                            let bit = rng.random_range(0..byte_size * 8);
                            if let Some(byte) = hash.get_mut(bit / 8) {
                                *byte ^= 1 << (bit % 8);
                            }
                        }
                        let entry = create_random_file_entry(hash, &format!("file_{file_number:05}.txt"));
                        add_hashes(&mut similar_images.image_hashes, vec![entry]);
                        file_number += 1;
                    }
                }
                similar_images.find_similar_hashes(&Arc::default(), None);
                let groups = similar_images.get_similar_images();
                SimilarImages::verify_duplicated_items(groups);
                for group in groups {
                    assert!(group.len() >= 2);
                    for entry in group {
                        assert!(
                            entry.difference <= tolerance,
                            "difference {} exceeded tolerance {tolerance}",
                            entry.difference
                        );
                    }
                }
                let files_count: usize = groups.iter().map(Vec::len).sum();
                let difference_sum: u64 = groups.iter().flatten().map(|entry| u64::from(entry.difference)).sum();
                (groups.len(), files_count, difference_sum)
            };

            let first = run_once();
            let second = run_once();
            assert_eq!(
                first, second,
                "non-deterministic output for byte_size={byte_size} tolerance={tolerance}"
            );
            assert!(
                first.0 > 0,
                "expected similar groups for byte_size={byte_size} tolerance={tolerance}: {first:?}"
            );
            assert!(
                first.1 > 1500,
                "too few grouped files for byte_size={byte_size} tolerance={tolerance}: {first:?}"
            );
        }
    }

    fn add_hashes(hashmap: &mut IndexMap<ImHash, Vec<ImagesEntry>>, file_entries: Vec<ImagesEntry>) {
        for fe in file_entries {
            for hash in &fe.hashes {
                hashmap.entry(hash.clone()).or_default().push(fe.clone());
            }
        }
    }

    fn create_random_file_entry(hash: Vec<u8>, name: &str) -> ImagesEntry {
        ImagesEntry {
            path: PathBuf::from(name.to_string()),
            size: 0,
            width: 100,
            height: 100,
            modified_date: 0,
            hashes: vec![hash],
            difference: 0,
            is_low_entropy: false,
            hash_signature: 0,
        }
    }
}

#[cfg(test)]
mod connect_results_tests {
    use super::*;

    #[test]
    fn test_connect_results_real_case() {
        // 0 -> hash1, 1 -> hash2, 2 -> hash3
        let partial_results = vec![
            (0u32, vec![(9, 1), (43, 2)]),
            (1u32, vec![(9, 0), (38, 2)]),
            (2u32, vec![(38, 1), (43, 0)]),
        ];

        let mut parent_children_count = vec![NOT_IN_PARENTS; 3];
        let mut child_of = vec![(NO_PARENT, 0); 3];
        let is_multi_image = vec![false; 3];

        SimilarImages::connect_results_by_id(
            partial_results,
            &mut parent_children_count,
            &mut child_of,
            &is_multi_image,
        );

        let parents_count = parent_children_count.iter().filter(|&&c| c != NOT_IN_PARENTS).count();
        let children_count = child_of.iter().filter(|&&(p, _)| p != NO_PARENT).count();
        assert_eq!(parents_count, 1);
        assert_eq!(children_count, 2);
    }

    #[test]
    fn test_connect_results_cleans_up_empty_parent_when_child_stolen() {
        // Parent 0 initially owns child 1 (dist 5); then closer pair (2, 1) at dist 2 steals child 1.
        // Parent 0's child count drops to 0 and must be cleared back to NOT_IN_PARENTS (no zombie parent).
        let mut parent_children_count = vec![NOT_IN_PARENTS; 4];
        let mut child_of = vec![(NO_PARENT, 0); 4];
        let is_multi_image = vec![false; 4];

        SimilarImages::connect_results_by_id(
            vec![(0u32, vec![(5, 1)])],
            &mut parent_children_count,
            &mut child_of,
            &is_multi_image,
        );
        assert_eq!(parent_children_count[0], 1);
        assert_eq!(child_of[1], (0, 5));

        SimilarImages::connect_results_by_id(
            vec![(2u32, vec![(2, 1)])],
            &mut parent_children_count,
            &mut child_of,
            &is_multi_image,
        );
        assert_eq!(parent_children_count[0], NOT_IN_PARENTS);
        assert_eq!(parent_children_count[2], 1);
        assert_eq!(child_of[1], (2, 2));
    }

    #[test]
    fn test_min_symmetric_hash_distance_handles_mismatched_lengths() {
        let a = vec![vec![0x00u8; 8]];
        let b = vec![vec![0x00u8; 16]];
        assert_eq!(super::super::min_symmetric_hash_distance(&a, &b), u32::MAX);

        let c = vec![vec![0xFFu8; 16], vec![0x01u8; 8]];
        assert_eq!(super::super::min_symmetric_hash_distance(&a, &c), 8);
    }

    #[test]
    fn test_merge_overlapping_groups_reselect_avoids_outlier_tie() {
        let mut params = get_default_parameters();
        params.max_difference = 4;
        let mut si = SimilarImages::new(params);

        // Cluster 1 [A, B, C, D] and Cluster 2 [A, Z, X, Y] both have length 4 and share anchor A.
        // d(A, Z) = 6 > 4 refuses the merge, so A stays in Cluster 1 and Cluster 2 must re-select
        // an anchor from [Z, X, Y] where d(X, Y) = 2, d(Z, X) = 6, d(Z, Y) = 6.
        // All three tie on max_d = 6, so the old selector picked Z and dropped [X, Y].
        let p_a = PathBuf::from("a.png");
        let p_b = PathBuf::from("b.png");
        let p_c = PathBuf::from("c.png");
        let p_d = PathBuf::from("d.png");
        let p_z = PathBuf::from("z.png");
        let p_x = PathBuf::from("x.png");
        let p_y = PathBuf::from("y.png");

        let h_zero = vec![0u8; 8];
        let h_x = vec![0b0000_0000u8, 0, 0, 0, 0, 0, 0, 0];
        let h_y = vec![0b0000_0011u8, 0, 0, 0, 0, 0, 0, 0]; // d(x, y) = 2
        let h_z = vec![0b1111_1001u8, 0, 0, 0, 0, 0, 0, 0]; // d(z, x) = 6, d(z, y) = 6

        si.insert_group_hash(&p_a, &h_zero);
        si.insert_group_hash(&p_b, &h_zero);
        si.insert_group_hash(&p_c, &h_zero);
        si.insert_group_hash(&p_d, &h_zero);
        si.insert_group_hash(&p_z, &h_z);
        si.insert_group_hash(&p_x, &h_x);
        si.insert_group_hash(&p_y, &h_y);

        let mk = |p: &PathBuf, diff: u32| ImagesEntry {
            path: p.clone(),
            difference: diff,
            ..create_random_file_entry(vec![], "tmp")
        };

        si.similar_vectors = vec![
            vec![mk(&p_a, 0), mk(&p_b, 0), mk(&p_c, 0), mk(&p_d, 0)],
            vec![mk(&p_a, 0), mk(&p_z, 6), mk(&p_x, 0), mk(&p_y, 2)],
        ];

        si.merge_overlapping_groups();

        let xy_group = si
            .similar_vectors
            .iter()
            .find(|g| g.iter().any(|e| e.path == p_x))
            .expect("valid pair [x, y] must survive anchor reselection");
        let paths: Vec<_> = xy_group.iter().map(|e| e.path.clone()).collect();
        assert!(paths.contains(&p_x) && paths.contains(&p_y));
        assert!(!paths.contains(&p_z));
    }
}
