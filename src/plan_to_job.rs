//! Translate an [`crate::op::ConvertPlan`] into an
//! [`oxideav_pipeline::Job`].
//!
//! The generated job has exactly one output keyed by the plan's
//! output path.  That output owns one or two tracks — an `all`
//! selector that pulls every stream through the filter chain in order.
//! The pipeline executor figures out which tracks actually exist in
//! the input (just a video stream for a PNG, both audio + video for
//! an MP4) and dispatches filters to the matching `FilterKind` at
//! DAG-build time.

use crate::filter_layouts;
use crate::frame_tap::{TAP_SINK, TapSpec};
use crate::image_sink::{self, LayoutHint};
use crate::op::{
    ConvertPlan, Dither, Mesh3DOptions, Mesh3DRenderMode, Op, ProjectionMode, ResizeMode,
};
use indexmap::IndexMap;
use oxideav_core::{Error, MediaType, PixelFormat, RuntimeContext, StreamInfo};
use oxideav_pipeline::schema::{ConvertNode, StreamSelector};
use oxideav_pipeline::{
    FilterNode, Job, OutputSpec, Render3DNode, SourceRef, TrackInput, TrackSpec,
};
use oxideav_pipeline::{OutputKind, select_streams};
use serde_json::{Value, json};

/// Backend name handed to [`Render3DNode::backend`] for the auto-route
/// 3D→raster pipeline path.  Mirrors the only [`oxideav_render::RenderBackend`]
/// variant the workspace ships today (`Scanline`); the pipeline executor
/// hands this name to the user-installed
/// [`oxideav_pipeline::executor::RenderSourceFactory`] which deserialises
/// the opts JSON back into the renderer's typed
/// [`oxideav_render::RenderOptions`].
///
/// When future render backends (`raycast`, `pathtrace`, …) land, a new
/// `-render-backend NAME` arg on the CLI side will override this default.
pub const RENDER3D_DEFAULT_BACKEND: &str = "scanline";

/// Default raster canvas dimensions for the 3D→raster job when no
/// `-resize` op pins them.  Matches [`crate::mesh3d_render`]'s
/// in-tree default so the auto-route helper produces the same canvas
/// as the legacy side-channel runner.
const DEFAULT_RENDER3D_WIDTH: u32 = 1024;
const DEFAULT_RENDER3D_HEIGHT: u32 = 1024;

/// Default `-bg` for the 3D render canvas: transparent black, matching
/// [`crate::mesh3d_render`].  Composites cleanly against any downstream
/// `-alpha remove`.
const DEFAULT_RENDER3D_BG: [u8; 4] = [0, 0, 0, 0];

/// Default vertical FOV for perspective projection (degrees).
const DEFAULT_RENDER3D_FOV_DEG: f32 = 60.0;

/// Build a [`Job`] from a [`ConvertPlan`].
///
/// `ctx` is consulted via its [`ContainerRegistry`](oxideav_core::ContainerRegistry)
/// to map the output extension to a codec id — sibling crates that
/// register a container (e.g. `oxideav-png`, `oxideav-qoi`,
/// `oxideav-dds`) automatically extend the supported output set without
/// needing a hard-coded entry here.
///
/// When the plan needs `convert`'s own still-image writer (encoder
/// options, `%d` per-frame fan-out) the job's single output is the
/// reserved [`TAP_SINK`] (`@out`) with no codec: [`crate::run`] binds
/// it to [`crate::frame_tap`], which encodes and muxes.
pub fn plan_to_job(plan: &ConvertPlan, ctx: &RuntimeContext) -> Result<Job, Error> {
    plan_pipeline(plan, ctx).map(|p| p.job)
}

/// [`plan_to_job`] plus the planning notes and the frame-tap writer
/// spec [`crate::run`] needs. Kept separate so the public planner
/// stays side-effect free.
pub(crate) fn plan_pipeline(plan: &ConvertPlan, ctx: &RuntimeContext) -> Result<Planned, Error> {
    // Walk ops, distinguishing track-side filters from sink-side
    // metadata (format / quality / strip).  Filters are flattened
    // into the recursive `TrackInput` chain; the rest are deferred
    // to the sink.  Per-op lowering lives in [`lower_op`], shared
    // with [`plan_to_render3d_job`].
    let mut sink = SinkSide::default();

    // The input's streams, read from its container header once (the
    // still-image planning reuses them); a refusal under the plan's
    // allow / deny lists is the error here, before any decoder exists.
    let probed = image_sink::probe_streams_restricted(&plan.input, ctx, &plan.restrictions)?;

    // Starting input: the file itself.
    let source = TrackInput::Source(SourceRef {
        from: plan.input.clone(),
    });
    // Source-aware resize geometry (`50%`, `>`/`<`, `^`, `@`, and the
    // aspect-preserving default) is resolved against the input's
    // geometry here, where the container header is known; the
    // pipeline's resize filter takes literal dimensions.
    let source_dims = probed.as_deref().and_then(|streams| {
        let video: Vec<&StreamInfo> = streams
            .iter()
            .filter(|s| s.params.media_type == MediaType::Video)
            .collect();
        let ordinal = if plan.output_template.is_some() {
            image_sink::fanout_stream(&video.iter().map(|s| (*s).clone()).collect::<Vec<_>>())
        } else {
            image_sink::still_stream(&video.iter().map(|s| (*s).clone()).collect::<Vec<_>>())
        };
        video
            .get(ordinal)
            .and_then(|s| s.params.width.zip(s.params.height))
    });
    let ops = resolve_geometry_ops(&plan.ops, source_dims);
    let mut notes = Vec::new();

    // Filter ops run on layouts the filters declare: the running
    // layout starts at what the selected stream decodes to and is
    // converted ahead of an op exactly when that op's filter refuses
    // it (`filter_layouts`) — a deep, JPEG-range or palette source
    // reaches every filter that takes it untouched, and the sink pick
    // applies to the layout the chain emits.
    let src_layout = probed.as_deref().and_then(|streams| {
        let video: Vec<StreamInfo> = streams
            .iter()
            .filter(|s| s.params.media_type == MediaType::Video)
            .cloned()
            .collect();
        let ordinal = if plan.output_template.is_some() {
            image_sink::fanout_stream(&video)
        } else {
            image_sink::still_stream(&video)
        };
        video.get(ordinal).and_then(|s| s.params.pixel_format)
    });
    let (filtered_layout, narrowings) = match src_layout {
        Some(src) => {
            let (out, n) = filter_layouts::plan_layouts(src, &ops);
            (Some(out), n)
        }
        None => (None, Vec::new()),
    };
    let mut chain = source;
    for (i, op) in ops.iter().enumerate() {
        if let Some(n) = narrowings.iter().find(|n| n.before_op == i) {
            let wrapped = wrap_convert(chain, n.to);
            if wrapped.is_convert() {
                notes.push(format!(
                    "convert: note: {} runs in {:?} (the frames are {:?}, which it does not take)",
                    op_flag(op),
                    n.to,
                    n.from
                ));
            }
            chain = wrapped;
        }
        chain = lower_op(chain, op, &mut sink, false);
    }

    let mut planned = finish_job(plan, ctx, chain, sink, probed, filtered_layout)?;
    notes.append(&mut planned.notes);
    planned.notes = notes;
    Ok(planned)
}

/// The command-line flag an op came from, for notes (`-sepia`).
fn op_flag(op: &Op) -> String {
    let dbg = format!("{op:?}");
    let name = dbg.split([' ', '{', '(']).next().unwrap_or("");
    let mut flag = String::from("-");
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                flag.push('-');
            }
            flag.push(ch.to_ascii_lowercase());
        } else {
            flag.push(ch);
        }
    }
    flag
}

/// `ops` with every `-resize` / `-thumbnail` whose mode depends on the
/// source geometry (`Default` fit, `Fill`, `Shrink`, `Grow`, `Percent`,
/// `Area`) resolved to literal dimensions (`Force`) against `source`
/// — the input's geometry, carried through the ops that change it
/// (`-crop`, `-extent`, a 90° `-rotate`, earlier resizes). Without a
/// known geometry (no probe, or after `-trim`) the ops are returned
/// unchanged and the pipeline's resize applies its literal reading.
pub fn resolve_geometry_ops(ops: &[Op], source: Option<(u32, u32)>) -> Vec<Op> {
    let mut dims = source;
    ops.iter()
        .map(|op| match op {
            Op::Resize {
                width,
                height,
                mode,
            } => {
                let (w, h, m) = resolve_resize(*width, *height, *mode, &mut dims);
                Op::Resize {
                    width: w,
                    height: h,
                    mode: m,
                }
            }
            Op::Thumbnail {
                width,
                height,
                mode,
            } => {
                let (w, h, m) = resolve_resize(*width, *height, *mode, &mut dims);
                Op::Thumbnail {
                    width: w,
                    height: h,
                    mode: m,
                }
            }
            Op::Crop { w, h, .. } => {
                dims = Some((*w, *h));
                op.clone()
            }
            Op::Extent { width, height, .. } => {
                dims = Some((*width, *height));
                op.clone()
            }
            Op::Rotate { degrees } => {
                if degrees.rem_euclid(180) == 90 {
                    dims = dims.map(|(w, h)| (h, w));
                } else if degrees.rem_euclid(90) != 0 {
                    dims = None;
                }
                op.clone()
            }
            Op::Trim { .. } => {
                dims = None;
                op.clone()
            }
            other => other.clone(),
        })
        .collect()
}

/// One resize against the running geometry: literal `Force` output
/// when the geometry is known (and the geometry becomes the output),
/// the request unchanged otherwise.
fn resolve_resize(
    width: u32,
    height: u32,
    mode: ResizeMode,
    dims: &mut Option<(u32, u32)>,
) -> (u32, u32, ResizeMode) {
    match (*dims, mode) {
        (_, ResizeMode::Force) => {
            *dims = Some((width, height));
            (width, height, ResizeMode::Force)
        }
        (Some((sw, sh)), m) => {
            let (w, h) = m.resolve(width, height, sw, sh);
            *dims = Some((w, h));
            (w, h, ResizeMode::Force)
        }
        (None, m) => (width, height, m),
    }
}

/// Layouts the `oxideav-image-filter` filters operate on (its
/// documented set); anything else is converted before the first
/// filter op by [`filter_input_layout`].
const FILTER_LAYOUTS: &[PixelFormat] = &[
    PixelFormat::Gray8,
    PixelFormat::Rgb24,
    PixelFormat::Rgba,
    PixelFormat::Yuv420P,
    PixelFormat::Yuv422P,
    PixelFormat::Yuv444P,
];

/// The layout to convert a `src` frame to before filter ops: `None`
/// when the filters take `src`; else 8-bit grey for a grey source,
/// RGBA when the source carries alpha (or a palette, whose entries may
/// be transparent), RGB otherwise — the layouts every filter handles.
/// `None` as well when pixfmt has no route.
pub fn filter_input_layout(src: PixelFormat) -> Option<PixelFormat> {
    if FILTER_LAYOUTS.contains(&src) {
        return None;
    }
    let info = oxideav_pixfmt::FormatInfo::of(src);
    let gray = matches!(
        src,
        PixelFormat::MonoBlack
            | PixelFormat::MonoWhite
            | PixelFormat::Gray10Le
            | PixelFormat::Gray12Le
            | PixelFormat::Gray16Le
            | PixelFormat::GrayF32Le
    );
    let target = if gray {
        PixelFormat::Gray8
    } else if info.has_alpha
        || info.is_palette
        || matches!(src, PixelFormat::Ya8 | PixelFormat::Ya16Le)
    {
        PixelFormat::Rgba
    } else {
        PixelFormat::Rgb24
    };
    oxideav_pixfmt::supports(src, target).then_some(target)
}

/// Build a 3D→raster [`Job`] from a [`ConvertPlan`] whose input is a
/// 3D-asset path (`.stl`/`.obj`/`.gltf`/`.glb`/`.usdz`/`.fbx`/`.mtl`).
///
/// Shape:
///
/// * The track input is [`TrackInput::Render3D`] — the pipeline
///   executor hands the `source` URI + `backend` name + opaque `opts`
///   JSON to the caller-installed
///   [`oxideav_pipeline::executor::RenderSourceFactory`].  That factory
///   is the layer that talks to [`oxideav_render`] and the
///   [`oxideav_mesh3d::Mesh3DRegistry`]; pipeline itself stays codec-
///   and render-agnostic.
/// * `Op::Resize` and `Op::Background` are absorbed by the renderer —
///   the resize dims seed `width` / `height` on the opts struct, and
///   the background seeds `background`.  Neither survives as a filter
///   node because the renderer produces the canvas at the requested
///   size directly (no downsample step, AA stays native to the raster
///   grid).
/// * `Mesh3DOptions::bg` wins over `Op::Background` so users can keep
///   the IM canvas-fill semantics separate from the renderer's clear
///   colour — mirrors [`crate::mesh3d_render`]'s `pick_render_bg`.
/// * Every other op (rotate / flip / negate / tonal / colour-grading
///   / strip / quality / …) is forwarded through the regular
///   [`plan_to_job`] filter chain on top of the Render3D source so the
///   post-rasterisation transforms keep their existing JSON dialect.
/// * The output codec is resolved by the same
///   [`ContainerRegistry`](oxideav_core::ContainerRegistry) lookup used
///   by [`plan_to_job`].
///
/// `opts` JSON mirrors the field shape of
/// [`oxideav_render::RenderOptions`] (one field per key, lowercase /
/// snake_case names) so the consumer's `RenderSourceFactory` can
/// deserialise it directly.  Keys: `width`, `height`, `background`
/// (RGBA `[u8; 4]`), `shading`, `projection`, `fov_deg`, `light` (object
/// with `azimuth_deg` / `elevation_deg` / `intensity`), `camera`
/// (object with `elevation_deg` / `azimuth_deg` / `distance`, or `null`),
/// `aa`.  Unset `Mesh3DOptions` fall back to the renderer's documented
/// defaults so a bare `convert in.gltf out.png` produces a sensible
/// canvas without any flag plumbing.
pub fn plan_to_render3d_job(plan: &ConvertPlan, ctx: &RuntimeContext) -> Result<Job, Error> {
    let (width, height) = pick_render3d_dims(&plan.ops);
    let bg = pick_render3d_bg(&plan.ops, &plan.mesh3d_options);
    let opts = build_render3d_opts(&plan.mesh3d_options, width, height, bg);

    // Source node: the renderer absorbs the file IO via the installed
    // RenderSourceFactory, so the source URI lives on Render3DNode
    // rather than on a SourceRef leaf.
    let mut chain = TrackInput::Render3D(Render3DNode {
        source: plan.input.clone(),
        backend: RENDER3D_DEFAULT_BACKEND.to_string(),
        opts,
    });

    let mut sink = SinkSide::default();
    for op in &plan.ops {
        chain = lower_op(chain, op, &mut sink, true);
    }

    finish_job(plan, ctx, chain, sink, None, None).map(|p| p.job)
}

/// Pull the render canvas dimensions from the op chain: the LAST
/// `-resize WxH` (any mode) seeds the canvas; otherwise the default
/// 1024×1024.  Mirrors [`crate::mesh3d_render::pick_dims`] so the
/// auto-route helper and the legacy side-channel runner agree on
/// canvas size for the same flag combination.
fn pick_render3d_dims(ops: &[Op]) -> (u32, u32) {
    for op in ops.iter().rev() {
        // `-thumbnail WxH` carries the same geometry request as
        // `-resize WxH` (plus Strip, handled by `lower_op`). Both are
        // absorbed by the renderer, so both must seed the canvas —
        // ignoring Thumbnail here silently produced the 1024×1024
        // default for `convert scene.gltf -thumbnail 256x256 out.png`.
        if let Op::Resize { width, height, .. } | Op::Thumbnail { width, height, .. } = op {
            return (*width, *height);
        }
    }
    (DEFAULT_RENDER3D_WIDTH, DEFAULT_RENDER3D_HEIGHT)
}

/// `-bg COLOR` (`Mesh3DOptions::bg`) wins over `-background COLOR`
/// (`Op::Background`); both fall back to transparent black.  Mirrors
/// [`crate::mesh3d_render::pick_render_bg`].
fn pick_render3d_bg(ops: &[Op], options: &Mesh3DOptions) -> [u8; 4] {
    if let Some(bg) = options.bg {
        return bg;
    }
    for op in ops.iter().rev() {
        if let Op::Background(c) = op {
            return *c;
        }
    }
    DEFAULT_RENDER3D_BG
}

/// Build the `opts` JSON payload that ships on
/// [`Render3DNode::opts`].  Field shape mirrors
/// [`oxideav_render::RenderOptions`] one-for-one so the consumer's
/// installed `RenderSourceFactory` can `serde_json::from_value` it
/// straight into the typed struct.  None-valued `Mesh3DOptions` fall
/// back to the renderer's documented defaults (Flat shading,
/// perspective projection, 60° FOV, default directional light at
/// 45°/45°/1.0, auto-frame camera, 1× AA).
fn build_render3d_opts(options: &Mesh3DOptions, width: u32, height: u32, bg: [u8; 4]) -> Value {
    let shading = options
        .render_mode
        .map(shading_tag_from_mode)
        .unwrap_or("flat");
    let projection = options
        .projection
        .map(projection_tag_from_mode)
        .unwrap_or("perspective");
    let fov_deg = f32j(options.fov_deg.unwrap_or(DEFAULT_RENDER3D_FOV_DEG));
    // The renderer's default light spec lives behind
    // `LightSpec::default_light()` on the oxideav-render side; mirror
    // the same defaults here so the JSON carries the same values the
    // typed struct would have produced.
    let light = options
        .light
        .map(|l| {
            json!({
                "azimuth_deg": f32j(l.azimuth_deg),
                "elevation_deg": f32j(l.elevation_deg),
                "intensity": f32j(l.intensity),
            })
        })
        .unwrap_or_else(|| {
            json!({
                "azimuth_deg": 45.0,
                "elevation_deg": 45.0,
                "intensity": 1.0,
            })
        });
    let camera = options.camera.map(|c| {
        json!({
            "elevation_deg": f32j(c.elevation_deg),
            "azimuth_deg": f32j(c.azimuth_deg),
            "distance": f32j(c.distance),
        })
    });
    let aa = options.aa.unwrap_or(1).clamp(1, 8);

    json!({
        "width": width,
        "height": height,
        "background": [bg[0], bg[1], bg[2], bg[3]],
        "shading": shading,
        "projection": projection,
        "fov_deg": fov_deg,
        "light": light,
        "camera": camera,
        "aa": aa,
    })
}

/// Stable lowercase tag for the JSON-side `shading` field.  Matches the
/// snake-case identifier scheme used by
/// [`oxideav_render::ShadingMode`]'s variants (Flat/Wireframe/Gouraud/
/// Phong are single-word, NormalDebug/DepthDebug become
/// `normal-debug` / `depth-debug` — same dash-cased shape as
/// `video.auto-gamma` etc. elsewhere in the JSON dialect).
fn shading_tag_from_mode(mode: Mesh3DRenderMode) -> &'static str {
    match mode {
        Mesh3DRenderMode::Flat => "flat",
        Mesh3DRenderMode::Wireframe => "wireframe",
        Mesh3DRenderMode::Gouraud => "gouraud",
        Mesh3DRenderMode::Phong => "phong",
        Mesh3DRenderMode::NormalDebug => "normal-debug",
        Mesh3DRenderMode::DepthDebug => "depth-debug",
    }
}

/// Stable lowercase tag for the JSON-side `projection` field.
fn projection_tag_from_mode(mode: ProjectionMode) -> &'static str {
    match mode {
        ProjectionMode::Perspective => "perspective",
        ProjectionMode::Orthographic => "orthographic",
    }
}

/// Sink-side (non-filter) state accumulated while walking ops:
/// the encoder params bag, metadata stripping, `-format` override.
struct SinkSide {
    codec_params: Value,
    strip_metadata: bool,
    format_override: Option<String>,
    /// `-depth N` — consumed by the still-image target selection.
    depth: Option<u8>,
    /// `-quality N` (the last one), for the still-image writer: the
    /// encoder's `quality` option when its schema declares one.
    quality: Option<u8>,
    /// `--opt KEY=VALUE` pairs, in command-line order.
    encoder_opts: Vec<(String, String)>,
    /// `-threads N` → the job's `threads` key (`0` / unset = auto).
    threads: Option<usize>,
    /// `-set KEY=VALUE` / `-comment TEXT` pairs, in command-line
    /// order, a later value for a key replacing the earlier one.
    metadata: Vec<(String, String)>,
}

impl Default for SinkSide {
    fn default() -> Self {
        SinkSide {
            codec_params: json!({}),
            strip_metadata: false,
            format_override: None,
            depth: None,
            quality: None,
            encoder_opts: Vec::new(),
            threads: None,
            metadata: Vec::new(),
        }
    }
}

/// Convert an `f32` op value to a JSON number without widening noise.
///
/// A plain `json!(x)` widens f32→f64 bit-exactly, so `-light 10,20,0.9`
/// would emit `"intensity": 0.8999999761581421` into the job document.
/// Round-tripping through the f32's shortest decimal representation
/// keeps the number the user actually typed (`0.9`) — the JSON stays
/// snapshot-clean, and a consumer narrowing f64→f32 lands on the same
/// f32 either way (shortest-repr is round-trip-exact by definition).
fn f32j(v: f32) -> Value {
    json!(v.to_string().parse::<f64>().unwrap_or(f64::from(v)))
}

/// Lower one [`Op`] onto the recursive filter chain, or fold it into
/// the sink-side state.
///
/// Shared by [`plan_to_job`] and [`plan_to_render3d_job`].
/// `absorb_canvas` selects the 3D-render behaviour where the renderer
/// produces the canvas directly ([`pick_render3d_dims`] /
/// [`pick_render3d_bg`] already consumed `-resize` / `-background`,
/// and the resize half of `-thumbnail` is likewise absorbed) so those
/// ops must not ALSO survive as filter nodes — skipping them avoids a
/// redundant resize / background pass downstream of the Render3D
/// source.
fn lower_op(chain: TrackInput, op: &Op, sink: &mut SinkSide, absorb_canvas: bool) -> TrackInput {
    // A filter-chain step — wrap the current chain in a FilterNode.
    let wrap = |prev: TrackInput, filter: &str, params: Value| {
        TrackInput::Filter(FilterNode {
            filter: filter.to_string(),
            params,
            input: Box::new(prev),
        })
    };

    match op {
        Op::Resize {
            width,
            height,
            mode,
        } => {
            if absorb_canvas {
                // Renderer absorbs the dims — encoded directly onto
                // the RenderOptions payload, not as a filter node.
                return chain;
            }
            // The pipeline's resize factory takes literal target
            // dims today. We forward `width`/`height` along with
            // the geometry mode tag so a future executor pass can
            // resolve the source-aware variants (Fill/Shrink/Grow/
            // Percent/Area) against the actual frame size at
            // DAG-build time. Until that lands, only `Default` and
            // `Force` are pixel-accurate on the pipeline path —
            // the source-aware modes degrade to `Default` semantics
            // when the executor sees a mode it doesn't understand.
            // The PDF side-channel (which already knows the source
            // dims) honours every mode today.
            wrap(
                chain,
                "video.resize",
                json!({
                    "width": width,
                    "height": height,
                    "interpolation": "bilinear",
                    "mode": mode.as_tag(),
                }),
            )
        }
        Op::Thumbnail {
            width,
            height,
            mode,
        } => {
            // `-thumbnail` is sugar for `Resize + Strip` (and, on a
            // future pass, EXIF auto-orient). On the render path the
            // renderer already produced the canvas at the requested
            // size via `pick_render3d_dims`, so only the strip half
            // survives there.
            sink.strip_metadata = true;
            if absorb_canvas {
                return chain;
            }
            wrap(
                chain,
                "video.resize",
                json!({
                    "width": width,
                    "height": height,
                    "interpolation": "bilinear",
                    "mode": mode.as_tag(),
                }),
            )
        }
        Op::Define { key, value } => {
            // Forward the literal key (preserving any `:` namespace
            // separator) onto the codec params bag. Values that
            // parse as integers / floats / booleans still come
            // through as JSON strings — codecs that care about
            // type can re-parse from the string. Bare `-define KEY`
            // (no `=VALUE`) becomes `{"KEY": true}`.
            match value {
                Some(v) => sink.codec_params[key.clone()] = json!(v),
                None => sink.codec_params[key.clone()] = json!(true),
            }
            chain
        }
        Op::Blur { radius, sigma } => wrap(
            chain,
            "video.blur",
            json!({
                "radius": radius,
                "sigma": f32j(*sigma),
                "planes": "all"
            }),
        ),
        Op::Edge { radius } => wrap(chain, "video.edge", json!({ "radius": radius })),
        Op::Colors { count, dither } => {
            // Palette quantisation: rely on the pipeline's
            // ConvertNode (pixfmt) which already supports
            // `pal8` + dither via `oxideav-pixfmt`.  We nest
            // the palette step inline as a filter-shaped node
            // that the executor recognises by name.
            let dither_str = match dither {
                Dither::None => "none",
                Dither::Bayer => "bayer",
                Dither::FloydSteinberg => "floyd_steinberg",
            };
            wrap(
                chain,
                "video.pixfmt",
                json!({
                    "format": "pal8",
                    "dither": dither_str,
                    "colors": count,
                }),
            )
        }
        Op::Format(fmt) => {
            sink.format_override = Some(fmt.clone());
            chain
        }
        Op::Quality(q) => {
            sink.codec_params["quality"] = json!(q);
            sink.quality = Some((*q).min(100) as u8);
            chain
        }
        Op::Strip => {
            sink.strip_metadata = true;
            chain
        }
        Op::Depth(d) => {
            sink.depth = Some(*d);
            chain
        }
        Op::EncoderOpt { key, value } => {
            sink.encoder_opts.push((key.clone(), value.clone()));
            chain
        }
        Op::Threads(n) => {
            sink.threads = (*n >= 1).then_some(*n);
            chain
        }
        Op::SetMetadata { key, value } => {
            match sink.metadata.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = value.clone(),
                None => sink.metadata.push((key.clone(), value.clone())),
            }
            chain
        }
        // Vector-input ops; dropped on both paths. Raster inputs have
        // no DPI, no composite-over-bg semantics that wouldn't
        // conflict with `-resize`/etc., and no alpha-channel grammar
        // to honour beyond what the encoder already does; on the
        // render path `-background` was already consumed by
        // `pick_render3d_bg` before the walk. The pdf_runner
        // side-channel applies them when reading PDFs.
        Op::Density(_) | Op::Background(_) | Op::Alpha(_) => chain,
        Op::Rotate { degrees } => wrap(chain, "video.rotate", json!({ "degrees": degrees })),
        Op::Flip => wrap(chain, "video.flip", json!({})),
        Op::Flop => wrap(chain, "video.flop", json!({})),
        Op::Crop { x, y, w, h } => wrap(
            chain,
            "video.crop",
            json!({ "x": x, "y": y, "width": w, "height": h }),
        ),
        Op::Extent {
            width,
            height,
            x,
            y,
            bg,
        } => {
            // The `oxideav-image-filter` `Extent` factory accepts
            // `width`/`height` plus optional signed `offset_x` /
            // `offset_y` and an RGBA `background` array. We forward
            // everything verbatim — the background was already
            // resolved against the source-order `-background` ops
            // at args-parse time so the plan walker stays
            // stateless.
            wrap(
                chain,
                "video.extent",
                json!({
                    "width": width,
                    "height": height,
                    "offset_x": x,
                    "offset_y": y,
                    "background": [bg[0], bg[1], bg[2], bg[3]],
                }),
            )
        }
        Op::Negate => wrap(chain, "video.negate", json!({})),
        Op::Sharpen { radius, sigma } => wrap(
            chain,
            "video.sharpen",
            json!({ "radius": radius, "sigma": f32j(*sigma) }),
        ),
        Op::Unsharp {
            radius,
            sigma,
            amount,
            threshold,
        } => wrap(
            chain,
            "video.unsharp",
            json!({
                "radius": radius,
                "sigma": f32j(*sigma),
                "amount": f32j(*amount),
                "threshold": threshold,
            }),
        ),
        Op::Gamma { value } => wrap(chain, "video.gamma", json!({ "value": f32j(*value) })),
        Op::BrightnessContrast {
            brightness,
            contrast,
        } => wrap(
            chain,
            "video.brightness-contrast",
            json!({ "brightness": f32j(*brightness), "contrast": f32j(*contrast) }),
        ),
        Op::Contrast { delta } => {
            // IM's bare `-contrast` flag bumps contrast by a single
            // 5%-of-range step. Multiple `-contrast` accumulate
            // linearly. Map to the brightness-contrast factory's
            // contrast-only knob so the executor can fold this into
            // a single LUT pass alongside any explicit
            // `-brightness-contrast` already in the chain.
            let pct = f64::from(*delta) * 5.0;
            wrap(chain, "video.contrast", json!({ "value": pct }))
        }
        Op::Sepia { threshold } => wrap(
            chain,
            "video.sepia",
            json!({ "threshold": f32j(*threshold) }),
        ),
        Op::Modulate {
            brightness,
            saturation,
            hue,
        } => {
            // IM's hue is "percent-of-base around 100" — 0 is
            // -180°, 100 is identity, 200 is +180°. The
            // image-filter factory accepts degrees directly via
            // `hue_degrees`, so translate. The subtract/scale runs
            // in f64 on the noise-free decimal value so round CLI
            // inputs produce round degree values (hue=150 → 90.0,
            // not 89.99999…).
            let hue_clean = f32j(*hue).as_f64().unwrap_or(f64::from(*hue));
            let hue_degrees = (hue_clean - 100.0) * 1.8;
            wrap(
                chain,
                "video.modulate",
                json!({
                    "brightness": f32j(*brightness),
                    "saturation": f32j(*saturation),
                    "hue_degrees": hue_degrees,
                }),
            )
        }
        Op::Level {
            black,
            gamma,
            white,
        } => wrap(
            chain,
            "video.level",
            json!({ "black": black, "gamma": f32j(*gamma), "white": white }),
        ),
        Op::Normalize => wrap(chain, "video.normalize", json!({})),
        Op::Threshold { value } => wrap(chain, "video.threshold", json!({ "value": value })),
        Op::Posterize { levels } => wrap(chain, "video.posterize", json!({ "levels": levels })),
        Op::Solarize { value } => wrap(chain, "video.solarize", json!({ "value": value })),
        Op::Colorspace(cs) => {
            let lower = cs.to_ascii_lowercase();
            if lower == "gray" || lower == "grey" {
                return wrap(chain, "video.grayscale", json!({ "preserve_alpha": true }));
            }
            // `rgb` / `srgb` are recorded no-ops — input keeps its
            // colourspace, downstream encoder converts as needed.
            chain
        }
        Op::Vignette {
            radius,
            sigma,
            x,
            y,
        } => wrap(
            chain,
            "video.vignette",
            json!({
                "x": f32j(*x),
                "y": f32j(*y),
                "radius": f32j(*radius),
                "sigma": f32j(*sigma),
            }),
        ),
        Op::Colorize { color, amount } => wrap(
            chain,
            "video.colorize",
            json!({
                "color": [color[0], color[1], color[2], color[3]],
                "amount": f32j(*amount),
            }),
        ),
        Op::Equalize => wrap(chain, "video.equalize", json!({})),
        Op::AutoGamma => wrap(chain, "video.auto-gamma", json!({})),
        Op::Trim { fuzz } => {
            // The image-filter `Trim` factory accepts `fuzz` as a
            // 0..=255 byte plus an optional `background` array. We
            // forward only `fuzz` here — the args parser doesn't
            // expose a per-`-trim` colour override yet, so the
            // factory falls back to its corner-pixel auto-detection
            // (matching IM's behaviour when neither `-bordercolor`
            // nor `-background` is set).
            wrap(chain, "video.trim", json!({ "fuzz": fuzz }))
        }
        Op::Roll { dx, dy } => {
            // Signed circular shift; the `oxideav-image-filter`
            // `Roll` factory accepts `dx`/`dy` (also `x`/`y`
            // aliases). Pixels that fall off one edge wrap around to
            // the opposite edge so the visible image translates as a
            // rigid block; width/height stay unchanged, so no shape
            // recovery is needed downstream.
            wrap(chain, "video.roll", json!({ "dx": dx, "dy": dy }))
        }
    }
}

/// Result of planning the regular pipeline route: the job, the
/// human-facing notes [`crate::run`] prints to stderr, and — when the
/// plan needs `convert`'s own still-image writer (encoder options,
/// `%d` fan-out) — the writer spec for the job's [`TAP_SINK`] output.
pub(crate) struct Planned {
    pub job: Job,
    pub notes: Vec<String>,
    pub tap: Option<TapSpec>,
}

/// What the still-image planning learned about the input.
struct StillInput {
    /// Video-stream ordinal the track is pinned to.
    ordinal: usize,
    /// The input's video streams (container order).
    streams: Vec<StreamInfo>,
    /// The output encoder's accepted layouts.
    accepted: Vec<PixelFormat>,
    /// The layout the filter chain emits (the selected stream's own
    /// when there are no filter ops), when the planner knows it.
    filtered: Option<PixelFormat>,
}

impl StillInput {
    /// The layout the frames reach the sink in: the filter chain's
    /// output, else the selected stream's own.
    fn sink_source_layout(&self) -> Option<PixelFormat> {
        self.filtered
            .or(self.streams[self.ordinal].params.pixel_format)
    }
}

/// Shared tail for both planners: fold sink-side state into the codec
/// params, resolve the output codec, assemble the single-output
/// [`Job`], and enforce the schema-validation guarantee.
///
/// `probed` (the input's streams from its container header) enables
/// the still-image sink planning (see [`crate::image_sink`]): when the
/// output resolves to an image encoder, the track is pinned to one
/// video stream and — for a plain conversion — to the encoder input
/// layout that loses nothing the source carries.
/// The frames of every sizable still output go to `convert`'s own
/// writer ([`crate::frame_tap`]). The 3D-render planner passes `None`
/// (its source is a renderer, not a file with streams).
fn finish_job(
    plan: &ConvertPlan,
    ctx: &RuntimeContext,
    chain: TrackInput,
    mut sink: SinkSide,
    probed: Option<Vec<StreamInfo>>,
    filtered_layout: Option<PixelFormat>,
) -> Result<Planned, Error> {
    let probe_input = probed.is_some();
    // Sink-side metadata handling.
    if sink.strip_metadata {
        sink.codec_params["strip_metadata"] = json!(true);
    }
    // `-format` selects an output target here. A codec's own `format`
    // option (e.g. H.264 packet framing) is independent.

    // A sequence-brand output (`.heics` / `.heifs` / `.avifs`) fed by a
    // timed source codes that source's frames as a video track for the
    // sequence muxer; the still encoder the extension resolves to
    // would refuse the second picture.
    if plan.output_template.is_none()
        && let Some((codec, ordinal)) = sequence_output(plan, ctx, &sink, probed.as_deref())
    {
        for (k, v) in sink.encoder_opts {
            sink.codec_params[k] = json!(v);
        }
        check_sequence_codec(&mut sink.codec_params, codec)?;
        let mut notes = Vec::new();
        notes.push(format!(
                "convert: note: '{}' is an image sequence; coding the frames of video stream #{ordinal} as {codec} into its track",
                plan.output
            ));
        let track = TrackSpec {
            input: chain,
            codec: Some(codec.to_string()),
            params: sink.codec_params,
            stream_selector: Some(video_selector(ordinal)),
        };
        let job = single_output_job(
            &plan.output,
            OutputSpec {
                audio: vec![],
                video: vec![track],
                subtitle: vec![],
                all: vec![],
            },
            sink.threads,
        )?;
        return Ok(Planned {
            job,
            notes,
            tap: None,
        });
    }

    // The pipeline insists every filter-terminated track carry an
    // output codec — frames can't be stream-copied.  Infer from the
    // output extension (or `-format` override) so the IM-style
    // `convert in.png -resize 64x64 out.jpg` works without the user
    // stating the obvious.
    let codec = codec_for_output(
        sink.format_override.as_deref(),
        &plan.output,
        sink.quality,
        ctx,
    );

    // Encoder options: `--opt` (validated against the encoder's
    // declared schema) plus the extension-implied ones (`.avif` ⇒
    // `codec=av1`).
    let out_ext = sink
        .format_override
        .clone()
        .or_else(|| ext_of(&plan.output).map(str::to_string));
    let options = image_sink::encoder_options(
        ctx,
        codec.as_deref(),
        out_ext.as_deref(),
        &sink.encoder_opts,
    )?;
    let fanout = plan.output_template.is_some();
    let wants_tap = fanout || !options.is_empty();

    let mut notes = Vec::new();
    let timed_output = !fanout
        && out_ext
            .as_deref()
            .is_some_and(image_sink::is_timed_still_output);
    let still = probed.as_deref().and_then(|streams| {
        still_input(
            plan,
            ctx,
            streams,
            codec.as_deref(),
            fanout,
            timed_output,
            filtered_layout,
            &mut notes,
        )
    });

    // Only the writer opens the muxer itself: a job the executor runs
    // carries no container string pairs (the pipeline's `Job` has no
    // field for them), so `-set` / `-comment` are dropped on every
    // other route, with a note.
    let executor_writes = match (&still, wants_tap) {
        (Some(si), false) => !tap_can_write(plan, &chain, si, &sink, codec.as_deref()),
        (Some(_), true) => false,
        (None, _) => true,
    };
    if executor_writes && !sink.metadata.is_empty() {
        notes.push(format!(
            "convert: note: -set / -comment dropped: this output is written by the pipeline executor, whose job carries no container metadata ({})",
            sink.metadata
                .iter()
                .map(|(k, _)| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let (job, tap) = match (still, wants_tap) {
        // Every still output `convert` can size runs through its own
        // writer (quality, metadata, the thread budget); the executor
        // keeps the ones it cannot (an undeclared source layout, a
        // bit-packed layout after filter ops).
        (Some(si), false) if !tap_can_write(plan, &chain, &si, &sink, codec.as_deref()) => {
            let job = still_job(plan, chain, codec, sink, &si, &mut notes)?;
            (job, None)
        }
        (Some(si), _) => {
            let (job, tap) = tap_job(plan, ctx, chain, codec, sink, si, options, &mut notes)?;
            (job, Some(tap))
        }
        (None, true) => {
            let what = if fanout {
                format!(
                    "a `%d` output template ('{}') fans out one file per frame",
                    plan.output
                )
            } else {
                "encoder options (--opt, or ones the output extension implies)".to_string()
            };
            return Err(Error::unsupported(format!(
                "convert: {what} — that needs a still-image output format (png, ppm, heic, avif, …) and an input file whose streams can be read"
            )));
        }
        (None, false) => {
            if sink.depth.is_some() {
                notes.push(
                    "convert: note: -depth applies to still-image outputs only; ignored"
                        .to_string(),
                );
            }
            if probe_input
                && let Some(out) =
                    container_default_output(plan, ctx, &chain, &sink, codec.as_deref(), &mut notes)
            {
                let job = single_output_job(&plan.output, out, sink.threads)?;
                return Ok(Planned {
                    job,
                    notes,
                    tap: None,
                });
            }
            let track = TrackSpec {
                input: chain,
                codec,
                params: sink.codec_params,
                stream_selector: None,
            };
            let out = OutputSpec {
                audio: vec![],
                video: vec![],
                subtitle: vec![],
                all: vec![track],
            };
            (single_output_job(&plan.output, out, sink.threads)?, None)
        }
    };
    Ok(Planned { job, notes, tap })
}

/// Per-stream tracks for an output that cannot take the input as a
/// whole:
///
/// * streams the output cannot hold are left out
///   ([`oxideav_pipeline::select_streams`]: a video + audio input
///   written to `.wav` / `.flac` keeps its best audio stream, to `.y4m`
///   its video), each with a `convert: note:` line;
/// * for a container whose extension names no codec (`.webm`, `.mkv`,
///   …), streams it cannot store as-is get the container's default
///   codec (see [`crate::container_defaults`]); the rest are
///   stream-copied. A single-codec output (`.flac`) encodes every kept
///   stream with that codec.
///
/// One track per kept audio / video stream, pinned by its kind ordinal
/// in the input. `None` keeps the single `all` track (nothing dropped,
/// nothing to re-encode, or the input could not be probed).
fn container_default_output(
    plan: &ConvertPlan,
    ctx: &RuntimeContext,
    chain: &TrackInput,
    sink: &SinkSide,
    codec: Option<&str>,
    notes: &mut Vec<String>,
) -> Option<OutputSpec> {
    let ext = sink
        .format_override
        .clone()
        .or_else(|| ext_of(&plan.output).map(str::to_string))?
        .to_ascii_lowercase();
    let container = ctx.containers.container_for_extension(&ext)?.to_string();
    let streams = image_sink::probe_streams(&plan.input, ctx)?;
    let output = match codec {
        Some(c) => OutputKind::SingleCodec(c),
        None => OutputKind::Container(&container),
    };
    let selection = select_streams(&ctx.containers, &ctx.codecs, output, &streams);
    // Nothing fits: keep the historical job so the muxer / encoder
    // reports why.
    if selection.keep.is_empty() {
        return None;
    }
    // A timed output takes the image-sequence tracks, not the cover
    // still: when a kept video stream is timed, the kept stills (one
    // tick of a 1/1 time base — how HEIF exposes its image items) are
    // skipped. Stream order is not relied on.
    let timed_video_kept = streams.iter().any(|s| {
        s.params.media_type == MediaType::Video
            && selection.keeps(s.index)
            && !image_sink::is_still(s)
    });
    let skipped_stills: Vec<u32> = if timed_video_kept {
        streams
            .iter()
            .filter(|s| {
                s.params.media_type == MediaType::Video
                    && selection.keeps(s.index)
                    && image_sink::is_still(s)
            })
            .map(|s| s.index)
            .collect()
    } else {
        Vec::new()
    };
    let kept = |idx: u32| selection.keeps(idx) && !skipped_stills.contains(&idx);
    // (kind, ordinal among the input's streams of that kind, codec).
    let tracks: Vec<(MediaType, u32, Option<String>)> = match codec {
        Some(c) => kind_ordinals(&streams)
            .into_iter()
            .map(|(idx, kind, ordinal)| (idx, kind, ordinal, Some(c.to_string())))
            .filter(|(idx, ..)| kept(*idx))
            .map(|(_, kind, ordinal, codec)| (kind, ordinal, codec))
            .collect(),
        None => {
            let planned = crate::container_defaults::plan_tracks(ctx, &container, &streams);
            if planned.is_none() && selection.dropped.is_empty() && skipped_stills.is_empty() {
                return None;
            }
            let ordinals = kind_ordinals(&streams);
            ordinals
                .into_iter()
                .filter(|(idx, ..)| kept(*idx))
                .map(|(_, kind, ordinal)| {
                    let codec = planned.as_ref().and_then(|p| {
                        p.iter()
                            .find(|(k, o, _)| *k == kind && *o == ordinal)
                            .and_then(|(_, _, c)| c.clone())
                    });
                    (kind, ordinal, codec)
                })
                .collect()
        }
    };
    if selection.dropped.is_empty() && skipped_stills.is_empty() && codec.is_some() {
        return None;
    }
    for idx in &skipped_stills {
        notes.push(format!(
            "convert: skipping still-image stream #{idx} of '{}' (the cover image); a timed output takes the image-sequence track",
            plan.input
        ));
    }
    notes.extend(
        selection
            .notes
            .iter()
            .map(|n| format!("convert: {n} ('{}')", plan.input)),
    );
    let mut out = OutputSpec {
        audio: vec![],
        video: vec![],
        subtitle: vec![],
        all: vec![],
    };
    for (kind, ordinal, codec) in tracks {
        let params = if codec.is_some() {
            sink.codec_params.clone()
        } else {
            json!({})
        };
        let track = TrackSpec {
            input: chain.clone(),
            codec,
            params,
            stream_selector: Some(StreamSelector {
                kind: Some(kind),
                index: Some(ordinal),
            }),
        };
        match kind {
            MediaType::Video => out.video.push(track),
            _ => out.audio.push(track),
        }
    }
    Some(out)
}

/// `(input stream index, kind, ordinal among that kind)` for every
/// audio / video stream — the shape a track's kind-relative stream
/// selector addresses.
fn kind_ordinals(streams: &[StreamInfo]) -> Vec<(u32, MediaType, u32)> {
    let (mut video, mut audio) = (0u32, 0u32);
    streams
        .iter()
        .filter_map(|s| {
            let counter = match s.params.media_type {
                MediaType::Video => &mut video,
                MediaType::Audio => &mut audio,
                _ => return None,
            };
            let ordinal = *counter;
            *counter += 1;
            Some((s.index, s.params.media_type, ordinal))
        })
        .collect()
}

/// Wrap one output spec into a validated [`Job`].
fn single_output_job(key: &str, out: OutputSpec, threads: Option<usize>) -> Result<Job, Error> {
    let mut outputs = IndexMap::new();
    outputs.insert(key.to_string(), out);
    let job = Job {
        outputs,
        aliases: IndexMap::new(),
        threads,
    };
    // Guarantee: every job this planner emits satisfies the pipeline
    // schema's own invariants (non-empty source, non-blank codec ids,
    // …). Validating here turns a planner bug into a typed error at
    // plan time instead of an opaque executor failure later.
    job.validate()?;
    Ok(job)
}

/// Probe the input for the still-image planning. `None` when the
/// output is not an image encoder or the input's stream list cannot
/// be read from its header (the caller then keeps the historical job
/// shape).
///
/// `timed_output` (an animation format such as GIF): like a fan-out,
/// the image-sequence track is taken over the cover still.
#[allow(clippy::too_many_arguments)]
fn still_input(
    plan: &ConvertPlan,
    ctx: &RuntimeContext,
    probed: &[StreamInfo],
    codec: Option<&str>,
    fanout: bool,
    timed_output: bool,
    filtered: Option<PixelFormat>,
    notes: &mut Vec<String>,
) -> Option<StillInput> {
    let accepted = image_sink::encoder_accepted_formats(ctx, codec?)?;
    let streams: Vec<StreamInfo> = probed
        .iter()
        .filter(|s| s.params.media_type == MediaType::Video)
        .cloned()
        .collect();
    if streams.is_empty() {
        return None;
    }
    let takes_track = fanout || timed_output;
    let ordinal = if takes_track {
        image_sink::fanout_stream(&streams)
    } else {
        image_sink::still_stream(&streams)
    };
    if streams.len() > 1 {
        notes.push(if takes_track {
            format!(
                "convert: note: '{}' has {} video streams; writing the frames of video stream #{ordinal}",
                plan.input,
                streams.len()
            )
        } else {
            format!(
                "convert: note: '{}' has {} video streams; writing video stream #{ordinal} (the primary still image); use a `%d` output template for the image-sequence frames",
                plan.input,
                streams.len()
            )
        });
    }
    Some(StillInput {
        ordinal,
        streams,
        accepted,
        filtered,
    })
}

fn video_selector(ordinal: usize) -> StreamSelector {
    StreamSelector {
        kind: Some(MediaType::Video),
        index: Some(ordinal as u32),
    }
}

fn wrap_convert(chain: TrackInput, target: PixelFormat) -> TrackInput {
    match pixfmt_name(target) {
        Some(name) => TrackInput::Convert(ConvertNode {
            convert: name,
            input: Box::new(chain),
        }),
        None => chain,
    }
}

/// Plain still-image job: the pipeline encodes and muxes; the planner
/// pins the stream and (for a plain conversion) the encoder layout.
fn still_job(
    plan: &ConvertPlan,
    mut chain: TrackInput,
    codec: Option<String>,
    sink: SinkSide,
    si: &StillInput,
    notes: &mut Vec<String>,
) -> Result<Job, Error> {
    // Only a plain conversion has a known encoder input layout: filter
    // ops may change it, and the pipeline tracks it no better.
    if matches!(chain, TrackInput::Source(_)) {
        let hint = LayoutHint::for_output(&plan.output);
        if let Some(target) = si.streams[si.ordinal].params.pixel_format.and_then(|src| {
            image_sink::chroma_subsampled_default(
                codec.as_deref().unwrap_or(""),
                src,
                &si.accepted,
                sink.quality,
                &[],
            )
            .or_else(|| image_sink::pick_sink_format(src, &si.accepted, hint, sink.depth))
        }) {
            chain = wrap_convert(chain, target);
        }
    } else if sink.depth.is_some() {
        notes.push(
            "convert: note: -depth applies to plain conversions (no filter ops) unless encoder options are given; ignored"
                .to_string(),
        );
    }
    let track = TrackSpec {
        input: chain,
        codec,
        params: sink.codec_params,
        stream_selector: Some(video_selector(si.ordinal)),
    };
    single_output_job(
        &plan.output,
        OutputSpec {
            audio: vec![],
            video: vec![track],
            subtitle: vec![],
            all: vec![],
        },
        sink.threads,
    )
}

/// The track codec and source video-stream ordinal for a
/// sequence-brand output fed by a timed source ([`image_sink::sequence_codec`]):
/// the first timed video stream (never the cover still). `None` when
/// the output is not a sequence brand, the codec has no encoder, or
/// the input has no timed video stream (a still into `.heics` is a
/// still).
fn sequence_output(
    plan: &ConvertPlan,
    ctx: &RuntimeContext,
    sink: &SinkSide,
    probed: Option<&[StreamInfo]>,
) -> Option<(&'static str, usize)> {
    let ext = sink
        .format_override
        .clone()
        .or_else(|| ext_of(&plan.output).map(str::to_string))?;
    sequence_track(&ext, probed?, ctx).map(|(codec, ordinal, _)| (codec, ordinal))
}

/// Select the video encoder and first timed video stream for a HEIF
/// sequence extension. Return both its video ordinal (job selector)
/// and its source index (transcode route), skipping any cover image.
pub fn sequence_track(
    ext: &str,
    streams: &[StreamInfo],
    ctx: &RuntimeContext,
) -> Option<(&'static str, usize, u32)> {
    let codec = image_sink::sequence_codec(ext, ctx)?;
    let (ordinal, stream) = streams
        .iter()
        .filter(|s| s.params.media_type == MediaType::Video)
        .enumerate()
        .find(|(_, s)| !image_sink::is_still(s))?;
    Some((codec, ordinal, stream.index))
}

/// `codec` selects the HEIF item encoder. In a sequence the extension
/// already selected the track codec, and the encoder takes its own options.
fn check_sequence_codec(params: &mut Value, codec: &str) -> Result<(), Error> {
    if let Some(requested) = params.as_object_mut().and_then(|map| map.remove("codec"))
        && requested != codec
        && !(codec == "hevc" && requested == "h265")
    {
        return Err(Error::invalid(format!(
            "codec={requested} conflicts with sequence codec {codec}"
        )));
    }
    Ok(())
}

/// Whether [`tap_job`] can write this still output: the source
/// layout is declared (the writer sizes its frames from it) and, when
/// filter ops change the geometry, the frames reach the writer in a
/// byte-aligned layout it can measure (a bit-packed `pbm` after a
/// resize is left to the executor).
fn tap_can_write(
    plan: &ConvertPlan,
    chain: &TrackInput,
    si: &StillInput,
    sink: &SinkSide,
    codec: Option<&str>,
) -> bool {
    let Some(src) = si.sink_source_layout() else {
        return false;
    };
    if matches!(chain, TrackInput::Source(_)) {
        return true;
    }
    let hint = LayoutHint::for_output(&plan.output);
    let target = image_sink::chroma_subsampled_default(
        codec.unwrap_or(""),
        src,
        &si.accepted,
        sink.quality,
        &[],
    )
    .or_else(|| image_sink::pick_sink_format(src, &si.accepted, hint, sink.depth))
    .unwrap_or(if si.accepted.is_empty() || si.accepted.contains(&src) {
        src
    } else {
        si.accepted[0]
    });
    let bits = target.bits_per_pixel_approx();
    bits.is_multiple_of(8) && !oxideav_pixfmt::FormatInfo::of(target).is_palette
}

/// Frame-tap job: the executor decodes / filters / converts into the
/// reserved [`TAP_SINK`]; [`crate::frame_tap`] encodes and muxes.
#[allow(clippy::too_many_arguments)]
fn tap_job(
    plan: &ConvertPlan,
    ctx: &RuntimeContext,
    chain: TrackInput,
    codec: Option<String>,
    sink: SinkSide,
    si: StillInput,
    options: Vec<(String, String)>,
    notes: &mut Vec<String>,
) -> Result<(Job, TapSpec), Error> {
    let codec = codec.ok_or_else(|| Error::unsupported("convert: no output codec"))?;
    let stream = si.streams[si.ordinal].clone();
    let src = si.sink_source_layout().ok_or_else(|| {
        Error::unsupported(format!(
            "convert: '{}' does not declare the pixel layout of video stream #{}",
            plan.input, si.ordinal
        ))
    })?;
    let hint = LayoutHint::for_output(&plan.output);
    // The layout the frames reach the writer in: the planner's pick,
    // else what the pipeline itself would pick (the source when the
    // encoder takes it, otherwise the encoder's first choice).
    let target =
        image_sink::chroma_subsampled_default(&codec, src, &si.accepted, sink.quality, &options)
            .or_else(|| image_sink::pick_sink_format(src, &si.accepted, hint, sink.depth))
            .unwrap_or_else(|| {
                if si.accepted.is_empty() || si.accepted.contains(&src) {
                    src
                } else {
                    si.accepted[0]
                }
            });
    let bare = matches!(chain, TrackInput::Source(_));
    // A palette source the encoder does not take is expanded by the
    // writer itself (the gateway's palette-alpha rules, compositing
    // on a target without alpha) rather than by a convert node, which
    // would drop the palette's transparency.
    let expand_palette = bare && src == PixelFormat::Pal8 && target != PixelFormat::Pal8;
    let chain = if target != src && !expand_palette {
        let wrapped = wrap_convert(chain, target);
        if !wrapped.is_convert() {
            return Err(Error::unsupported(format!(
                "convert: no job-schema name for the {target:?} layout"
            )));
        }
        wrapped
    } else {
        chain
    };
    let dims = if bare {
        stream.params.width.zip(stream.params.height)
    } else {
        None
    };
    let container_key = sink
        .format_override
        .clone()
        .or_else(|| ext_of(&plan.output).map(str::to_string))
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let container = ctx
        .containers
        .container_for_extension(&container_key)
        .ok_or_else(|| {
            Error::format_not_found(format!(
                "convert: no container registered for '.{container_key}'"
            ))
        })?
        .to_string();
    let track = TrackSpec {
        input: chain,
        codec: None,
        params: json!({}),
        stream_selector: Some(video_selector(si.ordinal)),
    };
    let job = single_output_job(
        TAP_SINK,
        OutputSpec {
            audio: vec![],
            video: vec![track],
            subtitle: vec![],
            all: vec![],
        },
        sink.threads,
    )?;
    // The encoder's thread budget resolves exactly as the executor's:
    // the job's `threads` key, else the host's parallelism.
    let threads = plan.execution_context().threads;
    let metadata = carried_metadata(ctx, &container, &codec, &sink.metadata, notes);
    let tap = TapSpec {
        input: plan.input.clone(),
        codec,
        container,
        options,
        frame_format: target,
        dims,
        stream,
        output: plan.output.clone(),
        template: plan.output_template.clone(),
        threads,
        quality: sink.quality,
        strip_metadata: sink.strip_metadata,
        expand_palette,
        background: last_background(&plan.ops),
        metadata,
    };
    Ok((job, tap))
}

/// The `-set` / `-comment` pairs the output's muxer stores
/// (`Muxer::carries_metadata_key`, asked of a muxer opened on an
/// in-memory sink for the stream the writer will open it with); every
/// other key is dropped here with a note naming it.
fn carried_metadata(
    ctx: &RuntimeContext,
    container: &str,
    codec: &str,
    pairs: &[(String, String)],
    notes: &mut Vec<String>,
) -> Vec<(String, String)> {
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut params = oxideav_core::CodecParameters::video(oxideav_core::CodecId::new(codec));
    params.width = Some(16);
    params.height = Some(16);
    let stream = StreamInfo {
        index: 0,
        time_base: oxideav_core::TimeBase::new(1, 1),
        duration: None,
        start_time: None,
        params,
    };
    let sink: Box<dyn oxideav_core::WriteSeek> = Box::new(std::io::Cursor::new(Vec::new()));
    let muxer = ctx.containers.open_muxer(container, sink, &[stream]).ok();
    let (carried, dropped): (Vec<_>, Vec<_>) = pairs
        .iter()
        .cloned()
        .partition(|(k, _)| muxer.as_ref().is_some_and(|m| m.carries_metadata_key(k)));
    if !dropped.is_empty() {
        notes.push(format!(
            "convert: note: '{container}' carries no metadata key {} (-set / -comment dropped there; the muxer's docs list the keys it stores)",
            dropped
                .iter()
                .map(|(k, _)| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    carried
}

/// The last `-background` colour, else opaque white (the canvas
/// default every `convert` compositing step uses).
fn last_background(ops: &[Op]) -> [u8; 4] {
    ops.iter()
        .rev()
        .find_map(|o| match o {
            Op::Background(c) => Some(*c),
            _ => None,
        })
        .unwrap_or([255, 255, 255, 255])
}

/// Canonical short name the job schema parses back into `fmt`
/// (`Rgb48Le` → `rgb48le`), or `None` when the schema has no name for
/// it — the planner then leaves the choice to the pipeline.
fn pixfmt_name(fmt: PixelFormat) -> Option<String> {
    let name = format!("{fmt:?}").to_ascii_lowercase();
    (oxideav_pipeline::schema::parse_pixel_format(&name).ok() == Some(fmt)).then_some(name)
}

fn ext_of(path: &str) -> Option<&str> {
    let last = path.rsplit('/').next().unwrap_or(path);
    let last = last.split('?').next().unwrap_or(last);
    let dot = last.rfind('.')?;
    Some(&last[dot + 1..])
}

/// Guess the output codec from the extension, honouring `-format`
/// override.
///
/// Resolution order:
///
/// 1. Consult [`ContainerRegistry::container_for_extension`]
///    (`oxideav_core::ContainerRegistry`). For image-format crates the
///    container name doubles as the codec id (e.g. `png` → `png`,
///    `qoi` → `qoi`, `dds` → `dds`), so a registered extension Just
///    Works without any hard-coded knowledge here. New sibling crates
///    extend the supported set the moment the umbrella registers them.
/// 2. Otherwise return `None` and let the pipeline infer per-track
///    (the right answer for video containers like MP4/MKV that don't
///    pin a single codec, and the prompt to add `-format CODEC` for
///    extensions nobody has registered yet).
fn codec_for_output(
    format_override: Option<&str>,
    output: &str,
    quality: Option<u8>,
    ctx: &RuntimeContext,
) -> Option<String> {
    image_sink::resolve_output_codec_with(format_override, output, quality, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_ordinals_count_per_media_type_in_input_order() {
        use oxideav_core::{CodecId, CodecParameters, TimeBase};
        let mk = |index: u32, params: CodecParameters| StreamInfo {
            index,
            time_base: TimeBase::new(1, 25),
            duration: None,
            start_time: Some(0),
            params,
        };
        let streams = [
            mk(0, CodecParameters::video(CodecId::new("h264"))),
            mk(1, CodecParameters::audio(CodecId::new("aac"))),
            mk(2, CodecParameters::subtitle(CodecId::new("srt"))),
            mk(3, CodecParameters::audio(CodecId::new("flac"))),
        ];
        assert_eq!(
            kind_ordinals(&streams),
            vec![
                (0, MediaType::Video, 0),
                (1, MediaType::Audio, 0),
                (3, MediaType::Audio, 1),
            ]
        );
    }
    use crate::op::ResizeMode;

    fn plan_with(ops: Vec<Op>) -> ConvertPlan {
        ConvertPlan {
            input: "in.png".into(),
            input_pages: None,
            ops,
            output: "out.jpg".into(),
            output_template: None,
            help: false,
            ping: false,
            probe: false,
            probe_json: false,
            probe_watch: false,
            mesh3d_options: Default::default(),
            restrictions: Default::default(),
        }
    }

    /// Empty context — every extension resolves to `None` since no
    /// crates have registered any extension/codec pairs yet.
    fn empty_ctx() -> RuntimeContext {
        RuntimeContext::new()
    }

    #[test]
    fn empty_plan_is_passthrough() {
        let job = plan_to_job(&plan_with(vec![]), &empty_ctx()).unwrap();
        assert_eq!(job.outputs.len(), 1);
        let (key, out) = job.outputs.iter().next().unwrap();
        assert_eq!(key, "out.jpg");
        assert_eq!(out.all.len(), 1);
        match &out.all[0].input {
            TrackInput::Source(s) => assert_eq!(s.from, "in.png"),
            other => panic!("expected direct source, got {other:?}"),
        }
    }

    #[test]
    fn resize_produces_filter_wrapper() {
        let job = plan_to_job(
            &plan_with(vec![Op::Resize {
                width: 64,
                height: 32,
                mode: ResizeMode::Default,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let out = job.outputs.values().next().unwrap();
        match &out.all[0].input {
            TrackInput::Filter(f) => {
                // `video.` prefix — the pipeline's dag uses it to
                // route to FilterKind::Video.
                assert_eq!(f.filter, "video.resize");
                assert_eq!(f.params["width"], 64);
                assert_eq!(f.params["height"], 32);
            }
            other => panic!("expected filter, got {other:?}"),
        }
    }

    #[test]
    fn chain_order_preserved() {
        let job = plan_to_job(
            &plan_with(vec![
                Op::Resize {
                    width: 64,
                    height: 64,
                    mode: ResizeMode::Default,
                },
                Op::Blur {
                    radius: 2,
                    sigma: 1.0,
                },
            ]),
            &empty_ctx(),
        )
        .unwrap();
        let out = job.outputs.values().next().unwrap();
        // Ops apply outside-in on the recursive TrackInput: the
        // innermost node is the source; the outermost filter is the
        // last op in source order (blur).
        let outer = match &out.all[0].input {
            TrackInput::Filter(f) => f,
            other => panic!("expected outer filter, got {other:?}"),
        };
        assert_eq!(outer.filter, "video.blur");
        let inner = match outer.input.as_ref() {
            TrackInput::Filter(f) => f,
            other => panic!("expected inner filter, got {other:?}"),
        };
        assert_eq!(inner.filter, "video.resize");
    }

    #[test]
    fn quality_and_strip_land_in_codec_params() {
        let job = plan_to_job(&plan_with(vec![Op::Quality(85), Op::Strip]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        assert_eq!(track.params["quality"], 85);
        assert_eq!(track.params["strip_metadata"], true);
    }

    #[test]
    fn resize_mode_tag_emitted_in_filter_params() {
        // Each ResizeMode round-trips through the JSON params as a
        // stable lowercase tag. Future executor passes can branch off
        // these without us re-shaping the IR.
        for (mode, tag) in [
            (ResizeMode::Default, "default"),
            (ResizeMode::Force, "force"),
            (ResizeMode::Fill, "fill"),
            (ResizeMode::Shrink, "shrink"),
            (ResizeMode::Grow, "grow"),
            (ResizeMode::Percent, "percent"),
            (ResizeMode::Area, "area"),
        ] {
            let job = plan_to_job(
                &plan_with(vec![Op::Resize {
                    width: 100,
                    height: 100,
                    mode,
                }]),
                &empty_ctx(),
            )
            .unwrap();
            let track = &job.outputs.values().next().unwrap().all[0];
            let f = match &track.input {
                TrackInput::Filter(f) => f,
                other => panic!("expected resize filter, got {other:?}"),
            };
            assert_eq!(f.params["mode"], tag, "mode={mode:?}");
        }
    }

    #[test]
    fn thumbnail_unrolls_into_resize_plus_strip() {
        let job = plan_to_job(
            &plan_with(vec![Op::Thumbnail {
                width: 200,
                height: 200,
                mode: ResizeMode::Fill,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        // Resize node present with mode=fill.
        let f = match &track.input {
            TrackInput::Filter(f) => f,
            other => panic!("expected outer resize filter, got {other:?}"),
        };
        assert_eq!(f.filter, "video.resize");
        assert_eq!(f.params["mode"], "fill");
        // And strip_metadata also set on the codec params side.
        assert_eq!(track.params["strip_metadata"], true);
    }

    #[test]
    fn define_with_value_lands_in_codec_params() {
        let job = plan_to_job(
            &plan_with(vec![Op::Define {
                key: "jpeg:dct-method".into(),
                value: Some("float".into()),
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        assert_eq!(track.params["jpeg:dct-method"], "float");
    }

    #[test]
    fn define_bare_key_becomes_json_true() {
        let job = plan_to_job(
            &plan_with(vec![Op::Define {
                key: "png:strip-comments".into(),
                value: None,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        assert_eq!(track.params["png:strip-comments"], true);
    }

    #[test]
    fn multiple_defines_all_preserved() {
        // Ensures sequential `-define` flags don't shadow each other.
        let job = plan_to_job(
            &plan_with(vec![
                Op::Define {
                    key: "jpeg:dct-method".into(),
                    value: Some("float".into()),
                },
                Op::Define {
                    key: "jpeg:optimize-coding".into(),
                    value: Some("true".into()),
                },
                Op::Define {
                    key: "webp:lossless".into(),
                    value: None,
                },
            ]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        assert_eq!(track.params["jpeg:dct-method"], "float");
        assert_eq!(track.params["jpeg:optimize-coding"], "true");
        assert_eq!(track.params["webp:lossless"], true);
    }

    // ---- codec_for_output coverage ----

    #[test]
    fn unknown_extension_returns_none() {
        // Empty context — no registrations, so every lookup is None.
        let ctx = empty_ctx();
        assert!(codec_for_output(None, "out.jpg", None, &ctx).is_none());
        assert!(codec_for_output(None, "out.mkv", None, &ctx).is_none());
        assert!(codec_for_output(None, "out.unknown_ext_xyz", None, &ctx).is_none());
    }

    #[test]
    fn registry_hit_returns_container_name() {
        // Register a synthetic container under an extension and
        // confirm the resolver picks it up. This is the path every
        // image-format crate rides (qoi, dds, exr, icer, pict, jxs,
        // jxl, jp2, png, qoi, …) once their `register_containers`
        // call lands and the umbrella wires them in.
        let mut ctx = RuntimeContext::new();
        ctx.containers.register_extension("foo", "foo_codec");
        assert_eq!(
            codec_for_output(None, "out.foo", None, &ctx).as_deref(),
            Some("foo_codec")
        );
        // Case-insensitive on the input filename.
        assert_eq!(
            codec_for_output(None, "OUT.FOO", None, &ctx).as_deref(),
            Some("foo_codec")
        );
    }

    /// Walk the recursive TrackInput chain and collect every filter
    /// node's name in source order (innermost first → applied first).
    fn collect_filter_names(input: &TrackInput) -> Vec<String> {
        let mut names = Vec::new();
        let mut cur = input;
        while let TrackInput::Filter(f) = cur {
            names.push(f.filter.clone());
            cur = f.input.as_ref();
        }
        names.reverse();
        names
    }

    /// Pull out the filter node matching `name` (first match found).
    fn find_filter<'a>(input: &'a TrackInput, name: &str) -> Option<&'a FilterNode> {
        let mut cur = input;
        while let TrackInput::Filter(f) = cur {
            if f.filter == name {
                return Some(f);
            }
            cur = f.input.as_ref();
        }
        None
    }

    #[test]
    fn sharpen_wires_to_video_sharpen_factory() {
        let job = plan_to_job(
            &plan_with(vec![Op::Sharpen {
                radius: 2,
                sigma: 1.0,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.sharpen").expect("video.sharpen node");
        assert_eq!(f.params["radius"], 2);
        assert!((f.params["sigma"].as_f64().unwrap() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn unsharp_wires_full_params() {
        let job = plan_to_job(
            &plan_with(vec![Op::Unsharp {
                radius: 3,
                sigma: 1.5,
                amount: 0.8,
                threshold: 7,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.unsharp").expect("video.unsharp node");
        assert_eq!(f.params["radius"], 3);
        assert!((f.params["sigma"].as_f64().unwrap() - 1.5).abs() < 1e-6);
        assert!((f.params["amount"].as_f64().unwrap() - 0.8).abs() < 1e-6);
        assert_eq!(f.params["threshold"], 7);
    }

    #[test]
    fn gamma_wires_value_key() {
        let job = plan_to_job(&plan_with(vec![Op::Gamma { value: 2.2 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.gamma").expect("video.gamma node");
        assert!((f.params["value"].as_f64().unwrap() - 2.2).abs() < 1e-6);
    }

    #[test]
    fn brightness_contrast_wires_both_keys() {
        let job = plan_to_job(
            &plan_with(vec![Op::BrightnessContrast {
                brightness: 10.0,
                contrast: -5.0,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.brightness-contrast")
            .expect("video.brightness-contrast node");
        assert!((f.params["brightness"].as_f64().unwrap() - 10.0).abs() < 1e-6);
        assert!((f.params["contrast"].as_f64().unwrap() - (-5.0)).abs() < 1e-6);
    }

    #[test]
    fn contrast_step_translates_to_factor() {
        let job = plan_to_job(&plan_with(vec![Op::Contrast { delta: 1 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.contrast").expect("video.contrast node");
        // delta=1 → 5% contrast bump.
        assert!((f.params["value"].as_f64().unwrap() - 5.0).abs() < 1e-6);
    }

    #[test]
    fn modulate_translates_hue_to_degrees() {
        // IM hue=200 (max) → +180°; hue=0 → -180°; hue=100 → 0°.
        let job = plan_to_job(
            &plan_with(vec![Op::Modulate {
                brightness: 100.0,
                saturation: 100.0,
                hue: 200.0,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.modulate").expect("video.modulate node");
        assert!((f.params["brightness"].as_f64().unwrap() - 100.0).abs() < 1e-6);
        assert!((f.params["saturation"].as_f64().unwrap() - 100.0).abs() < 1e-6);
        assert!((f.params["hue_degrees"].as_f64().unwrap() - 180.0).abs() < 1e-6);
    }

    #[test]
    fn level_wires_all_three_endpoints() {
        let job = plan_to_job(
            &plan_with(vec![Op::Level {
                black: 16,
                gamma: 1.2,
                white: 235,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.level").expect("video.level node");
        assert_eq!(f.params["black"], 16);
        assert!((f.params["gamma"].as_f64().unwrap() - 1.2).abs() < 1e-6);
        assert_eq!(f.params["white"], 235);
    }

    #[test]
    fn normalize_wires_empty_params() {
        let job = plan_to_job(&plan_with(vec![Op::Normalize]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.normalize").expect("video.normalize node");
        // Defaults — empty object.
        assert!(f.params.as_object().unwrap().is_empty());
    }

    #[test]
    fn threshold_wires_value() {
        let job =
            plan_to_job(&plan_with(vec![Op::Threshold { value: 200 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.threshold").expect("video.threshold node");
        assert_eq!(f.params["value"], 200);
    }

    #[test]
    fn posterize_wires_levels() {
        let job = plan_to_job(&plan_with(vec![Op::Posterize { levels: 6 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.posterize").expect("video.posterize node");
        assert_eq!(f.params["levels"], 6);
    }

    #[test]
    fn solarize_wires_value() {
        let job = plan_to_job(&plan_with(vec![Op::Solarize { value: 100 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.solarize").expect("video.solarize node");
        assert_eq!(f.params["value"], 100);
    }

    #[test]
    fn sepia_wires_threshold() {
        let job =
            plan_to_job(&plan_with(vec![Op::Sepia { threshold: 0.8 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.sepia").expect("video.sepia node");
        assert!((f.params["threshold"].as_f64().unwrap() - 0.8).abs() < 1e-6);
    }

    #[test]
    fn colorspace_gray_wires_grayscale_factory() {
        let job = plan_to_job(
            &plan_with(vec![Op::Colorspace("Gray".into())]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.grayscale").expect("video.grayscale node");
        assert_eq!(f.params["preserve_alpha"], true);
    }

    #[test]
    fn colorspace_rgb_is_pure_passthrough() {
        let job =
            plan_to_job(&plan_with(vec![Op::Colorspace("RGB".into())]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        // No filter wrapping the source — `Op::Colorspace("rgb")` is
        // a recorded no-op.
        match &track.input {
            TrackInput::Source(_) => {}
            other => panic!("expected raw source, got {other:?}"),
        }
    }

    #[test]
    fn rotate_wires_video_rotate_factory() {
        let job = plan_to_job(&plan_with(vec![Op::Rotate { degrees: 90 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.rotate").expect("video.rotate node");
        assert_eq!(f.params["degrees"], 90);
    }

    #[test]
    fn flip_flop_wire_independent_factories() {
        let job = plan_to_job(&plan_with(vec![Op::Flip, Op::Flop]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let names = collect_filter_names(&track.input);
        assert_eq!(
            names,
            vec!["video.flip".to_string(), "video.flop".to_string()]
        );
    }

    #[test]
    fn crop_wires_xywh() {
        let job = plan_to_job(
            &plan_with(vec![Op::Crop {
                x: 1,
                y: 2,
                w: 10,
                h: 20,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.crop").expect("video.crop node");
        assert_eq!(f.params["x"], 1);
        assert_eq!(f.params["y"], 2);
        assert_eq!(f.params["width"], 10);
        assert_eq!(f.params["height"], 20);
    }

    #[test]
    fn negate_wires_video_negate_factory() {
        let job = plan_to_job(&plan_with(vec![Op::Negate]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        find_filter(&track.input, "video.negate").expect("video.negate node");
    }

    /// `Op::Extent` lowers to a `video.extent` FilterNode carrying
    /// width / height / signed offsets / RGBA background — the four
    /// keys the `oxideav-image-filter` `Extent` factory consumes.
    #[test]
    fn extent_wires_width_height_offsets_background() {
        let job = plan_to_job(
            &plan_with(vec![Op::Extent {
                width: 200,
                height: 150,
                x: -10,
                y: 20,
                bg: [12, 34, 56, 200],
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.extent").expect("video.extent node");
        assert_eq!(f.params["width"], 200);
        assert_eq!(f.params["height"], 150);
        assert_eq!(f.params["offset_x"], -10);
        assert_eq!(f.params["offset_y"], 20);
        let bg = f.params["background"].as_array().expect("background array");
        assert_eq!(bg.len(), 4);
        assert_eq!(bg[0], 12);
        assert_eq!(bg[1], 34);
        assert_eq!(bg[2], 56);
        assert_eq!(bg[3], 200);
    }

    /// End-to-end shape check: build a plan with a sharpen op,
    /// translate to a Job, then take the JSON params we emitted and
    /// hand them to the **real** image-filter factory (registered in
    /// the test ctx). The factory must accept them — confirming the
    /// CLI side speaks the same JSON dialect the registry expects.
    ///
    /// NOTE: this verifies the JSON-dialect contract once the new
    /// image-filter factories land in the published registry. The
    /// published 0.1.1 image-filter only registers `blur`, `edge`,
    /// `resize`; the round-next factories (sharpen / gamma / etc.)
    /// are on master and pending publish. We skip the assertion in
    /// the standalone-published path to avoid flapping; inside the
    /// workspace (where image-filter is path-patched to in-tree),
    /// the assertion runs and proves the contract.
    #[test]
    fn sharpen_emitted_params_are_accepted_by_image_filter_registry() {
        use oxideav_core::{PixelFormat, PortSpec, TimeBase};

        let job = plan_to_job(
            &plan_with(vec![Op::Sharpen {
                radius: 1,
                sigma: 0.5,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.sharpen").expect("video.sharpen node");

        // Stand up a real ctx with the image-filter factories wired.
        let mut filter_ctx = RuntimeContext::new();
        oxideav_image_filter::register(&mut filter_ctx);

        // Skip the registry assertion when the build saw an older
        // image-filter that hasn't published the round-next factories
        // yet. The `wrap()`-produced JSON is the same in either case.
        if !filter_ctx.filters.contains("sharpen") {
            return;
        }

        // Pretend we're the executor: ask the registry to build a
        // StreamFilter from the JSON params we just emitted.
        let inputs = [PortSpec::video(
            "in",
            4,
            4,
            PixelFormat::Rgba,
            TimeBase::new(1, 30),
        )];
        filter_ctx
            .filters
            .make("video.sharpen", &f.params, &inputs)
            .expect("registry must accept the JSON params we emit");
    }

    /// Same shape check for every newly-wired round-next factory.
    /// Driving them all through one test keeps the test count modest
    /// while still catching the "we emitted a key the factory doesn't
    /// recognise" class of bugs.
    ///
    /// Same caveat as `sharpen_emitted_params_…`: skipped on
    /// standalone-published until image-filter publishes the new
    /// factories.
    #[test]
    fn every_round_next_op_round_trips_through_image_filter_registry() {
        use oxideav_core::{PixelFormat, PortSpec, TimeBase};

        // A representative input port; most factories ignore the dim
        // values but Crop reads `width`/`height` so we use 16x16.
        let make_inputs = |w: u32, h: u32, fmt: PixelFormat| {
            [PortSpec::video("in", w, h, fmt, TimeBase::new(1, 30))]
        };

        let mut filter_ctx = RuntimeContext::new();
        oxideav_image_filter::register(&mut filter_ctx);

        // Skip the registry-build assertion when the linked image-filter
        // pre-dates the round-next factories. JSON-shape coverage (the
        // other tests) still runs.
        if !filter_ctx.filters.contains("sharpen") {
            return;
        }

        // (op, expected filter-id, inputs)
        let cases: Vec<(Op, &str, [PortSpec; 1])> = vec![
            (
                Op::Sharpen {
                    radius: 1,
                    sigma: 0.5,
                },
                "video.sharpen",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (
                Op::Unsharp {
                    radius: 1,
                    sigma: 0.5,
                    amount: 1.0,
                    threshold: 0,
                },
                "video.unsharp",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (
                Op::Gamma { value: 1.8 },
                "video.gamma",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (
                Op::BrightnessContrast {
                    brightness: 10.0,
                    contrast: -5.0,
                },
                "video.brightness-contrast",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (
                Op::Contrast { delta: 1 },
                "video.contrast",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (
                Op::Sepia { threshold: 0.8 },
                "video.sepia",
                make_inputs(4, 4, PixelFormat::Rgb24),
            ),
            (
                Op::Modulate {
                    brightness: 100.0,
                    saturation: 100.0,
                    hue: 100.0,
                },
                "video.modulate",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (
                Op::Level {
                    black: 16,
                    gamma: 1.2,
                    white: 235,
                },
                "video.level",
                make_inputs(4, 4, PixelFormat::Gray8),
            ),
            (
                Op::Normalize,
                "video.normalize",
                make_inputs(4, 4, PixelFormat::Gray8),
            ),
            (
                Op::Threshold { value: 128 },
                "video.threshold",
                make_inputs(4, 4, PixelFormat::Gray8),
            ),
            (
                Op::Posterize { levels: 4 },
                "video.posterize",
                make_inputs(4, 4, PixelFormat::Gray8),
            ),
            (
                Op::Solarize { value: 100 },
                "video.solarize",
                make_inputs(4, 4, PixelFormat::Gray8),
            ),
            (
                Op::Colorspace("Gray".into()),
                "video.grayscale",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (
                Op::Rotate { degrees: 90 },
                "video.rotate",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
            (Op::Flip, "video.flip", make_inputs(4, 4, PixelFormat::Rgba)),
            (Op::Flop, "video.flop", make_inputs(4, 4, PixelFormat::Rgba)),
            (
                Op::Crop {
                    x: 1,
                    y: 1,
                    w: 2,
                    h: 2,
                },
                "video.crop",
                make_inputs(16, 16, PixelFormat::Rgba),
            ),
            (
                Op::Negate,
                "video.negate",
                make_inputs(4, 4, PixelFormat::Rgba),
            ),
        ];

        // Round-after-next factories. Skip them as a group when the
        // linked image-filter pre-dates the vignette/colorize/equalize/
        // auto-gamma additions (published 0.1.1 only registers up to the
        // round-prev set). We piggy-back on the same skip pattern as
        // above — if `vignette` isn't in the registry, none of the new
        // four are.
        let mut later_cases: Vec<(Op, &str, [PortSpec; 1])> = Vec::new();
        if filter_ctx.filters.contains("vignette") {
            later_cases.push((
                Op::Vignette {
                    radius: 50.0,
                    sigma: 25.0,
                    x: 0.5,
                    y: 0.5,
                },
                "video.vignette",
                make_inputs(4, 4, PixelFormat::Rgba),
            ));
            later_cases.push((
                Op::Colorize {
                    color: [200, 100, 50, 255],
                    amount: 0.4,
                },
                "video.colorize",
                make_inputs(4, 4, PixelFormat::Rgba),
            ));
            later_cases.push((
                Op::Equalize,
                "video.equalize",
                make_inputs(4, 4, PixelFormat::Gray8),
            ));
            later_cases.push((
                Op::AutoGamma,
                "video.auto-gamma",
                make_inputs(4, 4, PixelFormat::Gray8),
            ));
        }
        let cases: Vec<(Op, &str, [PortSpec; 1])> = cases.into_iter().chain(later_cases).collect();

        for (op, expected_name, inputs) in cases {
            let job = plan_to_job(&plan_with(vec![op.clone()]), &empty_ctx()).unwrap();
            let track = &job.outputs.values().next().unwrap().all[0];
            let f = find_filter(&track.input, expected_name)
                .unwrap_or_else(|| panic!("expected node {expected_name} for {op:?}"));
            filter_ctx
                .filters
                .make(expected_name, &f.params, &inputs)
                .unwrap_or_else(|e| {
                    panic!(
                        "registry rejected emitted params for {op:?}: {e:?} \
                         (json: {})",
                        f.params
                    )
                });
        }
    }

    /// True end-to-end on a 4x4 RGBA fixture: synthesise a frame, run
    /// it through `image_filter::Sharpen` directly to get the expected
    /// output bytes, then walk the same JSON params through the
    /// registry-built filter and compare. This locks down the
    /// "factory takes the same params we emit" contract at a pixel
    /// level, not just at a build-success level.
    ///
    /// Skipped on standalone-published until the image-filter sharpen
    /// factory publishes (today's published 0.1.1 doesn't have it).
    #[test]
    fn sharpen_4x4_pixel_match_through_registry() {
        use oxideav_core::{
            Frame, PixelFormat, PortSpec, Result as CoreResult, TimeBase, VideoFrame, VideoPlane,
            filter::FilterContext,
        };
        use oxideav_image_filter::{ImageFilter, Sharpen, VideoStreamParams};

        // 4x4 RGBA fixture with an obvious horizontal edge so sharpen
        // produces a visible delta.
        let make_frame = || {
            let mut data = Vec::with_capacity(4 * 4 * 4);
            for _y in 0..4 {
                for x in 0..4 {
                    let v = if x < 2 { 60 } else { 200 };
                    data.extend_from_slice(&[v, v, v, 255]);
                }
            }
            VideoFrame {
                pts: None,
                planes: vec![VideoPlane { stride: 16, data }],
            }
        };

        // Reference: call the library directly with the same params
        // the CLI translates `-sharpen 1x0.5` to.
        let reference = Sharpen::new(1, 0.5)
            .apply(
                &make_frame(),
                VideoStreamParams {
                    format: PixelFormat::Rgba,
                    width: 4,
                    height: 4,
                },
            )
            .expect("library Sharpen apply");

        // Through the registry: build the plan, translate to a Job,
        // grab the JSON, build the filter via the registry, run.
        let plan = ConvertPlan {
            input: "in.png".into(),
            input_pages: None,
            ops: vec![Op::Sharpen {
                radius: 1,
                sigma: 0.5,
            }],
            output: "out.png".into(),
            output_template: None,
            help: false,
            ping: false,
            probe: false,
            probe_json: false,
            probe_watch: false,
            mesh3d_options: Default::default(),
            restrictions: Default::default(),
        };
        let job = plan_to_job(&plan, &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.sharpen").expect("video.sharpen node");

        let mut filter_ctx = RuntimeContext::new();
        oxideav_image_filter::register(&mut filter_ctx);

        // Skip when the linked image-filter pre-dates the sharpen
        // factory (published 0.1.1 only registers blur/edge/resize).
        if !filter_ctx.filters.contains("sharpen") {
            return;
        }

        let inputs = [PortSpec::video(
            "in",
            4,
            4,
            PixelFormat::Rgba,
            TimeBase::new(1, 30),
        )];
        let mut built = filter_ctx
            .filters
            .make("video.sharpen", &f.params, &inputs)
            .expect("factory build");

        struct Collect {
            out: Vec<Frame>,
        }
        impl FilterContext for Collect {
            fn emit(&mut self, _port: usize, frame: Frame) -> CoreResult<()> {
                self.out.push(frame);
                Ok(())
            }
        }
        let mut col = Collect { out: Vec::new() };
        built
            .push(&mut col, 0, &Frame::Video(make_frame()))
            .expect("filter push");
        let registry_out = match col.out.into_iter().next().unwrap() {
            Frame::Video(v) => v,
            other => panic!("expected video frame, got {other:?}"),
        };

        // Pixel-exact match: same params, same input → same output.
        assert_eq!(
            registry_out.planes[0].data, reference.planes[0].data,
            "registry-built sharpen must match library Sharpen byte-for-byte"
        );
    }

    #[test]
    fn vignette_wires_centre_radius_sigma() {
        let job = plan_to_job(
            &plan_with(vec![Op::Vignette {
                radius: 50.0,
                sigma: 25.0,
                x: 0.5,
                y: 0.5,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.vignette").expect("video.vignette node");
        assert!((f.params["x"].as_f64().unwrap() - 0.5).abs() < 1e-6);
        assert!((f.params["y"].as_f64().unwrap() - 0.5).abs() < 1e-6);
        assert!((f.params["radius"].as_f64().unwrap() - 50.0).abs() < 1e-6);
        assert!((f.params["sigma"].as_f64().unwrap() - 25.0).abs() < 1e-6);
    }

    #[test]
    fn colorize_wires_color_array_and_amount() {
        let job = plan_to_job(
            &plan_with(vec![Op::Colorize {
                color: [200, 100, 50, 255],
                amount: 0.4,
            }]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.colorize").expect("video.colorize node");
        let arr = f.params["color"].as_array().expect("color is array");
        assert_eq!(arr.len(), 4);
        assert_eq!(arr[0], 200);
        assert_eq!(arr[1], 100);
        assert_eq!(arr[2], 50);
        assert_eq!(arr[3], 255);
        assert!((f.params["amount"].as_f64().unwrap() - 0.4).abs() < 1e-6);
    }

    #[test]
    fn equalize_wires_empty_params() {
        let job = plan_to_job(&plan_with(vec![Op::Equalize]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.equalize").expect("video.equalize node");
        assert!(f.params.as_object().unwrap().is_empty());
    }

    #[test]
    fn auto_gamma_wires_empty_params() {
        let job = plan_to_job(&plan_with(vec![Op::AutoGamma]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.auto-gamma").expect("video.auto-gamma node");
        assert!(f.params.as_object().unwrap().is_empty());
    }

    #[test]
    fn long_chain_preserves_source_order() {
        // Sanity that all the new filters interleave with existing
        // ones in source order (innermost = first parsed).
        let job = plan_to_job(
            &plan_with(vec![
                Op::Resize {
                    width: 64,
                    height: 64,
                    mode: ResizeMode::Default,
                },
                Op::Sharpen {
                    radius: 1,
                    sigma: 0.5,
                },
                Op::Gamma { value: 1.8 },
                Op::Negate,
            ]),
            &empty_ctx(),
        )
        .unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let names = collect_filter_names(&track.input);
        assert_eq!(
            names,
            vec![
                "video.resize".to_string(),
                "video.sharpen".to_string(),
                "video.gamma".to_string(),
                "video.negate".to_string(),
            ]
        );
    }

    /// `Op::Trim` lowers to a `video.trim` FilterNode carrying the
    /// captured fuzz tolerance. The factory infers the reference
    /// background from the input's `(0, 0)` pixel when no explicit
    /// `background` array is forwarded (IM's default behaviour).
    #[test]
    fn trim_wires_fuzz_value() {
        let job = plan_to_job(&plan_with(vec![Op::Trim { fuzz: 17 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.trim").expect("video.trim node");
        assert_eq!(f.params["fuzz"], 17);
        // No background override → factory falls back to corner pixel.
        assert!(f.params.get("background").is_none());
    }

    /// Default `Op::Trim { fuzz: 0 }` is the canonical no-fuzz exact-
    /// match shape — pin it explicitly so a future refactor that
    /// switches the default representation surfaces here, not on the
    /// pipeline executor.
    #[test]
    fn trim_default_fuzz_lowers_to_zero() {
        let job = plan_to_job(&plan_with(vec![Op::Trim { fuzz: 0 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.trim").expect("video.trim node");
        assert_eq!(f.params["fuzz"], 0);
    }

    /// `Op::Roll` lowers to a `video.roll` FilterNode carrying the
    /// signed `dx`/`dy` shift values. The image-filter factory
    /// recognises both `dx`/`dy` and the `x`/`y` aliases; we forward
    /// the canonical pair.
    #[test]
    fn roll_lowers_to_video_roll() {
        let job = plan_to_job(&plan_with(vec![Op::Roll { dx: 5, dy: -10 }]), &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let f = find_filter(&track.input, "video.roll").expect("video.roll node");
        assert_eq!(f.params["dx"], 5);
        assert_eq!(f.params["dy"], -10);
    }

    #[test]
    fn format_override_uses_registry() {
        let mut ctx = RuntimeContext::new();
        ctx.containers.register_extension("bar", "bar_codec");
        // -format BAR with output that ends in something else still
        // lands on bar_codec.
        assert_eq!(
            codec_for_output(Some("BAR"), "out.unrelated", None, &ctx).as_deref(),
            Some("bar_codec")
        );
        // -format with no matching registration → None (caller can
        // surface a "use -format CODEC" hint).
        assert!(codec_for_output(Some("nothing"), "out.unrelated", None, &ctx).is_none());
    }

    // ---- plan_to_render3d_job coverage (Phase C-3b) ----

    use crate::op::{CameraSpec as OpCameraSpec, LightSpec as OpLightSpec};

    fn render3d_plan(input: &str, output: &str, ops: Vec<Op>, opts: Mesh3DOptions) -> ConvertPlan {
        ConvertPlan {
            input: input.into(),
            input_pages: None,
            ops,
            output: output.into(),
            output_template: None,
            help: false,
            ping: false,
            probe: false,
            probe_json: false,
            probe_watch: false,
            mesh3d_options: opts,
            restrictions: Default::default(),
        }
    }

    /// Bare `convert cube.stl out.png` lowers to a single Render3D
    /// source with the scanline backend, no surrounding filters, and
    /// the default 1024×1024 canvas with transparent black background.
    /// `opts` carries every key the renderer needs at default values.
    #[test]
    fn render3d_defaults_emit_scanline_source_at_1024x1024() {
        let plan = render3d_plan("cube.stl", "out.png", vec![], Mesh3DOptions::default());
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        assert_eq!(job.outputs.len(), 1);
        let out = job.outputs.values().next().unwrap();
        assert_eq!(out.all.len(), 1);
        let track = &out.all[0];
        let node = match &track.input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D, got {other:?}"),
        };
        assert_eq!(node.source, "cube.stl");
        assert_eq!(node.backend, RENDER3D_DEFAULT_BACKEND);
        assert_eq!(node.backend, "scanline");
        assert_eq!(node.opts["width"], 1024);
        assert_eq!(node.opts["height"], 1024);
        let bg = node.opts["background"]
            .as_array()
            .expect("background array");
        assert_eq!(bg.len(), 4);
        for c in bg {
            assert_eq!(c.as_u64(), Some(0));
        }
        assert_eq!(node.opts["shading"], "flat");
        assert_eq!(node.opts["projection"], "perspective");
        assert!((node.opts["fov_deg"].as_f64().unwrap() - 60.0).abs() < 1e-6);
        assert_eq!(node.opts["aa"], 1);
        // Default light spec: 45°/45°/1.0 — matches LightSpec::default_light
        // on the renderer side.
        let l = &node.opts["light"];
        assert!((l["azimuth_deg"].as_f64().unwrap() - 45.0).abs() < 1e-6);
        assert!((l["elevation_deg"].as_f64().unwrap() - 45.0).abs() < 1e-6);
        assert!((l["intensity"].as_f64().unwrap() - 1.0).abs() < 1e-6);
        // Auto-frame camera = null.
        assert!(node.opts["camera"].is_null());
    }

    /// `-resize WxH` seeds the render canvas dims on the opts struct
    /// and does NOT survive as a `video.resize` filter node — the
    /// renderer produces the canvas at the requested size directly.
    #[test]
    fn resize_is_absorbed_into_render_dims_not_emitted_as_filter() {
        let plan = render3d_plan(
            "scene.gltf",
            "out.png",
            vec![Op::Resize {
                width: 800,
                height: 600,
                mode: ResizeMode::Default,
            }],
            Mesh3DOptions::default(),
        );
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let node = match &track.input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D directly (resize absorbed), got {other:?}"),
        };
        assert_eq!(node.opts["width"], 800);
        assert_eq!(node.opts["height"], 600);
    }

    /// `-background COLOR` seeds the render canvas clear colour on the
    /// opts struct and does NOT survive as a separate node.
    #[test]
    fn background_op_is_absorbed_into_render_bg() {
        let plan = render3d_plan(
            "cube.stl",
            "out.png",
            vec![Op::Background([12, 34, 56, 200])],
            Mesh3DOptions::default(),
        );
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        let node = match &track.input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D directly, got {other:?}"),
        };
        let bg = node.opts["background"]
            .as_array()
            .expect("background array");
        assert_eq!(bg[0], 12);
        assert_eq!(bg[1], 34);
        assert_eq!(bg[2], 56);
        assert_eq!(bg[3], 200);
    }

    /// `-bg` on `Mesh3DOptions` wins over a preceding `-background`
    /// op (mirrors `mesh3d_render::pick_render_bg`'s precedence).
    #[test]
    fn bg_option_overrides_background_op() {
        let opts = Mesh3DOptions {
            bg: Some([10, 20, 30, 255]),
            ..Mesh3DOptions::default()
        };
        let plan = render3d_plan(
            "cube.stl",
            "out.png",
            vec![Op::Background([99, 99, 99, 255])],
            opts,
        );
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let node = match &job.outputs.values().next().unwrap().all[0].input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D, got {other:?}"),
        };
        let bg = node.opts["background"].as_array().unwrap();
        assert_eq!(bg[0], 10);
        assert_eq!(bg[1], 20);
        assert_eq!(bg[2], 30);
        assert_eq!(bg[3], 255);
    }

    /// Every `Mesh3DRenderMode` round-trips through the opts JSON via a
    /// stable lowercase tag.
    #[test]
    fn render_mode_round_trips_through_opts() {
        let cases = [
            (Mesh3DRenderMode::Flat, "flat"),
            (Mesh3DRenderMode::Wireframe, "wireframe"),
            (Mesh3DRenderMode::Gouraud, "gouraud"),
            (Mesh3DRenderMode::Phong, "phong"),
            (Mesh3DRenderMode::NormalDebug, "normal-debug"),
            (Mesh3DRenderMode::DepthDebug, "depth-debug"),
        ];
        for (mode, tag) in cases {
            let opts = Mesh3DOptions {
                render_mode: Some(mode),
                ..Mesh3DOptions::default()
            };
            let plan = render3d_plan("cube.stl", "out.png", vec![], opts);
            let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
            let node = match &job.outputs.values().next().unwrap().all[0].input {
                TrackInput::Render3D(n) => n,
                other => panic!("expected Render3D, got {other:?}"),
            };
            assert_eq!(node.opts["shading"], tag, "mode={mode:?}");
        }
    }

    /// Projection mode round-trips between `Mesh3DOptions::projection`
    /// and the opts JSON.
    #[test]
    fn projection_mode_round_trips_through_opts() {
        for (mode, tag) in [
            (ProjectionMode::Perspective, "perspective"),
            (ProjectionMode::Orthographic, "orthographic"),
        ] {
            let opts = Mesh3DOptions {
                projection: Some(mode),
                ..Mesh3DOptions::default()
            };
            let plan = render3d_plan("cube.stl", "out.png", vec![], opts);
            let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
            let node = match &job.outputs.values().next().unwrap().all[0].input {
                TrackInput::Render3D(n) => n,
                other => panic!("expected Render3D, got {other:?}"),
            };
            assert_eq!(node.opts["projection"], tag, "mode={mode:?}");
        }
    }

    /// `-light A,E,I` lands on opts as a three-key sub-object.
    #[test]
    fn light_override_round_trips_through_opts() {
        let opts = Mesh3DOptions {
            light: Some(OpLightSpec {
                azimuth_deg: 12.0,
                elevation_deg: 34.0,
                intensity: 0.75,
            }),
            ..Mesh3DOptions::default()
        };
        let plan = render3d_plan("cube.stl", "out.png", vec![], opts);
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let node = match &job.outputs.values().next().unwrap().all[0].input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D, got {other:?}"),
        };
        let l = &node.opts["light"];
        assert!((l["azimuth_deg"].as_f64().unwrap() - 12.0).abs() < 1e-6);
        assert!((l["elevation_deg"].as_f64().unwrap() - 34.0).abs() < 1e-6);
        assert!((l["intensity"].as_f64().unwrap() - 0.75).abs() < 1e-6);
    }

    /// `-camera E,A,D` lands on opts as a three-key sub-object; absence
    /// stays `null`.
    #[test]
    fn camera_override_round_trips_through_opts() {
        let opts = Mesh3DOptions {
            camera: Some(OpCameraSpec {
                elevation_deg: 30.0,
                azimuth_deg: 45.0,
                distance: 1.5,
            }),
            ..Mesh3DOptions::default()
        };
        let plan = render3d_plan("cube.stl", "out.png", vec![], opts);
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let node = match &job.outputs.values().next().unwrap().all[0].input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D, got {other:?}"),
        };
        let c = &node.opts["camera"];
        assert!((c["elevation_deg"].as_f64().unwrap() - 30.0).abs() < 1e-6);
        assert!((c["azimuth_deg"].as_f64().unwrap() - 45.0).abs() < 1e-6);
        assert!((c["distance"].as_f64().unwrap() - 1.5).abs() < 1e-6);
    }

    /// `-fov DEGREES` round-trips through opts as a float.
    #[test]
    fn fov_override_round_trips_through_opts() {
        let opts = Mesh3DOptions {
            fov_deg: Some(35.0),
            ..Mesh3DOptions::default()
        };
        let plan = render3d_plan("cube.stl", "out.png", vec![], opts);
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let node = match &job.outputs.values().next().unwrap().all[0].input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D, got {other:?}"),
        };
        assert!((node.opts["fov_deg"].as_f64().unwrap() - 35.0).abs() < 1e-6);
    }

    /// `-aa N` round-trips through opts; the helper clamps to `1..=8`
    /// to match the renderer's documented range.
    #[test]
    fn aa_round_trips_through_opts_and_clamps_to_range() {
        for in_aa in [1_u32, 2, 4, 8] {
            let opts = Mesh3DOptions {
                aa: Some(in_aa),
                ..Mesh3DOptions::default()
            };
            let plan = render3d_plan("cube.stl", "out.png", vec![], opts);
            let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
            let node = match &job.outputs.values().next().unwrap().all[0].input {
                TrackInput::Render3D(n) => n,
                other => panic!("expected Render3D, got {other:?}"),
            };
            assert_eq!(node.opts["aa"], in_aa, "in_aa={in_aa}");
        }
        // Out-of-range values clamp to the [1, 8] window: 0 → 1, 9 → 8.
        for (in_aa, expected) in [(0_u32, 1_u32), (9, 8), (100, 8)] {
            let opts = Mesh3DOptions {
                aa: Some(in_aa),
                ..Mesh3DOptions::default()
            };
            let plan = render3d_plan("cube.stl", "out.png", vec![], opts);
            let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
            let node = match &job.outputs.values().next().unwrap().all[0].input {
                TrackInput::Render3D(n) => n,
                other => panic!("expected Render3D, got {other:?}"),
            };
            assert_eq!(
                node.opts["aa"], expected,
                "in_aa={in_aa} expected clamp→{expected}"
            );
        }
    }

    /// Post-rasterisation ops (rotate / flip / negate / sharpen / strip
    /// / quality) survive as filter nodes wrapping the Render3D source,
    /// preserving source order from innermost (= first parsed) to
    /// outermost (= last parsed).
    #[test]
    fn post_raster_ops_wrap_the_render3d_source_in_source_order() {
        let plan = render3d_plan(
            "scene.gltf",
            "out.png",
            vec![
                Op::Rotate { degrees: 90 },
                Op::Negate,
                Op::Sharpen {
                    radius: 1,
                    sigma: 0.5,
                },
                Op::Strip,
                Op::Quality(85),
            ],
            Mesh3DOptions::default(),
        );
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        // Quality + strip land on codec params, not as filter nodes.
        assert_eq!(track.params["quality"], 85);
        assert_eq!(track.params["strip_metadata"], true);
        // Walk the chain: outermost (last in source order) is sharpen,
        // then negate, then rotate, then the Render3D leaf.
        let outer = match &track.input {
            TrackInput::Filter(f) => f,
            other => panic!("expected outer filter, got {other:?}"),
        };
        assert_eq!(outer.filter, "video.sharpen");
        let mid = match outer.input.as_ref() {
            TrackInput::Filter(f) => f,
            other => panic!("expected mid filter, got {other:?}"),
        };
        assert_eq!(mid.filter, "video.negate");
        let inner = match mid.input.as_ref() {
            TrackInput::Filter(f) => f,
            other => panic!("expected inner filter, got {other:?}"),
        };
        assert_eq!(inner.filter, "video.rotate");
        assert_eq!(inner.params["degrees"], 90);
        // The recursion bottoms out at a Render3D node (not Source).
        match inner.input.as_ref() {
            TrackInput::Render3D(n) => {
                assert_eq!(n.source, "scene.gltf");
                assert_eq!(n.backend, "scanline");
            }
            other => panic!("expected Render3D leaf, got {other:?}"),
        }
    }

    /// `Op::Thumbnail` strips metadata and lets the renderer absorb the
    /// resize half — no `video.resize` filter survives on a 3D→raster
    /// job.
    #[test]
    fn thumbnail_absorbs_resize_and_sets_strip_metadata() {
        let plan = render3d_plan(
            "cube.stl",
            "out.png",
            vec![Op::Thumbnail {
                width: 256,
                height: 256,
                mode: ResizeMode::Fill,
            }],
            Mesh3DOptions::default(),
        );
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        // No video.resize filter because thumbnail absorbed. Strip
        // metadata lands on codec params per IM's contract, AND the
        // requested geometry seeds the render canvas — previously the
        // dims were dropped and the canvas silently stayed at the
        // 1024×1024 default.
        assert_eq!(track.params["strip_metadata"], true);
        match &track.input {
            TrackInput::Render3D(node) => {
                assert_eq!(node.opts["width"], 256);
                assert_eq!(node.opts["height"], 256);
            }
            other => panic!("expected Render3D (no surviving filters), got {other:?}"),
        }
    }

    /// Mixed `-resize` / `-thumbnail` geometry: the LAST one in source
    /// order wins the canvas, mirroring the last-resize-wins rule.
    #[test]
    fn last_geometry_op_wins_render_canvas() {
        let plan = render3d_plan(
            "cube.stl",
            "out.png",
            vec![
                Op::Resize {
                    width: 512,
                    height: 512,
                    mode: ResizeMode::Default,
                },
                Op::Thumbnail {
                    width: 256,
                    height: 128,
                    mode: ResizeMode::Fill,
                },
            ],
            Mesh3DOptions::default(),
        );
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let node = match &job.outputs.values().next().unwrap().all[0].input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D, got {other:?}"),
        };
        assert_eq!(node.opts["width"], 256);
        assert_eq!(node.opts["height"], 128);
    }

    /// The output codec resolves through the same `ContainerRegistry`
    /// lookup `plan_to_job` uses — register an extension, observe the
    /// resolved codec id on the track.
    #[test]
    fn render3d_output_codec_resolves_via_registry() {
        let mut ctx = RuntimeContext::new();
        ctx.containers.register_extension("png", "png_codec");
        let plan = render3d_plan("scene.gltf", "out.png", vec![], Mesh3DOptions::default());
        let job = plan_to_render3d_job(&plan, &ctx).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        assert_eq!(track.codec.as_deref(), Some("png_codec"));
    }

    #[test]
    fn sequence_codec_checks_the_requested_stream_and_keeps_encoder_settings() {
        for (requested, track) in [("av1", "av1"), ("hevc", "hevc"), ("h265", "hevc")] {
            let mut params = json!({"codec": requested, "quality": 90});
            check_sequence_codec(&mut params, track).unwrap();
            assert_eq!(params, json!({"quality": 90}));
        }
        assert!(check_sequence_codec(&mut json!({"codec":"av1"}), "hevc").is_err());
        assert!(check_sequence_codec(&mut json!({"codec":"hevc"}), "av1").is_err());
    }

    #[test]
    fn sequence_track_uses_the_timed_video_index_after_a_cover() {
        use oxideav_core::{CodecInfo, CodecParameters, TimeBase};
        let mut ctx = RuntimeContext::new();
        ctx.codecs
            .register(CodecInfo::new("av1".into()).encoder(|_| unreachable!()));
        let cover = StreamInfo {
            index: 3,
            params: CodecParameters::video("heif".into()),
            time_base: TimeBase::SECONDS,
            start_time: None,
            duration: Some(1),
        };
        let timed = StreamInfo {
            index: 7,
            time_base: TimeBase::MILLIS,
            duration: Some(2000),
            ..cover.clone()
        };
        assert_eq!(
            sequence_track("avifs", std::slice::from_ref(&cover), &ctx),
            None
        );
        let streams = [cover, timed];
        assert_eq!(sequence_track("AVIFS", &streams, &ctx), Some(("av1", 1, 7)));
        assert_eq!(sequence_track("avif", &streams, &ctx), None);
    }

    #[test]
    fn render3d_format_override_selects_the_codec_only() {
        let mut ctx = RuntimeContext::new();
        ctx.containers.register_extension("jpg", "jpeg_codec");
        let plan = render3d_plan(
            "scene.gltf",
            "out.unrelated",
            vec![Op::Format("jpg".into())],
            Mesh3DOptions::default(),
        );
        let job = plan_to_render3d_job(&plan, &ctx).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        assert_eq!(track.codec.as_deref(), Some("jpeg_codec"));
        assert!(track.params.get("format").is_none());
    }

    /// `-define KEY=VALUE` lands on codec params on the 3D path same as
    /// on the regular pipeline path.
    #[test]
    fn render3d_define_lands_on_codec_params() {
        let plan = render3d_plan(
            "cube.stl",
            "out.png",
            vec![
                Op::Define {
                    key: "png:strip-comments".into(),
                    value: None,
                },
                Op::Define {
                    key: "jpeg:dct-method".into(),
                    value: Some("float".into()),
                },
            ],
            Mesh3DOptions::default(),
        );
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let track = &job.outputs.values().next().unwrap().all[0];
        assert_eq!(track.params["png:strip-comments"], true);
        assert_eq!(track.params["jpeg:dct-method"], "float");
    }

    /// The full opts struct round-trips through `serde_json` (every
    /// field is present, every field is a value the consumer's typed
    /// deserialiser can read).
    #[test]
    fn render3d_opts_carry_every_documented_field() {
        let plan = render3d_plan("cube.stl", "out.png", vec![], Mesh3DOptions::default());
        let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
        let node = match &job.outputs.values().next().unwrap().all[0].input {
            TrackInput::Render3D(n) => n,
            other => panic!("expected Render3D, got {other:?}"),
        };
        for key in [
            "width",
            "height",
            "background",
            "shading",
            "projection",
            "fov_deg",
            "light",
            "camera",
            "aa",
        ] {
            assert!(
                node.opts.get(key).is_some(),
                "opts is missing documented field {key:?} — full opts: {}",
                node.opts
            );
        }
    }

    // ---- schema-validation + JSON round-trip guarantees ----

    /// Every op the planner knows how to lower, exercised once. Kept
    /// as a function so both the validation sweep and the round-trip
    /// sweep iterate the same corpus — adding an `Op` variant without
    /// extending this list is caught by the exhaustive `match` in
    /// `plan_to_job` going non-exhaustive, and adding it HERE keeps
    /// the guarantees covering it.
    fn representative_op_corpus() -> Vec<Vec<Op>> {
        vec![
            vec![],
            vec![Op::Resize {
                width: 64,
                height: 32,
                mode: ResizeMode::Fill,
            }],
            vec![Op::Thumbnail {
                width: 128,
                height: 128,
                mode: ResizeMode::Default,
            }],
            vec![Op::Define {
                key: "jpeg:dct-method".into(),
                value: Some("float".into()),
            }],
            vec![Op::Blur {
                radius: 2,
                sigma: 1.0,
            }],
            vec![Op::Edge { radius: 1 }],
            vec![Op::Colors {
                count: 16,
                dither: Dither::FloydSteinberg,
            }],
            vec![Op::Format("png".into()), Op::Quality(85), Op::Strip],
            vec![Op::Density(300), Op::Background([1, 2, 3, 4])],
            vec![Op::Alpha(crate::op::AlphaOp::Remove)],
            vec![Op::Rotate { degrees: -270 }, Op::Flip, Op::Flop],
            vec![Op::Crop {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            }],
            vec![Op::Extent {
                width: 10,
                height: 20,
                x: -1,
                y: 1,
                bg: [0, 0, 0, 255],
            }],
            vec![Op::Negate],
            vec![Op::Sharpen {
                radius: 1,
                sigma: 0.5,
            }],
            vec![Op::Unsharp {
                radius: 2,
                sigma: 1.0,
                amount: 0.8,
                threshold: 3,
            }],
            vec![Op::Gamma { value: 2.2 }],
            vec![Op::BrightnessContrast {
                brightness: 10.0,
                contrast: -5.0,
            }],
            vec![Op::Contrast { delta: 2 }],
            vec![Op::Sepia { threshold: 0.8 }],
            vec![Op::Modulate {
                brightness: 110.0,
                saturation: 90.0,
                hue: 150.0,
            }],
            vec![Op::Level {
                black: 16,
                gamma: 1.1,
                white: 235,
            }],
            vec![Op::Normalize, Op::Equalize, Op::AutoGamma],
            vec![Op::Threshold { value: 128 }],
            vec![Op::Posterize { levels: 4 }],
            vec![Op::Solarize { value: 200 }],
            vec![Op::Colorspace("gray".into())],
            vec![Op::Colorspace("srgb".into())],
            vec![Op::Vignette {
                radius: 50.0,
                sigma: 25.0,
                x: 0.5,
                y: 0.5,
            }],
            vec![Op::Colorize {
                color: [200, 100, 50, 255],
                amount: 0.4,
            }],
            vec![Op::Trim { fuzz: 12 }],
            vec![Op::Roll { dx: -3, dy: 7 }],
            // A deep mixed chain — closest to real-world flag soup.
            vec![
                Op::Density(150),
                Op::Resize {
                    width: 800,
                    height: 600,
                    mode: ResizeMode::Shrink,
                },
                Op::Background([255, 255, 255, 255]),
                Op::Alpha(crate::op::AlphaOp::Off),
                Op::Sharpen {
                    radius: 1,
                    sigma: 0.5,
                },
                Op::Colorspace("gray".into()),
                Op::Colors {
                    count: 2,
                    dither: Dither::FloydSteinberg,
                },
                Op::Quality(92),
                Op::Strip,
                Op::Define {
                    key: "png:compression-level".into(),
                    value: Some("9".into()),
                },
            ],
        ]
    }

    /// GUARANTEE: every job the planner emits passes the pipeline
    /// schema's own `Job::validate()`. `plan_to_job` also enforces
    /// this at runtime now — the test documents the invariant and
    /// keeps the corpus honest.
    #[test]
    fn every_emitted_job_passes_pipeline_validation() {
        for (i, ops) in representative_op_corpus().into_iter().enumerate() {
            let job = plan_to_job(&plan_with(ops.clone()), &empty_ctx())
                .unwrap_or_else(|e| panic!("corpus[{i}] {ops:?} failed to plan: {e}"));
            job.validate()
                .unwrap_or_else(|e| panic!("corpus[{i}] {ops:?} emitted invalid job: {e}"));
        }
    }

    /// GUARANTEE: every emitted job survives a full trip through the
    /// pipeline's JSON dialect — serialise, re-parse, re-serialise,
    /// byte-identical. This is what makes `convert`-planned jobs
    /// storable / replayable as `oxideav run` documents.
    #[test]
    fn every_emitted_job_round_trips_through_job_json() {
        let mut ctx = RuntimeContext::new();
        ctx.containers.register_extension("jpg", "mjpeg");
        for (i, ops) in representative_op_corpus().into_iter().enumerate() {
            let job = plan_to_job(&plan_with(ops.clone()), &ctx).unwrap();
            let first = job.to_json_pretty();
            let reparsed = Job::from_json(&first).unwrap_or_else(|e| {
                panic!("corpus[{i}] {ops:?} JSON did not re-parse: {e}\n{first}")
            });
            reparsed
                .validate()
                .unwrap_or_else(|e| panic!("corpus[{i}] re-parsed job invalid: {e}"));
            let second = reparsed.to_json_pretty();
            assert_eq!(
                first, second,
                "corpus[{i}] {ops:?}: JSON round-trip not stable"
            );
        }
    }

    /// Same two guarantees for the 3D→raster planner: validation +
    /// byte-stable JSON round-trip, across default and fully-specified
    /// `Mesh3DOptions` plus post-raster op chains.
    #[test]
    fn every_emitted_render3d_job_validates_and_round_trips() {
        let option_corpus = vec![
            Mesh3DOptions::default(),
            Mesh3DOptions {
                render_mode: Some(Mesh3DRenderMode::Phong),
                projection: Some(ProjectionMode::Orthographic),
                fov_deg: Some(35.0),
                light: Some(crate::op::LightSpec {
                    azimuth_deg: 12.0,
                    elevation_deg: 34.0,
                    intensity: 0.75,
                }),
                camera: Some(crate::op::CameraSpec {
                    elevation_deg: 30.0,
                    azimuth_deg: 45.0,
                    distance: 1.5,
                }),
                bg: Some([10, 20, 30, 255]),
                aa: Some(4),
                ..Mesh3DOptions::default()
            },
        ];
        let op_corpus = vec![
            vec![],
            vec![
                Op::Resize {
                    width: 800,
                    height: 600,
                    mode: ResizeMode::Default,
                },
                Op::Background([255, 255, 255, 255]),
                Op::Rotate { degrees: 90 },
                Op::Negate,
                Op::Quality(85),
                Op::Strip,
            ],
        ];
        for opts in &option_corpus {
            for ops in &op_corpus {
                let plan = render3d_plan("scene.gltf", "out.png", ops.clone(), opts.clone());
                let job = plan_to_render3d_job(&plan, &empty_ctx()).unwrap();
                job.validate()
                    .unwrap_or_else(|e| panic!("render3d job invalid: {e} (ops={ops:?})"));
                let first = job.to_json_pretty();
                let reparsed = Job::from_json(&first)
                    .unwrap_or_else(|e| panic!("render3d JSON did not re-parse: {e}\n{first}"));
                let second = reparsed.to_json_pretty();
                assert_eq!(first, second, "render3d JSON round-trip not stable");
                // The Render3D node itself must survive structurally:
                // source / backend / opts equal after the trip.
                let orig = match &job.outputs.values().next().unwrap().all[0].input.leaf() {
                    TrackInput::Render3D(n) => (*n).clone(),
                    other => panic!("expected Render3D leaf, got {other:?}"),
                };
                let back = match &reparsed.outputs.values().next().unwrap().all[0]
                    .input
                    .leaf()
                {
                    TrackInput::Render3D(n) => (*n).clone(),
                    other => panic!("expected Render3D leaf after re-parse, got {other:?}"),
                };
                assert_eq!(orig, back, "Render3D node changed across the round-trip");
            }
        }
    }

    /// An empty input path can never reach the executor: the planner's
    /// validation hook rejects it with the pipeline's typed error
    /// instead of letting an unopenable "" source fail deep inside a
    /// run.
    #[test]
    fn empty_input_path_is_rejected_at_plan_time() {
        let mut plan = plan_with(vec![]);
        plan.input = String::new();
        let err = plan_to_job(&plan, &empty_ctx()).expect_err("empty source must not plan");
        let msg = format!("{err}");
        assert!(msg.contains("empty `from`"), "got: {msg}");
    }
}
