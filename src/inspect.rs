//! Common header-only input handling for `--probe` and `-ping`.

use oxideav_core::{
    Error, PixelFormat, Result, RuntimeContext, SourceOutput, StreamInfo, TimeBase,
};

pub(crate) struct Header<'a> {
    pub streams: &'a [StreamInfo],
    pub metadata: &'a [(String, String)],
    pub duration_micros: Option<i64>,
    pub source: Source,
}

pub(crate) enum Source {
    Container { format: String, size: u64 },
    Packets,
    Frames,
}

impl Source {
    pub fn label(&self) -> &str {
        match self {
            Self::Container { format, .. } => format,
            Self::Packets => "PACKETS",
            Self::Frames => "FRAMES",
        }
    }
}

/// Borrow headers while the demuxer or source is open. Packet and frame
/// inputs already advertise their streams and have no container to probe.
pub(crate) fn inspect<T>(
    input: &str,
    ctx: &RuntimeContext,
    command: &str,
    visit: impl FnOnce(Header<'_>) -> T,
) -> Result<T> {
    let invalid = |e: Error| Error::invalid(format!("convert {command}: {input}: {e}"));
    Ok(match ctx.sources.open(input)? {
        SourceOutput::Bytes(bytes) => {
            let mut handle: Box<dyn oxideav_core::ReadSeek> = Box::new(bytes);
            let hint = ext_from_uri(input);
            let format = ctx
                .containers
                .probe_input(&mut *handle, hint.as_deref())
                .map_err(invalid)?;
            let demuxer = ctx
                .containers
                .open_demuxer(&format, handle, &ctx.codecs)
                .map_err(invalid)?;
            visit(Header {
                streams: demuxer.streams(),
                metadata: demuxer.metadata(),
                duration_micros: demuxer.duration_micros(),
                source: Source::Container {
                    format: format_label_for(&format, demuxer.format_name()),
                    size: std::fs::metadata(input).map(|m| m.len()).unwrap_or(0),
                },
            })
        }
        SourceOutput::Packets(source) => visit(Header {
            streams: source.streams(),
            metadata: source.metadata(),
            duration_micros: source.duration_micros(),
            source: Source::Packets,
        }),
        SourceOutput::Frames(source) => {
            let duration = source.duration_micros();
            let stream = StreamInfo {
                index: 0,
                params: source.params().clone(),
                time_base: TimeBase::new(1, 1_000_000),
                duration,
                start_time: None,
            };
            visit(Header {
                streams: std::slice::from_ref(&stream),
                metadata: source.metadata(),
                duration_micros: duration,
                source: Source::Frames,
            })
        }
        SourceOutput::MultiTitle(_) => {
            return Err(Error::unsupported(format!(
                "convert {command}: {input}: multi-title sources are not supported"
            )));
        }
        _ => {
            return Err(Error::unsupported(format!(
                "convert {command}: {input}: unsupported source kind"
            )));
        }
    })
}

/// Report the widest component for mixed-width packed RGB.
/// Float RGB samples are linear. For integer YUV retain the display
/// label used by the original `-ping` output.
pub(crate) fn describe_pixel_format(pf: PixelFormat) -> (u8, &'static str) {
    use PixelFormat::*;
    match pf {
        MonoBlack | MonoWhite => (1, "Gray"),
        Gray8 | Ya8 => (8, "Gray"),
        Gray10Le => (10, "Gray"),
        Gray12Le => (12, "Gray"),
        Gray16Le | Ya16Le => (16, "Gray"),
        GrayF32Le => (32, "Gray"),
        Cmyk | CmykInverted => (8, "CMYK"),
        Rgb555Le | Rgb555Be | Bgr555Le | Bgr555Be => (5, "sRGB"),
        Rgb565Le | Rgb565Be | Bgr565Le | Bgr565Be => (6, "sRGB"),
        Rgb24 | Rgba | Bgr24 | Bgra | Argb | Abgr | Rgbx | Bgrx | Xrgb | Xbgr | Pal8 | Gbrp8
        | Gbrap8 | Yuv420P | Yuv422P | Yuv444P | YuvJ420P | YuvJ422P | YuvJ444P | Yuv411P
        | Yuv440P | Nv12 | Nv21 | Yuyv422 | Uyvy422 | Yuva420P | Yuva422P | Yuva444P => (8, "sRGB"),
        Yuv420P10Le | Yuv422P10Le | Yuv444P10Le | Yuv440P10Le | Yuva420P10Le | Yuva422P10Le
        | Yuva444P10Le | Gbrp10Le | Gbrap10Le => (10, "sRGB"),
        Yuv420P12Le | Yuv422P12Le | Yuv444P12Le | Yuv440P12Le | Yuva420P12Le | Yuva422P12Le
        | Yuva444P12Le | Gbrp12Le | Gbrap12Le => (12, "sRGB"),
        Gbrp14Le | Gbrap14Le => (14, "sRGB"),
        Rgb48Le | Rgba64Le | Yuv420P16Le | Yuv422P16Le | Yuv444P16Le | Yuv440P16Le
        | Yuva420P16Le | Yuva422P16Le | Yuva444P16Le | Gbrp16Le | Gbrap16Le => (16, "sRGB"),
        RgbF32Le | RgbaF32Le | GbrpF32Le | GbrapF32Le => (32, "RGB"),
        _ => (0, "Unknown"),
    }
}

fn format_label_for(format: &str, name: &str) -> String {
    if name.is_empty() { format } else { name }.to_ascii_uppercase()
}

/// Strip query and fragment before looking for the final path separator.
/// Either may itself contain slashes and dots.
fn ext_from_uri(uri: &str) -> Option<String> {
    let path = uri.split(['?', '#']).next()?;
    let last = path.rsplit(['/', '\\']).next()?;
    let (name, ext) = last.rsplit_once('.')?;
    (!name.is_empty() && !ext.is_empty()).then(|| ext.to_ascii_lowercase())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_label_uppercase() {
        assert_eq!(format_label_for("png", "png"), "PNG");
        assert_eq!(format_label_for("png", ""), "PNG");
        assert_eq!(format_label_for("matroska", "MKV"), "MKV");
    }

    #[test]
    fn ext_hint() {
        assert_eq!(ext_from_uri("/tmp/a.png").as_deref(), Some("png"));
        assert_eq!(
            ext_from_uri("https://x/y.JPG?cache=1").as_deref(),
            Some("jpg")
        );
        assert_eq!(ext_from_uri("noext").as_deref(), None);
        assert_eq!(
            ext_from_uri("file.jpg?u=/path.gif#t=4").as_deref(),
            Some("jpg")
        );
        assert_eq!(ext_from_uri(r"C:\a.b\name"), None);
        assert_eq!(ext_from_uri(".profile"), None);
        assert_eq!(ext_from_uri("image."), None);
    }

    #[test]
    fn component_depth_tracks_layout_and_padding() {
        use PixelFormat::*;
        for (pf, depth, label) in [
            (Bgr555Be, 5, "sRGB"),
            (Rgb565Le, 6, "sRGB"),
            (Bgrx, 8, "sRGB"),
            (CmykInverted, 8, "CMYK"),
            (Gray10Le, 10, "Gray"),
            (Gray12Le, 12, "Gray"),
            (GrayF32Le, 32, "Gray"),
            (Yuv440P10Le, 10, "sRGB"),
            (Yuva422P12Le, 12, "sRGB"),
            (Gbrp14Le, 14, "sRGB"),
            (Gbrap16Le, 16, "sRGB"),
            (RgbaF32Le, 32, "RGB"),
        ] {
            assert_eq!(describe_pixel_format(pf), (depth, label));
        }
    }

    #[test]
    fn pixel_format_mapping_covers_common_cases() {
        assert_eq!(describe_pixel_format(PixelFormat::Rgb24), (8, "sRGB"));
        assert_eq!(describe_pixel_format(PixelFormat::Rgba64Le), (16, "sRGB"));
        assert_eq!(describe_pixel_format(PixelFormat::Gray8), (8, "Gray"));
        assert_eq!(describe_pixel_format(PixelFormat::Gray16Le), (16, "Gray"));
        assert_eq!(describe_pixel_format(PixelFormat::Ya16Le), (16, "Gray"));
        assert_eq!(
            describe_pixel_format(PixelFormat::Yuv420P10Le),
            (10, "sRGB")
        );
        assert_eq!(describe_pixel_format(PixelFormat::Cmyk), (8, "CMYK"));
        assert_eq!(describe_pixel_format(PixelFormat::MonoBlack), (1, "Gray"));
    }
}
