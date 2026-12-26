use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use czkawka_core::common::image::{
    ImgResizeOptions, LoadedImage, decode_thumbnail_as_rgba, encode_rgba_as_thumbnail, load_image_from_path_lenient,
};
use log::trace;

pub enum ThumbnailData {
    Loaded(Vec<u8>, u32, u32),
    Placeholder,
    Evict,
}

pub struct ThumbnailResult {
    pub scan_id: u32,
    pub item_gen: u64,
    pub group_idx: usize,
    pub item_idx: usize,
    pub path: String,
    pub data: ThumbnailData,
}

pub struct ThumbTask {
    pub group_idx: usize,
    pub item_idx: usize,
    pub path: String,
}

fn get_total_ram_mb() -> u64 {
    if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
        for line in content.lines() {
            if line.starts_with("MemTotal:")
                && let Some(kb_str) = line.split_whitespace().nth(1)
                && let Ok(kb) = kb_str.parse::<u64>()
            {
                return kb / 1024;
            }
        }
    }
    4096
}

pub fn cache_limit_bytes() -> u64 {
    let ram_mb = get_total_ram_mb();
    #[cfg(target_os = "android")]
    let limit_mb: u64 = if ram_mb <= 2048 {
        48
    } else if ram_mb <= 4096 {
        96
    } else if ram_mb <= 8192 {
        160
    } else {
        256
    };
    #[cfg(not(target_os = "android"))]
    let limit_mb: u64 = if ram_mb <= 2048 {
        128
    } else if ram_mb <= 4096 {
        256
    } else if ram_mb <= 8192 {
        512
    } else {
        1024
    };
    limit_mb * 1024 * 1024
}

const MAX_DISK_THUMBNAIL_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const MTIME_REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

pub fn thumbnail_cache_dir() -> PathBuf {
    #[cfg(target_os = "android")]
    {
        let base = crate::android_cache_path().unwrap_or("/data/data/io.github.qarmin.cedinia/cache");
        PathBuf::from(base).join("img_thumbnails")
    }
    #[cfg(not(target_os = "android"))]
    {
        let base = std::env::var("XDG_CACHE_HOME").map_or_else(
            |_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache"),
            PathBuf::from,
        );
        base.join("cedinia").join("img_thumbnails")
    }
}

fn cache_key(path: &str, mtime_secs: u64, file_size: u64) -> String {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    path.hash(&mut h);
    mtime_secs.hash(&mut h);
    file_size.hash(&mut h);
    format!("{:016x}.thumb", h.finish())
}

fn try_read_thumbnail_cache(cache_path: &Path) -> Option<(Vec<u8>, u32, u32)> {
    decode_thumbnail_as_rgba(&std::fs::read(cache_path).ok()?).ok()
}

fn try_write_thumbnail_cache(cache_path: &Path, rgba: &[u8], w: u32, h: u32) {
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = cache_path.with_extension(format!("{}.{}.tmp", std::process::id(), seq));
    let written =
        encode_rgba_as_thumbnail(rgba, w, h).and_then(|bytes| std::fs::write(&tmp, bytes).map_err(|e| e.to_string()));
    if written.is_ok() {
        if std::fs::rename(&tmp, cache_path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub fn make_placeholder_image() -> slint::Image {
    const W: u32 = 32;
    const H: u32 = 32;
    const CELL: u32 = 16;
    let mut rgba = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let off = ((y * W + x) * 4) as usize;
            let v = if ((x / CELL) + (y / CELL)).is_multiple_of(2) {
                160u8
            } else {
                80u8
            };
            rgba[off] = v;
            rgba[off + 1] = v;
            rgba[off + 2] = v;
            rgba[off + 3] = 255;
        }
    }
    rgba_to_slint_image(&rgba, W, H)
}

pub fn rgba_to_slint_image(rgba: &[u8], width: u32, height: u32) -> slint::Image {
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba, width, height);
    slint::Image::from_rgba8(buffer)
}

pub fn load_and_resize_thumbnail(path: &str, cache_dir: &Path) -> Option<(Vec<u8>, u32, u32)> {
    let meta = std::fs::metadata(path).ok();
    let (mtime_secs, file_size) = meta.as_ref().map_or((0, 0), |m| {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        (mtime, m.len())
    });

    let cache_file = cache_dir.join(cache_key(path, mtime_secs, file_size));

    if let Some(cached) = try_read_thumbnail_cache(&cache_file) {
        let needs_touch = std::fs::metadata(&cache_file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age >= MTIME_REFRESH_INTERVAL);
        if needs_touch {
            let touched = std::fs::File::options()
                .write(true)
                .open(&cache_file)
                .and_then(|f| f.set_modified(SystemTime::now()));
            if let Err(e) = touched {
                trace!("Failed to refresh mtime of {}: {e}", cache_file.display());
            }
        }
        trace!("Loaded thumbnail from cache for {path} ({file_size} bytes)");
        return Some(cached);
    }
    trace!("Generating thumbnail for {path} ({file_size} bytes)");
    let loaded_data = load_image_from_path_lenient(
        path,
        Some(ImgResizeOptions {
            max_width: 256,
            max_height: 256,
        }),
    )
    .ok()?;

    let LoadedImage {
        image,
        original_width,
        original_height,
    } = loaded_data;

    let should_cache = original_width >= 256 || original_height >= 256;

    let (w, h) = (image.width(), image.height());
    let raw = image.into_rgba8();

    if should_cache {
        trace!("Caching thumbnail for {path} at {w}x{h}");
        try_write_thumbnail_cache(&cache_file, &raw, w, h);
    } else {
        trace!("Not caching thumbnail for {path} since it's smaller than 256x256 ({original_width}x{original_height})");
    }

    Some((raw, w, h))
}

pub fn cleanup_old_thumbnails() {
    let cache_dir = thumbnail_cache_dir();
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_hours(720))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut survivors: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total_bytes: u64 = 0;

    if let Ok(entries) = std::fs::read_dir(&cache_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = entry.metadata() {
                if !meta.is_file() {
                    continue;
                }
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if modified < cutoff {
                    let _ = std::fs::remove_file(&path);
                } else {
                    let len = meta.len();
                    total_bytes = total_bytes.saturating_add(len);
                    survivors.push((modified, len, path));
                }
            }
        }
    }

    if total_bytes > MAX_DISK_THUMBNAIL_CACHE_BYTES {
        // Evict oldest cached thumbnails first until under the disk cap.
        survivors.sort_unstable_by_key(|(mtime, _, _)| *mtime);
        for (_, len, path) in survivors {
            if total_bytes <= MAX_DISK_THUMBNAIL_CACHE_BYTES {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
            }
        }
    }
}

struct LoadedThumbMeta {
    group_idx: usize,
    item_idx: usize,
    bytes: u64,
    last_used_tick: u64,
}

struct ThumbQueueState {
    queue: VecDeque<ThumbTask>,
    queued_paths: HashSet<String>,
    in_flight: HashSet<String>,
    loaded: HashMap<String, LoadedThumbMeta>,
    event_seq: u64,
    used_bytes: u64,
    tick: u64,
    min_active_tick: u64,
}

/// Viewport-driven, LRU-bounded thumbnail loader.
///
/// Decodes only requested groups (with prefetch neighbors) and evicts least-recently-used
/// thumbnails outside the active window back to the shared placeholder when RAM reaches
/// `cache_limit_bytes()`, while keeping disk cache warm for instant reload on scroll-back.
pub struct ThumbnailManager {
    scan_id: u32,
    limit_bytes: u64,
    cancel: AtomicBool,
    state: Mutex<ThumbQueueState>,
    cvar: Condvar,
}

impl ThumbnailManager {
    pub fn start(scan_id: u32, tx: std::sync::mpsc::SyncSender<ThumbnailResult>) -> Arc<Self> {
        let cache_dir = thumbnail_cache_dir();
        let _ = std::fs::create_dir_all(&cache_dir);
        let cache_dir = Arc::new(cache_dir);

        let manager = Arc::new(Self {
            scan_id,
            limit_bytes: cache_limit_bytes(),
            cancel: AtomicBool::new(false),
            state: Mutex::new(ThumbQueueState {
                queue: VecDeque::new(),
                queued_paths: HashSet::new(),
                in_flight: HashSet::new(),
                loaded: HashMap::new(),
                event_seq: 0,
                used_bytes: 0,
                tick: 0,
                min_active_tick: 0,
            }),
            cvar: Condvar::new(),
        });

        let num_workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
        for _ in 0..num_workers {
            let mgr = Arc::clone(&manager);
            let worker_tx = tx.clone();
            let dir = Arc::clone(&cache_dir);
            std::thread::spawn(move || mgr.worker_loop(&worker_tx, &dir));
        }

        manager
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Ok(mut st) = self.state.lock() {
            st.queue.clear();
            st.queued_paths.clear();
        }
        self.cvar.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Requests thumbnail loading for a batch of visible + prefetched items.
    /// Already-loaded items refresh their LRU tick and live `(group_idx, item_idx)` hint;
    /// unloaded items are pushed to the front of the LIFO queue so newly visible groups load first.
    pub fn request_tasks(&self, tasks: Vec<ThumbTask>) {
        if self.is_cancelled() || tasks.is_empty() {
            return;
        }
        let mut wake = false;
        if let Ok(mut st) = self.state.lock() {
            st.tick = st.tick.saturating_add(1);
            let cur_tick = st.tick;
            // Protect items touched in recent scroll windows from immediate eviction.
            st.min_active_tick = cur_tick.saturating_sub(2);

            for task in tasks.into_iter().rev() {
                if let Some(meta) = st.loaded.get_mut(&task.path) {
                    meta.last_used_tick = cur_tick;
                    meta.group_idx = task.group_idx;
                    meta.item_idx = task.item_idx;
                    continue;
                }
                if st.in_flight.contains(&task.path) {
                    continue;
                }
                if st.queued_paths.contains(&task.path) {
                    // Promote to front so the most recently visible group decodes first.
                    if let Some(pos) = st.queue.iter().position(|t| t.path == task.path)
                        && let Some(existing) = st.queue.remove(pos)
                    {
                        st.queue.push_front(ThumbTask {
                            group_idx: task.group_idx,
                            item_idx: task.item_idx,
                            path: existing.path,
                        });
                    }
                    continue;
                }
                st.queued_paths.insert(task.path.clone());
                st.queue.push_front(task);
                wake = true;
            }
        }
        if wake {
            self.cvar.notify_all();
        }
    }

    fn collect_evictions(
        st: &mut ThumbQueueState,
        limit: u64,
        protected_path: &str,
    ) -> Vec<(u64, usize, usize, String)> {
        let mut evictions = Vec::new();
        while st.used_bytes > limit {
            // Prefer evicting the oldest thumbnail outside the active scroll window.
            let candidate_inactive = st
                .loaded
                .iter()
                .filter(|(p, m)| p.as_str() != protected_path && m.last_used_tick < st.min_active_tick)
                .min_by_key(|(_, m)| m.last_used_tick)
                .map(|(p, _)| p.clone());

            let victim_path = candidate_inactive.or_else(|| {
                st.loaded
                    .iter()
                    .filter(|(p, _)| p.as_str() != protected_path)
                    .min_by_key(|(_, m)| m.last_used_tick)
                    .map(|(p, _)| p.clone())
            });

            let Some(path) = victim_path else {
                break;
            };
            if let Some(meta) = st.loaded.remove(&path) {
                st.used_bytes = st.used_bytes.saturating_sub(meta.bytes);
                st.event_seq = st.event_seq.saturating_add(1);
                evictions.push((st.event_seq, meta.group_idx, meta.item_idx, path));
            }
        }
        evictions
    }

    fn worker_loop(&self, tx: &std::sync::mpsc::SyncSender<ThumbnailResult>, cache_dir: &Path) {
        loop {
            let task = {
                let Ok(mut st) = self.state.lock() else {
                    break;
                };
                loop {
                    if self.is_cancelled() {
                        return;
                    }
                    if let Some(t) = st.queue.pop_front() {
                        st.queued_paths.remove(&t.path);
                        if st.loaded.contains_key(&t.path) || st.in_flight.contains(&t.path) {
                            continue;
                        }
                        st.in_flight.insert(t.path.clone());
                        break t;
                    }
                    st = match self.cvar.wait(st) {
                        Ok(guard) => guard,
                        Err(_) => return,
                    };
                }
            };

            if self.is_cancelled() {
                if let Ok(mut st) = self.state.lock() {
                    st.in_flight.remove(&task.path);
                }
                return;
            }

            let decoded = load_and_resize_thumbnail(&task.path, cache_dir);

            let (item_gen, data, evictions) = {
                let Ok(mut st) = self.state.lock() else {
                    break;
                };
                st.in_flight.remove(&task.path);
                if self.is_cancelled() {
                    return;
                }
                match decoded {
                    Some((rgba, w, h)) => {
                        let bytes = rgba.len() as u64;
                        st.tick = st.tick.saturating_add(1);
                        let cur_tick = st.tick;
                        let prev_bytes = st.loaded.insert(
                            task.path.clone(),
                            LoadedThumbMeta {
                                group_idx: task.group_idx,
                                item_idx: task.item_idx,
                                bytes,
                                last_used_tick: cur_tick,
                            },
                        );
                        if let Some(old) = prev_bytes {
                            st.used_bytes = st.used_bytes.saturating_sub(old.bytes);
                        }
                        st.used_bytes = st.used_bytes.saturating_add(bytes);
                        let evicts = Self::collect_evictions(&mut st, self.limit_bytes, &task.path);
                        st.event_seq = st.event_seq.saturating_add(1);
                        (st.event_seq, ThumbnailData::Loaded(rgba, w, h), evicts)
                    }
                    None => {
                        st.event_seq = st.event_seq.saturating_add(1);
                        (st.event_seq, ThumbnailData::Placeholder, Vec::new())
                    }
                }
            };

            for (ev_seq, ev_g, ev_i, ev_path) in evictions {
                if self.is_cancelled() {
                    return;
                }
                if tx
                    .send(ThumbnailResult {
                        scan_id: self.scan_id,
                        item_gen: ev_seq,
                        group_idx: ev_g,
                        item_idx: ev_i,
                        path: ev_path,
                        data: ThumbnailData::Evict,
                    })
                    .is_err()
                {
                    return;
                }
            }

            if self.is_cancelled() {
                return;
            }
            if tx
                .send(ThumbnailResult {
                    scan_id: self.scan_id,
                    item_gen,
                    group_idx: task.group_idx,
                    item_idx: task.item_idx,
                    path: task.path,
                    data,
                })
                .is_err()
            {
                return;
            }
        }
    }
}
