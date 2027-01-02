//! Header-only reporting for byte, packet and frame sources.
use oxideav_cli_convert::{args, ping, probe};
use oxideav_core::{
    ChannelLayout, CodecId, CodecParameters, CodecTag, ColorSignal, Frame, FrameSource, Packet,
    PacketSource, PixelFormat, Rational, Result, RuntimeContext, SampleFormat, StreamInfo,
    TimeBase,
};

struct Packets {
    streams: Vec<StreamInfo>,
    tags: Vec<(String, String)>,
}

impl PacketSource for Packets {
    fn next_packet(&mut self) -> Result<Packet> {
        panic!("inspection consumed a packet")
    }
    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }
    fn duration_micros(&self) -> Option<i64> {
        Some(1_500_000)
    }
    fn metadata(&self) -> &[(String, String)] {
        &self.tags
    }
}

struct Frames(CodecParameters);
impl FrameSource for Frames {
    fn next_frame(&mut self) -> Result<Frame> {
        panic!("inspection consumed a frame")
    }
    fn params(&self) -> &CodecParameters {
        &self.0
    }
    fn duration_micros(&self) -> Option<i64> {
        Some(250_000)
    }
}

fn video(format: PixelFormat) -> CodecParameters {
    let mut params = CodecParameters::video(CodecId::new("rawvideo"));
    params.width = Some(128);
    params.height = Some(72);
    params.pixel_format = Some(format);
    params.frame_rate = Some(Rational::new(25, 1));
    params
}

fn stream(index: u32, params: CodecParameters) -> StreamInfo {
    StreamInfo {
        index,
        params,
        start_time: Some(-100),
        duration: Some(1500),
        time_base: TimeBase::new(1, 1000),
    }
}

fn audio() -> CodecParameters {
    let mut p = CodecParameters::audio(CodecId::new("pcm"));
    p.sample_format = Some(SampleFormat::S24);
    p.channel_layout = Some(ChannelLayout::Stereo);
    p.sample_rate = Some(48_000);
    p.language = Some("ita".into());
    p.bit_rate = Some(2_304_000);
    p
}

fn context() -> RuntimeContext {
    let mut ctx = RuntimeContext::new();
    ctx.sources.register_packets("feed", |uri| {
        let mut p = video(PixelFormat::Yuva444P12Le);
        p.color_signal = ColorSignal::from_code_points(9, 16, 9, false);
        p.tag = Some(CodecTag::fourcc(b"test"));
        p.bit_rate = Some(u64::MAX);
        let mut streams = vec![stream(0, audio())];
        if !uri.ends_with("audio") {
            streams.push(stream(2, p));
            streams.push(stream(3, video(PixelFormat::Xrgb)));
        }
        Ok(Box::new(Packets {
            streams,
            tags: vec![("track:\"3\"".into(), "夜\n海".into())],
        }))
    });
    ctx.sources.register_frames("preview", |_| {
        Ok(Box::new(Frames(video(PixelFormat::GbrapF32Le))))
    });
    ctx
}

fn json(ctx: &RuntimeContext, uri: &str) -> serde_json::Value {
    let plan = args::parse(&["--probe".into(), "--json".into(), uri.into()]).unwrap();
    let report = probe::render(&plan, ctx).unwrap();
    assert_eq!(report.lines().count(), 1);
    serde_json::from_str(&report).unwrap()
}
fn header(ctx: &RuntimeContext, uri: &str) -> String {
    let plan = args::parse(&["-ping".into(), uri.into()]).unwrap();
    ping::render(&plan, ctx).unwrap()
}

#[test]
fn packet_headers_include_timing_language_and_hdr_signal() {
    let ctx = context();
    let v = json(&ctx, "feed://multi");
    assert_eq!(v["kind"], "video");
    assert_eq!(v["source"], "packets");
    assert_eq!(v["stream_count"], 3);
    assert_eq!(v["duration_s"], 1.5);
    assert_eq!(v["metadata"]["track:\"3\""], "夜\n海");
    let video = &v["streams"][1];
    assert_eq!(video["index"], 2);
    assert_eq!(video["alpha"], "yes");
    assert_eq!(video["bit_depth"], 12);
    assert_eq!(video["bit_rate"], u64::MAX);
    assert_eq!(video["start_time_s"], -0.1);
    assert_eq!(video["frame_rate_fps"], 25.0);
    assert_eq!(video["color_range"], "limited");
    assert_eq!(video["color_primaries"], "bt2020");
    assert_eq!(video["color_transfer"], "pq");
    assert_eq!(video["color_matrix"], "bt2020ncl");
    assert_eq!(video["codec_tag"], "fourcc(TEST)");
    assert_eq!(v["streams"][2]["alpha"], "no");
    assert!(v["streams"][2].get("color_transfer").is_none());
    let lines = header(&ctx, "feed://multi");
    assert!(lines.contains("feed://multi[0] PACKETS 128x72 128x72+0+0 12-bit sRGB 0B"));
    assert!(lines.contains("feed://multi[1] PACKETS 128x72 128x72+0+0 8-bit sRGB 0B"));
}

#[test]
fn audio_only_has_no_video_dimensions() {
    let ctx = context();
    let v = json(&ctx, "feed://audio");
    assert_eq!(v["kind"], "audio");
    let audio = &v["streams"][0];
    assert_eq!(audio["channels"], 2);
    assert_eq!(audio["language"], "ita");
    assert_eq!(audio["sample_format"], "s24");
    assert_eq!(audio["sample_rate_hz"], 48000);
    assert_eq!(audio["bit_depth"], 24);
    assert_eq!(
        header(&ctx, "feed://audio"),
        "feed://audio PACKETS 0x0 0x0+0+0 - 0B\n"
    );
}

#[test]
fn frame_sources_advertise_float_samples_and_alpha() {
    let ctx = context();
    let v = json(&ctx, "preview://live");
    assert_eq!(v["source"], "frames");
    let stream = &v["streams"][0];
    assert_eq!(stream["duration_s"], 0.25);
    assert_eq!(stream["pixel_format"], "GbrapF32Le");
    assert_eq!(stream["bit_depth"], 32);
    assert_eq!(stream["alpha"], "yes");
    assert_eq!(
        header(&ctx, "preview://live"),
        "preview://live FRAMES 128x72 128x72+0+0 32-bit RGB 0B\n"
    );
}

#[test]
fn byte_inputs_keep_container_and_file_size() {
    let mut ctx = RuntimeContext::new();
    oxideav_source::register(&mut ctx);
    oxideav_bmp::register(&mut ctx);
    let bytes = oxideav_bmp::encode_rgb8(3, 2, &[77; 18], &Default::default()).unwrap();
    let path = std::env::temp_dir().join(format!("oxideav-probe-{}.bmp", std::process::id()));
    std::fs::write(&path, &bytes).unwrap();
    let v = json(&ctx, path.to_str().unwrap());
    let lines = header(&ctx, path.to_str().unwrap());
    std::fs::remove_file(path).unwrap();
    assert_eq!(v["kind"], "image");
    assert_eq!(v["container"], "BMP");
    assert_eq!(v["file_size_bytes"], bytes.len());
    assert!(lines.contains(" BMP 3x2 3x2+0+0 "));
}

#[cfg(feature = "generator")]
#[test]
fn generator_shorthand_can_be_inspected() {
    let mut ctx = RuntimeContext::new();
    oxideav_generator::register(&mut ctx);
    let v = json(&ctx, "xc:red");
    assert_eq!(v["source"], "frames");
    assert!(v["streams"][0]["width"].as_u64().unwrap() > 0);
    assert!(header(&ctx, "xc:red").contains(" FRAMES "));
}
