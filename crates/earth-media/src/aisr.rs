//! Open-source AI super resolution: a 2x SRVGGNetCompact ("compact", the
//! Real-ESRGAN video architecture) ONNX model executed by onnxruntime. The
//! shipped model is 2x-HFA2kAVCCompact (resources/aisr/README.md).
//!
//! This is the freely-shippable AI backend for the Enhance "AI" mode (the
//! Maxine SDK in `nvsr` stays as an alternative backend, but it's paywalled
//! behind NVIDIA AI Enterprise on Linux, so this is the one users can actually
//! have). Everything runs LOCALLY and OFFLINE:
//!   * the model is an inert weights file (no code, no network access — the
//!     runtime just does the math it describes),
//!   * onnxruntime is loaded dynamically and never phones home (telemetry is
//!     explicitly disabled at init as belt-and-braces; the Linux builds have
//!     none to begin with),
//!   * frames go engine-in, engine-out in this process — nothing is written
//!     or transmitted (the TensorRT engine cache under <dir>/trt-cache is a
//!     compiled form of the same local model, written locally).
//!
//! Discovery (no link-time deps; all optional at runtime):
//!   * dir: EARTH_AISR_DIR, default ~/.earthreclaim/aisr
//!   * model, first found wins (see MODELS):
//!       - <dir>/hfa2kavc-x2-rgba8.onnx — 2x-HFA2kAVCCompact wrapped
//!         (scripts/aisr/wrap_rgba8.py) to take and return packed RGBA u8
//!         NHWC, so the layout/normalisation work runs on the GPU and the
//!         host<->device copies are 4 bytes/pixel instead of 12.
//!       - <dir>/realesr-x2.onnx — the Real-ESRGAN animevideo model that
//!         installs before 1.2.8 have (NCHW f32 RGB in [0,1], converted on
//!         the CPU); kept so they keep working until the installer is rerun.
//!     Each model needs its own file name: the TensorRT engine cache is keyed
//!     on the name and graph layout, not the weights.
//!   * runtime: <dir>/libonnxruntime.so if present (e.g. the official
//!     onnxruntime-gpu release, giving the CUDA provider), else the system
//!     libonnxruntime.so.1 (CPU — correct but slow; fine for photos/preview,
//!     a warning is logged for video).
//!   * TensorRT (optional, fastest): <dir>/libonnxruntime_providers_tensorrt.so
//!     (in the same official onnxruntime-gpu release) + the TensorRT 10 libs
//!     from the `tensorrt-cu12-libs` PyPI wheel (libnvinfer & co) in <dir>.
//!     The first engage compiles a TensorRT engine (one-time, minutes) and
//!     caches it in <dir>/trt-cache; every later run loads in seconds. Kill
//!     switch: EARTH_AISR_TRT=off falls back to the CUDA provider.
//!
//! Per-frame path: a reusable (CUDA-pinned when available) input buffer — no
//! per-frame input allocation — through plain `session.run`. NOT IoBinding:
//! bound outputs came back with un-fenced/stale plane data on the CUDA and
//! TensorRT providers (see `Bound`). With the RGBA8 model the CPU side is
//! just two row copies (frame -> input tensor, output tensor -> frame).

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use ort::execution_providers::{CUDAExecutionProvider, TensorRTExecutionProvider};
use ort::memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

/// Fixed model scale (the shipped model is a 2x SRVGGNetCompact export).
pub const SCALE: u32 = 2;

/// Largest input the AI path scales (bigger sources stay 1:1 and the GL stage
/// falls back to FSR — see `nvsr::nv_factor`, which gates on these). Also the
/// ceiling of the TensorRT optimization profile, so one cached engine covers
/// every size the gate can admit. Change the gate ONLY here: TensorRT fails
/// inference HARD on shapes outside the profile, so a gate above the profile
/// ceiling would produce broken (fallback-scaled) playback, not just a slow
/// path. Measured on an RTX 4060 Ti (fp16 TRT engine): 360p ~13 ms, 480p
/// ~26 ms, 720p ~65 ms/frame — a raise past 720p is far off real-time
/// anyway.
pub(crate) const MAX_IN_W: i32 = 1280;
pub(crate) const MAX_IN_H: i32 = 720;

/// Smallest input the AI path scales — the TensorRT profile floor. Sources
/// tinier than this (absurd for video) stay 1:1 and get GL-FSR like
/// oversized ones; the same hard-failure rule as MAX_IN_* applies below the
/// profile, so keep `nvsr::nv_factor` gated on it.
pub(crate) const MIN_IN: i32 = 32;

fn aisr_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("EARTH_AISR_DIR") {
        return PathBuf::from(dir);
    }
    std::env::var("HOME")
        .map(|h| PathBuf::from(h).join(".earthreclaim").join("aisr"))
        .unwrap_or_else(|_| PathBuf::from("/tmp/earthreclaim-aisr"))
}

/// How a model file exchanges pixels with us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// `rgba` u8 [1,h,w,4] -> `rgba_out` u8 [1,2h,2w,4] (wrap_rgba8.py).
    Rgba8,
    /// `input` f32 [1,3,h,w] in [0,1] -> f32 [1,3,2h,2w] (plain export).
    PlanarF32,
}

impl Layout {
    /// TensorRT optimization-profile shape for an input of `h`x`w`. The names
    /// must match the export's input name; TensorRT rejects others.
    fn profile_shape(self, h: i32, w: i32) -> String {
        match self {
            Layout::Rgba8 => format!("rgba:1x{}x{}x4", h, w),
            Layout::PlanarF32 => format!("input:1x3x{}x{}", h, w),
        }
    }
}

/// An installable model file: how it exchanges pixels and its UI name.
struct ModelFile {
    file: &'static str,
    layout: Layout,
    name: &'static str,
}

/// Model files in preference order (see the module docs).
const MODELS: &[ModelFile] = &[
    ModelFile { file: "hfa2kavc-x2-rgba8.onnx", layout: Layout::Rgba8, name: "HFA2kAVCCompact ×2" },
    ModelFile { file: "realesr-x2.onnx", layout: Layout::PlanarF32, name: "Real-ESRGAN animevideo ×2" },
];

/// The installed model to use, if any.
fn model() -> Option<(PathBuf, &'static ModelFile)> {
    let dir = aisr_dir();
    MODELS.iter().map(|m| (dir.join(m.file), m)).find(|(path, _)| path.exists())
}

/// Initialise the ort environment once (dynamic runtime, telemetry off).
/// Returns false when no usable onnxruntime library could be loaded.
fn ort_ready() -> bool {
    static INIT: OnceLock<bool> = OnceLock::new();
    *INIT.get_or_init(|| {
        // Prefer a runtime dropped next to the model (e.g. onnxruntime-gpu for
        // the CUDA provider); fall back to the system library.
        let local = aisr_dir().join("libonnxruntime.so");
        let path = if local.exists() {
            // CUDA/TensorRT provider deps (cuDNN/cuBLAS/libnvinfer) may live in
            // the same dir — preload so the providers resolve without
            // LD_LIBRARY_PATH (same trick as the Maxine loader: ld.so finds
            // already-loaded SONAMEs).
            preload_dir_libs(&aisr_dir());
            local.to_string_lossy().into_owned()
        } else {
            "libonnxruntime.so.1".to_string()
        };
        let init = ort::init_from(&path).map(|b| b.with_telemetry(false).commit());
        init.is_ok()
    })
}

/// Best-effort preload of CUDA/TensorRT provider dependencies dropped into the
/// aisr dir. Order matters: each dlopen resolves its own deps against what is
/// already resident, so bases come before the libs that link them.
fn preload_dir_libs(dir: &std::path::Path) {
    const PREFIXES: &[&str] = &[
        "libcudart", "libnvrtc", "libcurand", "libcufft", "libcublasLt", "libcublas", "libcudnn",
        // TensorRT 10 (from the tensorrt-cu12-libs wheel): core first, then
        // the libs linking it. builder_resource is dlopen'd BY libnvinfer at
        // engine-build time by bare SONAME — resident-preloading it is the
        // only way that resolves outside LD_LIBRARY_PATH.
        "libnvinfer.so", "libnvinfer_builder_resource", "libnvinfer_plugin", "libnvonnxparser",
    ];
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.contains(".so") && PREFIXES.iter().any(|pre| name.starts_with(pre))
        })
        .collect();
    files.sort_by_key(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        (PREFIXES.iter().position(|pre| name.starts_with(pre)).unwrap_or(usize::MAX), name)
    });
    for path in files {
        match unsafe { libloading::Library::new(&path) } {
            Ok(lib) => std::mem::forget(lib),
            Err(_) => {} // optional dep; the provider reports what's missing
        }
    }
}

/// Whether CUDA execution is actually usable (provider lib + cuDNN resolve).
/// The AI mode is gated on this for VIDEO: CPU inference takes seconds per
/// frame at video resolutions, which would stall the pipeline into uselessness.
fn cuda_ready() -> bool {
    static CUDA: OnceLock<bool> = OnceLock::new();
    *CUDA.get_or_init(|| {
        if !ort_ready() {
            return false;
        }
        use ort::execution_providers::ExecutionProvider;
        CUDAExecutionProvider::default().is_available().unwrap_or(false)
    })
}

/// Whether the TensorRT provider should be attempted: its provider lib and the
/// TensorRT runtime are installed, and it isn't switched off.
fn trt_enabled() -> bool {
    if matches!(std::env::var("EARTH_AISR_TRT").as_deref(), Ok("off") | Ok("0")) {
        return false;
    }
    let dir = aisr_dir();
    dir.join("libonnxruntime_providers_tensorrt.so").exists()
        && dir.join("libnvinfer.so.10").exists()
}

/// Whether the open AI upscaler can run: model present + runtime loads + CUDA.
pub fn available() -> bool {
    model().is_some() && ort_ready() && cuda_ready()
}

/// The loaded model's UI name and the execution provider its session
/// actually got, once built.
static ACTIVE: OnceLock<(&'static str, &'static str)> = OnceLock::new();

/// UI-facing model/backend name. Before the first engage builds the session
/// it names the model that will load and the provider it should get.
pub fn model_label() -> String {
    let (name, ep) = ACTIVE.get().copied().unwrap_or_else(|| {
        let name = model().map(|(_, m)| m.name).unwrap_or("AI model");
        (name, if trt_enabled() { "TensorRT" } else { "CUDA" })
    });
    format!("{} fp16 ({})", name, ep)
}

/// Engage-time preflight: build (and cache) the session AND run one warm-up
/// inference, so a broken model/runtime refuses the MODE SWITCH with a clear
/// error instead of failing per-frame mid-playback — and so the one-time
/// TensorRT engine build (minutes on the very first engage, then cached in
/// trt-cache/) happens HERE rather than stalling the streaming thread.
pub fn preflight() -> Result<(), String> {
    static WARM: OnceLock<Result<(), String>> = OnceLock::new();
    WARM.get_or_init(|| {
        engine()?;
        let (w, h) = (640usize, 360usize);
        let input = vec![0u8; w * h * 4];
        let mut out = vec![0u8; (w * 2) * (h * 2) * 4];
        process(&input, w, h, w * 4, &mut out, w * 2 * 4)?;
        // Price the model for the scale curve (`nvsr::ai_input_size`): the
        // BEST of a few timed frames — transient GPU contention at engage
        // time shouldn't shrink the curve for the whole session; the curve's
        // budget share already leaves headroom for contention.
        let mut best = f64::MAX;
        for _ in 0..8 {
            let t = std::time::Instant::now();
            process(&input, w, h, w * 4, &mut out, w * 2 * 4)?;
            best = best.min(t.elapsed().as_secs_f64());
        }
        let _ = COST_NS_PER_PX.set(best * 1e9 / (w * h) as f64);
        Ok(())
    })
    .clone()
}

/// Measured whole-frame cost (copies + transfers + inference) per INPUT
/// pixel, in ns — set by `preflight`. Cost is linear in pixels (see
/// ai_model_timing), so this one number prices any input size.
static COST_NS_PER_PX: OnceLock<f64> = OnceLock::new();

/// The measured per-pixel cost, once `preflight` has run.
pub fn cost_ns_per_px() -> Option<f64> {
    COST_NS_PER_PX.get().copied()
}

/// The live inference state: one session plus the reusable per-size input
/// buffer (rebuilt only when the input size changes).
struct Engine {
    session: Session,
    layout: Layout,
    /// Execution provider the session got ("TensorRT" / "CUDA").
    ep: &'static str,
    bound: Option<Bound>,
}

/// The process-wide engine for the installed model.
fn engine() -> Result<&'static Mutex<Engine>, String> {
    static ENGINE: OnceLock<Result<Mutex<Engine>, String>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let (path, m) = model().ok_or_else(|| {
                format!("AI model not installed (expected {} in {})", MODELS[0].file, aisr_dir().display())
            })?;
            let engine = Engine::new(&path, m.layout)?;
            let _ = ACTIVE.set((m.name, engine.ep));
            Ok(Mutex::new(engine))
        })
        .as_ref()
        .map_err(|e| e.clone())
}

fn session_builder() -> Result<ort::session::builder::SessionBuilder, String> {
    let builder = Session::builder()
        .map_err(|e| format!("AI session builder failed: {}", e))?;
    let builder = builder
        .with_optimization_level(GraphOptimizationLevel::Level2)
        .map_err(|e| format!("AI optimization level failed: {}", e))?;
    builder
        .with_intra_threads(num_threads())
        .map_err(|e| format!("AI threads failed: {}", e))
}

/// Build the session on the fastest usable provider: TensorRT (fp16, cached
/// engine) when its libs are installed, else CUDA (ort silently keeps CPU when
/// even that is missing — `available()` gates video on CUDA regardless).
/// Returns the session and the provider it got ("TensorRT" / "CUDA").
fn build_session(path: &std::path::Path, layout: Layout) -> Result<(Session, &'static str), String> {
    if trt_enabled() {
        let cache = aisr_dir().join("trt-cache");
        let _ = std::fs::create_dir_all(&cache);
        let cache = cache.to_string_lossy().into_owned();
        // One explicit optimization profile spanning everything the gate can
        // send: the cached engine serves ALL sizes — no rebuild when the
        // video size changes mid-session. (The engine cache is keyed by the
        // model's hash, so each model file gets its own engine.)
        let trt = TensorRTExecutionProvider::default()
            .with_fp16(true)
            .with_engine_cache(true)
            .with_engine_cache_path(&cache)
            .with_timing_cache(true)
            .with_timing_cache_path(&cache)
            .with_profile_min_shapes(layout.profile_shape(MIN_IN, MIN_IN))
            .with_profile_opt_shapes(layout.profile_shape(360, 640))
            .with_profile_max_shapes(layout.profile_shape(MAX_IN_H, MAX_IN_W))
            .build()
            .error_on_failure();
        // CUDA second: any node TensorRT declines still runs on the GPU
        // instead of silently landing on the CPU provider.
        let cuda = CUDAExecutionProvider::default().build();
        let built = session_builder()?
            .with_execution_providers([trt, cuda])
            .map_err(|e| format!("AI execution providers failed: {}", e))
            .and_then(|mut b| {
                b.commit_from_file(path)
                    .map_err(|e| format!("AI model failed to load: {}", e))
            });
        match built {
            Ok(s) => return Ok((s, "TensorRT")),
            Err(e) => log::warn!(
                "[earth-media] aisr: TensorRT provider failed ({}) — falling back to CUDA",
                e
            ),
        }
    }
    let cuda = CUDAExecutionProvider::default().build();
    let session = session_builder()?
        .with_execution_providers([cuda])
        .map_err(|e| format!("AI execution providers failed: {}", e))?
        .commit_from_file(path)
        .map_err(|e| format!("AI model failed to load: {}", e))?;
    Ok((session, "CUDA"))
}

fn num_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(4)
}

/// Reusable per-size input buffer, written in place every frame (no per-frame
/// tensor allocation). CUDA-pinned (page-locked) host memory when the provider
/// offers it — DMA H2D without an intermediate pageable copy — else a plain
/// CPU tensor (still reused; only the copy is slower).
///
/// DELIBERATELY NOT ort IoBinding: with a bound output (pinned OR plain CPU),
/// reading after run_binding + synchronize_outputs returned STALE PLANE DATA
/// with the CUDA/TensorRT providers (ort 2.0.0-rc.12) — the device->host copy
/// into the bound buffer isn't fenced. On screen: horizontal color bands over
/// AI playback (R/G planes missing per band). Plain `session.run` completes
/// the output copy before returning; pinned-input reuse is kept because that
/// copy is sequenced before the kernels. Regression: ai_model_channel_
/// integrity_480p.
struct Bound {
    in_w: usize,
    in_h: usize,
    input_name: String,
    // Declaration order = drop order: the input tensor must drop BEFORE the
    // allocator that owns its pinned memory.
    input: Input,
    _alloc: Option<Allocator>,
}

/// The reusable input tensor, in the model's layout.
enum Input {
    Rgba8(Tensor<u8>),
    PlanarF32(Tensor<f32>),
}

impl Bound {
    fn new(session: &Session, layout: Layout, in_w: usize, in_h: usize) -> Result<Self, String> {
        let (input, alloc) = match layout {
            Layout::Rgba8 => {
                let (t, a) = reusable_tensor::<u8>(session, [1, in_h, in_w, 4])?;
                (Input::Rgba8(t), a)
            }
            Layout::PlanarF32 => {
                let (t, a) = reusable_tensor::<f32>(session, [1, 3, in_h, in_w])?;
                (Input::PlanarF32(t), a)
            }
        };
        let input_name = session
            .inputs()
            .first()
            .map(|i| i.name().to_string())
            .ok_or("AI model has no inputs")?;
        Ok(Self { in_w, in_h, input_name, input, _alloc: alloc })
    }
}

/// A tensor written in place every frame: CUDA-pinned when the provider
/// offers it (returned with its allocator, which must outlive it), else a
/// plain CPU tensor.
fn reusable_tensor<T>(session: &Session, shape: [usize; 4]) -> Result<(Tensor<T>, Option<Allocator>), String>
where
    T: ort::value::PrimitiveTensorElementType + std::fmt::Debug + Clone + Default + 'static,
{
    let pinned = || -> Result<(Tensor<T>, Allocator), ort::Error> {
        let alloc = Allocator::new(
            session,
            MemoryInfo::new(AllocationDevice::CUDA_PINNED, 0, AllocatorType::Device, MemoryType::CPUInput)?,
        )?;
        let tensor = Tensor::<T>::new(&alloc, shape)?;
        Ok((tensor, alloc))
    };
    match pinned() {
        Ok((tensor, alloc)) => Ok((tensor, Some(alloc))),
        Err(_) => {
            let tensor = Tensor::from_array((shape, vec![T::default(); shape.iter().product()]))
                .map_err(|e| format!("AI input buffer failed: {}", e))?;
            Ok((tensor, None))
        }
    }
}

/// Copy `rows` rows of `row_bytes` between stride-padded buffers — one bulk
/// copy when both sides are tightly packed (the usual case for RGBA).
fn copy_rows(src: &[u8], src_stride: usize, dst: &mut [u8], dst_stride: usize, row_bytes: usize, rows: usize) {
    if src_stride == row_bytes && dst_stride == row_bytes {
        let n = row_bytes * rows;
        dst[..n].copy_from_slice(&src[..n]);
        return;
    }
    for y in 0..rows {
        dst[y * dst_stride..y * dst_stride + row_bytes]
            .copy_from_slice(&src[y * src_stride..y * src_stride + row_bytes]);
    }
}

/// RGBA u8 rows (stride-padded) -> NCHW f32 RGB [0,1]. Plane-split slices and
/// exact chunks keep the inner loops bounds-check-free and autovectorizable.
fn rgba_to_chw(input: &[u8], w: usize, h: usize, stride: usize, chw: &mut [f32]) {
    const INV: f32 = 1.0 / 255.0;
    let plane = w * h;
    let (r_pl, rest) = chw.split_at_mut(plane);
    let (g_pl, b_pl) = rest.split_at_mut(plane);
    for y in 0..h {
        let row = &input[y * stride..y * stride + w * 4];
        let r_row = &mut r_pl[y * w..(y + 1) * w];
        let g_row = &mut g_pl[y * w..(y + 1) * w];
        let b_row = &mut b_pl[y * w..(y + 1) * w];
        for (i, px) in row.chunks_exact(4).enumerate() {
            r_row[i] = px[0] as f32 * INV;
            g_row[i] = px[1] as f32 * INV;
            b_row[i] = px[2] as f32 * INV;
        }
    }
}

/// NCHW f32 [0,1] -> RGBA u8 rows (stride-padded, opaque alpha).
fn chw_to_rgba(chw: &[f32], w: usize, h: usize, output: &mut [u8], stride: usize) {
    #[inline(always)]
    fn to_u8(v: f32) -> u8 {
        (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    }
    let plane = w * h;
    let (r_pl, rest) = chw.split_at(plane);
    let (g_pl, b_pl) = rest.split_at(plane);
    for y in 0..h {
        let row = &mut output[y * stride..y * stride + w * 4];
        let r_row = &r_pl[y * w..(y + 1) * w];
        let g_row = &g_pl[y * w..(y + 1) * w];
        let b_row = &b_pl[y * w..(y + 1) * w];
        for (i, px) in row.chunks_exact_mut(4).enumerate() {
            px[0] = to_u8(r_row[i]);
            px[1] = to_u8(g_row[i]);
            px[2] = to_u8(b_row[i]);
            px[3] = 255;
        }
    }
}

/// Upscale one RGBA frame 2x. `input` is tightly usable via `in_stride`;
/// output is written with `out_stride`. Alpha is dropped (opaque out) — video
/// frames are opaque anyway.
pub fn process(
    input: &[u8],
    in_w: usize,
    in_h: usize,
    in_stride: usize,
    output: &mut [u8],
    out_stride: usize,
) -> Result<(), String> {
    let mut guard = engine()?.lock().map_err(|e| format!("AI session poisoned: {}", e))?;
    guard.run(input, in_w, in_h, in_stride, output, out_stride)
}

impl Engine {
    fn new(path: &std::path::Path, layout: Layout) -> Result<Self, String> {
        if !ort_ready() {
            return Err("onnxruntime could not be loaded".to_string());
        }
        let (session, ep) = build_session(path, layout)?;
        Ok(Self { session, layout, ep, bound: None })
    }

    /// One RGBA frame through the model (see `process`).
    fn run(
        &mut self,
        input: &[u8],
        in_w: usize,
        in_h: usize,
        in_stride: usize,
        output: &mut [u8],
        out_stride: usize,
    ) -> Result<(), String> {
        let (out_w, out_h) = (in_w * SCALE as usize, in_h * SCALE as usize);
        let Engine { session, layout, bound, .. } = self;
        if bound.as_ref().map_or(true, |b| b.in_w != in_w || b.in_h != in_h) {
            *bound = None; // release the old buffers before allocating replacements
            *bound = Some(Bound::new(session, *layout, in_w, in_h)?);
        }
        let b = bound.as_mut().expect("bound just ensured");

        let outputs = match &mut b.input {
            Input::Rgba8(t) => {
                let (_, buf) = t.extract_tensor_mut();
                copy_rows(input, in_stride, buf, in_w * 4, in_w * 4, in_h);
                session.run(ort::inputs![b.input_name.as_str() => &*t])
            }
            Input::PlanarF32(t) => {
                let (_, chw) = t.extract_tensor_mut();
                rgba_to_chw(input, in_w, in_h, in_stride, chw);
                session.run(ort::inputs![b.input_name.as_str() => &*t])
            }
        }
        .map_err(|e| format!("AI inference failed: {}", e))?;

        match layout {
            Layout::Rgba8 => {
                let (shape, data) = outputs[0]
                    .try_extract_tensor::<u8>()
                    .map_err(|e| format!("AI output extract failed: {}", e))?;
                let dims: Vec<usize> = shape.iter().map(|d| *d as usize).collect();
                if dims != [1, out_h, out_w, 4] {
                    return Err(format!("AI output shape {:?} != expected [1,{},{},4]", dims, out_h, out_w));
                }
                copy_rows(data, out_w * 4, output, out_stride, out_w * 4, out_h);
            }
            Layout::PlanarF32 => {
                let (shape, data) = outputs[0]
                    .try_extract_tensor::<f32>()
                    .map_err(|e| format!("AI output extract failed: {}", e))?;
                let dims: Vec<usize> = shape.iter().map(|d| *d as usize).collect();
                if dims.len() != 4 || dims[1] < 3 || dims[2] != out_h || dims[3] != out_w {
                    return Err(format!("AI output shape {:?} != expected [1,3,{},{}]", dims, out_h, out_w));
                }
                chw_to_rgba(data, out_w, out_h, output, out_stride);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real end-to-end inference (needs the model in EARTH_AISR_DIR and a
    /// loadable onnxruntime): 64x48 gradient in, 128x96 out, sane pixel range.
    /// Run with: cargo test -- --ignored
    #[test]
    #[ignore = "needs an AI model + onnxruntime installed"]
    fn ai_model_upscales_2x() {
        let (w, h) = (64usize, 48usize);
        let mut input = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                input[i] = (x * 255 / w) as u8;
                input[i + 1] = (y * 255 / h) as u8;
                input[i + 2] = 128;
                input[i + 3] = 255;
            }
        }
        let (ow, oh) = (w * 2, h * 2);
        let mut output = vec![0u8; ow * oh * 4];
        process(&input, w, h, w * 4, &mut output, ow * 4).expect("inference failed");

        // Output must be non-degenerate and roughly track the gradient.
        let mid = (oh / 2 * ow + ow / 2) * 4;
        assert_eq!(output[mid + 3], 255, "alpha must be opaque");
        let sum: u64 = output.iter().step_by(4).map(|&v| v as u64).sum();
        let mean = sum / (ow as u64 * oh as u64);
        assert!(mean > 60 && mean < 190, "red-channel mean {} looks degenerate", mean);
    }

    /// The pure conversions must survive strides and round-trip losslessly
    /// enough (u8 -> f32 -> u8 is exact for in-range values).
    #[test]
    fn rgba_chw_roundtrip_with_strides() {
        let (w, h) = (5usize, 3usize);
        let in_stride = w * 4 + 12; // deliberately padded
        let mut rgba = vec![0u8; in_stride * h];
        for y in 0..h {
            for x in 0..w {
                let i = y * in_stride + x * 4;
                rgba[i] = (x * 40) as u8;
                rgba[i + 1] = (y * 70) as u8;
                rgba[i + 2] = (x * y * 20) as u8;
                rgba[i + 3] = 7; // alpha ignored
            }
        }
        let mut chw = vec![0f32; 3 * w * h];
        rgba_to_chw(&rgba, w, h, in_stride, &mut chw);
        let out_stride = w * 4 + 8;
        let mut back = vec![0u8; out_stride * h];
        chw_to_rgba(&chw, w, h, &mut back, out_stride);
        for y in 0..h {
            for x in 0..w {
                let a = y * in_stride + x * 4;
                let b = y * out_stride + x * 4;
                assert_eq!(&rgba[a..a + 3], &back[b..b + 3], "pixel ({},{})", x, y);
                assert_eq!(back[b + 3], 255, "alpha must be forced opaque");
            }
        }
    }

    /// Row copies must honour both strides and the bulk fast path.
    #[test]
    fn copy_rows_respects_strides() {
        let src: Vec<u8> = (0..30).collect(); // 3 rows, stride 10, 8 bytes used
        let mut dst = vec![0xAAu8; 3 * 12];
        copy_rows(&src, 10, &mut dst, 12, 8, 3);
        for y in 0..3 {
            assert_eq!(&dst[y * 12..y * 12 + 8], &src[y * 10..y * 10 + 8]);
            assert_eq!(&dst[y * 12 + 8..y * 12 + 12], &[0xAA; 4], "padding untouched");
        }
        let mut tight = vec![0u8; 24];
        copy_rows(&src, 8, &mut tight, 8, 8, 3);
        assert_eq!(&tight[..], &src[..24]);
    }

    /// The RGBA8-wrapped model must reproduce the plain export's pixels (the
    /// wrap only moves layout/normalisation into the graph). Runs BOTH model
    /// files from resources/aisr on a textured 480p frame with padded strides
    /// (the RGBA8 file wraps the author's fp16 export, the reference is the
    /// fp32 export of the same weights).
    /// The two fp16 TensorRT engines choose their own kernels, so fp16-level
    /// noise is allowed; a channel swap, offset or rounding bias is not.
    #[test]
    #[ignore = "needs onnxruntime + CUDA installed"]
    fn rgba8_model_matches_planar_model() {
        let _ = env_logger::builder().is_test(true).try_init();
        let res = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/aisr");
        let mut planar = Engine::new(&res.join("hfa2kavc-x2.onnx"), Layout::PlanarF32).unwrap();
        let mut packed = Engine::new(&res.join("hfa2kavc-x2-rgba8.onnx"), Layout::Rgba8).unwrap();
        println!("providers: planar on {}, rgba8 on {}", planar.ep, packed.ep);

        let (w, h) = (854usize, 480usize);
        let in_stride = w * 4 + 16;
        let mut input = vec![0u8; in_stride * h];
        let mut s = 0x2545_F491u32; // xorshift texture over gradients
        for y in 0..h {
            for x in 0..w {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                let i = y * in_stride + x * 4;
                input[i] = ((x * 255 / w) as u32 ^ (s & 0x1f)) as u8;
                input[i + 1] = ((y * 255 / h) as u32 ^ ((s >> 8) & 0x1f)) as u8;
                input[i + 2] = (((x + y) * 255 / (w + h)) as u32 ^ ((s >> 16) & 0x1f)) as u8;
                input[i + 3] = 255;
            }
        }
        let (ow, oh) = (w * 2, h * 2);
        let out_stride = ow * 4 + 32;
        let mut a = vec![0u8; out_stride * oh];
        let mut b = vec![0u8; out_stride * oh];
        planar.run(&input, w, h, in_stride, &mut a, out_stride).unwrap();
        packed.run(&input, w, h, in_stride, &mut b, out_stride).unwrap();

        let (mut max, mut sum, mut n) = (0i32, 0u64, 0u64);
        for y in 0..oh {
            for x in 0..ow {
                let i = y * out_stride + x * 4;
                assert_eq!(b[i + 3], 255, "alpha must be opaque");
                for c in 0..3 {
                    let d = (a[i + c] as i32 - b[i + c] as i32).abs();
                    max = max.max(d);
                    sum += d as u64;
                    n += 1;
                }
            }
        }
        let mean = sum as f64 / n as f64;
        println!("rgba8 vs planar: mean |diff| {:.3}, max {}", mean, max);
        assert!(mean < 0.5 && max <= 8, "rgba8 output diverges: mean {:.3}, max {}", mean, max);
    }

    /// Channel integrity at the real-world 480p size (854x480 -> 1708x960),
    /// including size ALTERNATION (rebinding the IO buffers): a solid known
    /// color in must come back as roughly that color in EVERY region of the
    /// output — catches partial/stale plane reads (seen as horizontal color
    /// bands over playback) that a single-size gradient test can miss.
    #[test]
    #[ignore = "needs an AI model + onnxruntime installed"]
    fn ai_model_channel_integrity_480p() {
        let solid = |w: usize, h: usize, rgb: [u8; 3]| {
            let mut v = vec![0u8; w * h * 4];
            for px in v.chunks_exact_mut(4) {
                px[0] = rgb[0];
                px[1] = rgb[1];
                px[2] = rgb[2];
                px[3] = 255;
            }
            v
        };
        let check = |w: usize, h: usize, rgb: [u8; 3]| {
            let input = solid(w, h, rgb);
            let (ow, oh) = (w * 2, h * 2);
            let mut output = vec![0u8; ow * oh * 4];
            process(&input, w, h, w * 4, &mut output, ow * 4).expect("inference failed");
            // Check 8 horizontal bands independently — banded corruption shows
            // up as one band's channel mean collapsing to ~0.
            for band in 0..8 {
                let y0 = oh * band / 8;
                let y1 = oh * (band + 1) / 8;
                let (mut sums, mut n) = ([0u64; 3], 0u64);
                for y in y0..y1 {
                    for px in output[y * ow * 4..(y + 1) * ow * 4].chunks_exact(4) {
                        sums[0] += px[0] as u64;
                        sums[1] += px[1] as u64;
                        sums[2] += px[2] as u64;
                        n += 1;
                    }
                }
                for c in 0..3 {
                    let mean = (sums[c] / n) as i32;
                    assert!(
                        (mean - rgb[c] as i32).abs() < 40,
                        "{}x{} band {}: channel {} mean {} != ~{} (banded corruption?)",
                        w, h, band, c, mean, rgb[c]
                    );
                }
            }
        };
        // Distinct per-channel values so any plane swap/offset is visible.
        check(854, 480, [200, 120, 40]);
        // Alternate sizes to force IO rebinds, then return to 480p.
        check(640, 360, [40, 200, 120]);
        check(854, 480, [200, 120, 40]);
    }

    /// Per-frame latency ladder over the sizes the nv_factor gate can admit,
    /// for BOTH model layouts (the files in resources/aisr), so the cost of
    /// the CPU conversion path vs the RGBA8 graph is measured side by side.
    /// Prints ms/frame (whole `run`: copies + transfers + inference).
    /// RTX 4060 Ti, fp16 TensorRT, HFA2kAVCCompact: RGBA8 10.1/18.4/41.6 ms,
    /// planar 12.6/22.4/51.1 ms at 360p/480p/720p. Do NOT add sizes above MAX_IN_W/H: they exceed the
    /// TensorRT optimization profile and fail hard (production can't reach
    /// that — the gate caps at the profile ceiling).
    #[test]
    #[ignore = "needs onnxruntime + CUDA installed"]
    fn ai_model_timing_640x360() {
        let res = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/aisr");
        for (file, layout) in [("hfa2kavc-x2-rgba8.onnx", Layout::Rgba8), ("hfa2kavc-x2.onnx", Layout::PlanarF32)] {
            let mut engine = Engine::new(&res.join(file), layout).expect("engine");
            for (w, h) in [(640usize, 360usize), (854, 480), (1280, 720)] {
                let input = vec![128u8; w * h * 4];
                let (ow, oh) = (w * 2, h * 2);
                let mut output = vec![0u8; ow * oh * 4];
                // Warm-up (per-size buffers + first-run kernel setup).
                engine.run(&input, w, h, w * 4, &mut output, ow * 4).expect("warm-up failed");
                let n = 60;
                let t0 = std::time::Instant::now();
                for _ in 0..n {
                    engine.run(&input, w, h, w * 4, &mut output, ow * 4).expect("inference failed");
                }
                let per = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;
                println!(
                    "{:?} on {} {}x{} -> {}x{}: {:.1} ms/frame ({:.1} fps)",
                    layout, engine.ep, w, h, ow, oh, per, 1000.0 / per
                );
            }
        }
    }
}
