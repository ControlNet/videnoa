use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use tracing::{debug, warn};

use crate::frame_pool::FramePool;
use crate::node::{check_cancelled_rx, ExecutionContext, Node, PortDefinition};
use crate::subprocess::{
    child_output, child_output_with_timeout, child_output_with_timeout_unless, spawn_child,
    TrackedChild,
};
use crate::types::{Chapter, Frame, MediaMetadata, PortData, PortType, StreamInfo};
// ffprobe JSON model (serde)
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize, Debug)]
pub struct FfprobeOutput {
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    chapters: Vec<FfprobeChapter>,
    format: FfprobeFormat,
}

#[derive(serde::Deserialize, Debug)]
#[allow(dead_code)]
struct FfprobeStream {
    index: usize,
    codec_name: Option<String>,
    codec_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    r_frame_rate: Option<String>,
    avg_frame_rate: Option<String>,
    /// "tt"/"bb"/"tb"/"bt" = interlaced; absent or "progressive" = progressive
    field_order: Option<String>,
    /// "smpte2084" = PQ, "arib-std-b67" = HLG
    color_transfer: Option<String>,
    /// YUV matrix tag, e.g. "bt709"; "unknown" or absent when untagged.
    color_space: Option<String>,
    /// Colour primaries tag, e.g. "bt709"; "unknown" or absent when untagged.
    color_primaries: Option<String>,
    bits_per_raw_sample: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
    #[serde(default)]
    disposition: HashMap<String, serde_json::Value>,
    /// Holds the display matrix rotation, if any.
    #[serde(default)]
    side_data_list: Vec<FfprobeSideData>,
}

#[derive(serde::Deserialize, Debug)]
struct FfprobeSideData {
    /// Degrees counterclockwise; FFmpeg reports it as an integer or a float.
    rotation: Option<serde_json::Number>,
}

impl FfprobeStream {
    /// Whether the display matrix turns the picture by a quarter turn.
    /// FFmpeg autorotates while decoding, so such frames come out with width
    /// and height swapped.
    fn is_quarter_turned(&self) -> bool {
        self.side_data_list
            .iter()
            .filter_map(|side_data| side_data.rotation.as_ref()?.as_f64())
            .any(|degrees| (degrees.round() as i64).rem_euclid(180) == 90)
    }
}

#[derive(serde::Deserialize, Debug)]
struct FfprobeChapter {
    start_time: Option<String>,
    end_time: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(serde::Deserialize, Debug)]
struct FfprobeFormat {
    format_name: Option<String>,
    start_time: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

pub(crate) fn parse_frame_rate(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() == 2 {
        let num: f64 = parts[0].parse().ok()?;
        let den: f64 = parts[1].parse().ok()?;
        if den > 0.0 {
            return Some(num / den);
        }
    }
    s.parse().ok()
}

/// Above this threshold `r_frame_rate` is typically a container timebase
/// (e.g. MP4 `90000/1` or WebM/FLV `1000/1`) rather than the video cadence
/// when `avg_frame_rate` is clearly lower.
const TIMEBASE_R_FRAME_RATE_THRESHOLD: f64 = 210.0;
const TIMEBASE_AVG_RATIO_THRESHOLD: f64 = 0.9;

/// Returns `Ok(None)` when neither rate is usable, and an error when
/// `r_frame_rate` is above the timebase threshold with no usable
/// `avg_frame_rate`, because it could be a timebase or a real high frame rate.
fn select_frame_rate(
    r_frame_rate: Option<&str>,
    avg_frame_rate: Option<&str>,
) -> Result<Option<f64>> {
    let parse_usable = |rate: Option<&str>| {
        rate.and_then(parse_frame_rate)
            .filter(|fps| fps.is_finite() && *fps > 0.0)
    };
    let r_fps = parse_usable(r_frame_rate);
    let avg_fps = parse_usable(avg_frame_rate);

    Ok(match (r_fps, avg_fps) {
        (Some(r), Some(avg)) if r > TIMEBASE_R_FRAME_RATE_THRESHOLD => {
            if avg < r * TIMEBASE_AVG_RATIO_THRESHOLD {
                Some(avg)
            } else {
                Some(r)
            }
        }
        (Some(r), None) if r > TIMEBASE_R_FRAME_RATE_THRESHOLD => bail!(
            "video stream reports r_frame_rate {} but no average frame rate is available, \
             so it cannot tell a container timebase from a real {r} fps source",
            r_frame_rate.unwrap_or_default()
        ),
        (Some(r), _) => Some(r),
        (None, Some(avg)) => Some(avg),
        (None, None) => None,
    })
}

pub(crate) fn fps_to_rational(fps: f64) -> (u32, u32) {
    if !fps.is_finite() || fps <= 0.0 {
        return (24000, 1001);
    }

    let mut best_num = fps.round() as u32;
    let mut best_den = 1_u32;
    let mut best_error = (fps - f64::from(best_num)).abs();

    for den in 2_u32..=1001 {
        let num = (fps * f64::from(den)).round() as u32;
        let error = (fps - f64::from(num) / f64::from(den)).abs();
        if error < best_error {
            best_num = num;
            best_den = den;
            best_error = error;
        }
    }

    if best_num == 0 {
        return (24000, 1001);
    }

    let divisor = gcd(best_num, best_den).max(1);
    (best_num / divisor, best_den / divisor)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let next = a % b;
        a = b;
        b = next;
    }
    a
}

fn format_fps_rational(fps: f64) -> String {
    let (num, den) = fps_to_rational(fps);
    format!("{num}/{den}")
}

fn detect_bit_depth(pix_fmt: &str, bits_per_raw_sample: Option<&str>) -> u8 {
    if let Some(bps) = bits_per_raw_sample {
        if let Ok(d) = bps.parse::<u8>() {
            if d > 8 {
                return d;
            }
        }
    }
    if pix_fmt.contains("10le") || pix_fmt.contains("10be") || pix_fmt.ends_with("p10") {
        return 10;
    }
    if pix_fmt.contains("12le") || pix_fmt.contains("12be") || pix_fmt.ends_with("p12") {
        return 12;
    }
    if pix_fmt.contains("16le") || pix_fmt.contains("16be") || pix_fmt.ends_with("p16") {
        return 16;
    }
    8
}

fn disposition_flag(stream: &FfprobeStream, key: &str) -> bool {
    disposition_value_set(stream.disposition.get(key))
}

/// Whether an ffprobe disposition value (`1`, `true` or `"1"`) is set.
pub(crate) fn disposition_value_set(value: Option<&serde_json::Value>) -> bool {
    value
        .and_then(|value| {
            value
                .as_bool()
                .or_else(|| value.as_i64().map(|n| n != 0))
                .or_else(|| value.as_str().map(|s| s != "0"))
        })
        .unwrap_or(false)
}

fn select_primary_video_stream(streams: &[FfprobeStream]) -> Option<&FfprobeStream> {
    streams
        .iter()
        .filter(|stream| stream.codec_type.as_deref() == Some("video"))
        .min_by_key(|stream| {
            primary_video_stream_rank(
                disposition_flag(stream, "attached_pic"),
                disposition_flag(stream, "default"),
                stream.index,
            )
        })
}

/// Sort key of the video stream a job decodes; the lowest key wins. Cover art
/// loses to real video, a default stream wins over others, then the lowest
/// index. Previews rank streams with the same key to show the same stream.
pub(crate) fn primary_video_stream_rank(
    is_attached_picture: bool,
    is_default: bool,
    index: usize,
) -> (bool, bool, usize) {
    (is_attached_picture, !is_default, index)
}

fn is_interlaced(field_order: Option<&str>) -> bool {
    match field_order {
        Some(fo) => matches!(fo, "tt" | "bb" | "tb" | "bt"),
        None => false,
    }
}

fn is_hdr(color_transfer: Option<&str>) -> bool {
    match color_transfer {
        Some(ct) => matches!(ct, "smpte2084" | "arib-std-b67"),
        None => false,
    }
}

/// ffprobe options for the metadata [`extract_metadata`] reads.
const FFPROBE_ARGS: [&str; 7] = [
    "-v",
    "quiet",
    "-print_format",
    "json",
    "-show_format",
    "-show_streams",
    "-show_chapters",
];

/// Longest a job waits for FFprobe on its input. FFprobe reads little, but
/// on a stalled network share it can hang.
pub(crate) const JOB_PROBE_TIMEOUT: Duration = Duration::from_secs(300);

/// [`run_ffprobe`], killed when it does not finish within `timeout`.
pub(crate) fn run_ffprobe_within(path: &Path, timeout: Duration) -> Result<FfprobeOutput> {
    run_ffprobe_unless_cancelled(path, timeout, &None)
}

/// [`run_ffprobe_within`] that also kills FFprobe, and returns
/// [`crate::node::WorkflowCancelled`], as soon as `cancellation` fires.
pub(crate) fn run_ffprobe_unless_cancelled(
    path: &Path,
    timeout: Duration,
    cancellation: &Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<FfprobeOutput> {
    check_cancelled_rx(cancellation)?;
    let mut command = crate::runtime::command_for("ffprobe");
    command
        .args(FFPROBE_ARGS)
        .arg(&*crate::subprocess::positional_path(path));
    let output = child_output_with_timeout_unless(command, None, timeout, &|| {
        check_cancelled_rx(cancellation).is_err()
    })
    .context("failed to execute ffprobe — is FFmpeg installed?")?;
    check_cancelled_rx(cancellation)?;
    output.check("ffprobe")?;
    serde_json::from_slice(&output.stdout).context("failed to parse ffprobe JSON output")
}

/// Fails unless `path` is, or links to, a regular file. FFmpeg blocks
/// forever opening a FIFO without a writer, and a device or a directory is
/// no video.
pub(crate) fn ensure_regular_file(path: &Path) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => bail!("input is not a regular file: {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("input file does not exist: {}", path.display())
        }
        Err(error) => {
            Err(error).with_context(|| format!("failed to read input file: {}", path.display()))
        }
    }
}

pub fn run_ffprobe(path: &Path) -> Result<FfprobeOutput> {
    let mut command = crate::runtime::command_for("ffprobe");
    command
        .args(FFPROBE_ARGS)
        .arg(&*crate::subprocess::positional_path(path));
    let output =
        child_output(command).context("failed to execute ffprobe — is FFmpeg installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ffprobe exited with status {}: {}",
            output.status,
            stderr.trim()
        );
    }

    let probe: FfprobeOutput =
        serde_json::from_slice(&output.stdout).context("failed to parse ffprobe JSON output")?;

    Ok(probe)
}

pub fn parse_ffprobe_json(json: &[u8]) -> Result<FfprobeOutput> {
    serde_json::from_slice(json).context("failed to parse ffprobe JSON")
}

#[derive(Debug, Clone)]
pub struct VideoStreamInfo {
    pub stream_index: usize,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub codec_name: String,
    pub pix_fmt: String,
    pub bit_depth: u8,
    /// YUV matrix tag reported by ffprobe; `None` when the stream is untagged.
    pub color_space: Option<String>,
    /// Colour primaries tag reported by ffprobe; `None` when untagged.
    pub color_primaries: Option<String>,
    /// Container start offset in seconds (`format.start_time`), if finite.
    pub format_start_time: Option<f64>,
}

pub fn extract_metadata(
    probe: &FfprobeOutput,
    source_path: &Path,
) -> Result<(VideoStreamInfo, MediaMetadata)> {
    let video_stream = select_primary_video_stream(&probe.streams)
        .ok_or_else(|| anyhow!("no video stream found"))?;

    if is_interlaced(video_stream.field_order.as_deref()) {
        bail!(
            "interlaced content detected (field_order={}). \
             Deinterlace before processing.",
            video_stream.field_order.as_deref().unwrap_or("unknown")
        );
    }

    if is_hdr(video_stream.color_transfer.as_deref()) {
        bail!(
            "HDR content detected (color_transfer={}). \
             Only SDR content is supported.",
            video_stream.color_transfer.as_deref().unwrap_or("unknown")
        );
    }

    let width = video_stream
        .width
        .ok_or_else(|| anyhow!("video stream missing width"))?;
    let height = video_stream
        .height
        .ok_or_else(|| anyhow!("video stream missing height"))?;
    if width == 0 || height == 0 {
        bail!("video stream reports {width}x{height} pixels");
    }
    let (width, height) = if video_stream.is_quarter_turned() {
        (height, width)
    } else {
        (width, height)
    };

    // A stream can report r_frame_rate "0/0" next to a valid avg_frame_rate,
    // or a container timebase (e.g. 90000/1 in VFR MP4, 1000/1 in WebM/FLV).
    let r_frame_rate = video_stream.r_frame_rate.as_deref();
    let avg_frame_rate = video_stream.avg_frame_rate.as_deref();
    let fps = match select_frame_rate(r_frame_rate, avg_frame_rate)? {
        Some(fps) => fps,
        None => {
            let raw = r_frame_rate.or(avg_frame_rate).unwrap_or("0/0");
            warn!("could not determine frame rate (got {raw}), defaulting to 23.976");
            23.976
        }
    };

    let pix_fmt = video_stream
        .pix_fmt
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    let bit_depth = detect_bit_depth(&pix_fmt, video_stream.bits_per_raw_sample.as_deref());
    let codec_name = video_stream
        .codec_name
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    let format_start_time = probe
        .format
        .start_time
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite());

    let video_info = VideoStreamInfo {
        stream_index: video_stream.index,
        width,
        height,
        fps,
        codec_name,
        pix_fmt,
        bit_depth,
        color_space: video_stream
            .color_space
            .clone()
            .filter(|tag| tag != "unknown"),
        color_primaries: video_stream
            .color_primaries
            .clone()
            .filter(|tag| tag != "unknown"),
        format_start_time,
    };

    let mut audio_streams = Vec::new();
    let mut subtitle_streams = Vec::new();
    let mut attachment_streams = Vec::new();

    for stream in &probe.streams {
        let codec_type = stream.codec_type.as_deref().unwrap_or("");
        let info = StreamInfo {
            index: stream.index,
            codec_name: stream.codec_name.clone().unwrap_or_default(),
            codec_type: codec_type.to_string(),
            language: stream.tags.get("language").cloned(),
            title: stream.tags.get("title").cloned(),
            metadata: stream.tags.clone(),
        };

        match codec_type {
            "audio" => audio_streams.push(info),
            "subtitle" => subtitle_streams.push(info),
            "attachment" => attachment_streams.push(info),
            _ => {}
        }
    }

    let chapters: Vec<Chapter> = probe
        .chapters
        .iter()
        .map(|ch| Chapter {
            start_time: ch
                .start_time
                .as_deref()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0),
            end_time: ch
                .end_time
                .as_deref()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0),
            title: ch.tags.get("title").cloned(),
        })
        .collect();

    let global_metadata = probe.format.tags.clone();
    let container_format = probe
        .format
        .format_name
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    let metadata = MediaMetadata {
        source_path: source_path.to_path_buf(),
        audio_streams,
        subtitle_streams,
        attachment_streams,
        chapters,
        global_metadata,
        container_format,
    };

    Ok((video_info, metadata))
}

pub struct VideoInputNode;

impl VideoInputNode {
    pub fn new(_params: &HashMap<String, serde_json::Value>) -> Result<Self> {
        Ok(Self)
    }
}

impl Node for VideoInputNode {
    fn node_type(&self) -> &str {
        "video_input"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![PortDefinition {
            name: "path".to_string(),
            port_type: PortType::Path,
            required: true,
            default_value: None,
        }]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![
            PortDefinition {
                name: "metadata".to_string(),
                port_type: PortType::Metadata,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "source_path".to_string(),
                port_type: PortType::Path,
                required: true,
                default_value: None,
            },
        ]
    }

    fn execute(
        &mut self,
        inputs: &HashMap<String, PortData>,
        ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        let path = match inputs.get("path") {
            Some(PortData::Path(p)) => p.clone(),
            _ => bail!("missing or invalid 'path' input (expected Path)"),
        };

        ensure_regular_file(&path)?;

        debug!(path = %path.display(), "running ffprobe");
        let probe = run_ffprobe_unless_cancelled(&path, JOB_PROBE_TIMEOUT, &ctx.cancellation)?;
        let (_video_info, metadata) = extract_metadata(&probe, &path)?;

        debug!(
            stream_index = _video_info.stream_index,
            width = _video_info.width,
            height = _video_info.height,
            fps = _video_info.fps,
            codec = %_video_info.codec_name,
            pix_fmt = %_video_info.pix_fmt,
            bit_depth = _video_info.bit_depth,
            audio_streams = metadata.audio_streams.len(),
            subtitle_streams = metadata.subtitle_streams.len(),
            "video input probed"
        );

        let mut outputs = HashMap::new();
        outputs.insert("metadata".to_string(), PortData::Metadata(metadata));
        outputs.insert("source_path".to_string(), PortData::Path(path));
        Ok(outputs)
    }
}

/// Decodes video to raw RGB frames via FFmpeg subprocess, yielding one frame
/// at a time. Uses `rgb24` for 8-bit, `rgb48le` for 10-bit+. Drains stderr in
/// a background thread to prevent pipe deadlock. Kills FFmpeg on [`Drop`].
pub struct VideoDecoder {
    child: TrackedChild,
    width: u32,
    height: u32,
    bit_depth: u8,
    frame_size: usize,
    _stderr_thread: Option<thread::JoinHandle<()>>,
    pool: Arc<FramePool>,
    done: bool,
    #[allow(dead_code)]
    hwaccel: Option<String>,
}

/// swscale `in_color_matrix` for a source stream.
///
/// A matrix tag wins. Untagged streams are treated as BT.709 at any size;
/// without this, swscale assumes BT.601 for every untagged stream.
pub(crate) fn source_color_matrix(color_space: Option<&str>) -> &'static str {
    match color_space {
        Some("bt709") => "bt709",
        Some("bt470bg") => "bt470",
        Some("smpte170m") => "smpte170m",
        Some("smpte240m") => "smpte240m",
        Some("fcc") => "fcc",
        Some("bt2020nc" | "bt2020c") => "bt2020",
        _ => "bt709",
    }
}

/// swscale flags for the YUV -> RGB conversion of decoded and preview frames.
/// `accurate_rnd` and `full_chroma_int` match the encoder side and keep the
/// round trip within ±2 per channel on 4:2:0 sources (±3 with plain bicubic).
pub(crate) const RGB_DECODE_SCALE_FLAGS: &str = "bicubic+accurate_rnd+full_chroma_int";

/// Whether a source uses wide-gamut primaries. The decoder converts YUV to RGB
/// with the source matrix, but the output is tagged BT.709 without a primaries
/// conversion, so such sources come out visibly desaturated.
///
/// A BT.2020 matrix implies BT.2020 primaries even when the primaries tag is
/// missing; PQ/HLG BT.2020 sources are rejected as HDR before this point.
pub(crate) fn primaries_not_converted(
    color_space: Option<&str>,
    color_primaries: Option<&str>,
) -> bool {
    color_space.is_some_and(|matrix| matrix.starts_with("bt2020"))
        || color_primaries.is_some_and(|primaries| {
            // Wide gamuts only: BT.2020, XYZ (SMPTE 428) and DCI-P3 (431/432).
            // SD and other near-BT.709 primaries differ too little to warn about.
            matches!(primaries, "bt2020" | "smpte428" | "smpte431" | "smpte432")
        })
}

fn build_decoder_args(
    path: &Path,
    pix_fmt: &str,
    stream_index: usize,
    hwaccel: Option<&str>,
    color_matrix: &str,
    fps: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["-nostdin".to_string()];

    // FFmpeg requires -hwaccel before -i
    if let Some(accel) = hwaccel {
        if accel == "cuda" {
            args.extend(["-hwaccel".to_string(), "cuda".to_string()]);
        }
    }

    args.push("-i".to_string());
    args.push(path.to_string_lossy().into_owned());
    args.extend([
        "-map".to_string(),
        format!("0:{stream_index}"),
        // Convert to RGB explicitly so the source matrix is applied.
        "-vf".to_string(),
        format!("scale=in_color_matrix={color_matrix}:flags={RGB_DECODE_SCALE_FLAGS}"),
        "-f".to_string(),
        "rawvideo".to_string(),
        "-pix_fmt".to_string(),
        pix_fmt.to_string(),
        "-vsync".to_string(),
        "cfr".to_string(),
        "-r".to_string(),
        fps.to_string(),
        "-v".to_string(),
        "error".to_string(),
        "pipe:1".to_string(),
    ]);
    args
}

/// Decodes only the first frame of `path`, exactly as [`VideoDecoder`] would
/// (same matrix, RGB format and software decode), killing FFmpeg when it does
/// not finish within `timeout`.
pub(crate) fn decode_first_frame(
    path: &Path,
    info: &VideoStreamInfo,
    timeout: Duration,
) -> Result<Frame> {
    decode_first_frame_with(crate::runtime::command_for("ffmpeg"), path, info, timeout)
}

fn decode_first_frame_with(
    mut command: std::process::Command,
    path: &Path,
    info: &VideoStreamInfo,
    timeout: Duration,
) -> Result<Frame> {
    let (pix_fmt, bytes_per_pixel) = if info.bit_depth > 8 {
        ("rgb48le", 6usize)
    } else {
        ("rgb24", 3usize)
    };
    let frame_size = info.width as usize * info.height as usize * bytes_per_pixel;
    let color_matrix = source_color_matrix(info.color_space.as_deref());
    let fps = format_fps_rational(info.fps);
    let mut args = build_decoder_args(path, pix_fmt, info.stream_index, None, color_matrix, &fps);
    // Stop after one frame; the output target stays last.
    let output_index = args.len() - 1;
    args.splice(
        output_index..output_index,
        ["-frames:v".to_string(), "1".to_string()],
    );

    command.args(&args);
    let output = child_output_with_timeout(command, None, timeout)
        .context("failed to launch ffmpeg — is it installed?")?;
    output.check("ffmpeg frame decoder")?;
    let mut data = output.stdout;
    match data.len() {
        0 => bail!("ffmpeg decoded no frame from {}", path.display()),
        len if len < frame_size => {
            bail!("partial frame from ffmpeg ({len}/{frame_size} bytes)")
        }
        _ => data.truncate(frame_size),
    }
    Ok(Frame::CpuRgb {
        data,
        width: info.width,
        height: info.height,
        bit_depth: info.bit_depth.max(8),
    })
}

impl VideoDecoder {
    pub fn new(path: &Path, info: &VideoStreamInfo, hwaccel: Option<&str>) -> Result<Self> {
        let (pix_fmt, bytes_per_pixel) = if info.bit_depth > 8 {
            ("rgb48le", 6usize)
        } else {
            ("rgb24", 3usize)
        };
        let frame_size = info.width as usize * info.height as usize * bytes_per_pixel;

        let hwaccel = match hwaccel {
            Some("none") | Some("") | None => None,
            Some(other) => Some(other),
        };

        let color_matrix = source_color_matrix(info.color_space.as_deref());
        if primaries_not_converted(info.color_space.as_deref(), info.color_primaries.as_deref()) {
            warn!(
                path = %path.display(),
                color_space = info.color_space.as_deref().unwrap_or("unknown"),
                color_primaries = info.color_primaries.as_deref().unwrap_or("unknown"),
                "source colours are converted with the source matrix ({color_matrix}), but \
                 its primaries are not converted to BT.709; the BT.709-tagged output will \
                 look less saturated or shifted"
            );
        }
        let fps = format_fps_rational(info.fps);
        let decode_args = build_decoder_args(
            path,
            pix_fmt,
            info.stream_index,
            hwaccel,
            color_matrix,
            &fps,
        );

        if hwaccel == Some("cuda") {
            debug!("NVDEC hardware decode enabled (hwaccel=cuda)");
        }

        let mut command = crate::runtime::command_for("ffmpeg");
        command
            .args(&decode_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child =
            spawn_child(command).context("failed to launch ffmpeg — is it installed?")?;

        let stderr = child.stderr.take().expect("stderr should be piped");
        let stderr_thread = thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                match line {
                    Ok(line) if !line.is_empty() => {
                        debug!(target: "ffmpeg_stderr", "{}", line);
                    }
                    Err(e) => {
                        debug!(target: "ffmpeg_stderr", "read error: {}", e);
                        break;
                    }
                    _ => {}
                }
            }
        });

        Ok(Self {
            child,
            width: info.width,
            height: info.height,
            bit_depth: if info.bit_depth > 8 {
                info.bit_depth
            } else {
                8
            },
            frame_size,
            _stderr_thread: Some(stderr_thread),
            pool: FramePool::shared(),
            done: false,
            hwaccel: hwaccel.map(|s| s.to_string()),
        })
    }

    /// Takes frame buffers from `pool`, where downstream stages return them.
    pub fn set_frame_pool(&mut self, pool: Arc<FramePool>) {
        self.pool = pool;
    }

    fn read_frame(&mut self) -> Result<Option<Frame>> {
        let stdout = self
            .child
            .stdout
            .as_mut()
            .ok_or_else(|| anyhow!("ffmpeg stdout not available"))?;

        // The read loop fills the whole buffer or fails.
        let mut data = self.pool.take_u8(self.frame_size);
        let mut total_read = 0;
        while total_read < self.frame_size {
            match stdout.read(&mut data[total_read..]) {
                Ok(0) => {
                    if total_read == 0 {
                        self.pool.recycle_u8(data);
                        return Ok(None);
                    }
                    bail!(
                        "partial frame at EOF ({total_read}/{} bytes)",
                        self.frame_size
                    );
                }
                Ok(n) => {
                    total_read += n;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    continue;
                }
                Err(e) => {
                    return Err(e).context("failed to read frame from ffmpeg stdout");
                }
            }
        }

        Ok(Some(Frame::CpuRgb {
            data,
            width: self.width,
            height: self.height,
            bit_depth: self.bit_depth,
        }))
    }

    pub fn finish(&mut self) -> Result<()> {
        let status = self.child.wait().context("failed to wait for ffmpeg")?;
        if !status.success() {
            bail!("ffmpeg exited with status {}", status);
        }
        Ok(())
    }
}

impl Iterator for VideoDecoder {
    type Item = Result<Frame>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.read_frame() {
            Ok(Some(frame)) => Some(Ok(frame)),
            Ok(None) => {
                self.done = true;
                self.finish().err().map(Err)
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self._stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    #[cfg(unix)]
    fn fault_injected_decoder(script: &str) -> VideoDecoder {
        // Synthetic subprocess output exercises the raw-frame protocol without a codec.
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        let child = spawn_child(command).unwrap();
        VideoDecoder {
            child,
            width: 1,
            height: 1,
            bit_depth: 8,
            frame_size: 3,
            _stderr_thread: None,
            pool: FramePool::shared(),
            done: false,
            hwaccel: None,
        }
    }

    #[test]
    #[cfg(unix)]
    fn decoder_reports_failure_after_complete_frames() {
        let mut decoder = fault_injected_decoder("printf abc; exit 7");
        assert!(decoder.next().unwrap().is_ok());
        assert!(decoder
            .next()
            .unwrap()
            .err()
            .unwrap()
            .to_string()
            .contains("status"));
        assert!(decoder.next().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn decoder_rejects_partial_frame_even_on_successful_exit() {
        let mut decoder = fault_injected_decoder("printf ab");
        assert!(decoder
            .next()
            .unwrap()
            .err()
            .unwrap()
            .to_string()
            .contains("partial frame"));
        assert!(decoder.next().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn decoder_reads_frames_into_buffers_returned_to_its_pool() {
        let mut decoder = fault_injected_decoder("printf abcdef");
        let pool = FramePool::shared();
        let recycled = pool.seed_u8(3, 0);
        decoder.set_frame_pool(Arc::clone(&pool));

        let Some(Ok(Frame::CpuRgb { data, .. })) = decoder.next() else {
            panic!("expected a frame");
        };
        assert_eq!(data.as_ptr(), recycled);
        assert_eq!(data, b"abc");
        let Some(Ok(Frame::CpuRgb { data, .. })) = decoder.next() else {
            panic!("expected a second frame");
        };
        assert_eq!(data, b"def");
        assert!(decoder.next().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn decoder_accepts_clean_eof() {
        let mut decoder = fault_injected_decoder("printf abc");
        assert!(decoder.next().unwrap().is_ok());
        assert!(decoder.next().is_none());
        assert!(decoder.next().is_none());
    }

    fn one_pixel_info() -> VideoStreamInfo {
        VideoStreamInfo {
            stream_index: 0,
            width: 1,
            height: 1,
            fps: 1.0,
            codec_name: "png".to_string(),
            pix_fmt: "rgb24".to_string(),
            bit_depth: 8,
            color_space: None,
            color_primaries: None,
            format_start_time: None,
        }
    }

    #[cfg(unix)]
    fn sh_command(script: &str) -> std::process::Command {
        // Decoder arguments follow as ignored positional parameters.
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script, "ffmpeg"]);
        command
    }

    #[test]
    #[cfg(unix)]
    fn first_frame_decode_returns_one_rgb_frame() {
        let frame = decode_first_frame_with(
            sh_command("printf abc"),
            Path::new("frame.png"),
            &one_pixel_info(),
            Duration::from_secs(10),
        )
        .unwrap();
        let Frame::CpuRgb {
            data,
            width,
            height,
            bit_depth,
        } = frame
        else {
            panic!("expected an RGB frame");
        };
        assert_eq!(
            (data.as_slice(), width, height, bit_depth),
            (&b"abc"[..], 1, 1, 8)
        );
    }

    #[test]
    #[cfg(unix)]
    fn first_frame_decode_uses_the_job_decoder_arguments_for_one_frame() {
        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("args");
        let script = format!(
            "printf '%s\\n' \"$@\" > '{}'; printf abc",
            args_file.display()
        );
        decode_first_frame_with(
            sh_command(&script),
            Path::new("frame.png"),
            &one_pixel_info(),
            Duration::from_secs(10),
        )
        .unwrap();
        let args: Vec<String> = std::fs::read_to_string(&args_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let mut expected =
            build_decoder_args(Path::new("frame.png"), "rgb24", 0, None, "bt709", "1/1");
        expected.insert(expected.len() - 1, "-frames:v".to_string());
        expected.insert(expected.len() - 1, "1".to_string());
        assert_eq!(args, expected);
    }

    #[test]
    #[cfg(unix)]
    fn decoder_passes_chosen_frame_rate_as_output_option_with_cfr() {
        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("args");
        let script = format!(
            "printf '%s\\n' \"$@\" > '{}'; printf abc",
            args_file.display()
        );
        let mut info = one_pixel_info();
        info.fps = 24_000.0 / 1_001.0;

        decode_first_frame_with(
            sh_command(&script),
            Path::new("clip.mp4"),
            &info,
            Duration::from_secs(10),
        )
        .unwrap();

        let args: Vec<String> = std::fs::read_to_string(&args_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let i_idx = args.iter().position(|a| a == "-i").unwrap();
        let r_idx = args
            .iter()
            .position(|a| a == "-r")
            .unwrap_or_else(|| panic!("expected -r in decoder args: {args:?}"));
        assert!(
            r_idx > i_idx,
            "-r must be an output option after -i: {args:?}"
        );
        assert_eq!(args[r_idx + 1], "24000/1001");
        assert!(
            args.windows(2).any(|w| w[0] == "-vsync" && w[1] == "cfr"),
            "expected -vsync cfr in decoder args: {args:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn first_frame_decode_rejects_missing_or_partial_frames() {
        for (script, expected) in [
            ("exit 0", "no frame"),
            ("printf ab", "partial frame"),
            (
                "printf 'Invalid data found\\n' >&2; exit 1",
                "Invalid data found",
            ),
        ] {
            let message = decode_first_frame_with(
                sh_command(script),
                Path::new("frame.png"),
                &one_pixel_info(),
                Duration::from_secs(10),
            )
            .err()
            .expect("the decode should fail")
            .to_string();
            assert!(message.contains(expected), "{script}: {message}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn first_frame_decode_kills_a_hung_ffmpeg() {
        let start = std::time::Instant::now();
        let message = decode_first_frame_with(
            sh_command("exec sleep 30"),
            Path::new("frame.png"),
            &one_pixel_info(),
            Duration::from_millis(200),
        )
        .err()
        .expect("a hung decoder should fail")
        .to_string();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(message.contains("timed out"), "{message}");
    }

    const SAMPLE_FFPROBE_JSON: &str = r#"{
        "streams": [
            {
                "index": 0,
                "codec_name": "hevc",
                "codec_type": "video",
                "width": 1920,
                "height": 1080,
                "pix_fmt": "yuv420p",
                "r_frame_rate": "24000/1001",
                "avg_frame_rate": "24000/1001",
                "tags": {
                    "BPS": "2440323",
                    "DURATION": "00:23:40.044000000"
                },
                "disposition": {}
            },
            {
                "index": 1,
                "codec_name": "aac",
                "codec_type": "audio",
                "tags": {
                    "language": "jpn",
                    "title": "Japanese"
                },
                "disposition": {}
            },
            {
                "index": 2,
                "codec_name": "aac",
                "codec_type": "audio",
                "tags": {
                    "language": "chi",
                    "title": "Chinese"
                },
                "disposition": {}
            },
            {
                "index": 3,
                "codec_name": "subrip",
                "codec_type": "subtitle",
                "tags": {
                    "language": "chi",
                    "title": "Traditional Chinese"
                },
                "disposition": {}
            },
            {
                "index": 4,
                "codec_name": "subrip",
                "codec_type": "subtitle",
                "tags": {
                    "language": "chi",
                    "title": "Simplified Chinese"
                },
                "disposition": {}
            }
        ],
        "chapters": [
            {
                "start_time": "0.000000",
                "end_time": "89.964000",
                "tags": { "title": "Opening" }
            },
            {
                "start_time": "89.964000",
                "end_time": "1330.037000",
                "tags": { "title": "Episode" }
            }
        ],
        "format": {
            "format_name": "matroska,webm",
            "tags": {
                "encoder": "libebml v1.4.4 + libmatroska v1.7.1",
                "creation_time": "2023-10-07T08:01:20.000000Z"
            }
        }
    }"#;

    #[test]
    fn test_parse_ffprobe_json() {
        let probe = parse_ffprobe_json(SAMPLE_FFPROBE_JSON.as_bytes()).unwrap();
        assert_eq!(probe.streams.len(), 5);
        assert_eq!(probe.chapters.len(), 2);
        assert_eq!(probe.format.format_name.as_deref(), Some("matroska,webm"));
    }

    #[test]
    fn test_extract_metadata_basic() {
        let probe = parse_ffprobe_json(SAMPLE_FFPROBE_JSON.as_bytes()).unwrap();
        let path = test_mkv_path();
        let (video_info, metadata) = extract_metadata(&probe, &path).unwrap();

        assert_eq!(video_info.stream_index, 0);
        assert_eq!(video_info.width, 1920);
        assert_eq!(video_info.height, 1080);
        assert!((video_info.fps - 23.976).abs() < 0.01);
        assert_eq!(video_info.codec_name, "hevc");
        assert_eq!(video_info.pix_fmt, "yuv420p");
        assert_eq!(video_info.bit_depth, 8);

        assert_eq!(metadata.source_path, path);
        assert_eq!(metadata.audio_streams.len(), 2);
        assert_eq!(metadata.subtitle_streams.len(), 2);
        assert_eq!(metadata.attachment_streams.len(), 0);
        assert_eq!(metadata.chapters.len(), 2);
        assert_eq!(metadata.container_format, "matroska,webm");
    }

    #[test]
    fn test_extract_metadata_audio_details() {
        let probe = parse_ffprobe_json(SAMPLE_FFPROBE_JSON.as_bytes()).unwrap();
        let path = test_mkv_path();
        let (_, metadata) = extract_metadata(&probe, path.as_path()).unwrap();

        let audio0 = &metadata.audio_streams[0];
        assert_eq!(audio0.index, 1);
        assert_eq!(audio0.codec_name, "aac");
        assert_eq!(audio0.codec_type, "audio");
        assert_eq!(audio0.language.as_deref(), Some("jpn"));
        assert_eq!(audio0.title.as_deref(), Some("Japanese"));

        let audio1 = &metadata.audio_streams[1];
        assert_eq!(audio1.index, 2);
        assert_eq!(audio1.language.as_deref(), Some("chi"));
    }

    #[test]
    fn test_extract_metadata_chapters() {
        let probe = parse_ffprobe_json(SAMPLE_FFPROBE_JSON.as_bytes()).unwrap();
        let path = test_mkv_path();
        let (_, metadata) = extract_metadata(&probe, path.as_path()).unwrap();

        assert_eq!(metadata.chapters.len(), 2);
        assert!((metadata.chapters[0].start_time - 0.0).abs() < 0.001);
        assert!((metadata.chapters[0].end_time - 89.964).abs() < 0.001);
        assert_eq!(metadata.chapters[0].title.as_deref(), Some("Opening"));
        assert_eq!(metadata.chapters[1].title.as_deref(), Some("Episode"));
    }

    fn single_video_stream_probe(stream_fields: &str) -> FfprobeOutput {
        let json = format!(
            r#"{{
            "streams": [{{
                "index": 0,
                "codec_name": "h264",
                "codec_type": "video",
                "pix_fmt": "yuv420p",
                {stream_fields},
                "tags": {{}}, "disposition": {{}}
            }}],
            "chapters": [],
            "format": {{ "format_name": "matroska,webm", "tags": {{}} }}
        }}"#
        );
        parse_ffprobe_json(json.as_bytes()).unwrap()
    }

    #[test]
    fn test_zero_r_frame_rate_falls_back_to_avg_frame_rate() {
        let probe = single_video_stream_probe(
            r#""width": 1920, "height": 1080,
               "r_frame_rate": "0/0", "avg_frame_rate": "25/1""#,
        );
        let (video_info, _) = extract_metadata(&probe, &test_mkv_path()).unwrap();
        assert_eq!(video_info.fps, 25.0);
    }

    #[test]
    fn test_timebase_r_frame_rate_prefers_avg_frame_rate() {
        // VFR MP4 reports a 90 kHz timebase as r_frame_rate.
        let mp4_probe = single_video_stream_probe(
            r#""width": 1920, "height": 1080,
               "r_frame_rate": "90000/1", "avg_frame_rate": "24000/1001""#,
        );
        let (mp4_info, _) = extract_metadata(&mp4_probe, &test_mkv_path()).unwrap();
        assert!(
            (mp4_info.fps - 24_000.0 / 1_001.0).abs() < 1e-6,
            "got {}",
            mp4_info.fps
        );

        // VFR WebM/FLV reports a 1 kHz timebase as r_frame_rate.
        let webm_probe = single_video_stream_probe(
            r#""width": 1920, "height": 1080,
               "r_frame_rate": "1000/1", "avg_frame_rate": "30000/1001""#,
        );
        let (webm_info, _) = extract_metadata(&webm_probe, &test_mkv_path()).unwrap();
        assert!(
            (webm_info.fps - 30_000.0 / 1_001.0).abs() < 1e-6,
            "got {}",
            webm_info.fps
        );

        // Genuine high-frame-rate video (average >= 70) keeps r_frame_rate.
        let hfr_probe = single_video_stream_probe(
            r#""width": 1920, "height": 1080,
               "r_frame_rate": "240/1", "avg_frame_rate": "240/1""#,
        );
        let (hfr_info, _) = extract_metadata(&hfr_probe, &test_mkv_path()).unwrap();
        assert_eq!(hfr_info.fps, 240.0);

        // Moderate r_frame_rate (<= 210) keeps r_frame_rate.
        let moderate_probe = single_video_stream_probe(
            r#""width": 1920, "height": 1080,
               "r_frame_rate": "120/1", "avg_frame_rate": "60/1""#,
        );
        let (moderate_info, _) = extract_metadata(&moderate_probe, &test_mkv_path()).unwrap();
        assert_eq!(moderate_info.fps, 120.0);
    }

    #[test]
    fn test_high_r_frame_rate_prefers_clearly_lower_avg_and_rejects_timebase_without_avg() {
        // VFR / dropped-frame clip with r=342/1 and avg=15885000/134737 (~117.896 fps).
        let dropped_probe = single_video_stream_probe(
            r#""width": 1920, "height": 1080,
               "r_frame_rate": "342/1", "avg_frame_rate": "15885000/134737""#,
        );
        let (dropped_info, _) = extract_metadata(&dropped_probe, &test_mkv_path()).unwrap();
        let expected_avg = 15_885_000.0 / 134_737.0;
        assert!(
            (dropped_info.fps - expected_avg).abs() < 1e-6,
            "expected ~{expected_avg}, got {}",
            dropped_info.fps
        );

        // An r_frame_rate above the timebase threshold with no usable avg_frame_rate
        // could be a timebase or a real high frame rate, so it must be rejected
        // instead of guessing (guessing 23.976 for a 240 fps source drops ~90% of frames).
        for r_frame_rate in ["90000/1", "240/1"] {
            let probe = single_video_stream_probe(&format!(
                r#""width": 1920, "height": 1080,
                   "r_frame_rate": "{r_frame_rate}", "avg_frame_rate": "0/0""#
            ));
            let error = extract_metadata(&probe, &test_mkv_path())
                .err()
                .expect("a timebase-sized r_frame_rate without avg_frame_rate must be rejected");
            let message = error.to_string();
            assert!(message.contains(r_frame_rate), "{message}");
            assert!(message.contains("no average frame rate"), "{message}");
        }
    }

    #[test]
    fn test_missing_frame_rates_default_to_23_976() {
        let probe = single_video_stream_probe(
            r#""width": 1920, "height": 1080,
               "r_frame_rate": "0/0", "avg_frame_rate": "0/0""#,
        );
        let (video_info, _) = extract_metadata(&probe, &test_mkv_path()).unwrap();
        assert!(
            (video_info.fps - 23.976).abs() < 1e-6,
            "expected fallback 23.976, got {}",
            video_info.fps
        );
    }

    #[test]
    fn test_zero_sized_video_stream_is_rejected() {
        let probe =
            single_video_stream_probe(r#""width": 0, "height": 1080, "r_frame_rate": "25/1""#);
        let error = extract_metadata(&probe, &test_mkv_path())
            .err()
            .expect("a 0-pixel-wide stream must be rejected");
        assert!(error.to_string().contains("0x1080"), "{error:#}");
    }

    #[test]
    fn test_reject_interlaced() {
        let json = r#"{
            "streams": [{
                "index": 0,
                "codec_name": "h264",
                "codec_type": "video",
                "width": 1920, "height": 1080,
                "pix_fmt": "yuv420p",
                "r_frame_rate": "30000/1001",
                "field_order": "tt",
                "tags": {}, "disposition": {}
            }],
            "chapters": [],
            "format": { "format_name": "matroska,webm", "tags": {} }
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mkv_path();
        let result = extract_metadata(&probe, path.as_path());
        assert!(result.is_err());
        let err_msg = result.err().expect("should be Err").to_string();
        assert!(
            err_msg.contains("interlaced"),
            "error should mention interlaced: {err_msg}"
        );
    }

    #[test]
    fn test_reject_hdr_pq() {
        let json = r#"{
            "streams": [{
                "index": 0,
                "codec_name": "hevc",
                "codec_type": "video",
                "width": 3840, "height": 2160,
                "pix_fmt": "yuv420p10le",
                "r_frame_rate": "24000/1001",
                "color_transfer": "smpte2084",
                "bits_per_raw_sample": "10",
                "tags": {}, "disposition": {}
            }],
            "chapters": [],
            "format": { "format_name": "matroska,webm", "tags": {} }
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mkv_path();
        let result = extract_metadata(&probe, path.as_path());
        assert!(result.is_err());
        let err_msg = result.err().expect("should be Err").to_string();
        assert!(
            err_msg.contains("HDR"),
            "error should mention HDR: {err_msg}"
        );
    }

    #[test]
    fn test_reject_hdr_hlg() {
        let json = r#"{
            "streams": [{
                "index": 0,
                "codec_name": "hevc",
                "codec_type": "video",
                "width": 3840, "height": 2160,
                "pix_fmt": "yuv420p10le",
                "r_frame_rate": "24000/1001",
                "color_transfer": "arib-std-b67",
                "bits_per_raw_sample": "10",
                "tags": {}, "disposition": {}
            }],
            "chapters": [],
            "format": { "format_name": "matroska,webm", "tags": {} }
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mkv_path();
        let result = extract_metadata(&probe, path.as_path());
        assert!(result.is_err());
        let err_msg = result.err().expect("should be Err").to_string();
        assert!(
            err_msg.contains("HDR"),
            "error should mention HDR: {err_msg}"
        );
    }

    #[test]
    fn test_accept_progressive_sdr() {
        let json = r#"{
            "streams": [{
                "index": 0,
                "codec_name": "hevc",
                "codec_type": "video",
                "width": 1920, "height": 1080,
                "pix_fmt": "yuv420p",
                "r_frame_rate": "24000/1001",
                "field_order": "progressive",
                "color_transfer": "bt709",
                "tags": {}, "disposition": {}
            }],
            "chapters": [],
            "format": { "format_name": "matroska,webm", "tags": {} }
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mkv_path();
        let result = extract_metadata(&probe, path.as_path());
        assert!(result.is_ok());
    }

    #[test]
    fn test_detect_bit_depth_8bit() {
        assert_eq!(detect_bit_depth("yuv420p", None), 8);
        assert_eq!(detect_bit_depth("yuv420p", Some("8")), 8);
    }

    #[test]
    fn test_detect_bit_depth_10bit() {
        assert_eq!(detect_bit_depth("yuv420p10le", Some("10")), 10);
        assert_eq!(detect_bit_depth("yuv420p10le", None), 10);
    }

    #[test]
    fn test_detect_bit_depth_12bit() {
        assert_eq!(detect_bit_depth("yuv420p12le", Some("12")), 12);
    }

    #[test]
    fn test_parse_frame_rate() {
        let fps = parse_frame_rate("24000/1001").unwrap();
        assert!((fps - 23.976).abs() < 0.01);

        let fps = parse_frame_rate("30/1").unwrap();
        assert!((fps - 30.0).abs() < 0.001);

        assert!(parse_frame_rate("0/0").is_none());
    }

    #[test]
    fn test_is_interlaced() {
        assert!(is_interlaced(Some("tt")));
        assert!(is_interlaced(Some("bb")));
        assert!(is_interlaced(Some("tb")));
        assert!(is_interlaced(Some("bt")));
        assert!(!is_interlaced(Some("progressive")));
        assert!(!is_interlaced(None));
    }

    #[test]
    fn test_is_hdr() {
        assert!(is_hdr(Some("smpte2084")));
        assert!(is_hdr(Some("arib-std-b67")));
        assert!(!is_hdr(Some("bt709")));
        assert!(!is_hdr(None));
    }

    #[test]
    fn test_no_video_stream_error() {
        let json = r#"{
            "streams": [{
                "index": 0,
                "codec_name": "aac",
                "codec_type": "audio",
                "tags": {}, "disposition": {}
            }],
            "chapters": [],
            "format": { "format_name": "mp3", "tags": {} }
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mp3_path();
        let result = extract_metadata(&probe, path.as_path());
        assert!(result.is_err());
        assert!(result
            .err()
            .expect("should be Err")
            .to_string()
            .contains("no video stream"));
    }

    #[test]
    fn test_node_ports() {
        let node = VideoInputNode;
        assert_eq!(node.node_type(), "video_input");

        let inputs = node.input_ports();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].name, "path");
        assert_eq!(inputs[0].port_type, PortType::Path);
        assert!(inputs[0].required);

        let outputs = node.output_ports();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].name, "metadata");
        assert_eq!(outputs[0].port_type, PortType::Metadata);
        assert_eq!(outputs[1].name, "source_path");
        assert_eq!(outputs[1].port_type, PortType::Path);
    }

    #[test]
    fn test_node_execute_missing_path() {
        let mut node = VideoInputNode;
        let ctx = ExecutionContext::default();
        let inputs = HashMap::new();
        let result = node.execute(&inputs, &ctx);
        assert!(result.is_err());
    }

    #[test]
    fn test_node_execute_nonexistent_file() {
        let mut node = VideoInputNode;
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert(
            "path".to_string(),
            PortData::Path(PathBuf::from("/nonexistent/video.mkv")),
        );
        let result = node.execute(&inputs, &ctx);
        assert!(result.is_err());
        assert!(result
            .err()
            .expect("should be Err")
            .to_string()
            .contains("does not exist"));
    }

    #[test]
    fn test_10bit_source_metadata() {
        let json = r#"{
            "streams": [{
                "index": 0,
                "codec_name": "hevc",
                "codec_type": "video",
                "width": 1920, "height": 1080,
                "pix_fmt": "yuv420p10le",
                "r_frame_rate": "24000/1001",
                "bits_per_raw_sample": "10",
                "tags": {}, "disposition": {}
            }],
            "chapters": [],
            "format": { "format_name": "matroska,webm", "tags": {} }
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mkv_path();
        let (info, _) = extract_metadata(&probe, path.as_path()).unwrap();
        assert_eq!(info.stream_index, 0);
        assert_eq!(info.bit_depth, 10);
    }

    #[test]
    fn test_extract_metadata_prefers_non_attached_picture_video_stream() {
        let json = r#"{
            "streams": [
                {
                    "index": 0,
                    "codec_name": "mjpeg",
                    "codec_type": "video",
                    "width": 720,
                    "height": 576,
                    "pix_fmt": "yuvj420p",
                    "r_frame_rate": "0/0",
                    "avg_frame_rate": "0/0",
                    "tags": {},
                    "disposition": {"attached_pic": 1}
                },
                {
                    "index": 3,
                    "codec_name": "hevc",
                    "codec_type": "video",
                    "width": 1920,
                    "height": 1080,
                    "pix_fmt": "yuv420p10le",
                    "r_frame_rate": "24000/1001",
                    "avg_frame_rate": "24000/1001",
                    "bits_per_raw_sample": "10",
                    "tags": {},
                    "disposition": {"attached_pic": 0, "default": 1}
                }
            ],
            "chapters": [],
            "format": {"format_name": "matroska,webm", "tags": {}}
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mkv_path();
        let (info, _metadata) = extract_metadata(&probe, path.as_path()).unwrap();

        assert_eq!(info.stream_index, 3);
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert_eq!(info.codec_name, "hevc");
        assert_eq!(info.bit_depth, 10);
    }

    #[test]
    fn test_attachment_streams_collected() {
        let json = r#"{
            "streams": [
                {
                    "index": 0,
                    "codec_name": "hevc",
                    "codec_type": "video",
                    "width": 1920, "height": 1080,
                    "pix_fmt": "yuv420p",
                    "r_frame_rate": "24000/1001",
                    "tags": {}, "disposition": {}
                },
                {
                    "index": 1,
                    "codec_name": "ttf",
                    "codec_type": "attachment",
                    "tags": { "filename": "font.ttf" },
                    "disposition": {}
                }
            ],
            "chapters": [],
            "format": { "format_name": "matroska,webm", "tags": {} }
        }"#;

        let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
        let path = test_mkv_path();
        let (_, metadata) = extract_metadata(&probe, path.as_path()).unwrap();
        assert_eq!(metadata.attachment_streams.len(), 1);
        assert_eq!(metadata.attachment_streams[0].codec_name, "ttf");
        assert_eq!(metadata.attachment_streams[0].codec_type, "attachment");
    }

    #[test]
    #[ignore]
    fn test_ffprobe_real_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../1.mkv");
        assert!(path.exists(), "1.mkv not found at {}", path.display());

        let probe = run_ffprobe(&path).unwrap();
        let (info, metadata) = extract_metadata(&probe, &path).unwrap();

        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert!((info.fps - 23.976).abs() < 0.01);
        assert_eq!(info.codec_name, "hevc");
        assert_eq!(info.bit_depth, 8);

        assert!(!metadata.audio_streams.is_empty());
        assert!(!metadata.subtitle_streams.is_empty());
        println!("container: {}", metadata.container_format);
        println!("audio streams: {}", metadata.audio_streams.len());
        println!("subtitle streams: {}", metadata.subtitle_streams.len());
        println!("chapters: {}", metadata.chapters.len());
    }

    #[test]
    #[ignore]
    fn test_video_decoder_reads_frames() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../1.mkv");
        assert!(path.exists(), "1.mkv not found at {}", path.display());

        let probe = run_ffprobe(&path).unwrap();
        let (info, _) = extract_metadata(&probe, &path).unwrap();

        let mut decoder = VideoDecoder::new(&path, &info, None).unwrap();

        let mut count = 0;
        for frame_result in decoder.by_ref().take(5) {
            let frame = frame_result.unwrap();
            match frame {
                Frame::CpuRgb {
                    ref data,
                    width,
                    height,
                    bit_depth,
                } => {
                    assert_eq!(width, 1920);
                    assert_eq!(height, 1080);
                    assert_eq!(bit_depth, 8);
                    assert_eq!(data.len(), 1920 * 1080 * 3);
                    count += 1;
                }
                _ => panic!("expected CpuRgb frame"),
            }
        }
        assert_eq!(count, 5);
    }

    #[test]
    #[ignore]
    fn test_node_execute_real_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../1.mkv");
        assert!(path.exists(), "1.mkv not found at {}", path.display());

        let mut node = VideoInputNode;
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert("path".to_string(), PortData::Path(path.clone()));

        let outputs = node.execute(&inputs, &ctx).unwrap();
        assert!(outputs.contains_key("metadata"));
        assert!(outputs.contains_key("source_path"));

        match outputs.get("source_path") {
            Some(PortData::Path(p)) => assert_eq!(p, &path),
            _ => panic!("expected Path output"),
        }

        match outputs.get("metadata") {
            Some(PortData::Metadata(m)) => {
                assert!(!m.audio_streams.is_empty());
                assert_eq!(m.source_path, path);
            }
            _ => panic!("expected Metadata output"),
        }
    }

    #[test]
    fn test_decoder_args_no_hwaccel() {
        let path = test_mkv_path();
        let args = build_decoder_args(path.as_path(), "rgb24", 4, None, "bt709", "24000/1001");

        assert!(!args.contains(&"-hwaccel".to_string()));
        let i_idx = args.iter().position(|a| a == "-i").unwrap();
        let map_idx = args.iter().position(|a| a == "-map").unwrap();
        let r_idx = args.iter().position(|a| a == "-r").unwrap();
        assert_eq!(args[i_idx + 1], path.to_string_lossy());
        assert_eq!(args[map_idx + 1], "0:4");
        assert!(r_idx > i_idx, "-r must come after -i");
        assert_eq!(args[r_idx + 1], "24000/1001");
        assert!(args.contains(&"rawvideo".to_string()));
        assert!(args.contains(&"rgb24".to_string()));
        assert!(args.contains(&"pipe:1".to_string()));
    }

    #[test]
    fn test_decoder_args_cuda_hwaccel() {
        let path = test_mkv_path();
        let args = build_decoder_args(
            path.as_path(),
            "rgb48le",
            2,
            Some("cuda"),
            "bt709",
            "24000/1001",
        );

        let hwaccel_idx = args.iter().position(|a| a == "-hwaccel").unwrap();
        let i_idx = args.iter().position(|a| a == "-i").unwrap();
        let map_idx = args.iter().position(|a| a == "-map").unwrap();

        assert_eq!(args[hwaccel_idx + 1], "cuda");
        assert!(hwaccel_idx < i_idx, "-hwaccel must come before -i");
        assert_eq!(args[map_idx + 1], "0:2");
        assert!(args.contains(&"rgb48le".to_string()));
        assert!(args.contains(&"pipe:1".to_string()));
    }

    #[test]
    fn test_decoder_args_none_string_hwaccel() {
        let path = test_mkv_path();
        let args = build_decoder_args(
            path.as_path(),
            "rgb24",
            0,
            Some("none"),
            "bt709",
            "24000/1001",
        );

        assert!(!args.contains(&"-hwaccel".to_string()));
    }

    #[test]
    fn test_decoder_args_unknown_hwaccel_ignored() {
        let path = test_mkv_path();
        let args = build_decoder_args(
            path.as_path(),
            "rgb24",
            7,
            Some("vulkan"),
            "bt709",
            "24000/1001",
        );

        assert!(!args.contains(&"-hwaccel".to_string()));
        let map_idx = args.iter().position(|a| a == "-map").unwrap();
        assert_eq!(args[map_idx + 1], "0:7");
    }

    #[test]
    fn decoder_args_convert_to_rgb_with_the_given_matrix() {
        let path = test_mkv_path();
        let args = build_decoder_args(path.as_path(), "rgb24", 0, None, "bt601", "24000/1001");

        let i_idx = args.iter().position(|a| a == "-i").unwrap();
        let vf_idx = args.iter().position(|a| a == "-vf").unwrap();
        assert!(vf_idx > i_idx, "-vf must be an output option");
        assert_eq!(
            args[vf_idx + 1],
            "scale=in_color_matrix=bt601:flags=bicubic+accurate_rnd+full_chroma_int"
        );
    }

    #[test]
    fn source_color_matrix_follows_the_stream_tag() {
        for (tag, expected) in [
            ("bt709", "bt709"),
            ("bt470bg", "bt470"),
            ("smpte170m", "smpte170m"),
            ("smpte240m", "smpte240m"),
            ("fcc", "fcc"),
            ("bt2020nc", "bt2020"),
            ("bt2020c", "bt2020"),
        ] {
            assert_eq!(source_color_matrix(Some(tag)), expected, "{tag}");
        }
    }

    #[test]
    fn primaries_warning_covers_bt2020_matrices_and_wide_gamut_primaries() {
        // BT.2020 matrices (SDR; PQ/HLG are rejected earlier) imply BT.2020 primaries.
        assert!(primaries_not_converted(Some("bt2020nc"), None));
        assert!(primaries_not_converted(Some("bt2020c"), Some("bt2020")));
        for primaries in ["bt2020", "smpte428", "smpte431", "smpte432"] {
            assert!(
                primaries_not_converted(Some("bt709"), Some(primaries)),
                "{primaries}"
            );
        }

        // SD and other near-BT.709 gamuts shift colours only slightly, so common
        // DVD/SD sources must not warn.
        for primaries in [
            "bt470m",
            "bt470bg",
            "smpte170m",
            "smpte240m",
            "film",
            "jedec-p22",
            "ebu3213",
        ] {
            assert!(
                !primaries_not_converted(Some("smpte170m"), Some(primaries)),
                "{primaries}"
            );
        }

        // BT.709 or unknown primaries need no warning.
        assert!(!primaries_not_converted(Some("bt709"), Some("bt709")));
        assert!(!primaries_not_converted(None, None));
        assert!(!primaries_not_converted(Some("smpte170m"), None));
        assert!(!primaries_not_converted(Some("bt709"), Some("unknown")));
        assert!(!primaries_not_converted(None, Some("reserved")));
    }

    #[test]
    fn extract_metadata_reads_the_primaries_tag() {
        let json = br#"{
            "streams": [{
                "index": 0, "codec_type": "video", "codec_name": "hevc",
                "width": 3840, "height": 2160, "pix_fmt": "yuv420p10le",
                "r_frame_rate": "24/1", "color_space": "bt2020nc",
                "color_transfer": "bt709", "color_primaries": "bt2020"
            }],
            "chapters": [],
            "format": {"format_name": "matroska,webm"}
        }"#;
        let probe = parse_ffprobe_json(json).unwrap();
        let (info, _) = extract_metadata(&probe, Path::new("/tmp/test.mkv")).unwrap();
        assert_eq!(info.color_space.as_deref(), Some("bt2020nc"));
        assert_eq!(info.color_primaries.as_deref(), Some("bt2020"));

        let untagged = parse_ffprobe_json(SAMPLE_FFPROBE_JSON.as_bytes()).unwrap();
        let (info, _) = extract_metadata(&untagged, Path::new("/tmp/test.mkv")).unwrap();
        assert_eq!(info.color_primaries, None);
    }

    #[test]
    fn quarter_turn_rotation_swaps_the_decoded_dimensions() {
        // FFmpeg autorotates while decoding, so a portrait phone clip stored
        // as 1920x1080 with a display matrix arrives as 1080x1920 frames.
        for (rotation, expected) in [
            ("90", (1080, 1920)),
            ("-90", (1080, 1920)),
            ("270", (1080, 1920)),
            ("180", (1920, 1080)),
            ("0", (1920, 1080)),
        ] {
            let json = format!(
                r#"{{
                    "streams": [{{
                        "index": 0, "codec_type": "video", "codec_name": "h264",
                        "width": 1920, "height": 1080, "pix_fmt": "yuv420p",
                        "r_frame_rate": "30/1",
                        "side_data_list": [
                            {{"side_data_type": "Display Matrix", "rotation": {rotation}}}
                        ]
                    }}],
                    "format": {{"format_name": "mov,mp4"}}
                }}"#
            );
            let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
            let (info, _) = extract_metadata(&probe, Path::new("/tmp/clip.mp4")).unwrap();
            assert_eq!((info.width, info.height), expected, "rotation {rotation}");
        }
    }

    #[test]
    fn untagged_sources_are_treated_as_bt709_at_any_size() {
        assert_eq!(source_color_matrix(None), "bt709");
        assert_eq!(source_color_matrix(Some("unknown")), "bt709");
        assert_eq!(source_color_matrix(Some("reserved")), "bt709");
    }

    #[test]
    fn extract_metadata_reads_the_color_space_tag() {
        let json = br#"{
            "streams": [{
                "index": 0, "codec_type": "video", "codec_name": "hevc",
                "width": 1920, "height": 1080, "pix_fmt": "yuv420p",
                "r_frame_rate": "24/1", "color_space": "bt709"
            }],
            "chapters": [],
            "format": {"format_name": "matroska,webm"}
        }"#;
        let probe = parse_ffprobe_json(json).unwrap();
        let (info, _) = extract_metadata(&probe, Path::new("/tmp/test.mkv")).unwrap();
        assert_eq!(info.color_space.as_deref(), Some("bt709"));

        let untagged = parse_ffprobe_json(SAMPLE_FFPROBE_JSON.as_bytes()).unwrap();
        let (info, _) = extract_metadata(&untagged, Path::new("/tmp/test.mkv")).unwrap();
        assert_eq!(info.color_space, None);
    }

    #[test]
    fn extract_metadata_reads_format_start_time() {
        for (start_time_field, expected) in [
            (r#", "start_time": "5.000000""#, Some(5.0)),
            (r#", "start_time": "-0.025000""#, Some(-0.025)),
            (r#", "start_time": "0.000000""#, Some(0.0)),
            (r#", "start_time": "N/A""#, None),
            ("", None),
        ] {
            let json = format!(
                r#"{{
                    "streams": [{{
                        "index": 0, "codec_type": "video", "codec_name": "h264",
                        "width": 1920, "height": 1080, "pix_fmt": "yuv420p",
                        "r_frame_rate": "24/1"
                    }}],
                    "chapters": [],
                    "format": {{"format_name": "matroska,webm"{start_time_field}}}
                }}"#
            );
            let probe = parse_ffprobe_json(json.as_bytes()).unwrap();
            let (info, _) = extract_metadata(&probe, Path::new("/tmp/test.mkv")).unwrap();
            assert_eq!(info.format_start_time, expected, "{start_time_field}");
        }
    }

    pub(crate) const COLOR_QUADRANTS: [[u8; 3]; 4] =
        [[200, 30, 30], [30, 200, 30], [30, 30, 200], [128, 128, 128]];

    /// RGB24 frame split into four solid quadrants of [`COLOR_QUADRANTS`].
    pub(crate) fn quadrant_frame(width: usize, height: usize) -> Vec<u8> {
        let mut rgb = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            for x in 0..width {
                let quadrant = usize::from(y >= height / 2) * 2 + usize::from(x >= width / 2);
                rgb.extend_from_slice(&COLOR_QUADRANTS[quadrant]);
            }
        }
        rgb
    }

    /// Asserts each quadrant centre of an RGB24 frame matches [`COLOR_QUADRANTS`].
    pub(crate) fn assert_quadrant_colors(rgb: &[u8], width: usize, height: usize, label: &str) {
        for (quadrant, expected) in COLOR_QUADRANTS.iter().enumerate() {
            let x = width / 4 + (quadrant % 2) * width / 2;
            let y = height / 4 + (quadrant / 2) * height / 2;
            let offset = (y * width + x) * 3;
            let actual = &rgb[offset..offset + 3];
            let close = actual
                .iter()
                .zip(expected)
                .all(|(a, e)| (i16::from(*a) - i16::from(*e)).abs() <= 2);
            assert!(
                close,
                "{label}: quadrant {quadrant} decoded {actual:?}, expected {expected:?}"
            );
        }
    }

    /// 8-bit RGB samples of a decoded `CpuRgb` frame (16-bit samples are rounded down to 8 bits).
    pub(crate) fn rgb8_samples(frame: Frame) -> Vec<u8> {
        let Frame::CpuRgb {
            data, bit_depth, ..
        } = frame
        else {
            panic!("expected a CpuRgb frame");
        };
        if bit_depth > 8 {
            data.as_chunks::<2>()
                .0
                .iter()
                .map(|sample| {
                    let value = u32::from(u16::from_le_bytes(*sample));
                    ((value * 255 + 32_767) / 65_535) as u8
                })
                .collect()
        } else {
            data
        }
    }

    /// Losslessly encodes one quadrant frame converted with `matrix` in
    /// limited or full range, optionally tagged. An untagged clip carries no
    /// colour tags at all: FFmpeg 5+ stamps the `scale` output matrix on the
    /// frame and libx264 writes it to the VUI, so `setparams` clears it.
    fn write_quadrant_clip(
        path: &Path,
        width: usize,
        height: usize,
        matrix: &str,
        full_range: bool,
        tag: Option<&str>,
    ) {
        let range = if full_range { "full" } else { "limited" };
        let mut filter =
            format!("scale=out_color_matrix={matrix}:out_range={range},format=yuv444p");
        if tag.is_none() {
            filter.push_str(
                ",setparams=colorspace=unknown:color_primaries=unknown:color_trc=unknown",
            );
        }
        let mut command = crate::runtime::command_for("ffmpeg");
        command.args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24"]);
        command.args([
            "-s",
            &format!("{width}x{height}"),
            "-r",
            "1",
            "-i",
            "pipe:0",
        ]);
        command.args(["-vf", &filter, "-c:v", "libx264", "-qp", "0"]);
        if let Some(tag) = tag {
            command.args([
                "-colorspace",
                tag,
                "-color_primaries",
                tag,
                "-color_trc",
                tag,
            ]);
        }
        if full_range {
            command.args(["-color_range", "pc"]);
        }
        let mut child = command
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("ffmpeg should start");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&quadrant_frame(width, height))
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "ffmpeg failed to write {}",
            path.display()
        );
    }

    #[test]
    #[ignore = "requires ffmpeg with libx264"]
    fn first_frame_decode_matches_the_streaming_decoder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        write_quadrant_clip(&path, 1280, 720, "bt709", false, Some("bt709"));
        let info = extract_metadata(
            &run_ffprobe_within(&path, Duration::from_secs(30)).unwrap(),
            &path,
        )
        .unwrap()
        .0;
        let streamed = VideoDecoder::new(&path, &info, None)
            .unwrap()
            .next()
            .expect("one frame")
            .unwrap();
        let first = decode_first_frame(&path, &info, Duration::from_secs(30)).unwrap();
        assert_eq!(rgb8_samples(first), rgb8_samples(streamed));
    }

    #[test]
    #[ignore = "requires ffmpeg with libx264"]
    fn decoder_recovers_source_rgb_for_tagged_and_untagged_matrices() {
        let dir = tempfile::tempdir().unwrap();
        for (name, width, height, matrix, full_range, tag) in [
            ("untagged-hd-bt709", 1280, 720, "bt709", false, None),
            ("untagged-sd-bt709", 720, 480, "bt709", false, None),
            (
                "tagged-sd-bt601",
                720,
                480,
                "smpte170m",
                false,
                Some("smpte170m"),
            ),
            ("tagged-hd-bt709", 1280, 720, "bt709", false, Some("bt709")),
            // Range is taken from the stream, not assumed limited.
            (
                "tagged-hd-bt709-full",
                1280,
                720,
                "bt709",
                true,
                Some("bt709"),
            ),
        ] {
            let path = dir.path().join(format!("{name}.mkv"));
            write_quadrant_clip(&path, width, height, matrix, full_range, tag);
            let probe = run_ffprobe(&path).unwrap();
            let (info, _) = extract_metadata(&probe, &path).unwrap();
            // The fixture must really be (un)tagged under every FFmpeg version.
            assert_eq!(info.color_space.as_deref(), tag, "{name}");
            let frame = VideoDecoder::new(&path, &info, None)
                .unwrap()
                .next()
                .expect("one frame")
                .unwrap();
            assert_quadrant_colors(&rgb8_samples(frame), width, height, name);
        }
    }

    #[test]
    #[ignore = "requires ffmpeg with libx264"]
    fn rotated_sources_decode_upright_frames_of_the_rotated_size() {
        // Given: a 64x32 clip whose display matrix turns it a quarter turn.
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.mp4");
        let rotated = dir.path().join("rotated.mp4");
        let ffmpeg = |args: &[&std::ffi::OsStr]| {
            let status = crate::runtime::command_for("ffmpeg")
                .args(["-v", "error", "-nostdin", "-y"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        };
        ffmpeg(&[
            "-f".as_ref(),
            "lavfi".as_ref(),
            "-i".as_ref(),
            "testsrc=s=64x32:d=1".as_ref(),
            "-c:v".as_ref(),
            "libx264".as_ref(),
            plain.as_os_str(),
        ]);
        ffmpeg(&[
            "-display_rotation".as_ref(),
            "90".as_ref(),
            "-i".as_ref(),
            plain.as_os_str(),
            "-c".as_ref(),
            "copy".as_ref(),
            rotated.as_os_str(),
        ]);

        // When: it is probed and decoded as a pipeline would.
        let (info, _) = extract_metadata(&run_ffprobe(&rotated).unwrap(), &rotated).unwrap();
        let frame = VideoDecoder::new(&rotated, &info, None)
            .unwrap()
            .next()
            .expect("one frame")
            .unwrap();
        let first = decode_first_frame(&rotated, &info, Duration::from_secs(30)).unwrap();

        // Then: frames are labelled 32x64 and hold the upright picture, i.e.
        // the stored 64x32 picture turned a quarter turn counterclockwise.
        assert_eq!((info.width, info.height), (32, 64));
        assert!(matches!(
            first,
            Frame::CpuRgb {
                width: 32,
                height: 64,
                ..
            }
        ));
        let upright = rgb8_samples(frame);
        let mut stored_args = build_decoder_args(
            &rotated,
            "rgb24",
            info.stream_index,
            None,
            "bt709",
            &format_fps_rational(info.fps),
        );
        stored_args.insert(1, "-noautorotate".to_string());
        let stored = crate::runtime::command_for("ffmpeg")
            .args(&stored_args)
            .output()
            .unwrap()
            .stdout;
        let (stored_width, upright_width) = (64, 32);
        let mut total_difference = 0_u64;
        for y in 0..64 {
            for x in 0..32 {
                for channel in 0..3 {
                    let up = upright[(y * upright_width + x) * 3 + channel];
                    let st = stored[(x * stored_width + (stored_width - 1 - y)) * 3 + channel];
                    total_difference += u64::from(up.abs_diff(st));
                }
            }
        }
        let mean_difference = total_difference as f64 / (64 * 32 * 3) as f64;
        assert!(mean_difference < 2.0, "mean difference {mean_difference}");
    }

    fn test_mkv_path() -> PathBuf {
        std::env::temp_dir().join("test.mkv")
    }

    fn test_mp3_path() -> PathBuf {
        std::env::temp_dir().join("test.mp3")
    }

    #[cfg(unix)]
    fn make_fifo(dir: &Path) -> PathBuf {
        let fifo = dir.join("input.mkv");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo only reads the NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        fifo
    }

    #[cfg(unix)]
    #[test]
    fn video_input_rejects_a_fifo_or_directory_without_probing_it() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = make_fifo(temp.path());
        for path in [fifo, temp.path().to_path_buf()] {
            let inputs = HashMap::from([("path".to_string(), PortData::Path(path.clone()))]);
            let err = VideoInputNode::new(&HashMap::new())
                .unwrap()
                .execute(&inputs, &ExecutionContext::default())
                .err()
                .expect("a special file must be rejected");
            assert!(
                err.to_string().contains("not a regular file"),
                "{}: {err:#}",
                path.display()
            );
        }

        let missing = temp.path().join("missing.mkv");
        let err = ensure_regular_file(&missing).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err:#}");
    }

    #[test]
    fn cancelled_probe_starts_no_ffprobe() {
        let (_cancel, rx) = tokio::sync::watch::channel(true);
        let err = run_ffprobe_unless_cancelled(
            Path::new("unused.mkv"),
            Duration::from_secs(5),
            &Some(rx),
        )
        .unwrap_err();
        assert!(crate::node::is_cancellation(&err), "{err:#}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires ffprobe"]
    fn probe_blocked_on_a_fifo_is_killed_when_the_job_is_cancelled() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = make_fifo(temp.path());
        let (cancel, rx) = tokio::sync::watch::channel(false);
        let (done, result) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        thread::spawn(move || {
            // FFprobe blocks opening a FIFO that has no writer.
            let _ = done.send(run_ffprobe_unless_cancelled(
                &fifo,
                Duration::from_secs(60),
                &Some(rx),
            ));
        });
        thread::sleep(Duration::from_millis(300));
        cancel.send(true).unwrap();
        let err = result
            .recv_timeout(Duration::from_secs(10))
            .expect("the probe must stop on cancel")
            .unwrap_err();
        assert!(crate::node::is_cancellation(&err), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
