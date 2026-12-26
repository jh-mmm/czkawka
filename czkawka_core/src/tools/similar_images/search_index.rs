use std::sync::Arc;

use hamming_bitwise_fast::hamming_bitwise_fast;

use crate::{
    common::bk_tree::{BKTree, Metric},
    tools::similar_images::ImHash,
};

/// Minimum number of indexed entries before building a multi-index hash table
/// or BK-tree; below this threshold a contiguous linear scan stays in L1 cache
/// and avoids index construction overhead.
const LINEAR_SCAN_THRESHOLD: usize = 128;

/// Maximum Hamming tolerance handled by 64-bit Multi-Index Hashing (MIH).
/// Covers every preset for 8x8 hashes (`Original` through `Minimal = 16`).
const MIH64_MAX_TOLERANCE: u32 = 16;

/// Relative cost of a single random CSR bucket probe compared to scanning one contiguous `u64`
/// in `Flat64Index` (L1/L2 cache-resident, hardware-prefetched, auto-vectorized XOR+POPCNT).
const MIH64_PROBE_COST: f64 = 8.0;

/// Relative cost of evaluating one MIH candidate (reading `cand_id`, random `seen_gen` check/mark,
/// random `hashes[cand_id]` load, and branch) compared to one contiguous `u64` linear scan element.
const MIH64_CANDIDATE_COST: f64 = 6.0;

/// Bijection on bit positions `0..64` (`bit -> (bit * 27) & 63`) that decorrelates spatially
/// adjacent bits in 8x8 DCT/gradient hashes across MIH chunks to avoid hot buckets while
/// preserving exact Hamming distance (`popcount(p(a) ^ p(b)) == popcount(a ^ b)`).
#[inline]
fn permute_bits_64(mut x: u64) -> u64 {
    let mut out = 0u64;
    while x != 0 {
        let bit = x.trailing_zeros();
        out |= 1u64 << ((bit * 27) & 63);
        x &= x - 1;
    }
    out
}

/// Fibonacci hashing multiplier used when folding chunks wider than 13 bits
/// into compact CSR bucket arrays.
const FIB_HASH_MULT: u64 = 0x9E37_79B9_7F4A_7C15;

/// Reusable per-thread scratch space for [`HashSearchIndex::find_into`].
pub(crate) struct SearchScratch {
    seen_gen: Vec<u16>,
    cur_gen: u16,
    bk_candidates: Vec<u32>,
}

impl SearchScratch {
    fn new(seen_len: usize) -> Self {
        Self {
            seen_gen: vec![0u16; seen_len],
            cur_gen: 0,
            bk_candidates: Vec::new(),
        }
    }

    fn next_generation(&mut self) -> u16 {
        if self.cur_gen == u16::MAX {
            self.seen_gen.fill(0);
            self.cur_gen = 1;
        } else {
            self.cur_gen += 1;
        }
        self.cur_gen
    }
}

/// Compact Compressed-Sparse-Row (CSR) bucket table for one bit-chunk of a 64-bit hash.
struct CsrTable {
    shift: u32,
    width: u32,
    mask: u64,
    bucket_bits: u32,
    fold: bool,
    max_radius: u32,
    offsets: Vec<u32>,
    entries: Vec<u32>,
}

impl CsrTable {
    fn build(hashes: &[u64], indexed_ids: &[u32], shift: u32, width: u32, max_radius: u32) -> Self {
        let mask = (1u64 << width) - 1;
        // Chunks of <= 13 bits map directly (<= 8192 buckets = 32 KiB offsets) with zero collisions.
        // Wider chunks (only used when max_radius == 0, i.e. tolerance 1..=3) fold into <= 16384 buckets.
        let (bucket_bits, fold) = if width <= 13 {
            (width, false)
        } else {
            let target_bits = indexed_ids
                .len()
                .max(1)
                .next_power_of_two()
                .trailing_zeros()
                .clamp(8, 14);
            (target_bits, true)
        };
        let num_buckets = 1usize << bucket_bits;
        let mut offsets = vec![0u32; num_buckets + 1];

        for &id in indexed_ids {
            if let Some(&h) = hashes.get(id as usize) {
                let b = Self::bucket_index_raw((h >> shift) & mask, bucket_bits, fold);
                if let Some(count) = offsets.get_mut(b + 1) {
                    *count += 1;
                }
            }
        }

        let mut acc = 0u32;
        for slot in &mut offsets {
            acc += *slot;
            *slot = acc;
        }

        let mut write_pos = offsets.get(..num_buckets).map_or_else(Vec::new, <[u32]>::to_vec);
        let mut entries = vec![0u32; indexed_ids.len()];

        for &id in indexed_ids {
            if let Some(&h) = hashes.get(id as usize) {
                let b = Self::bucket_index_raw((h >> shift) & mask, bucket_bits, fold);
                if let Some(pos_ref) = write_pos.get_mut(b) {
                    let pos = *pos_ref as usize;
                    *pos_ref += 1;
                    if let Some(dst) = entries.get_mut(pos) {
                        *dst = id;
                    }
                }
            }
        }

        Self {
            shift,
            width,
            mask,
            bucket_bits,
            fold,
            max_radius,
            offsets,
            entries,
        }
    }

    #[inline]
    fn bucket_index_raw(chunk_val: u64, bucket_bits: u32, fold: bool) -> usize {
        if fold {
            (chunk_val.wrapping_mul(FIB_HASH_MULT) >> (64 - bucket_bits)) as usize
        } else {
            chunk_val as usize
        }
    }

    #[inline]
    fn bucket_slice(&self, chunk_val: u64) -> &[u32] {
        let b = Self::bucket_index_raw(chunk_val, self.bucket_bits, self.fold);
        if let (Some(&start), Some(&end)) = (self.offsets.get(b), self.offsets.get(b + 1)) {
            self.entries.get(start as usize..end as usize).unwrap_or(&[])
        } else {
            &[]
        }
    }

    #[inline]
    fn probe_chunk<F>(&self, query_hash: u64, mut visit_bucket: F)
    where
        F: FnMut(&[u32]),
    {
        let chunk = (query_hash >> self.shift) & self.mask;
        visit_bucket(self.bucket_slice(chunk));

        if self.max_radius == 0 {
            return;
        }

        for b1 in 0..self.width {
            let c1 = chunk ^ (1u64 << b1);
            visit_bucket(self.bucket_slice(c1));
            if self.max_radius >= 2 {
                for b2 in (b1 + 1)..self.width {
                    let c2 = c1 ^ (1u64 << b2);
                    visit_bucket(self.bucket_slice(c2));
                }
            }
        }
    }
}

/// Multi-Index Hashing (Norouzi et al.) index for 64-bit perceptual hashes.
///
/// Guarantees 100% exact recall for Hamming radius `1..=16` by partitioning the
/// 64 bits into `m` disjoint chunks so that any pair within `tolerance` must
/// share at least one chunk within its assigned per-table radius (pigeonhole
/// principle).
struct Mih64Index {
    hashes: Vec<u64>,
    tables: Vec<CsrTable>,
}

/// Computes `(width, max_radius)` per chunk for a 64-bit MIH table using the pigeonhole principle.
/// Returns `None` if any chunk would require radius > 2 (not supported by `CsrTable::probe_chunk`).
fn mih64_chunk_params(num_chunks: u32, tolerance: u32) -> Option<(Vec<(u32, u32)>, usize)> {
    let base_width = 64 / num_chunks;
    let extra_bits = 64 % num_chunks;
    let q = tolerance / num_chunks;
    let rem = tolerance % num_chunks;

    let mut chunks = Vec::with_capacity(num_chunks as usize);
    let mut total_probes = 0usize;
    for i in 0..num_chunks {
        let width = base_width + u32::from(i < extra_bits);
        // Pigeonhole: first (rem + 1) chunks need radius q; remaining chunks need radius q - 1.
        // Sum of (radius_i + 1) = (rem + 1)*(q + 1) + (m - rem - 1)*q = m*q + rem + 1 = tolerance + 1.
        let max_radius = if i <= rem { q } else { q.saturating_sub(1) };
        let w = width as usize;
        let probes = match max_radius {
            0 => 1,
            1 => 1 + w,
            2 => 1 + w + w * w.saturating_sub(1) / 2,
            _ => return None,
        };
        total_probes = total_probes.saturating_add(probes);
        chunks.push((width, max_radius));
    }
    Some((chunks, total_probes))
}

/// Selects the best MIH64 chunk count for `(tolerance, indexed_len)`, or returns `None`
/// when contiguous linear scanning (`Flat64Index`) is expected to be faster.
fn select_mih64_chunks(tolerance: u32, indexed_len: usize) -> Option<u32> {
    if indexed_len < LINEAR_SCAN_THRESHOLD || !(1..=MIH64_MAX_TOLERANCE).contains(&tolerance) {
        return None;
    }

    let n = indexed_len as f64;
    let mut best: Option<(f64, u32)> = None;

    for num_chunks in 2..=7u32 {
        let Some((chunks, total_probes)) = mih64_chunk_params(num_chunks, tolerance) else {
            continue;
        };
        // Avoid MIH random bucket probing when dataset size isn't substantially larger than probe count.
        if indexed_len <= total_probes.saturating_mul(8) {
            continue;
        }
        let mut est_candidates = 0.0_f64;
        for (width, max_radius) in chunks {
            let w = width as usize;
            let table_probes = match max_radius {
                0 => 1,
                1 => 1 + w,
                _ => 1 + w + w * w.saturating_sub(1) / 2,
            } as f64;
            let bucket_bits = if width <= 13 {
                width
            } else {
                indexed_len
                    .max(1)
                    .next_power_of_two()
                    .trailing_zeros()
                    .clamp(8, 14)
            };
            let num_buckets = (1usize << bucket_bits) as f64;
            est_candidates += table_probes * (n / num_buckets);
        }
        let score = (total_probes as f64) * MIH64_PROBE_COST + est_candidates * MIH64_CANDIDATE_COST;
        if score < n && best.is_none_or(|(best_score, _)| score < best_score) {
            best = Some((score, num_chunks));
        }
    }

    best.map(|(_, num_chunks)| num_chunks)
}

impl Mih64Index {
    fn build(hashes: Vec<u64>, indexed_ids: &[u32], tolerance: u32, num_chunks: u32) -> Self {
        let (chunks, _) = mih64_chunk_params(num_chunks, tolerance)
            .expect("select_mih64_chunks only returns chunk counts with max_radius <= 2");

        let permuted_hashes: Vec<u64> = hashes.into_iter().map(permute_bits_64).collect();
        let mut tables = Vec::with_capacity(chunks.len());
        let mut shift = 0u32;
        for (width, max_radius) in chunks {
            tables.push(CsrTable::build(&permuted_hashes, indexed_ids, shift, width, max_radius));
            shift += width;
        }

        Self {
            hashes: permuted_hashes,
            tables,
        }
    }

    fn find_into<F>(&self, query_id: u32, tolerance: u32, scratch: &mut SearchScratch, mut on_match: F)
    where
        F: FnMut(u32, u32),
    {
        let Some(&query_hash) = self.hashes.get(query_id as usize) else {
            return;
        };
        let cur_gen = scratch.next_generation();
        let seen_gen = &mut scratch.seen_gen;
        let hashes = &self.hashes;

        for table in &self.tables {
            table.probe_chunk(query_hash, |bucket| {
                for &cand_id in bucket {
                    let cand_idx = cand_id as usize;
                    if let Some(seen) = seen_gen.get_mut(cand_idx) {
                        if *seen == cur_gen {
                            continue;
                        }
                        *seen = cur_gen;
                    }
                    if let Some(&cand_hash) = hashes.get(cand_idx) {
                        let dist = (query_hash ^ cand_hash).count_ones();
                        if dist <= tolerance {
                            on_match(dist, cand_id);
                        }
                    }
                }
            });
        }
    }
}

/// Contiguous 64-bit hash linear scan used for small/medium datasets or large tolerances.
/// Uses Structure-of-Arrays layout (8 bytes/hash instead of padded 16-byte tuples) and
/// 4-way unrolling to stay cache-resident and auto-vectorize cleanly (including ARM64 NEON).
struct Flat64Index {
    hashes: Vec<u64>,
    indexed_ids: Vec<u32>,
    indexed_hashes: Vec<u64>,
}

impl Flat64Index {
    fn build(hashes: Vec<u64>, indexed_ids: &[u32]) -> Self {
        let mut ids = Vec::with_capacity(indexed_ids.len());
        let mut vals = Vec::with_capacity(indexed_ids.len());
        for &id in indexed_ids {
            if let Some(&h) = hashes.get(id as usize) {
                ids.push(id);
                vals.push(h);
            }
        }
        Self {
            hashes,
            indexed_ids: ids,
            indexed_hashes: vals,
        }
    }

    fn find_into<F>(&self, query_id: u32, tolerance: u32, mut on_match: F)
    where
        F: FnMut(u32, u32),
    {
        let Some(&query_hash) = self.hashes.get(query_id as usize) else {
            return;
        };
        let (h_chunks, h_rem) = self.indexed_hashes.as_chunks::<4>();
        let (id_chunks, id_rem) = self.indexed_ids.as_chunks::<4>();
        for (hc, ic) in h_chunks.iter().zip(id_chunks.iter()) {
            let d0 = (query_hash ^ hc[0]).count_ones();
            let d1 = (query_hash ^ hc[1]).count_ones();
            let d2 = (query_hash ^ hc[2]).count_ones();
            let d3 = (query_hash ^ hc[3]).count_ones();
            if d0 <= tolerance {
                on_match(d0, ic[0]);
            }
            if d1 <= tolerance {
                on_match(d1, ic[1]);
            }
            if d2 <= tolerance {
                on_match(d2, ic[2]);
            }
            if d3 <= tolerance {
                on_match(d3, ic[3]);
            }
        }
        for (&cand_hash, &cand_id) in h_rem.iter().zip(id_rem.iter()) {
            let dist = (query_hash ^ cand_hash).count_ones();
            if dist <= tolerance {
                on_match(dist, cand_id);
            }
        }
    }
}

/// Flat contiguous byte storage for uniform-length hashes larger than 8 bytes
/// (e.g. 16x16 = 32 bytes, 32x32 = 128 bytes, 64x64 = 512 bytes).
struct FlatByteHashes {
    data: Vec<u8>,
    stride: usize,
}

impl FlatByteHashes {
    fn from_hashes(hashes: &[ImHash], stride: usize) -> Self {
        let mut data = Vec::with_capacity(hashes.len().saturating_mul(stride));
        for h in hashes {
            data.extend_from_slice(h);
        }
        Self { data, stride }
    }

    #[inline]
    fn slice(&self, id: u32) -> &[u8] {
        let start = (id as usize).saturating_mul(self.stride);
        let end = start.saturating_add(self.stride);
        self.data.get(start..end).unwrap_or(&[])
    }
}

struct FlatByteMetric {
    hashes: Arc<FlatByteHashes>,
}

fn hamming_var_len(a: &[u8], b: &[u8]) -> u32 {
    if a.len() == b.len() {
        return hamming_bitwise_fast(a, b);
    }
    let min_len = a.len().min(b.len());
    let len_diff_bits = a
        .len()
        .abs_diff(b.len())
        .saturating_mul(8)
        .min(u32::MAX as usize) as u32;
    let prefix_dist = if min_len == 0 {
        0
    } else if let (Some(pa), Some(pb)) = (a.get(..min_len), b.get(..min_len)) {
        hamming_bitwise_fast(pa, pb)
    } else {
        0
    };
    prefix_dist.saturating_add(len_diff_bits)
}

impl Metric<u32> for FlatByteMetric {
    fn distance(&self, a: &u32, b: &u32) -> u32 {
        hamming_var_len(self.hashes.slice(*a), self.hashes.slice(*b))
    }

    fn threshold_distance(&self, a: &u32, b: &u32, threshold: u32) -> Option<u32> {
        let d = self.distance(a, b);
        (d <= threshold).then_some(d)
    }
}

/// Contiguous flat linear scan for multi-byte hashes when `indexed_ids` is small
/// or `tolerance` is so large relative to bit length that a BK-tree cannot prune.
struct FlatBytesLinearIndex {
    hashes: FlatByteHashes,
    indexed_ids: Vec<u32>,
    /// Contiguous packed copy of hashes referenced by `indexed_ids` when `indexed_ids`
    /// is not already the identity sequence `0..hashes.len()` (e.g. reference mode or
    /// geometric invariance).
    indexed_data: Option<Vec<u8>>,
}

impl FlatBytesLinearIndex {
    fn build(hashes: FlatByteHashes, indexed_ids: &[u32]) -> Self {
        let num_hashes = if hashes.stride == 0 {
            0
        } else {
            hashes.data.len() / hashes.stride
        };
        let is_identity =
            indexed_ids.len() == num_hashes && indexed_ids.iter().enumerate().all(|(i, &id)| id as usize == i);
        let (valid_ids, indexed_data) = if is_identity {
            (indexed_ids.to_vec(), None)
        } else {
            let mut valid = Vec::with_capacity(indexed_ids.len());
            let mut packed = Vec::with_capacity(indexed_ids.len().saturating_mul(hashes.stride));
            for &id in indexed_ids {
                if (id as usize) < num_hashes {
                    valid.push(id);
                    packed.extend_from_slice(hashes.slice(id));
                }
            }
            (valid, Some(packed))
        };
        Self {
            hashes,
            indexed_ids: valid_ids,
            indexed_data,
        }
    }

    fn find_into<F>(&self, query_id: u32, tolerance: u32, mut on_match: F)
    where
        F: FnMut(u32, u32),
    {
        let stride = self.hashes.stride;
        if stride == 0 {
            return;
        }
        let query = self.hashes.slice(query_id);
        let data = self.indexed_data.as_deref().unwrap_or(&self.hashes.data);
        for (cand_hash, &cand_id) in data.chunks_exact(stride).zip(self.indexed_ids.iter()) {
            let dist = hamming_bitwise_fast(query, cand_hash);
            if dist <= tolerance {
                on_match(dist, cand_id);
            }
        }
    }
}

struct VarLenMetric {
    hashes: Arc<Vec<ImHash>>,
}

impl Metric<u32> for VarLenMetric {
    fn distance(&self, a: &u32, b: &u32) -> u32 {
        let sa = self.hashes.get(*a as usize).map_or(&[][..], Vec::as_slice);
        let sb = self.hashes.get(*b as usize).map_or(&[][..], Vec::as_slice);
        hamming_var_len(sa, sb)
    }

    fn threshold_distance(&self, a: &u32, b: &u32, threshold: u32) -> Option<u32> {
        let d = self.distance(a, b);
        (d <= threshold).then_some(d)
    }
}

/// Adaptive exact Hamming-distance search index over dense `u32` hash IDs.
///
/// Automatically selects the fastest exact structure for the hash size and
/// tolerance:
/// - 64-bit hashes (`hash_size = 8`) with `1 <= tolerance <= 16`: Multi-Index Hashing (`Mih64Index`)
/// - 64-bit hashes with small count or `tolerance > 16`: contiguous `u64` scan (`Flat64Index`)
/// - Uniform multi-byte hashes (`hash_size = 16 / 32 / 64`): contiguous flat byte storage
///   backed by either a `u32`-ID `BKTree` or direct contiguous scan when `tolerance` exceeds
///   the BK-tree pruning regime (`tolerance >= 2 * sqrt(bits)`)
/// - Mixed-length fallback: `u32`-ID `BKTree`
pub(crate) enum HashSearchIndex {
    Mih64(Mih64Index),
    Flat64(Flat64Index),
    FlatBytesBKTree(BKTree<u32, FlatByteMetric>),
    FlatBytesLinear(FlatBytesLinearIndex),
    VarLenBKTree(BKTree<u32, VarLenMetric>),
}

impl HashSearchIndex {
    pub(crate) fn build(hashes: &[ImHash], indexed_ids: &[u32], tolerance: u32) -> Self {
        let uniform_len = hashes
            .first()
            .map(Vec::len)
            .filter(|&len| len > 0 && hashes.iter().all(|h| h.len() == len));

        match uniform_len {
            Some(8) => {
                let hashes_u64: Vec<u64> = hashes
                    .iter()
                    .map(|h| {
                        let arr: [u8; 8] = h.as_slice().try_into().unwrap_or([0u8; 8]);
                        u64::from_ne_bytes(arr)
                    })
                    .collect();

                if let Some(num_chunks) = select_mih64_chunks(tolerance, indexed_ids.len()) {
                    Self::Mih64(Mih64Index::build(hashes_u64, indexed_ids, tolerance, num_chunks))
                } else {
                    Self::Flat64(Flat64Index::build(hashes_u64, indexed_ids))
                }
            }
            Some(stride) => {
                let flat = FlatByteHashes::from_hashes(hashes, stride);
                let total_bits = (stride as u64).saturating_mul(8);
                let tol_sq = u64::from(tolerance).saturating_mul(u64::from(tolerance));
                // In high-dimensional balanced Hamming spaces, distance std-dev is sqrt(bits)/2.
                // Once tolerance >= 2*sqrt(bits) (4*sigma -> tol^2 >= 4*bits), a BK-tree visits
                // virtually every node, so a direct contiguous scan avoids tree build + traversal cost.
                if indexed_ids.len() < LINEAR_SCAN_THRESHOLD || tol_sq >= total_bits.saturating_mul(4) {
                    Self::FlatBytesLinear(FlatBytesLinearIndex::build(flat, indexed_ids))
                } else {
                    let metric = FlatByteMetric { hashes: Arc::new(flat) };
                    let mut tree = BKTree::new(metric);
                    for &id in indexed_ids {
                        tree.add(id);
                    }
                    Self::FlatBytesBKTree(tree)
                }
            }
            None => {
                let metric = VarLenMetric {
                    hashes: Arc::new(hashes.to_vec()),
                };
                let mut tree = BKTree::new(metric);
                for &id in indexed_ids {
                    tree.add(id);
                }
                Self::VarLenBKTree(tree)
            }
        }
    }

    pub(crate) fn new_scratch(&self) -> SearchScratch {
        match self {
            Self::Mih64(mih) => SearchScratch::new(mih.hashes.len()),
            Self::Flat64(_) | Self::FlatBytesBKTree(_) | Self::FlatBytesLinear(_) | Self::VarLenBKTree(_) => {
                SearchScratch::new(0)
            }
        }
    }

    pub(crate) fn find_into<F>(&self, query_id: u32, tolerance: u32, scratch: &mut SearchScratch, mut on_match: F)
    where
        F: FnMut(u32, u32),
    {
        match self {
            Self::Mih64(mih) => mih.find_into(query_id, tolerance, scratch, on_match),
            Self::Flat64(flat) => flat.find_into(query_id, tolerance, on_match),
            Self::FlatBytesBKTree(tree) => {
                tree.find_into(&query_id, tolerance, &mut scratch.bk_candidates, |dist, &cand_id| {
                    on_match(dist, cand_id);
                });
            }
            Self::FlatBytesLinear(linear) => linear.find_into(query_id, tolerance, on_match),
            Self::VarLenBKTree(tree) => {
                tree.find_into(&query_id, tolerance, &mut scratch.bk_candidates, |dist, &cand_id| {
                    on_match(dist, cand_id);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use rand::{RngExt, SeedableRng, rngs::StdRng};

    use super::*;

    fn brute_force(hashes: &[ImHash], indexed_ids: &[u32], query_id: u32, tolerance: u32) -> Vec<(u32, u32)> {
        let q = &hashes[query_id as usize];
        let mut res: Vec<(u32, u32)> = indexed_ids
            .iter()
            .filter_map(|&id| {
                let d = hamming_bitwise_fast(q, &hashes[id as usize]);
                (d <= tolerance).then_some((d, id))
            })
            .collect();
        res.sort_unstable();
        res
    }

    fn index_find(index: &HashSearchIndex, query_id: u32, tolerance: u32, scratch: &mut SearchScratch) -> Vec<(u32, u32)> {
        let mut res = Vec::new();
        index.find_into(query_id, tolerance, scratch, |d, id| res.push((d, id)));
        let before_dedup = res.len();
        res.sort_unstable();
        res.dedup();
        assert_eq!(
            res.len(),
            before_dedup,
            "search index must never emit duplicate candidate IDs"
        );
        res
    }

    fn make_clustered_hashes(byte_len: usize, count: usize, max_flip: usize, seed: u64) -> Vec<ImHash> {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut seen = HashSet::with_capacity(count);
        let mut out = Vec::with_capacity(count);
        while out.len() < count {
            let base: Vec<u8> = (0..byte_len).map(|_| rng.random::<u8>()).collect();
            for _ in 0..4 {
                if out.len() >= count {
                    break;
                }
                let mut h = base.clone();
                let flips = rng.random_range(0..=max_flip);
                for _ in 0..flips {
                    let bit = rng.random_range(0..byte_len * 8);
                    h[bit / 8] ^= 1 << (bit % 8);
                }
                if seen.insert(h.clone()) {
                    out.push(h);
                }
            }
        }
        out
    }

    #[test]
    fn mih64_exact_match_across_all_tolerances() {
        let hashes = make_clustered_hashes(8, 600, 18, 42);
        let indexed_ids: Vec<u32> = (0..hashes.len() as u32).collect();

        for tolerance in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 20] {
            let index = HashSearchIndex::build(&hashes, &indexed_ids, tolerance);
            if select_mih64_chunks(tolerance, indexed_ids.len()).is_some() {
                assert!(matches!(index, HashSearchIndex::Mih64(_)));
            } else {
                assert!(matches!(index, HashSearchIndex::Flat64(_)));
            }
            let mut scratch = index.new_scratch();
            for query_id in (0..hashes.len() as u32).step_by(17) {
                let got = index_find(&index, query_id, tolerance, &mut scratch);
                let expected = brute_force(&hashes, &indexed_ids, query_id, tolerance);
                assert_eq!(got, expected, "mismatch at tolerance={tolerance}, query_id={query_id}");
            }
        }
    }

    #[test]
    fn adaptive_selection_prefers_flat64_when_random_probe_cost_dominates() {
        assert!(select_mih64_chunks(14, 500).is_none());
        assert!(select_mih64_chunks(16, 500).is_none());
        assert!(select_mih64_chunks(14, 2500).is_none());
        assert!(select_mih64_chunks(16, 2500).is_none());
        assert!(select_mih64_chunks(4, 2500).is_some());
        assert!(select_mih64_chunks(8, 2500).is_some());
        assert!(select_mih64_chunks(11, 2500).is_some());
        assert!(select_mih64_chunks(12, 2500).is_some());
    }

    #[test]
    fn permute_bits_64_is_bijection_and_preserves_hamming_distance() {
        let mut seen = 0u64;
        for bit in 0..64u32 {
            let mapped = permute_bits_64(1u64 << bit);
            assert_eq!(mapped.count_ones(), 1);
            assert_eq!(seen & mapped, 0, "collision at input bit {bit}");
            seen |= mapped;
        }
        assert_eq!(seen, u64::MAX);

        let mut rng = StdRng::seed_from_u64(12345);
        for _ in 0..200 {
            let a = rng.random::<u64>();
            let b = rng.random::<u64>();
            assert_eq!(
                (a ^ b).count_ones(),
                (permute_bits_64(a) ^ permute_bits_64(b)).count_ones()
            );
        }
    }

    #[test]
    fn mih64_handles_reference_subset_queries() {
        let hashes = make_clustered_hashes(8, 400, 10, 99);
        // Query IDs 0..100 are NOT in indexed_ids (simulating reference folder queries).
        let indexed_ids: Vec<u32> = (100..hashes.len() as u32).collect();

        for tolerance in [1, 4, 8, 11, 16] {
            let index = HashSearchIndex::build(&hashes, &indexed_ids, tolerance);
            let mut scratch = index.new_scratch();
            for query_id in 0..100u32 {
                let got = index_find(&index, query_id, tolerance, &mut scratch);
                let expected = brute_force(&hashes, &indexed_ids, query_id, tolerance);
                assert_eq!(got, expected, "subset mismatch at tolerance={tolerance}, query_id={query_id}");
            }
        }
    }

    #[test]
    fn multibyte_flat_bktree_and_linear_match_brute_force() {
        for (byte_len, tolerances) in [
            (32usize, [3u32, 16, 40].as_slice()),
            (128, [10u32, 32, 80].as_slice()),
            (512, [20u32, 160].as_slice()),
        ] {
            let hashes = make_clustered_hashes(byte_len, 220, 40, byte_len as u64);
            let indexed_ids: Vec<u32> = (0..hashes.len() as u32).collect();

            for &tolerance in tolerances {
                let index = HashSearchIndex::build(&hashes, &indexed_ids, tolerance);
                let mut scratch = index.new_scratch();
                for query_id in (0..hashes.len() as u32).step_by(11) {
                    let got = index_find(&index, query_id, tolerance, &mut scratch);
                    let expected = brute_force(&hashes, &indexed_ids, query_id, tolerance);
                    assert_eq!(
                        got, expected,
                        "mismatch at byte_len={byte_len}, tolerance={tolerance}, query_id={query_id}"
                    );
                }
            }
        }
    }

    #[test]
    fn scratch_generation_wraparound_preserves_exact_results() {
        let hashes = make_clustered_hashes(8, 200, 6, 7);
        let indexed_ids: Vec<u32> = (0..hashes.len() as u32).collect();
        let index = HashSearchIndex::build(&hashes, &indexed_ids, 4);
        let mut scratch = index.new_scratch();
        scratch.cur_gen = u16::MAX - 2;

        for query_id in 0..10u32 {
            let got = index_find(&index, query_id, 4, &mut scratch);
            let expected = brute_force(&hashes, &indexed_ids, query_id, 4);
            assert_eq!(got, expected, "wraparound mismatch at query_id={query_id}");
        }
    }

    #[test]
    fn var_len_bktree_handles_mismatched_hash_lengths() {
        let hashes: Vec<ImHash> = vec![
            vec![0x00, 0x00],
            vec![0x00, 0x01],
            vec![0x00, 0x00, 0xFF],
            vec![],
        ];
        let indexed_ids: Vec<u32> = vec![0, 1, 2, 3];
        let index = HashSearchIndex::build(&hashes, &indexed_ids, 4);
        let mut scratch = index.new_scratch();
        let got = index_find(&index, 0, 4, &mut scratch);
        assert_eq!(got, vec![(0, 0), (1, 1)]);
        let got_empty = index_find(&index, 3, 1, &mut scratch);
        assert_eq!(got_empty, vec![(0, 3)]);
    }

    #[test]
    fn flat_bytes_linear_filters_out_of_range_ids() {
        let hashes: Vec<ImHash> = vec![vec![0x00; 32], vec![0x01; 32]];
        let flat = FlatByteHashes::from_hashes(&hashes, 32);
        let index = FlatBytesLinearIndex::build(flat, &[99, 1, 0]);
        assert_eq!(index.indexed_ids, vec![1, 0]);
        let mut found = Vec::new();
        index.find_into(0, 0, |d, id| found.push((d, id)));
        assert_eq!(found, vec![(0, 0)]);
    }
}
