//! `-ping` runner — print one IM-format header line per "image" and
//! exit without decoding pixels or writing any output.
//!
//! Output line shape (matches `imagemagick identify` / `convert -ping
//! input info:`):
//!
//! ```text
//! <path> <FORMAT> <W>x<H> <W>x<H>+0+0 <DEPTH>-bit <COLORSPACE> <BYTES>B
//! ```
//!
//! For multi-page inputs (PDF) one line per selected page is emitted
//! with the path suffixed `[N]`. For container inputs we emit one line
//! per video stream (skipping audio-only files with a friendly note).

use crate::inspect::{Source, describe_pixel_format, inspect};
use std::fmt::Write as _;
use std::fs;

use oxideav_core::{Error, MediaType, Result, RuntimeContext};
use oxideav_pdf::read_pdf_to_scene;

use crate::op::ConvertPlan;
use crate::pdf_runner::is_pdf_input;

/// Print IM-format ping lines for `plan.input` to stdout.
pub fn run(plan: &ConvertPlan, ctx: &RuntimeContext) -> Result<()> {
    let (lines, no_video) = report(plan, ctx)?;
    if no_video {
        eprintln!(
            "convert -ping: {}: no video stream — emitting 0x0 line",
            plan.input
        );
    }
    print!("{lines}");
    Ok(())
}

/// Render the same header lines as [`run`], without printing diagnostics.
pub fn render(plan: &ConvertPlan, ctx: &RuntimeContext) -> Result<String> {
    report(plan, ctx).map(|(text, _)| text)
}

fn report(plan: &ConvertPlan, ctx: &RuntimeContext) -> Result<(String, bool)> {
    if is_pdf_input(&plan.input) {
        return ping_pdf(plan).map(|text| (text, false));
    }
    inspect(&plan.input, ctx, "-ping", |header| {
        let mut out = String::new();
        let path = &plan.input;
        let label = header.source.label();
        let size = match header.source {
            Source::Container { size, .. } => size,
            _ => 0,
        };
        let video = header
            .streams
            .iter()
            .filter(|s| s.params.media_type == MediaType::Video);
        let n = video.clone().count();
        if n == 0 {
            let _ = writeln!(out, "{path} {label} 0x0 0x0+0+0 - {size}B");
        }
        for (i, stream) in video.enumerate() {
            let p = &stream.params;
            let (w, h) = (p.width.unwrap_or(0), p.height.unwrap_or(0));
            let (depth, color) = p
                .pixel_format
                .map(describe_pixel_format)
                .unwrap_or((0, "Unknown"));
            out.push_str(path);
            if n > 1 {
                let _ = write!(out, "[{i}]");
            }
            let _ = write!(out, " {label} {w}x{h} {w}x{h}+0+0 ");
            if depth == 0 {
                out.push('?');
            } else {
                let _ = write!(out, "{depth}");
            }
            let _ = writeln!(out, "-bit {color} {size}B");
        }
        (out, n == 0)
    })
}

fn ping_pdf(plan: &ConvertPlan) -> Result<String> {
    let mut out = String::new();
    let bytes = fs::read(&plan.input)
        .map_err(|e| Error::invalid(format!("convert: failed to read {}: {e}", plan.input)))?;
    let file_size = bytes.len();
    let scene = read_pdf_to_scene(&bytes)
        .map_err(|e| Error::invalid(format!("convert: failed to parse PDF: {e:?}")))?;
    let pages = scene.pages.as_deref().unwrap_or(&[]);
    if pages.is_empty() {
        return Err(Error::invalid("convert: PDF has no pages to ping"));
    }
    let indices: Vec<usize> = match &plan.input_pages {
        Some(sel) => sel
            .resolve(pages.len())
            .map_err(|e| Error::invalid(format!("convert: input '{}': {e}", plan.input)))?,
        None => (0..pages.len()).collect(),
    };
    for idx in indices {
        let page = &pages[idx];
        // PDF Page width/height come in PostScript points (1/72 inch).
        // IM reports them as integer pixels for `-ping` (no rasterisation
        // happens; the geometry is the page's intrinsic point size).
        let w = page.width.round() as u32;
        let h = page.height.round() as u32;
        let _ = writeln!(
            out,
            "{}[{}] PDF {w}x{h} {w}x{h}+0+0 8-bit sRGB {}B",
            plan.input, idx, file_size
        );
    }
    Ok(out)
}
