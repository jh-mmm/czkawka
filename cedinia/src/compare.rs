use std::{
    cell::RefCell,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};

use czkawka_core::{
    common::image::{ImgResizeOptions, load_image_from_path_lenient},
    re_exported::{ColorType, Image, ResizeFilter},
};
use log::error;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    AppState, CompareImageData, MainWindow,
    callbacks::selection_ops::full_path_of,
    common::IntDataSimilarImages,
};

const COMPARE_PREVIEW_MAX_DIM: u32 = 1600;

struct CachedCompareSide {
    path: String,
    data: Arc<Vec<u8>>,
    width: u32,
    height: u32,
}

static LEFT_CACHE: Mutex<Option<CachedCompareSide>> = Mutex::new(None);
static RIGHT_CACHE: Mutex<Option<CachedCompareSide>> = Mutex::new(None);

fn store_side_cache(slot: &Mutex<Option<CachedCompareSide>>, path: &str, raw: &RawPixels) {
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(CachedCompareSide {
            path: path.to_string(),
            data: Arc::clone(&raw.data),
            width: raw.width,
            height: raw.height,
        });
    }
}

fn side_cache_matches(slot: &Mutex<Option<CachedCompareSide>>, path: &str) -> bool {
    slot.lock()
        .ok()
        .is_some_and(|guard| guard.as_ref().is_some_and(|c| c.path == path))
}

fn load_cached_side(slot: &Mutex<Option<CachedCompareSide>>, path: &str) -> Option<RawPixels> {
    let guard = slot.lock().ok()?;
    let cached = guard.as_ref()?;
    if cached.path == path {
        Some(RawPixels {
            data: Arc::clone(&cached.data),
            width: cached.width,
            height: cached.height,
        })
    } else {
        None
    }
}

struct CompareOpenJob {
    left_path: String,
    right_path: String,
    same_path: bool,
    left_idx: i32,
    right_idx: i32,
    load_total: i32,
    cancel: Arc<AtomicBool>,
    open_gen_counter: Arc<AtomicU64>,
    open_gen_val: u64,
    weak: slint::Weak<MainWindow>,
}

struct CompareSideJob {
    is_left: bool,
    path: String,
    gen_counter: Arc<AtomicU64>,
    gen_val: u64,
    weak: slint::Weak<MainWindow>,
}

struct CompareDiffJob {
    left_path: String,
    right_path: String,
    gen_counter: Arc<AtomicU64>,
    gen_val: u64,
    weak: slint::Weak<MainWindow>,
}

#[derive(Default)]
struct CompareWorkerQueue {
    open: Option<CompareOpenJob>,
    left: Option<CompareSideJob>,
    right: Option<CompareSideJob>,
    diff: Option<CompareDiffJob>,
}

struct CompareWorker {
    queue: Mutex<CompareWorkerQueue>,
    cvar: Condvar,
}

enum CompareTask {
    Open(CompareOpenJob),
    Side(CompareSideJob),
    Diff(CompareDiffJob),
}

fn compare_worker() -> &'static Arc<CompareWorker> {
    static WORKER: OnceLock<Arc<CompareWorker>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let worker = Arc::new(CompareWorker {
            queue: Mutex::new(CompareWorkerQueue::default()),
            cvar: Condvar::new(),
        });
        let w = Arc::clone(&worker);
        thread::spawn(move || {
            loop {
                let task = {
                    let Ok(mut q) = w.queue.lock() else {
                        return;
                    };
                    loop {
                        if let Some(job) = q.open.take() {
                            break CompareTask::Open(job);
                        }
                        if let Some(job) = q.left.take() {
                            break CompareTask::Side(job);
                        }
                        if let Some(job) = q.right.take() {
                            break CompareTask::Side(job);
                        }
                        if let Some(job) = q.diff.take() {
                            break CompareTask::Diff(job);
                        }
                        q = match w.cvar.wait(q) {
                            Ok(guard) => guard,
                            Err(_) => return,
                        };
                    }
                };
                match task {
                    CompareTask::Open(job) => run_open_job(job),
                    CompareTask::Side(job) => run_side_job(job),
                    CompareTask::Diff(job) => run_diff_job(job),
                }
            }
        });
        worker
    })
}

fn run_side_job(job: CompareSideJob) {
    if job.gen_counter.load(Ordering::Relaxed) != job.gen_val {
        return;
    }
    let raw = load_raw_image(&job.path, COMPARE_PREVIEW_MAX_DIM, COMPARE_PREVIEW_MAX_DIM);
    if job.gen_counter.load(Ordering::Relaxed) != job.gen_val {
        return;
    }
    let _ = job.weak.upgrade_in_event_loop(move |app| {
        if job.gen_counter.load(Ordering::Relaxed) == job.gen_val {
            if let Some(raw) = raw {
                let cache = if job.is_left { &LEFT_CACHE } else { &RIGHT_CACHE };
                store_side_cache(cache, &job.path, &raw);
                let img = raw.into_slint_image();
                if img.size().width > 0 {
                    let st = app.global::<AppState>();
                    if job.is_left {
                        st.set_compare_left_image(img);
                    } else {
                        st.set_compare_right_image(img);
                    }
                }
            }
            if app.global::<AppState>().get_compare_diff_active() {
                trigger_diff_compute(&app);
            }
        }
    });
}

fn run_diff_job(job: CompareDiffJob) {
    if job.gen_counter.load(Ordering::Relaxed) != job.gen_val {
        return;
    }
    let diff = compute_diff_image(&job.left_path, &job.right_path);
    if job.gen_counter.load(Ordering::Relaxed) != job.gen_val {
        return;
    }
    let _ = job.weak.upgrade_in_event_loop(move |app| {
        if job.gen_counter.load(Ordering::Relaxed) != job.gen_val {
            return;
        }
        let st = app.global::<AppState>();
        if let Some(raw) = diff {
            let img = raw.into_slint_image();
            if img.size().width > 0 {
                st.set_compare_diff_image(img);
                st.set_compare_diff_failed(false);
            } else {
                st.set_compare_diff_failed(true);
            }
        } else {
            st.set_compare_diff_failed(true);
        }
    });
}

fn run_open_job(job: CompareOpenJob) {
    let CompareOpenJob {
        left_path,
        right_path,
        same_path,
        left_idx,
        right_idx,
        load_total,
        cancel,
        open_gen_counter,
        open_gen_val,
        weak,
    } = job;
    if cancel.load(Ordering::Relaxed) {
        if open_gen_counter.load(Ordering::Relaxed) == open_gen_val {
            let gen_check = Arc::clone(&open_gen_counter);
            let _ = weak.upgrade_in_event_loop(move |app| {
                if gen_check.load(Ordering::Relaxed) == open_gen_val {
                    close_compare(&app);
                }
            });
        }
        return;
    }

    let left_full = load_raw_image(&left_path, COMPARE_PREVIEW_MAX_DIM, COMPARE_PREVIEW_MAX_DIM);
    if !cancel.load(Ordering::Relaxed) && open_gen_counter.load(Ordering::Relaxed) == open_gen_val {
        if let Some(ref r) = left_full {
            store_side_cache(&LEFT_CACHE, &left_path, r);
        }
        let gen_for_progress = Arc::clone(&open_gen_counter);
        let _ = weak.upgrade_in_event_loop(move |app| {
            if gen_for_progress.load(Ordering::Relaxed) == open_gen_val {
                app.global::<AppState>().set_compare_loading_current(1);
            }
        });
    }

    let right_full = if same_path || cancel.load(Ordering::Relaxed) {
        left_full.as_ref().map(|r| RawPixels {
            data: Arc::clone(&r.data),
            width: r.width,
            height: r.height,
        })
    } else {
        load_raw_image(&right_path, COMPARE_PREVIEW_MAX_DIM, COMPARE_PREVIEW_MAX_DIM)
    };
    if !cancel.load(Ordering::Relaxed)
        && open_gen_counter.load(Ordering::Relaxed) == open_gen_val
        && let Some(ref r) = right_full
    {
        store_side_cache(&RIGHT_CACHE, &right_path, r);
    }

    if cancel.load(Ordering::Relaxed) {
        if open_gen_counter.load(Ordering::Relaxed) == open_gen_val {
            let gen_check = Arc::clone(&open_gen_counter);
            let _ = weak.upgrade_in_event_loop(move |app| {
                if gen_check.load(Ordering::Relaxed) == open_gen_val {
                    close_compare(&app);
                }
            });
        }
        return;
    }

    let _ = weak.upgrade_in_event_loop(move |app| {
        if open_gen_counter.load(Ordering::Relaxed) != open_gen_val {
            return;
        }
        let state = app.global::<AppState>();
        let left_img = left_full
            .map(RawPixels::into_slint_image)
            .filter(|img| img.size().width > 0)
            .unwrap_or_else(|| fallback_thumbnail_for_idx(&state, left_idx));
        let right_img = if same_path {
            left_img.clone()
        } else {
            right_full
                .map(RawPixels::into_slint_image)
                .filter(|img| img.size().width > 0)
                .unwrap_or_else(|| fallback_thumbnail_for_idx(&state, right_idx))
        };
        state.set_compare_left_image(left_img);
        state.set_compare_right_image(right_img);
        state.set_compare_loading_current(load_total);
        state.set_compare_loading(false);
        state.set_compare_cancelling(false);
        if state.get_compare_diff_active() {
            trigger_diff_compute(&app);
        }
    });
}

fn clear_side_caches() {
    if let Ok(mut guard) = LEFT_CACHE.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = RIGHT_CACHE.lock() {
        *guard = None;
    }
}

fn swap_side_caches() {
    let left = LEFT_CACHE.lock().ok().and_then(|mut g| g.take());
    let right = RIGHT_CACHE.lock().ok().and_then(|mut g| g.take());
    if let Ok(mut g) = LEFT_CACHE.lock() {
        *g = right;
    }
    if let Ok(mut g) = RIGHT_CACHE.lock() {
        *g = left;
    }
}

thread_local! {
    static CANCEL_TOKEN: RefCell<Arc<AtomicBool>> =
        RefCell::new(Arc::new(AtomicBool::new(false)));
}

fn new_cancel_token() -> Arc<AtomicBool> {
    let token = Arc::new(AtomicBool::new(false));
    CANCEL_TOKEN.with(|t| *t.borrow_mut() = token.clone());
    token
}

fn request_cancel() {
    CANCEL_TOKEN.with(|t| t.borrow().store(true, Ordering::Relaxed));
}

thread_local! {
    static DIFF_GEN: RefCell<Arc<AtomicU64>> =
        RefCell::new(Arc::new(AtomicU64::new(0)));
    // Separate counters for set-left / set-right thumbnail loads so they
    // don't cancel each other when both sides are updated in quick succession.
    static SET_LEFT_GEN: RefCell<Arc<AtomicU64>> =
        RefCell::new(Arc::new(AtomicU64::new(0)));
    static SET_RIGHT_GEN: RefCell<Arc<AtomicU64>> =
        RefCell::new(Arc::new(AtomicU64::new(0)));
    // Counter for open_group background loads - used to discard stale results
    // when the user navigates to another group before the previous load finishes.
    static OPEN_GEN: RefCell<Arc<AtomicU64>> =
        RefCell::new(Arc::new(AtomicU64::new(0)));
}

fn next_diff_gen() -> (Arc<AtomicU64>, u64) {
    DIFF_GEN.with(|g| {
        let arc = g.borrow().clone();
        let val = arc.fetch_add(1, Ordering::Relaxed) + 1;
        (arc, val)
    })
}

fn next_set_left_gen() -> (Arc<AtomicU64>, u64) {
    SET_LEFT_GEN.with(|g| {
        let arc = g.borrow().clone();
        let val = arc.fetch_add(1, Ordering::Relaxed) + 1;
        (arc, val)
    })
}

fn next_set_right_gen() -> (Arc<AtomicU64>, u64) {
    SET_RIGHT_GEN.with(|g| {
        let arc = g.borrow().clone();
        let val = arc.fetch_add(1, Ordering::Relaxed) + 1;
        (arc, val)
    })
}

fn next_open_gen() -> (Arc<AtomicU64>, u64) {
    OPEN_GEN.with(|g| {
        let arc = g.borrow().clone();
        let val = arc.fetch_add(1, Ordering::Relaxed) + 1;
        (arc, val)
    })
}

struct RawPixels {
    data: Arc<Vec<u8>>,
    width: u32,
    height: u32,
}

impl RawPixels {
    fn into_slint_image(self) -> slint::Image {
        let expected_len = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4);
        if self.width == 0 || self.height == 0 || self.data.len() != expected_len {
            return slint::Image::default();
        }
        let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&self.data, self.width, self.height);
        slint::Image::from_rgba8(buf)
    }
}

fn fallback_thumbnail_for_idx(state: &AppState, compare_idx: i32) -> slint::Image {
    usize::try_from(compare_idx)
        .ok()
        .and_then(|idx| state.get_compare_images().row_data(idx))
        .map(|row| row.thumbnail)
        .filter(|img| img.size().width > 0 && img.size().height > 0)
        .unwrap_or_default()
}

fn load_raw_image(path: &str, max_w: u32, max_h: u32) -> Option<RawPixels> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    match load_image_from_path_lenient(
        path,
        Some(ImgResizeOptions {
            max_width: max_w,
            max_height: max_h,
        }),
    ) {
        Ok(result) => {
            let (width, height) = (result.image.width(), result.image.height());
            let data = result.image.into_rgba8();
            let expected_len = (width as usize).saturating_mul(height as usize).saturating_mul(4);
            if width == 0 || height == 0 || data.len() != expected_len {
                error!(
                    "compare: invalid decoded buffer for \"{path}\" ({width}x{height}, {} bytes)",
                    data.len()
                );
                return None;
            }
            Some(RawPixels {
                data: Arc::new(data),
                width,
                height,
            })
        }
        Err(e) => {
            error!("compare: failed to load \"{path}\": {e}");
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum D4Transform {
    Identity,
    FlipH,
    FlipV,
    Rot180,
    Rot90,
    Rot270,
    FlipHRot90,
    FlipHRot270,
}

const ALL_D4_TRANSFORMS: [D4Transform; 8] = [
    D4Transform::Identity,
    D4Transform::FlipH,
    D4Transform::FlipV,
    D4Transform::Rot180,
    D4Transform::Rot90,
    D4Transform::Rot270,
    D4Transform::FlipHRot90,
    D4Transform::FlipHRot270,
];

fn apply_d4(img: &Image, transform: D4Transform) -> Image {
    match transform {
        D4Transform::Identity => img.clone(),
        D4Transform::FlipH => img.flip_horizontal(),
        D4Transform::FlipV => img.flip_vertical(),
        D4Transform::Rot180 => img.rotate180(),
        D4Transform::Rot90 => img.rotate90(),
        D4Transform::Rot270 => img.rotate270(),
        D4Transform::FlipHRot90 => img.flip_horizontal().rotate90(),
        D4Transform::FlipHRot270 => img.flip_horizontal().rotate270(),
    }
}

fn mean_abs_rgb_diff(a: &[u8], b: &[u8]) -> f32 {
    let ap = a.as_chunks::<4>().0;
    let bp = b.as_chunks::<4>().0;
    let count = ap.len().min(bp.len());
    if count == 0 {
        return f32::MAX;
    }
    let mut sum = 0u64;
    for (lp, rp) in ap.iter().zip(bp.iter()) {
        sum += u64::from(lp[0].abs_diff(rp[0]))
            + u64::from(lp[1].abs_diff(rp[1]))
            + u64::from(lp[2].abs_diff(rp[2]));
    }
    sum as f32 / (count as f32 * 3.0)
}

fn find_best_alignment(left_img: &Image, right_img: &Image) -> D4Transform {
    let (lw, lh) = (left_img.width(), left_img.height());
    let (pw, ph) = if lw >= lh {
        (32u32, ((u64::from(lh) * 32) / u64::from(lw.max(1))).max(1) as u32)
    } else {
        (((u64::from(lw) * 32) / u64::from(lh.max(1))).max(1) as u32, 32u32)
    };
    let Ok(left_small) = left_img.resize(pw, ph, ResizeFilter::Lanczos3) else {
        return D4Transform::Identity;
    };
    let left_rgba = left_small.into_rgba8();

    let (rw, rh) = (right_img.width(), right_img.height());
    let (rpw, rph) = if rw >= rh {
        (32u32, ((u64::from(rh) * 32) / u64::from(rw.max(1))).max(1) as u32)
    } else {
        (((u64::from(rw) * 32) / u64::from(rh.max(1))).max(1) as u32, 32u32)
    };
    let Ok(right_small) = right_img.resize(rpw, rph, ResizeFilter::Lanczos3) else {
        return D4Transform::Identity;
    };

    let mut identity_mad = f32::MAX;
    let mut best_transform = D4Transform::Identity;
    let mut best_mad = f32::MAX;

    for transform in ALL_D4_TRANSFORMS {
        let candidate = apply_d4(&right_small, transform);
        let cand_rgba = if (candidate.width(), candidate.height()) == (pw, ph) {
            candidate.into_rgba8()
        } else if let Ok(resized) = candidate.resize(pw, ph, ResizeFilter::Lanczos3) {
            resized.into_rgba8()
        } else {
            continue;
        };
        let mad = mean_abs_rgb_diff(&left_rgba, &cand_rgba);
        if transform == D4Transform::Identity {
            identity_mad = mad;
        }
        if mad < best_mad {
            best_mad = mad;
            best_transform = transform;
        }
    }

    // Only apply a non-identity transform when it clearly improves pixel alignment,
    // avoiding accidental flips on nearly symmetric or uniform images.
    if best_transform != D4Transform::Identity && best_mad < identity_mad * 0.85 && identity_mad - best_mad > 2.0 {
        best_transform
    } else {
        D4Transform::Identity
    }
}

fn compute_diff_image(left_path: &str, right_path: &str) -> Option<RawPixels> {
    let left = load_cached_side(&LEFT_CACHE, left_path)
        .or_else(|| load_cached_side(&RIGHT_CACHE, left_path))
        .or_else(|| load_raw_image(left_path, COMPARE_PREVIEW_MAX_DIM, COMPARE_PREVIEW_MAX_DIM))?;
    let right = load_cached_side(&RIGHT_CACHE, right_path)
        .or_else(|| load_cached_side(&LEFT_CACHE, right_path))
        .or_else(|| load_raw_image(right_path, COMPARE_PREVIEW_MAX_DIM, COMPARE_PREVIEW_MAX_DIM))?;

    let (w, h) = (left.width, left.height);

    let left_img = Image::from_u8(w, h, ColorType::Rgba, (*left.data).clone()).ok()?;
    let right_img = Image::from_u8(right.width, right.height, ColorType::Rgba, (*right.data).clone()).ok()?;
    let best_transform = find_best_alignment(&left_img, &right_img);
    let left_data = left_img.into_rgba8();

    let aligned_right = if best_transform == D4Transform::Identity {
        right_img
    } else {
        apply_d4(&right_img, best_transform)
    };

    let right_data: Vec<u8> = if (aligned_right.width(), aligned_right.height()) == (w, h) {
        aligned_right.into_rgba8()
    } else {
        aligned_right.resize(w, h, ResizeFilter::Lanczos3).ok()?.into_rgba8()
    };

    let mut out: Vec<u8> = Vec::with_capacity((w * h * 4) as usize);
    for (lp, rp) in left_data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(right_data.as_chunks::<4>().0.iter())
    {
        let dr = (f32::from(lp[0]) - f32::from(rp[0])).powi(2);
        let dg = (f32::from(lp[1]) - f32::from(rp[1])).powi(2);
        let db = (f32::from(lp[2]) - f32::from(rp[2])).powi(2);
        // Gamma-boosted perceptual heatmap so subtle compression/sharpness differences stand out.
        let norm = ((dr + dg + db) / (3.0 * 255.0_f32 * 255.0_f32)).sqrt().clamp(0.0, 1.0);
        let boosted = norm.powf(0.55);
        let (r, g, b) = if boosted < 0.04 {
            let v = (boosted * 25.0 * 24.0) as u8;
            (v, v, v)
        } else if boosted < 0.35 {
            let t = (boosted - 0.04) / 0.31;
            ((t * 40.0) as u8, (60.0 + t * 140.0) as u8, (140.0 + t * 115.0) as u8)
        } else if boosted < 0.7 {
            let t = (boosted - 0.35) / 0.35;
            ((40.0 + t * 215.0) as u8, (200.0 + t * 55.0) as u8, (255.0 * (1.0 - t)) as u8)
        } else {
            let t = (boosted - 0.7) / 0.3;
            (255u8, (255.0 * (1.0 - t * 0.85)) as u8, (t * 40.0) as u8)
        };
        out.extend_from_slice(&[r, g, b, 255]);
    }

    Some(RawPixels {
        data: Arc::new(out),
        width: w,
        height: h,
    })
}

pub fn wire_compare(app: &MainWindow) {
    wire_compare_open(app);
    wire_compare_open_by_flat_idx(app);
    wire_compare_close(app);
    wire_compare_set_left(app);
    wire_compare_set_right(app);
    wire_compare_toggle_checkbox(app);
    wire_compare_next_group(app);
    wire_compare_prev_group(app);
    wire_compare_swap(app);
    wire_compare_cancel_load(app);
    wire_compare_compute_diff(app);
}

pub(crate) fn close_compare(app: &MainWindow) {
    request_cancel();
    let _ = next_open_gen();
    let _ = next_set_left_gen();
    let _ = next_set_right_gen();
    let _ = next_diff_gen();
    clear_side_caches();
    let state = app.global::<AppState>();
    state.set_compare_visible(false);
    state.set_compare_loading(false);
    state.set_compare_cancelling(false);
    state.set_compare_diff_active(false);
    state.set_compare_diff_failed(false);
    state.set_compare_left_image(slint::Image::default());
    state.set_compare_right_image(slint::Image::default());
    state.set_compare_diff_image(slint::Image::default());
    state.set_compare_images(ModelRc::new(VecModel::from(Vec::new())));
}

fn wire_compare_open(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_open(move |group_idx| {
        if let Some(app) = weak.upgrade()
            && let Ok(idx) = usize::try_from(group_idx)
        {
            open_group(&app, idx);
        }
    });
}

fn wire_compare_open_by_flat_idx(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_open_by_flat_idx(move |flat_idx| {
        if let Some(app) = weak.upgrade()
            && let Ok(idx) = usize::try_from(flat_idx)
        {
            let flat_model = app.get_similar_images_model();
            if let Some(group_idx) = crate::ignored_similar_images::group_index_for_flat_header(&flat_model, idx) {
                open_group(&app, group_idx);
            }
        }
    });
}

fn wire_compare_close(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_close(move || {
        if let Some(app) = weak.upgrade() {
            close_compare(&app);
        }
    });
}

fn enqueue_side_job(weak: slint::Weak<MainWindow>, is_left: bool, path: String) {
    let (gen_counter, gen_val) = if is_left {
        next_set_left_gen()
    } else {
        next_set_right_gen()
    };
    let worker = compare_worker();
    if let Ok(mut q) = worker.queue.lock() {
        let job = CompareSideJob {
            is_left,
            path,
            gen_counter,
            gen_val,
            weak,
        };
        if is_left {
            q.left = Some(job);
        } else {
            q.right = Some(job);
        }
        worker.cvar.notify_one();
    }
}

fn wire_compare_set_left(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_set_left(move |compare_idx| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<AppState>();
        let Ok(idx) = usize::try_from(compare_idx) else {
            return;
        };
        if compare_idx == state.get_compare_right_idx() {
            return;
        }
        let images = state.get_compare_images();
        let Some(row) = images.row_data(idx) else {
            return;
        };
        let path = row.path.to_string();
        let thumb_fallback = if row.thumbnail.size().width > 0 && row.thumbnail.size().height > 0 {
            row.thumbnail
        } else {
            slint::Image::default()
        };
        state.set_compare_left_idx(compare_idx);
        state.set_compare_left_image(thumb_fallback);
        state.set_compare_diff_image(slint::Image::default());
        state.set_compare_diff_failed(false);

        enqueue_side_job(weak.clone(), true, path);
    });
}

fn wire_compare_set_right(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_set_right(move |compare_idx| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<AppState>();
        let Ok(idx) = usize::try_from(compare_idx) else {
            return;
        };
        if compare_idx == state.get_compare_left_idx() {
            return;
        }
        let images = state.get_compare_images();
        let Some(row) = images.row_data(idx) else {
            return;
        };
        let path = row.path.to_string();
        let thumb_fallback = if row.thumbnail.size().width > 0 && row.thumbnail.size().height > 0 {
            row.thumbnail
        } else {
            slint::Image::default()
        };
        state.set_compare_right_idx(compare_idx);
        state.set_compare_right_image(thumb_fallback);
        state.set_compare_diff_image(slint::Image::default());
        state.set_compare_diff_failed(false);

        enqueue_side_job(weak.clone(), false, path);
    });
}

fn wire_compare_toggle_checkbox(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_toggle_checkbox(move |compare_idx| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<AppState>();
        let Ok(cidx) = usize::try_from(compare_idx) else {
            return;
        };
        let images_model = state.get_compare_images();

        let Some(item) = images_model.row_data(cidx) else {
            return;
        };
        if item.is_reference {
            return;
        }
        let new_checked = !item.checked;
        let Ok(flat_idx) = usize::try_from(item.flat_idx) else {
            return;
        };
        let Ok(group_idx) = usize::try_from(item.group_idx) else {
            return;
        };
        let Ok(item_idx) = usize::try_from(item.item_idx) else {
            return;
        };

        // checked state lives in three separate models (flat, gallery groups, compare) - update all.
        // Guard against races where the underlying models were rebuilt by ignore/delete/rescan.
        let flat_model = app.get_similar_images_model();
        let Some(mut row) = flat_model.row_data(flat_idx) else {
            return;
        };
        if row.is_header || row.is_reference {
            return;
        }
        let groups = app.get_similar_images_groups();
        let Some(group) = groups.row_data(group_idx) else {
            return;
        };
        let Some(mut gi) = group.items.row_data(item_idx) else {
            return;
        };
        // Verify path identity across all three models to guard against stale indices.
        if gi.full_path != item.path || full_path_of(&row) != item.path.as_str() {
            return;
        }

        row.checked = new_checked;
        flat_model.set_row_data(flat_idx, row);

        gi.checked = new_checked;
        group.items.set_row_data(item_idx, gi);

        update_compare_checked(&images_model, cidx, new_checked);

        let delta: i64 = if new_checked { 1 } else { -1 };
        let cur = state.get_selected_count() as i64 + delta;
        state.set_selected_count(cur.max(0) as i32);
    });
}

fn wire_compare_next_group(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_next_group(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<AppState>();
        let groups = app.get_similar_images_groups();
        let Ok(current) = usize::try_from(state.get_compare_current_group_idx()) else {
            return;
        };
        let next = current + 1;
        if next < groups.row_count() {
            open_group(&app, next);
        }
    });
}

fn wire_compare_prev_group(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_prev_group(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<AppState>();
        let Ok(current) = usize::try_from(state.get_compare_current_group_idx()) else {
            return;
        };
        if current > 0 {
            open_group(&app, current - 1);
        }
    });
}

fn wire_compare_swap(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_swap(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        // Invalidate any in-flight async loads so stale images cannot overwrite the swapped sides.
        let _ = next_set_left_gen();
        let _ = next_set_right_gen();
        let _ = next_diff_gen();
        swap_side_caches();
        let state = app.global::<AppState>();
        let li = state.get_compare_left_idx();
        let ri = state.get_compare_right_idx();
        let li_img = state.get_compare_left_image();
        let ri_img = state.get_compare_right_image();
        state.set_compare_left_idx(ri);
        state.set_compare_right_idx(li);
        state.set_compare_left_image(ri_img);
        state.set_compare_right_image(li_img);
        state.set_compare_diff_image(slint::Image::default());
        state.set_compare_diff_failed(false);

        let mut re_enqueued = false;
        if !state.get_compare_loading() {
            let images = state.get_compare_images();
            let new_left_path = usize::try_from(ri)
                .ok()
                .and_then(|i| images.row_data(i))
                .map_or_default(|d| d.path.to_string());
            let new_right_path = usize::try_from(li)
                .ok()
                .and_then(|i| images.row_data(i))
                .map_or_default(|d| d.path.to_string());
            if !new_left_path.is_empty() && !side_cache_matches(&LEFT_CACHE, &new_left_path) {
                re_enqueued = true;
                enqueue_side_job(weak.clone(), true, new_left_path);
            }
            if !new_right_path.is_empty() && !side_cache_matches(&RIGHT_CACHE, &new_right_path) {
                re_enqueued = true;
                enqueue_side_job(weak.clone(), false, new_right_path);
            }
        }
        if state.get_compare_diff_active() && !state.get_compare_loading() && !re_enqueued {
            trigger_diff_compute(&app);
        }
    });
}

fn wire_compare_cancel_load(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_cancel_load(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        app.global::<AppState>().set_compare_cancelling(true);
        request_cancel();
    });
}

fn trigger_diff_compute(app: &MainWindow) {
    let state = app.global::<AppState>();
    let Ok(li) = usize::try_from(state.get_compare_left_idx()) else {
        state.set_compare_diff_failed(true);
        return;
    };
    let Ok(ri) = usize::try_from(state.get_compare_right_idx()) else {
        state.set_compare_diff_failed(true);
        return;
    };
    let images = state.get_compare_images();

    let left_path = images.row_data(li).map_or_default(|d| d.path.to_string());
    let right_path = images.row_data(ri).map_or_default(|d| d.path.to_string());
    if left_path.is_empty() || right_path.is_empty() {
        state.set_compare_diff_failed(true);
        return;
    }

    state.set_compare_diff_image(slint::Image::default());
    state.set_compare_diff_failed(false);
    let (gen_counter, gen_val) = next_diff_gen();
    let worker = compare_worker();
    if let Ok(mut q) = worker.queue.lock() {
        q.diff = Some(CompareDiffJob {
            left_path,
            right_path,
            gen_counter,
            gen_val,
            weak: app.as_weak(),
        });
        worker.cvar.notify_one();
    }
}

fn wire_compare_compute_diff(app: &MainWindow) {
    let weak = app.as_weak();
    app.global::<AppState>().on_compare_compute_diff(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        trigger_diff_compute(&app);
    });
}

pub(crate) fn open_group(app: &MainWindow, group_idx: usize) {
    let groups = app.get_similar_images_groups();
    let state = app.global::<AppState>();

    let Some(group) = groups.row_data(group_idx) else {
        return;
    };
    if group.items.row_count() == 0 {
        return;
    }

    let flat_model = app.get_similar_images_model();
    let mut compare_data: Vec<CompareImageData> = Vec::with_capacity(group.items.row_count());

    for i in 0..group.items.row_count() {
        let Some(item) = group.items.row_data(i) else {
            continue;
        };

        // Use the live checked state and original dimensions from the flat model (may have changed
        // since the gallery group was last built).
        let flat_row = usize::try_from(item.flat_idx)
            .ok()
            .and_then(|fi| flat_model.row_data(fi));
        let live_checked = flat_row.as_ref().map_or(item.checked, |r| r.checked);
        let orig_width = flat_row
            .as_ref()
            .and_then(|r| r.val_int.row_data(IntDataSimilarImages::Width as usize))
            .unwrap_or(0);
        let orig_height = flat_row
            .as_ref()
            .and_then(|r| r.val_int.row_data(IntDataSimilarImages::Height as usize))
            .unwrap_or(0);

        let get_str = |idx: usize| -> SharedString { item.val_str.row_data(idx).unwrap_or_default() };

        compare_data.push(CompareImageData {
            path: item.full_path.clone(),
            dir: get_str(crate::common::STR_IDX_PATH),
            name: item.name.clone(),
            size: item.size.clone(),
            dims: get_str(crate::common::StrDataSimilarImages::DimsDisplay as usize),
            modified: get_str(crate::common::STR_IDX_MODIFIED),
            orig_width,
            orig_height,
            checked: live_checked && !item.is_reference,
            is_reference: item.is_reference,
            thumbnail: item.thumbnail.clone(),
            flat_idx: item.flat_idx,
            group_idx: group_idx as i32,
            item_idx: i as i32,
        });
    }

    let total = compare_data.len() as i32;
    let left_idx = 0i32;
    let right_idx = (total - 1).min(1);
    let left_path = compare_data.first().map_or_default(|s| s.path.to_string());
    let right_path = compare_data
        .get(right_idx as usize)
        .map_or_default(|s| s.path.to_string());
    let same_path = left_path == right_path;
    let load_total = if same_path { 1 } else { 2 };

    let _ = next_set_left_gen();
    let _ = next_set_right_gen();
    let _ = next_diff_gen();
    // Advance OPEN_GEN before cancelling the previous token so a superseded
    // loader thread exits immediately without triggering close_compare().
    let (open_gen_counter, open_gen_val) = next_open_gen();
    request_cancel();
    let cancel = new_cancel_token();

    clear_side_caches();
    state.set_compare_current_group_idx(group_idx as i32);
    state.set_compare_total_groups(groups.row_count() as i32);
    state.set_compare_reset_view_gen(state.get_compare_reset_view_gen().wrapping_add(1));
    state.set_compare_images(ModelRc::new(VecModel::from(compare_data)));
    state.set_compare_left_idx(left_idx);
    state.set_compare_right_idx(right_idx);
    state.set_compare_left_image(slint::Image::default());
    state.set_compare_right_image(slint::Image::default());
    state.set_compare_diff_image(slint::Image::default());
    state.set_compare_diff_failed(false);
    state.set_compare_loading(true);
    state.set_compare_cancelling(false);
    state.set_compare_loading_current(0);
    state.set_compare_loading_total(load_total);
    state.set_compare_visible(true);

    // Ensure strip thumbnails load even when opening groups outside the initial gallery window.
    crate::app::request_group_thumbs(app, group_idx, 1, 2);

    // RawPixels (not slint::Image) crosses the thread boundary - slint::Image isn't Send.
    let worker = compare_worker();
    if let Ok(mut q) = worker.queue.lock() {
        q.open = Some(CompareOpenJob {
            left_path,
            right_path,
            same_path,
            left_idx,
            right_idx,
            load_total,
            cancel,
            open_gen_counter,
            open_gen_val,
            weak: app.as_weak(),
        });
        worker.cvar.notify_one();
    }
}

fn update_compare_checked(images_model: &ModelRc<CompareImageData>, compare_idx: usize, new_checked: bool) {
    let Some(mut item) = images_model.row_data(compare_idx) else {
        return;
    };
    item.checked = new_checked;
    images_model.set_row_data(compare_idx, item);
}
