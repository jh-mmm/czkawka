pub mod core;
mod search_index;
pub mod traits;

pub use core::return_similarity_from_similarity_preset;

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use hamming_bitwise_fast::hamming_bitwise_fast;
use image_hasher::{FilterType, HashAlg};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::common::{model::FileEntry, tool_data::CommonToolData, traits::ResultEntry};

type ImHash = Vec<u8>;

// Proportional Hamming distance thresholds across hash sizes (64 / 256 / 1024 / 4096 bits):
// VeryHigh (~1.2-1.6%), High (~3.1%), Medium (~6.25%), Small (~10.9%), VerySmall (~17.2%), Minimal (~25%)
pub const SIMILAR_VALUES: [[u32; 6]; 4] = [
    [1, 2, 4, 7, 11, 16],           // 8
    [3, 8, 16, 28, 44, 64],         // 16
    [12, 32, 64, 112, 176, 256],    // 32
    [48, 128, 256, 448, 704, 1024], // 64
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImagesEntry {
    pub path: PathBuf,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub modified_date: u64,
    pub hashes: Vec<ImHash>,
    pub difference: u32,
    pub is_low_entropy: bool,
    #[serde(skip)]
    pub hash_signature: u64,
}

impl ResultEntry for ImagesEntry {
    fn get_path(&self) -> &Path {
        &self.path
    }
    fn get_modified_date(&self) -> u64 {
        self.modified_date
    }
    fn get_size(&self) -> u64 {
        self.size
    }
}
impl FileEntry {
    fn into_images_entry(self) -> ImagesEntry {
        ImagesEntry {
            size: self.size,
            path: self.path,
            modified_date: self.modified_date,

            width: 0,
            height: 0,
            hashes: Vec::new(),
            difference: 0,
            is_low_entropy: false,
            hash_signature: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GeometricInvariance {
    Off,
    MirrorFlip,
    MirrorFlipRotate90,
}

impl GeometricInvariance {
    pub const fn as_cache_tag(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::MirrorFlip => "mirror_flip",
            Self::MirrorFlipRotate90 => "mirror_flip_rotate90",
        }
    }
}

#[derive(Clone, Debug, Copy)]
pub enum SimilarityPreset {
    Original,
    VeryHigh,
    High,
    Medium,
    Small,
    VerySmall,
    Minimal,
    None,
}

#[cfg(test)]
struct Hamming;

#[cfg(test)]
impl crate::common::bk_tree::Metric<ImHash> for Hamming {
    fn distance(&self, a: &ImHash, b: &ImHash) -> u32 {
        hamming_bitwise_fast(a, b)
    }

    fn threshold_distance(&self, a: &ImHash, b: &ImHash, threshold: u32) -> Option<u32> {
        let d = hamming_bitwise_fast(a, b);
        if d > threshold { None } else { Some(d) }
    }
}

#[derive(Clone)]
pub struct SimilarImagesParameters {
    pub max_difference: u32,
    pub hash_size: u8,
    pub hash_alg: HashAlg,
    pub image_filter: FilterType,
    pub exclude_images_with_same_size: bool,
    pub exclude_images_with_same_resolution: bool,
    pub geometric_invariance: GeometricInvariance,
    pub use_dct: bool,
}

impl SimilarImagesParameters {
    pub fn new(
        max_difference: u32,
        hash_size: u8,
        hash_alg: HashAlg,
        image_filter: FilterType,
        exclude_images_with_same_size: bool,
        exclude_images_with_same_resolution: bool,
        geometric_invariance: GeometricInvariance,
    ) -> Self {
        assert!([8, 16, 32, 64].contains(&hash_size));
        Self {
            max_difference,
            hash_size,
            hash_alg,
            image_filter,
            exclude_images_with_same_size,
            exclude_images_with_same_resolution,
            geometric_invariance,
            use_dct: false,
        }
    }

    pub const fn with_dct(mut self, use_dct: bool) -> Self {
        self.use_dct = use_dct;
        self
    }
}

pub struct SimilarImages {
    common_data: CommonToolData,
    information: Info,
    similar_vectors: Vec<Vec<ImagesEntry>>,
    similar_referenced_vectors: Vec<(ImagesEntry, Vec<ImagesEntry>)>,
    // Hashmap with image hashes and Vector with names of files
    image_hashes: IndexMap<ImHash, Vec<ImagesEntry>>,
    // Original-orientation hashes recorded when geometric invariance is enabled so the
    // search index only indexes primary orientations (reducing index size by 4x-8x).
    primary_hashes: HashSet<ImHash>,
    // Per-image true primary hash (first valid original-orientation hash) recorded when
    // geometric invariance is enabled so `group_hashes` always places each image's own
    // primary hash at index 0 even when it collides with another image's transformed hash.
    primary_hash_by_path: HashMap<PathBuf, ImHash>,
    // Hashes retained only for surviving similar-image groups (primary hash at index 0)
    // so overlap merging and UI anchor-based difference recomputation can stay exact.
    group_hashes: HashMap<PathBuf, Vec<ImHash>>,
    images_to_check: BTreeMap<String, ImagesEntry>,
    params: SimilarImagesParameters,
}

#[derive(Default, Clone, Copy)]
pub struct Info {
    pub initial_found_files: usize,
    pub number_of_duplicates: usize,
    pub number_of_groups: usize,
    pub scanning_time: Duration,
}

impl SimilarImages {
    pub fn get_params(&self) -> &SimilarImagesParameters {
        &self.params
    }

    pub const fn get_similar_images(&self) -> &Vec<Vec<ImagesEntry>> {
        &self.similar_vectors
    }

    pub fn get_similar_images_referenced(&self) -> &Vec<(ImagesEntry, Vec<ImagesEntry>)> {
        &self.similar_referenced_vectors
    }

    pub fn get_use_reference(&self) -> bool {
        self.common_data.use_reference_folders
    }

    pub const fn get_information(&self) -> Info {
        self.information
    }

    /// Recomputes each entry's `difference` relative to `anchor` using the exact minimum
    /// Hamming distance across retained hashes (accounting for geometric invariance when enabled).
    pub fn recompute_difference_from_anchor(&self, anchor: &ImagesEntry, others: &mut [ImagesEntry]) {
        let Some(anchor_hashes) = self.group_hashes.get(&anchor.path) else {
            return;
        };
        for other in others {
            if other.path == anchor.path {
                other.difference = 0;
                continue;
            }
            if let Some(other_hashes) = self.group_hashes.get(&other.path) {
                other.difference = min_symmetric_hash_distance(anchor_hashes, other_hashes);
            }
        }
    }
    /// Takes retained per-path hashes (primary hash at index 0) for surviving similar-image groups
    /// so UI callers can recompute distances when a group anchor is deleted later.
    pub fn take_group_hashes(&mut self) -> HashMap<PathBuf, Vec<Vec<u8>>> {
        std::mem::take(&mut self.group_hashes)
    }
}

fn safe_hamming_distance(a: &[u8], b: &[u8]) -> u32 {
    if a.len() == b.len() {
        hamming_bitwise_fast(a, b)
    } else {
        u32::MAX
    }
}

pub fn min_symmetric_hash_distance(a_hashes: &[Vec<u8>], b_hashes: &[Vec<u8>]) -> u32 {
    let (Some(a_primary), Some(b_primary)) = (a_hashes.first(), b_hashes.first()) else {
        return u32::MAX;
    };
    let mut best = safe_hamming_distance(a_primary, b_primary);
    for bh in b_hashes.iter().skip(1) {
        best = best.min(safe_hamming_distance(a_primary, bh));
    }
    for ah in a_hashes.iter().skip(1) {
        best = best.min(safe_hamming_distance(ah, b_primary));
    }
    best
}
