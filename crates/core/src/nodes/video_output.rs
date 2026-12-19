//! VideoOutput node: FFmpeg encode with full stream mux from source file.
//!
//! Launches an FFmpeg encode subprocess that receives raw RGB frames via stdin
//! pipe, converts them with swscale (`scale` with the BT.709 matrix in limited
//! range, then `format` and `setparams` tags), and muxes the encoded video with
//! ALL original non-video streams (audio, subtitle, attachment, chapter) from
//! the source file.
//!
//! Matroska outputs are muxed in two steps: FFmpeg writes the encoded video to
//! a hidden file beside the output, then mkvmerge adds the source's other
//! streams. When FFmpeg copies them itself, its scheduler reads the source far
//! ahead of the slow piped video whenever a copied stream has no packet for a
//! while (font attachments never have any, subtitles pause between lines,
//! shorter audio tracks end early), so whole audio tracks can land before the
//! first video frame. Other containers keep the single FFmpeg pass.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tempfile::TempPath;
use tracing::{debug, info, warn};

use crate::frame_pool::FramePool;
use crate::node::{ExecutionContext, Node, PortDefinition, StagedOutputHook};
use crate::nodes::resize::ResizeAlgorithm;
use crate::streaming_executor::{FrameSink, SinkFinish};
use crate::subprocess::{
    child_output, child_output_with_timeout, describe_stderr, positional_path,
    read_to_end_on_thread, spawn_child, wait_or_kill, wait_unless, StderrTail, TrackedChild,
    STDERR_TAIL_BYTES,
};
use crate::types::{Frame, PortData, PortType};

/// Test frame for the NVENC probe. NVENC enforces a minimum frame size (an
/// A40 rejects anything below 144x144 with "Frame dimensions are less than
/// the minimum supported value"), so the probe must not use a tiny frame.
const NVENC_PROBE_SIZE: &str = "256x256";
/// Longest an NVENC probe may run before it is killed and reported as failed.
const NVENC_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest `mkvmerge --identify` may take on the source (it may sit on slow
/// network storage).
const MKVMERGE_IDENTIFY_TIMEOUT: Duration = Duration::from_secs(120);
/// The random part of a staged output name.
pub(crate) const STAGED_RANDOM_LEN: usize = 6;
/// The longest file name, in bytes, on ext4, btrfs and XFS. NTFS allows 255
/// UTF-16 units, which a 255-byte UTF-8 name never exceeds.
const FILE_NAME_MAX: usize = 255;

/// The output stem as written into a staged name
/// `.<stem>[.<owner>].<random>.videnoa-<role>[.<ext>]`, shortened at a
/// character boundary so that the whole name fits in [`FILE_NAME_MAX`] bytes.
/// The restart sweep recomputes it from the name's role and extension.
pub(crate) fn staged_stem<'a>(
    stem: &'a str,
    owner: Option<&str>,
    role: &str,
    extension: &str,
) -> &'a str {
    let owner_len = owner.map_or(0, |owner| owner.len() + 1);
    let extension_len = if extension.is_empty() {
        0
    } else {
        extension.len() + 1
    };
    let fixed = 2 + owner_len + STAGED_RANDOM_LEN + ".videnoa-".len() + role.len() + extension_len;
    let mut end = FILE_NAME_MAX.saturating_sub(fixed).min(stem.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    &stem[..end]
}

/// The encoder settings an NVENC probe exercises.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NvencProbeKey {
    codec: String,
    pixel_format: String,
    preset: String,
    profile: &'static str,
}

/// NVENC configurations that passed their probe in this process; the GPU and
/// FFmpeg do not change while it runs.
fn probed_nvenc_configs() -> &'static Mutex<HashSet<NvencProbeKey>> {
    static PROBED: OnceLock<Mutex<HashSet<NvencProbeKey>>> = OnceLock::new();
    PROBED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// One spatial resample applied by FFmpeg before pixel-format conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputScale {
    pub width: u32,
    pub height: u32,
    pub algorithm: ResizeAlgorithm,
}

/// swscale options converting RGB to BT.709 limited-range YUV.
pub(crate) const BT709_LIMITED_OUTPUT: &str = "out_color_matrix=bt709:out_range=limited";
/// `setparams` filter tagging frames as BT.709 limited range.
pub(crate) const BT709_LIMITED_TAGS: &str =
    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=limited";

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// Path to the original source file (for non-video stream muxing).
    pub source_path: PathBuf,
    /// Path to the output file.
    pub output_path: PathBuf,
    /// Video codec (e.g. "libx265").
    pub codec: String,
    /// Constant Rate Factor.
    pub crf: i64,
    /// Output pixel format (e.g. "yuv420p10le").
    pub pixel_format: String,
    /// Width of the raw frames written to the FFmpeg pipe.
    pub width: u32,
    /// Height of the raw frames written to the FFmpeg pipe.
    pub height: u32,
    /// Frame rate as rational string (e.g. "24000/1001").
    pub fps: String,
    /// Input bit depth (8 or 10+). Determines rawvideo pix_fmt (rgb24 vs rgb48le).
    pub bit_depth: u8,
    /// Constant quality for NVENC (used instead of CRF). Default: 20.
    pub cq_value: Option<i64>,
    /// NVENC preset (p1-p7). Default: "p4".
    pub nvenc_preset: Option<String>,
    /// Software encoder preset (e.g. "medium", "slow", "veryslow" for x265/x264).
    pub x265_preset: Option<String>,
    /// Resamples applied in order to the piped frames before encoding.
    pub output_scales: Vec<OutputScale>,
    /// The job whose staged files these are. It is part of their names, so a
    /// restart removes only the files of the jobs it interrupted.
    pub staging_owner: Option<String>,
    /// Optional hook to durably register staged output paths before/as
    /// temporary staged files are created on disk.
    pub staged_output_hook: Option<StagedOutputHook>,
    /// Container start offset in seconds (`format.start_time` from ffprobe),
    /// used to align re-encoded video with copied Matroska tracks in mkvmerge.
    pub source_start_time: Option<f64>,
}

impl EncoderConfig {
    /// Final encoded resolution after all output scales.
    pub fn output_dimensions(&self) -> (u32, u32) {
        self.output_scales
            .last()
            .map_or((self.width, self.height), |scale| {
                (scale.width, scale.height)
            })
    }

    fn is_nvenc(&self) -> bool {
        self.codec == "hevc_nvenc" || self.codec == "h264_nvenc"
    }

    fn output_is_matroska(&self) -> bool {
        self.output_path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("mkv") || extension.eq_ignore_ascii_case("mka")
            })
    }

    /// Fails if the output names the source file, by any path. Writing the
    /// result over the source would destroy the only original copy.
    pub fn ensure_output_is_not_source(&self) -> Result<()> {
        // An error means one of them does not exist yet, so they differ.
        if same_file::is_same_file(&self.source_path, &self.output_path).unwrap_or(false) {
            bail!(
                "output {} is the source file; choose a different output path",
                self.output_path.display()
            );
        }
        Ok(())
    }

    /// Reserves a new hidden file beside the output, named after it, e.g.
    /// `.Episode.a1B2c3.videnoa-video.mkv`. The random part keeps concurrent
    /// encodes (and `x.mkv` next to `x.mka`) apart; the file is removed when
    /// the returned path is dropped.
    fn reserve_temp_beside_output(&self, role: &str, extension: &str) -> Result<TempPath> {
        if let Some(hook) = &self.staged_output_hook {
            hook.record(&self.output_path)?;
        }
        let full_stem = self
            .output_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = staged_stem(&full_stem, self.staging_owner.as_deref(), role, extension);
        let dir = match self.output_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let prefix = match &self.staging_owner {
            Some(owner) => format!(".{stem}.{owner}."),
            None => format!(".{stem}."),
        };
        let suffix = if extension.is_empty() {
            format!(".videnoa-{role}")
        } else {
            format!(".videnoa-{role}.{extension}")
        };
        let mut builder = tempfile::Builder::new();
        builder
            .prefix(&prefix)
            .suffix(&suffix)
            .rand_bytes(STAGED_RANDOM_LEN);
        // The mux file becomes the output: give it the umask-based mode of
        // any new file rather than a temp file's owner-only one.
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
        let file = builder
            .tempfile_in(dir)
            .with_context(|| format!("failed to create a temporary file in {}", dir.display()))?;
        if let Some(hook) = &self.staged_output_hook {
            hook.record(file.path())?;
        }
        Ok(file.into_temp_path())
    }

    /// mkvmerge arguments that write `merged` from the encoded `video_only`
    /// file followed by every non-video stream, chapter, tag and attachment
    /// of the source. Global tags come from the source only; mkvmerge writes
    /// the track statistics.
    pub fn build_mkvmerge_args(&self, video_only: &Path, merged: &Path) -> Vec<String> {
        let sync_offset_ms = self
            .source_start_time
            .and_then(start_time_seconds_to_ms)
            .unwrap_or(0);
        self.build_mkvmerge_args_with_sync(video_only, merged, sync_offset_ms)
    }

    fn build_mkvmerge_args_with_sync(
        &self,
        video_only: &Path,
        merged: &Path,
        sync_offset_ms: i64,
    ) -> Vec<String> {
        let mut args = vec![
            "--quiet".into(),
            "--output".into(),
            merged.to_string_lossy().into_owned(),
            "--no-global-tags".into(),
            "--default-track-flag".into(),
            "0:yes".into(),
        ];
        if sync_offset_ms > 0 {
            args.extend(["--sync".into(), format!("0:{sync_offset_ms}")]);
        }
        args.push(positional_path(video_only).to_string_lossy().into_owned());
        args.push("--no-video".into());
        if sync_offset_ms < 0 {
            // Shift copied tracks forward instead of shifting video negatively,
            // which would drop leading frames from the re-encoded video.
            args.extend(["--sync".into(), format!("-1:{}", -sync_offset_ms)]);
        }
        args.push(
            positional_path(&self.source_path)
                .to_string_lossy()
                .into_owned(),
        );
        args
    }

    fn nvenc_profile(&self) -> &'static str {
        if self.codec == "h264_nvenc" {
            "high"
        } else if self.pixel_format.contains("10") || self.pixel_format == "p010le" {
            "main10"
        } else {
            "main"
        }
    }

    fn nvenc_probe_error(&self, details: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "NVENC probe failed for requested codec '{}'; software fallback was not applied: {}",
            self.codec,
            details.trim()
        )
    }

    /// Confirms the NVENC encoder can open with this configuration before a
    /// job streams frames into it.
    fn probe_nvenc(&self) -> Result<()> {
        self.probe_nvenc_with(|| crate::runtime::command_for("ffmpeg"))
    }

    /// Runs the probe from `command` unless the same NVENC configuration
    /// already passed in this process. Failures are not memoised so a later
    /// job reports a fresh cause (the GPU may have been busy or recovered).
    fn probe_nvenc_with(&self, command: impl FnOnce() -> Command) -> Result<()> {
        if !self.is_nvenc() {
            return Ok(());
        }
        let key = self.nvenc_probe_key();
        let mut probed = probed_nvenc_configs()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if probed.contains(&key) {
            debug!(codec = %self.codec, "NVENC probe already passed for this configuration");
            return Ok(());
        }
        self.run_nvenc_probe(command())?;
        probed.insert(key);
        Ok(())
    }

    fn nvenc_probe_key(&self) -> NvencProbeKey {
        NvencProbeKey {
            codec: self.codec.clone(),
            pixel_format: self.pixel_format.clone(),
            preset: self.nvenc_preset.as_deref().unwrap_or("p4").to_string(),
            profile: self.nvenc_profile(),
        }
    }

    fn run_nvenc_probe(&self, command: Command) -> Result<()> {
        self.run_nvenc_probe_with_timeout(command, NVENC_PROBE_TIMEOUT)
    }

    fn run_nvenc_probe_with_timeout(&self, mut command: Command, timeout: Duration) -> Result<()> {
        let cq = self.cq_value.unwrap_or(20).to_string();
        command
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=size={NVENC_PROBE_SIZE}:rate=1:color=black"),
                "-frames:v",
                "1",
                "-c:v",
                &self.codec,
                "-rc",
                "vbr",
                "-cq",
                &cq,
                "-preset",
                self.nvenc_preset.as_deref().unwrap_or("p4"),
                "-profile:v",
                self.nvenc_profile(),
                "-b:v",
                "0",
                "-pix_fmt",
                &self.pixel_format,
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = spawn_child(command).map_err(|error| {
            self.nvenc_probe_error(&format!("failed to execute FFmpeg probe: {error}"))
        })?;
        let stderr = child.stderr.take().expect("stderr should be piped");
        let mut stderr_tail = StderrTail::spawn(stderr, |line| {
            debug!(target: "ffmpeg_nvenc_probe_stderr", "{line}");
        })
        .map_err(|error| {
            self.nvenc_probe_error(&format!("failed to read FFmpeg probe output: {error}"))
        })?;

        let status = wait_or_kill(&mut child, timeout).map_err(|error| {
            self.nvenc_probe_error(&format!("failed to wait for FFmpeg probe: {error}"))
        })?;
        let stderr = describe_stderr(&stderr_tail.join());
        match status {
            Some(status) if status.success() => Ok(()),
            Some(status) => {
                Err(self.nvenc_probe_error(&format!("FFmpeg exited with {status}; {stderr}")))
            }
            None => Err(self.nvenc_probe_error(&format!(
                "FFmpeg probe did not finish within {}s and was killed; {stderr}",
                timeout.as_secs(),
            ))),
        }
    }

    /// Arguments for one FFmpeg pass that encodes the piped frames and copies
    /// the source's non-video streams into the output.
    pub fn build_ffmpeg_args(&self) -> Vec<String> {
        self.ffmpeg_args(&self.output_path, true)
    }

    /// [`Self::build_ffmpeg_args`] writing to `staged` instead, which is
    /// moved over the output once the encode has finished.
    fn build_staged_ffmpeg_args(&self, staged: &Path) -> Vec<String> {
        self.ffmpeg_args(staged, true)
    }

    /// Arguments that encode only the piped frames into `video_only`, for
    /// mkvmerge to finish.
    pub fn build_video_only_ffmpeg_args(&self, video_only: &Path) -> Vec<String> {
        self.ffmpeg_args(video_only, false)
    }

    /// Encodes into `target`, also copying the source's other streams when
    /// `copy_source_streams` is set.
    fn ffmpeg_args(&self, target: &Path, copy_source_streams: bool) -> Vec<String> {
        let input_pix_fmt = if self.bit_depth > 8 {
            "rgb48le"
        } else {
            "rgb24"
        };

        let size = format!("{}x{}", self.width, self.height);

        // The final swscale pass resamples (if requested) and converts RGB to the
        // output YUV format with the BT.709 matrix in limited range; `setparams`
        // then tags the stream to match. swscale's default matrix is BT.601, so
        // the matrix must be explicit. Earlier resizes stay in the RGB pipe format
        // so that only the final pass converts.
        let mut scale_filters: Vec<String> = self
            .output_scales
            .iter()
            .map(|scale| {
                format!(
                    "scale={}:{}:flags={}+accurate_rnd+full_chroma_int",
                    scale.width,
                    scale.height,
                    scale.algorithm.ffmpeg_flag()
                )
            })
            .collect();
        if scale_filters.is_empty() {
            scale_filters.push("scale=flags=bicubic".to_string());
        }
        let color_conversion = format!(
            "{}:{BT709_LIMITED_OUTPUT}",
            scale_filters.pop().expect("at least one scale filter")
        );
        let rgb_resizes: String = scale_filters
            .iter()
            .map(|filter| format!("{filter},format={input_pix_fmt},"))
            .collect();
        let vf_filter = format!(
            "{rgb_resizes}{color_conversion},format={pf},{BT709_LIMITED_TAGS},setsar=1",
            pf = self.pixel_format,
        );

        let is_nvenc = self.is_nvenc();

        let mut args: Vec<String> = vec![
            "-nostdin".into(),
            "-y".into(),
            // Progress records end in `\r`, never `\n`, so they would pile up
            // as one ever-growing line in the stderr tail.
            "-nostats".into(),
            "-f".into(),
            "rawvideo".into(),
            "-pix_fmt".into(),
            input_pix_fmt.into(),
            "-s".into(),
            size,
            "-r".into(),
            self.fps.clone(),
            "-i".into(),
            "pipe:0".into(),
        ];
        if copy_source_streams {
            args.extend(["-i".into(), self.source_path.to_string_lossy().into_owned()]);
        }
        args.extend(["-map".into(), "0:v:0".into()]);
        if copy_source_streams {
            args.extend(["-map".into(), "1".into(), "-map".into(), "-1:v".into()]);
        }
        args.extend(["-c:v".into(), self.codec.clone()]);

        if is_nvenc {
            let cq = self.cq_value.unwrap_or(20);
            let preset = self.nvenc_preset.as_deref().unwrap_or("p4");
            args.extend([
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                cq.to_string(),
                "-preset".into(),
                preset.into(),
                "-profile:v".into(),
                self.nvenc_profile().into(),
                "-b:v".into(),
                "0".into(),
            ]);
        } else {
            args.extend(["-crf".into(), self.crf.to_string()]);
            if let Some(ref preset) = self.x265_preset {
                args.extend(["-preset".into(), preset.clone()]);
            }
        }

        args.extend([
            "-pix_fmt".into(),
            self.pixel_format.clone(),
            "-vf".into(),
            vf_filter,
        ]);
        if copy_source_streams {
            args.extend([
                "-c:a".into(),
                "copy".into(),
                "-c:s".into(),
                "copy".into(),
                "-c:t".into(),
                "copy".into(),
                "-map_metadata".into(),
                "1".into(),
                "-map_chapters".into(),
                "1".into(),
                "-disposition:v:0".into(),
                "default".into(),
                "-copy_unknown".into(),
            ]);
        }

        if self.codec == "libx265" && self.pixel_format.contains("10") {
            args.push("-x265-params".into());
            args.push("profile=main10".into());
        }

        if !copy_source_streams {
            args.push(positional_path(target).to_string_lossy().into_owned());
            return args;
        }

        if self.output_is_matroska() {
            args.extend(["-default_mode".into(), "passthrough".into()]);
        }

        args.push(positional_path(target).to_string_lossy().into_owned());

        args
    }

    pub fn frame_size(&self) -> usize {
        let bytes_per_pixel: usize = if self.bit_depth > 8 { 6 } else { 3 };
        self.width as usize * self.height as usize * bytes_per_pixel
    }
}

/// FFmpeg encode subprocess. Accepts raw RGB frames via stdin pipe, drains
/// stderr in a background thread, kills FFmpeg on [`Drop`].
pub struct VideoEncoder {
    child: TrackedChild,
    stdin: Option<ChildStdin>,
    stderr: StderrTail,
    frame_size: usize,
    /// Pipe bit depth; RGB frames of another depth are converted before writing.
    bit_depth: u8,
    config: EncoderConfig,
    /// How the output is still to be published; [`MuxPlan::Done`] once it is.
    mux: MuxPlan,
    /// Receives written frames so upstream stages can reuse their buffers.
    pool: Arc<FramePool>,
}

/// How the encoded video is combined with the source's other streams and
/// published. The output path is only written once the encode succeeded.
enum MuxPlan {
    /// FFmpeg copies them while it encodes into `staged`, which then
    /// replaces the output.
    Direct { staged: TempPath },
    /// FFmpeg writes only the video to `video_only`; `command` (mkvmerge)
    /// then builds the output from it and the source.
    Mkvmerge {
        video_only: TempPath,
        command: Box<Command>,
        sync_offset_ms: i64,
    },
    /// Nothing is left to publish.
    Done,
}

impl MuxPlan {
    fn direct(config: &EncoderConfig) -> Result<Self> {
        let extension = config
            .output_path
            .extension()
            .map(|extension| extension.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Self::Direct {
            staged: config.reserve_temp_beside_output("direct", &extension)?,
        })
    }

    fn for_config(config: &EncoderConfig) -> Result<Self> {
        Self::for_config_with(config, || crate::runtime::command_for("mkvmerge"))
    }

    /// Matroska outputs use mkvmerge when it can read the source. A missing
    /// mkvmerge fails the job now rather than after hours of processing.
    fn for_config_with(config: &EncoderConfig, mkvmerge: impl Fn() -> Command) -> Result<Self> {
        if !config.output_is_matroska() {
            return Self::direct(config);
        }

        let mut identify = mkvmerge();
        identify
            .args(["--identify", "--identification-format", "json"])
            .arg(&*positional_path(&config.source_path));
        let output = child_output_with_timeout(identify, None, MKVMERGE_IDENTIFY_TIMEOUT).map_err(
            |error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    anyhow::anyhow!(
                        "mkvmerge is required to mux MKV outputs but was not found; install the \
                         media tools bundle with scripts/setup_dev_media_tools.sh (on Windows, \
                         bin_win64.zip must include mkvmerge.exe)"
                    )
                } else {
                    anyhow::anyhow!("failed to run mkvmerge: {error}")
                }
            },
        )?;
        // mkvmerge reports its errors on stdout rather than stderr.
        output.check("mkvmerge --identify").with_context(|| {
            format!(
                "mkvmerge cannot identify {}: {}",
                config.source_path.display(),
                String::from_utf8_lossy(&output.stdout).trim()
            )
        })?;

        let identification = parse_mkvmerge_identification(&output.stdout)?;
        if identification.can_read {
            let sync_offset_ms =
                resolve_mkvmerge_sync_ms(config.source_start_time, &identification);
            Ok(Self::Mkvmerge {
                video_only: config.reserve_temp_beside_output("video", "mkv")?,
                command: Box::new(mkvmerge()),
                sync_offset_ms,
            })
        } else {
            warn!(
                source = %config.source_path.display(),
                "mkvmerge cannot read the source; FFmpeg will copy its streams, which may \
                 leave audio poorly interleaved with the video"
            );
            Self::direct(config)
        }
    }
}

fn start_time_seconds_to_ms(seconds: f64) -> Option<i64> {
    if !seconds.is_finite() {
        return None;
    }
    let ms = (seconds * 1_000.0).round();
    if !ms.is_finite() || ms.abs() >= i64::MAX as f64 {
        return None;
    }
    Some(ms as i64)
}

#[derive(Debug, PartialEq, Eq)]
struct MkvmergeIdentification {
    can_read: bool,
    container_type: Option<String>,
    min_track_timestamp_ms: Option<i64>,
}

fn parse_mkvmerge_identification(identification: &[u8]) -> Result<MkvmergeIdentification> {
    let report: serde_json::Value = serde_json::from_slice(identification)
        .context("failed to parse mkvmerge identification JSON")?;
    let container = &report["container"];
    let can_read = container["recognized"].as_bool() == Some(true)
        && container["supported"].as_bool() == Some(true);
    let container_type = container["type"].as_str().map(str::to_owned);
    let min_track_timestamp_ms = report["tracks"]
        .as_array()
        .and_then(|tracks| {
            tracks
                .iter()
                .filter_map(|track| track["properties"]["minimum_timestamp"].as_i64())
                .min()
        })
        .map(|ns| (ns as f64 / 1_000_000.0).round() as i64);
    Ok(MkvmergeIdentification {
        can_read,
        container_type,
        min_track_timestamp_ms,
    })
}

/// Whether `mkvmerge --identify --identification-format json` output says it
/// can read the file.
#[cfg(test)]
fn mkvmerge_can_read(identification: &[u8]) -> Result<bool> {
    Ok(parse_mkvmerge_identification(identification)?.can_read)
}

/// Computes the `--sync` offset in milliseconds for mkvmerge.
///
/// Matroska/WebM readers preserve source track timestamps, so video encoded
/// starting at 0 needs the source's start offset (`format.start_time`, or
/// mkvmerge's reported minimum track timestamp when unset). Other containers
/// (such as MP4 and MPEG-TS) are already normalized to 0 by mkvmerge, so
/// adding `format.start_time` there would desync or drop copied tracks.
fn resolve_mkvmerge_sync_ms(
    source_start_time: Option<f64>,
    identification: &MkvmergeIdentification,
) -> i64 {
    let config_ms = source_start_time.and_then(start_time_seconds_to_ms);
    match identification.container_type.as_deref() {
        Some("Matroska") => config_ms
            .or(identification.min_track_timestamp_ms)
            .unwrap_or(0),
        Some(_) => 0,
        None => config_ms.unwrap_or(0),
    }
}

/// Runs mkvmerge (`command`) into a temporary file and moves it to the
/// output once mkvmerge succeeds; exit status 1 means it succeeded with
/// warnings. On any failure the output is left as it was and the encoded
/// video is kept so the expensive encode is not lost.
fn mux_with_mkvmerge(
    mut command: Command,
    config: &EncoderConfig,
    video_only: TempPath,
    sync_offset_ms: i64,
    cancelled: &dyn Fn() -> bool,
) -> Result<SinkFinish> {
    let output_path = &config.output_path;
    let extension = output_path
        .extension()
        .map_or_else(|| "mkv".into(), |extension| extension.to_string_lossy());
    let merged = match config.reserve_temp_beside_output("mux", &extension) {
        Ok(merged) => merged,
        Err(error) => bail!(
            "{error:#}; the encoded video {}",
            keep_encoded_video(video_only)
        ),
    };

    info!(output = %output_path.display(), "mkvmerge: adding the source's other streams");
    command
        .args(config.build_mkvmerge_args_with_sync(&video_only, &merged, sync_offset_ms))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match spawn_child(command) {
        Ok(child) => child,
        Err(error) => bail!(
            "failed to run mkvmerge: {error}; the encoded video {}",
            keep_encoded_video(video_only)
        ),
    };
    // Both pipes are drained while mkvmerge runs, so its progress output
    // cannot fill a pipe and stall it.
    let readers =
        read_to_end_on_thread(child.stdout.take().expect("stdout is piped")).and_then(|stdout| {
            read_to_end_on_thread(child.stderr.take().expect("stderr is piped"))
                .map(|stderr| (stdout, stderr))
        });
    let (stdout, stderr) = match readers {
        Ok(readers) => readers,
        Err(error) => {
            // Dropping the child kills and reaps it before its input is kept.
            drop(child);
            bail!(
                "failed to read mkvmerge output: {error}; the encoded video {}",
                keep_encoded_video(video_only)
            )
        }
    };
    // A mux from slow storage can take minutes: a cancel stops it.
    let waited = wait_unless(&mut child, cancelled);
    let read = |reader: std::thread::JoinHandle<std::io::Result<Vec<u8>>>| {
        reader.join().ok().and_then(Result::ok).unwrap_or_default()
    };
    let (stdout, stderr) = (read(stdout), read(stderr));
    let status = match waited {
        Ok(Some(status)) => status,
        Ok(None) => {
            info!(output = %output_path.display(), "job cancelled; mkvmerge stopped");
            return Ok(SinkFinish::Discarded);
        }
        Err(error) => bail!(
            "failed to wait for mkvmerge: {error}; the encoded video {}",
            keep_encoded_video(video_only)
        ),
    };
    // mkvmerge reports warnings and errors on stdout.
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    let report = report.trim();
    let tail =
        &report[report.floor_char_boundary(report.len().saturating_sub(STDERR_TAIL_BYTES))..];

    match status.code() {
        Some(0) => {}
        Some(1) => {
            warn!(output = %output_path.display(), report = %tail, "mkvmerge finished with warnings")
        }
        _ => bail!(
            "mkvmerge exited with {}; the encoded video {}; output: {}",
            status,
            keep_encoded_video(video_only),
            if tail.is_empty() { "(none)" } else { tail }
        ),
    }

    if cancelled() {
        info!(output = %output_path.display(), "job cancelled; discarding the muxed output");
        return Ok(SinkFinish::Discarded);
    }
    if let Err(error) = merged.persist(output_path) {
        bail!(
            "failed to move the mkvmerge output to {}: {error}; the encoded video {}",
            output_path.display(),
            keep_encoded_video(video_only)
        );
    }
    if let Err(error) = video_only.close() {
        warn!(%error, "failed to remove the video-only file");
    }
    Ok(SinkFinish::Published)
}

/// Keeps the encoded video after a failed mux or publish and says where it
/// is. It is renamed from its staged "video" or "direct" role to "kept",
/// which the restart sweep (`server/staged_outputs.rs`) never removes.
fn keep_encoded_video(video_only: TempPath) -> String {
    let path = match video_only.keep() {
        Ok(path) => path,
        Err(error) => return format!("could not be kept ({error})"),
    };
    let kept = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| path.with_file_name(kept_file_name(name)));
    match kept {
        Some(kept) if std::fs::rename(&path, &kept).is_ok() => {
            format!("is kept at {}", kept.display())
        }
        _ => format!("is kept at {}", path.display()),
    }
}

/// Renames the staged role (a Direct encode or a video-only file) in `name`
/// to the "kept" role, which the restart sweep never removes.
fn kept_file_name(name: &str) -> String {
    [".videnoa-video", ".videnoa-direct"]
        .into_iter()
        .find(|role| name.contains(role))
        .map_or_else(
            || name.to_string(),
            |role| name.replacen(role, ".videnoa-kept", 1),
        )
}

/// How long a failed encoder may take to exit before it is killed so its
/// stderr can be reported.
const ENCODER_FAILURE_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

impl VideoEncoder {
    pub fn new(config: &EncoderConfig) -> Result<Self> {
        config.ensure_output_is_not_source()?;
        config.probe_nvenc()?;
        let mux = MuxPlan::for_config(config)?;
        Self::spawn_with(config, crate::runtime::command_for("ffmpeg"), mux)
    }

    /// Starts the encoder from `command` (an FFmpeg executable) with the
    /// arguments built from `config`, finishing the output as `mux` says.
    fn spawn_with(config: &EncoderConfig, mut command: Command, mux: MuxPlan) -> Result<Self> {
        let args = match &mux {
            MuxPlan::Direct { staged } => config.build_staged_ffmpeg_args(staged),
            MuxPlan::Mkvmerge { video_only, .. } => config.build_video_only_ffmpeg_args(video_only),
            MuxPlan::Done => bail!("the encoder has no output to write"),
        };
        let frame_size = config.frame_size();

        debug!(
            cmd = %format!("ffmpeg {}", args.join(" ")),
            "launching FFmpeg encoder"
        );

        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child =
            spawn_child(command).context("failed to launch ffmpeg — is it installed?")?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to open ffmpeg stdin"))?;

        let stderr = child.stderr.take().expect("stderr should be piped");
        let stderr = StderrTail::spawn(stderr, |line| {
            debug!(target: "ffmpeg_encode_stderr", "{line}");
        })
        .context("failed to read ffmpeg stderr")?;

        let (output_width, output_height) = config.output_dimensions();
        debug!(
            width = config.width,
            height = config.height,
            output_width,
            output_height,
            fps = %config.fps,
            codec = %config.codec,
            crf = config.crf,
            pix_fmt = %config.pixel_format,
            "FFmpeg encoder started"
        );

        Ok(Self {
            child,
            stdin: Some(stdin),
            stderr,
            frame_size,
            bit_depth: config.bit_depth,
            config: config.clone(),
            mux,
            pool: FramePool::shared(),
        })
    }

    pub fn set_frame_pool(&mut self, pool: Arc<FramePool>) {
        self.pool = pool;
    }

    /// Frame data must be exactly `width * height * bpp` bytes.
    pub fn write_frame(&mut self, data: &[u8]) -> Result<()> {
        if data.len() != self.frame_size {
            bail!(
                "frame size mismatch: expected {} bytes, got {}",
                self.frame_size,
                data.len()
            );
        }

        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("encoder stdin already closed"))?;

        if let Err(error) = stdin.write_all(data) {
            // A broken pipe means FFmpeg already exited; its stderr says why.
            let exit = describe_encoder_exit(&mut self.child, &mut self.stderr);
            bail!("failed to write frame to ffmpeg stdin: {error}; {exit}");
        }

        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        self.finish_unless_cancelled(&AtomicBool::new(false))
            .map(|_| ())
    }

    /// Finishes the encode and publishes the output, unless `cancelled` is
    /// set by the time it would be published: then the encode is discarded
    /// and the output path is left as it was.
    pub fn finish_unless_cancelled(&mut self, cancelled: &AtomicBool) -> Result<SinkFinish> {
        self.finish_unless_cancelled_with(cancelled, || crate::runtime::command_for("mkvpropedit"))
    }

    fn finish_unless_cancelled_with(
        &mut self,
        cancelled: &AtomicBool,
        mkvpropedit: impl Fn() -> Command,
    ) -> Result<SinkFinish> {
        drop(self.stdin.take());

        let is_cancelled = || cancelled.load(Ordering::SeqCst);
        let output_path = &self.config.output_path;
        let status = match wait_unless(&mut self.child, &is_cancelled)
            .context("failed to wait for ffmpeg")?
        {
            Some(status) => status,
            None => {
                self.mux = MuxPlan::Done;
                let _ = self.stderr.join();
                info!(output = %output_path.display(), "job cancelled; ffmpeg encoder stopped");
                return Ok(SinkFinish::Discarded);
            }
        };
        let stderr = self.stderr.join();

        if !status.success() {
            bail!(
                "ffmpeg encoder exited with {status}; {}",
                describe_stderr(&stderr)
            );
        }

        debug!("FFmpeg encoder finished successfully");

        match std::mem::replace(&mut self.mux, MuxPlan::Done) {
            MuxPlan::Direct { staged } => {
                if is_cancelled() {
                    info!(output = %output_path.display(), "job cancelled; discarding the encode");
                    return Ok(SinkFinish::Discarded);
                }
                // Post-process MKV files: regenerate track statistics tags.
                add_mkv_statistics_tags_with(&staged, mkvpropedit);
                if is_cancelled() {
                    info!(output = %output_path.display(), "job cancelled; discarding the encode");
                    return Ok(SinkFinish::Discarded);
                }
                if let Err(error) = staged.persist(output_path) {
                    bail!(
                        "failed to move the encoded output to {}: {}; the encoded video {}",
                        output_path.display(),
                        error.error,
                        keep_encoded_video(error.path)
                    );
                }
            }
            // mkvmerge writes the track statistics tags itself.
            MuxPlan::Mkvmerge {
                video_only,
                command,
                sync_offset_ms,
            } => {
                if is_cancelled() {
                    info!(output = %output_path.display(), "job cancelled; skipping the mux");
                    return Ok(SinkFinish::Discarded);
                }
                return mux_with_mkvmerge(
                    *command,
                    &self.config,
                    video_only,
                    sync_offset_ms,
                    &is_cancelled,
                );
            }
            MuxPlan::Done => {}
        }

        Ok(SinkFinish::Published)
    }
}

/// Reports how a failed encoder process ended, quoting its stderr tail.
/// Waits briefly for the exit, killing the process if it is still running.
pub(crate) fn describe_encoder_exit(child: &mut TrackedChild, stderr: &mut StderrTail) -> String {
    let exit = match wait_or_kill(child, ENCODER_FAILURE_EXIT_TIMEOUT) {
        Ok(Some(status)) => format!("ffmpeg exited with {status}"),
        Ok(None) => "ffmpeg was still running and has been killed".to_string(),
        Err(error) => format!("failed to wait for ffmpeg: {error}"),
    };
    format!("{exit}; {}", describe_stderr(&stderr.join()))
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stderr.join();
        // FFmpeg has exited, so dropping `mux` next can remove its unfinished
        // temp file even on Windows.
    }
}

impl VideoEncoder {
    fn write_rgb24(&mut self, rgb: &[u8]) -> Result<()> {
        if self.bit_depth > 8 {
            VideoEncoder::write_frame(self, &rgb24_to_rgb48le(rgb))
        } else {
            VideoEncoder::write_frame(self, rgb)
        }
    }
}

fn rgb48le_to_rgb24(data: &[u8]) -> Result<Vec<u8>> {
    let (samples, remainder) = data.as_chunks::<2>();
    anyhow::ensure!(
        remainder.is_empty(),
        "RGB48 frame has an odd byte length {}",
        data.len()
    );
    Ok(samples
        .iter()
        .map(|sample| {
            let value = u32::from(u16::from_le_bytes(*sample));
            ((value * 255 + 32_767) / 65_535) as u8
        })
        .collect())
}

fn rgb24_to_rgb48le(data: &[u8]) -> Vec<u8> {
    data.iter()
        .flat_map(|&value| (u16::from(value) * 257).to_le_bytes())
        .collect()
}

impl FrameSink for VideoEncoder {
    fn write_frame(&mut self, frame: &Frame) -> Result<()> {
        match frame {
            Frame::CpuRgb {
                data, bit_depth, ..
            } => match (*bit_depth > 8, self.bit_depth > 8) {
                (true, false) => VideoEncoder::write_frame(self, &rgb48le_to_rgb24(data)?),
                (false, true) => VideoEncoder::write_frame(self, &rgb24_to_rgb48le(data)),
                _ => VideoEncoder::write_frame(self, data),
            },
            Frame::NchwF16 {
                data,
                height,
                width,
            } => {
                let rgb = nchw_f16_to_rgb(data, *height as usize, *width as usize)?;
                self.write_rgb24(&rgb)
            }
            Frame::NchwF32 {
                data,
                height,
                width,
            } => {
                let rgb = nchw_f32_to_rgb(data, *height as usize, *width as usize)?;
                self.write_rgb24(&rgb)
            }
            _ => bail!("unsupported Frame variant for encoding"),
        }
    }

    fn finish(&mut self) -> Result<()> {
        VideoEncoder::finish(self)
    }

    fn finish_unless_cancelled(&mut self, cancelled: &AtomicBool) -> Result<SinkFinish> {
        VideoEncoder::finish_unless_cancelled(self, cancelled)
    }

    fn release_frame(&mut self, frame: Frame) {
        self.pool.recycle_frame(frame);
    }
}

pub fn verify_output(output_path: &Path, expected_width: u32, expected_height: u32) -> Result<()> {
    let mut command = crate::runtime::command_for("ffprobe");
    command
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "-show_chapters",
        ])
        .arg(output_path);
    let output = child_output(command).context("failed to execute ffprobe for verification")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ffprobe verification failed with status {}: {}",
            output.status,
            stderr.trim()
        );
    }

    let probe: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("failed to parse ffprobe JSON")?;

    let streams = probe["streams"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("ffprobe output missing streams array"))?;

    let video = streams
        .iter()
        .find(|s| s["codec_type"].as_str() == Some("video"))
        .ok_or_else(|| anyhow::anyhow!("output file has no video stream"))?;

    let width = video["width"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("video stream missing width"))?;
    let height = video["height"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("video stream missing height"))?;

    if width != expected_width as u64 || height != expected_height as u64 {
        bail!(
            "output resolution mismatch: expected {}x{}, got {}x{}",
            expected_width,
            expected_height,
            width,
            height
        );
    }

    info!(
        path = %output_path.display(),
        width = width,
        height = height,
        codec = %video["codec_name"].as_str().unwrap_or("unknown"),
        "output verification passed"
    );

    Ok(())
}

pub struct VideoOutputNode;

impl VideoOutputNode {
    pub fn new() -> Self {
        Self
    }
}

impl Default for VideoOutputNode {
    fn default() -> Self {
        Self::new()
    }
}

impl Node for VideoOutputNode {
    fn node_type(&self) -> &str {
        "video_output"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![
            PortDefinition {
                name: "source_path".to_string(),
                port_type: PortType::Path,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "output_path".to_string(),
                port_type: PortType::Path,
                required: true,
                default_value: None,
            },
            PortDefinition {
                name: "codec".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("libx265")),
            },
            PortDefinition {
                name: "crf".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: Some(serde_json::json!(18)),
            },
            PortDefinition {
                name: "cq_value".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: Some(serde_json::json!(20)),
            },
            PortDefinition {
                name: "nvenc_preset".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("p4")),
            },
            PortDefinition {
                name: "x265_preset".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("medium")),
            },
            PortDefinition {
                name: "pixel_format".to_string(),
                port_type: PortType::Str,
                required: false,
                default_value: Some(serde_json::json!("yuv420p10le")),
            },
            // Optional final output size; applied as an FFmpeg scale before encoding.
            PortDefinition {
                name: "width".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: None,
            },
            PortDefinition {
                name: "height".to_string(),
                port_type: PortType::Int,
                required: false,
                default_value: None,
            },
        ]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![PortDefinition {
            name: "output_path".to_string(),
            port_type: PortType::Path,
            required: true,
            default_value: None,
        }]
    }

    fn execute(
        &mut self,
        inputs: &HashMap<String, PortData>,
        ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        let source_path = match inputs.get("source_path") {
            Some(PortData::Path(p)) => p.clone(),
            _ => bail!("missing or invalid 'source_path' input (expected Path)"),
        };

        let output_path = match inputs.get("output_path") {
            Some(PortData::Path(p)) => p.clone(),
            _ => bail!("missing or invalid 'output_path' input (expected Path)"),
        };

        let width = optional_positive_dimension(inputs, "width")?;
        let height = optional_positive_dimension(inputs, "height")?;

        let codec = match inputs.get("codec") {
            Some(PortData::Str(s)) => s.clone(),
            _ => "libx265".to_string(),
        };

        let crf = match inputs.get("crf") {
            Some(PortData::Int(v)) => *v,
            _ => 18,
        };

        let pixel_format = match inputs.get("pixel_format") {
            Some(PortData::Str(s)) => s.clone(),
            _ => "yuv420p10le".to_string(),
        };

        if !source_path.exists() {
            bail!("source file does not exist: {}", source_path.display());
        }

        ctx.record_staged_output(&output_path)?;

        debug!(
            source = %source_path.display(),
            output = %output_path.display(),
            codec = %codec,
            crf = crf,
            pix_fmt = %pixel_format,
            width = ?width,
            height = ?height,
            "video output config validated"
        );

        let mut outputs = HashMap::new();
        outputs.insert("output_path".to_string(), PortData::Path(output_path));
        Ok(outputs)
    }
}

/// Read an optional positive `width`/`height` input.
pub(crate) fn optional_positive_dimension(
    inputs: &HashMap<String, PortData>,
    name: &str,
) -> Result<Option<u32>> {
    match inputs.get(name) {
        Some(PortData::Int(value)) => {
            if *value <= 0 {
                bail!("{name} must be positive, got {value}");
            }
            u32::try_from(*value)
                .map(Some)
                .with_context(|| format!("{name} is too large: {value}"))
        }
        Some(_) => bail!("invalid '{name}' input (expected Int)"),
        None => Ok(None),
    }
}

pub(crate) fn default_pixel_format_for_codec(codec: &str) -> &'static str {
    match codec {
        "libx264" | "h264_nvenc" => "yuv420p",
        "hevc_nvenc" => "p010le",
        _ => "yuv420p10le",
    }
}

pub(crate) fn compatible_pixel_format<'a>(codec: &str, requested: &'a str) -> &'a str {
    let compatible = match codec {
        "libx265" => matches!(requested, "yuv420p10le" | "yuv420p"),
        "hevc_nvenc" => matches!(requested, "p010le" | "yuv420p"),
        "libx264" | "h264_nvenc" => requested == "yuv420p",
        _ => true,
    };
    if compatible {
        requested
    } else {
        default_pixel_format_for_codec(codec)
    }
}

/// Run `mkvpropedit --add-track-statistics-tags` on an MKV output file to
/// regenerate BPS, NUMBER_OF_FRAMES, NUMBER_OF_BYTES, and other track
/// statistics tags that FFmpeg does not produce.
///
/// Degrades gracefully: logs a warning if mkvpropedit is not installed or
/// the output is not an MKV file.
#[cfg(test)]
fn add_mkv_statistics_tags(output_path: &Path) {
    add_mkv_statistics_tags_with(output_path, || crate::runtime::command_for("mkvpropedit"));
}

fn add_mkv_statistics_tags_with(output_path: &Path, mkvpropedit: impl Fn() -> Command) {
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if !ext.eq_ignore_ascii_case("mkv") && !ext.eq_ignore_ascii_case("mka") {
        return;
    }

    let mut command = mkvpropedit();
    command
        .arg(&*positional_path(output_path))
        .arg("--add-track-statistics-tags");
    match child_output(command) {
        Ok(result) if result.status.success() => {
            info!(
                path = %output_path.display(),
                "mkvpropedit: track statistics tags added"
            );
        }
        Ok(result) => {
            let stdout = String::from_utf8_lossy(&result.stdout);
            let stderr = String::from_utf8_lossy(&result.stderr);
            warn!(
                path = %output_path.display(),
                status = %result.status,
                stdout = %stdout.trim(),
                stderr = %stderr.trim(),
                "mkvpropedit failed to add track statistics tags"
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("mkvpropedit not found — install mkvtoolnix to regenerate MKV track statistics");
        }
        Err(e) => {
            warn!(error = %e, "failed to run mkvpropedit");
        }
    }
}

fn nchw_f16_to_rgb(data: &[u16], h: usize, w: usize) -> Result<Vec<u8>> {
    crate::nodes::fp16_rgb::f16_bits_nchw_to_rgb(
        data,
        crate::nodes::fp16_rgb::NchwCrop::full(h, w),
        crate::nodes::fp16_rgb::Quantization::RoundNearest,
    )
}

fn nchw_f32_to_rgb(data: &[f32], h: usize, w: usize) -> Result<Vec<u8>> {
    let expected = 3 * h * w;
    anyhow::ensure!(
        data.len() == expected,
        "NchwF32 length mismatch: expected {expected}, got {}",
        data.len()
    );
    let mut rgb = vec![0u8; expected];

    let plane_size = h * w;

    let r_plane = &data[..plane_size];
    let g_plane = &data[plane_size..2 * plane_size];
    let b_plane = &data[2 * plane_size..3 * plane_size];

    const CHUNK: usize = 4096;

    let mut offset = 0;
    while offset < plane_size {
        let len = CHUNK.min(plane_size - offset);
        let r_chunk = &r_plane[offset..offset + len];
        let g_chunk = &g_plane[offset..offset + len];
        let b_chunk = &b_plane[offset..offset + len];
        let dst = &mut rgb[offset * 3..(offset + len) * 3];

        for j in 0..len {
            let r = (r_chunk[j] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let g = (g_chunk[j] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let b = (b_chunk[j] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            dst[j * 3] = r;
            dst[j * 3 + 1] = g;
            dst[j * 3 + 2] = b;
        }

        offset += len;
    }
    Ok(rgb)
}

#[cfg(test)]
fn nchw_f32_to_rgb_scalar(data: &[f32], h: usize, w: usize) -> Result<Vec<u8>> {
    let expected = 3 * h * w;
    anyhow::ensure!(
        data.len() == expected,
        "NchwF32 length mismatch: expected {expected}, got {}",
        data.len()
    );
    let mut rgb = vec![0u8; expected];
    let plane_size = h * w;
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let r = (data[idx] * 255.0).round().clamp(0.0, 255.0) as u8;
            let g = (data[plane_size + idx] * 255.0).round().clamp(0.0, 255.0) as u8;
            let b = (data[2 * plane_size + idx] * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            let out_idx = (y * w + x) * 3;
            rgb[out_idx] = r;
            rgb[out_idx + 1] = g;
            rgb[out_idx + 2] = b;
        }
    }
    Ok(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Frame;
    use std::path::PathBuf;

    /// Where `keep_encoded_video` moves a staged video-only file.
    fn kept_path(video_only: &Path) -> PathBuf {
        let name = video_only.file_name().unwrap().to_string_lossy();
        video_only.with_file_name(kept_file_name(&name))
    }

    fn default_config() -> EncoderConfig {
        EncoderConfig {
            source_path: test_source_path(),
            output_path: test_output_path(),
            codec: "libx265".to_string(),
            crf: 18,
            pixel_format: "yuv420p10le".to_string(),
            width: 3840,
            height: 2160,
            fps: "24000/1001".to_string(),
            bit_depth: 8,
            cq_value: None,
            nvenc_preset: None,
            x265_preset: None,
            output_scales: Vec::new(),
            staging_owner: None,
            staged_output_hook: None,
            source_start_time: None,
        }
    }

    #[test]
    fn test_nchw_f32_to_rgb_simd_vs_scalar() {
        let h = 256;
        let w = 256;
        let plane_size = h * w;
        let mut data = vec![0.0f32; plane_size * 3];

        for c in 0..3 {
            for y in 0..h {
                for x in 0..w {
                    let idx = y * w + x;
                    let v = ((c * 1000 + idx) % 512) as f32;
                    data[c * plane_size + idx] = (v - 128.0) / 255.0;
                }
            }
        }

        let optimized = nchw_f32_to_rgb(&data, h, w).unwrap();
        let scalar = nchw_f32_to_rgb_scalar(&data, h, w).unwrap();
        assert_eq!(optimized, scalar);
    }

    #[test]
    fn nchw_f16_fallback_preserves_round_to_nearest() {
        let data = vec![half::f16::from_f32(0.5).to_bits(); 3];
        let rgb = nchw_f16_to_rgb(&data, 1, 1).unwrap();
        assert_eq!(rgb, vec![128, 128, 128]);
    }

    #[test]
    fn nchw_f16_fallback_rejects_wrong_length() {
        let error = nchw_f16_to_rgb(&[0; 2], 1, 1).unwrap_err();
        assert!(error.to_string().contains("expected 3, got 2"));
    }

    #[test]
    fn test_encoder_config_frame_size_8bit() {
        let config = default_config();
        assert_eq!(config.frame_size(), 3840 * 2160 * 3);
    }

    #[test]
    fn test_encoder_config_frame_size_16bit() {
        let mut config = default_config();
        config.bit_depth = 10;
        assert_eq!(config.frame_size(), 3840 * 2160 * 6);
    }

    #[test]
    fn test_ffmpeg_args_basic_structure() {
        let config = default_config();
        let args = config.build_ffmpeg_args();

        assert_eq!(args[0], "-nostdin");
        assert_eq!(args[1], "-y");
        // FFmpeg's `\r`-separated progress would pile up in the stderr tail.
        assert!(args.contains(&"-nostats".to_string()));

        assert!(args.contains(&"-f".to_string()));
        assert!(args.contains(&"rawvideo".to_string()));
        assert!(args.contains(&"pipe:0".to_string()));

        let pix_idx = args.iter().position(|a| a == "-pix_fmt").unwrap();
        assert_eq!(args[pix_idx + 1], "rgb24");

        assert!(args.contains(&test_source_path().to_string_lossy().to_string()));

        assert!(args.contains(&"0:v:0".to_string()));
        assert!(args.contains(&"-1:v".to_string()));

        assert!(args.contains(&"libx265".to_string()));
        assert!(args.contains(&"18".to_string()));

        let vf_idx = args.iter().position(|a| a == "-vf").unwrap();
        let vf = &args[vf_idx + 1];
        assert!(vf.contains("format=yuv420p10le"), "vf: {vf}");
        assert!(
            vf.contains("out_color_matrix=bt709:out_range=limited"),
            "vf: {vf}"
        );
        assert!(
            vf.contains(
                "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=limited"
            ),
            "vf: {vf}"
        );
        assert!(!vf.contains("zscale"), "vf: {vf}");

        assert!(args.windows(2).any(|w| w[0] == "-c:a" && w[1] == "copy"));
        assert!(args.windows(2).any(|w| w[0] == "-c:s" && w[1] == "copy"));
        assert!(args.windows(2).any(|w| w[0] == "-c:t" && w[1] == "copy"));

        assert!(args
            .windows(2)
            .any(|w| w[0] == "-map_metadata" && w[1] == "1"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-map_chapters" && w[1] == "1"));

        assert!(args.contains(&"-copy_unknown".to_string()));

        assert_eq!(args.last().unwrap(), &test_output_path().to_string_lossy());
    }

    #[test]
    fn test_ffmpeg_args_10bit_input() {
        let mut config = default_config();
        config.bit_depth = 10;
        let args = config.build_ffmpeg_args();

        let pix_idx = args.iter().position(|a| a == "-pix_fmt").unwrap();
        assert_eq!(args[pix_idx + 1], "rgb48le");
    }

    #[test]
    fn test_ffmpeg_args_x265_10bit_profile() {
        let config = default_config();
        let args = config.build_ffmpeg_args();

        assert!(
            args.windows(2)
                .any(|w| w[0] == "-x265-params" && w[1] == "profile=main10"),
            "expected -x265-params profile=main10 in args: {:?}",
            args
        );
    }

    #[test]
    fn test_ffmpeg_args_no_x265_params_for_8bit_output() {
        let mut config = default_config();
        config.pixel_format = "yuv420p".to_string();
        let args = config.build_ffmpeg_args();

        assert!(
            !args.contains(&"-x265-params".to_string()),
            "should not have -x265-params for 8-bit output"
        );
    }

    #[test]
    fn test_ffmpeg_args_custom_codec() {
        let mut config = default_config();
        config.codec = "libx264".to_string();
        config.pixel_format = "yuv420p".to_string();
        let args = config.build_ffmpeg_args();

        assert!(args.contains(&"libx264".to_string()));
        assert!(!args.contains(&"-x265-params".to_string()));
    }

    #[test]
    fn test_ffmpeg_args_resolution_and_fps() {
        let config = default_config();
        let args = config.build_ffmpeg_args();

        assert!(args.contains(&"3840x2160".to_string()));
        assert!(args.contains(&"24000/1001".to_string()));
    }

    fn output_scale(width: u32, height: u32, algorithm: ResizeAlgorithm) -> OutputScale {
        OutputScale {
            width,
            height,
            algorithm,
        }
    }

    fn video_filter(config: &EncoderConfig) -> String {
        let args = config.build_ffmpeg_args();
        let vf_idx = args.iter().position(|a| a == "-vf").unwrap();
        args[vf_idx + 1].clone()
    }

    #[test]
    fn output_scales_resample_before_pixel_format_conversion() {
        let mut config = default_config();
        config.width = 5120;
        config.height = 2880;
        config.output_scales = vec![output_scale(3840, 2160, ResizeAlgorithm::Lanczos)];

        let args = config.build_ffmpeg_args();
        let size_idx = args.iter().position(|a| a == "-s").unwrap();
        assert_eq!(
            args[size_idx + 1],
            "5120x2880",
            "pipe input keeps the upstream size"
        );

        let vf = video_filter(&config);
        assert!(
            vf.starts_with(
                "scale=3840:2160:flags=lanczos+accurate_rnd+full_chroma_int:\
                 out_color_matrix=bt709:out_range=limited,format=yuv420p10le,"
            ),
            "vf: {vf}"
        );
        assert_eq!(config.output_dimensions(), (3840, 2160));
    }

    #[test]
    fn output_scales_are_applied_in_order() {
        let mut config = default_config();
        config.output_scales = vec![
            output_scale(1920, 1080, ResizeAlgorithm::Bilinear),
            output_scale(1280, 720, ResizeAlgorithm::Nearest),
        ];

        let vf = video_filter(&config);
        assert!(
            vf.starts_with(
                "scale=1920:1080:flags=bilinear+accurate_rnd+full_chroma_int,format=rgb24,\
                 scale=1280:720:flags=neighbor+accurate_rnd+full_chroma_int:\
                 out_color_matrix=bt709:out_range=limited,format=yuv420p10le,"
            ),
            "vf: {vf}"
        );
        assert_eq!(config.output_dimensions(), (1280, 720));
    }

    #[test]
    fn video_filter_without_output_scales_converts_with_bt709_first() {
        let config = default_config();
        assert!(video_filter(&config).starts_with(
            "scale=flags=bicubic:out_color_matrix=bt709:out_range=limited,format=yuv420p10le,"
        ));
        assert_eq!(config.output_dimensions(), (3840, 2160));
    }

    #[test]
    fn matroska_output_preserves_source_default_track_flags() {
        // Given: an MKV output whose source can contain multiple default tracks.
        let config = default_config();

        // When: FFmpeg arguments are built for the final mux.
        let args = config.build_ffmpeg_args();

        // Then: the Matroska muxer uses source dispositions without re-inferring them.
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-default_mode" && w[1] == "passthrough"));
    }

    #[test]
    fn raw_video_output_is_marked_as_the_default_video_track() {
        // Given: the generated rawvideo input has no source disposition metadata.
        let config = default_config();

        // When: FFmpeg arguments are built for the final mux.
        let args = config.build_ffmpeg_args();

        // Then: the single generated video stream remains the default video track.
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-disposition:v:0" && w[1] == "default"));
    }

    #[test]
    fn video_filter_marks_ai_output_as_square_pixel() {
        // Given: raw RGB frames, which do not carry a sample aspect ratio.
        let config = default_config();

        // When: FFmpeg arguments are built for encoding.
        let args = config.build_ffmpeg_args();

        // Then: the encoded video explicitly carries square-pixel display metadata.
        let vf_idx = args.iter().position(|arg| arg == "-vf").unwrap();
        assert!(args[vf_idx + 1].contains("setsar=1"));
    }

    #[test]
    fn test_node_type() {
        let node = VideoOutputNode::new();
        assert_eq!(node.node_type(), "video_output");
    }

    #[test]
    fn test_node_input_ports() {
        let node = VideoOutputNode::new();
        let ports = node.input_ports();

        assert_eq!(ports.len(), 10);

        let names: Vec<&str> = ports.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"source_path"));
        assert!(names.contains(&"output_path"));
        assert!(names.contains(&"codec"));
        assert!(names.contains(&"crf"));
        assert!(names.contains(&"pixel_format"));
        assert!(names.contains(&"cq_value"));
        assert!(names.contains(&"nvenc_preset"));
        assert!(names.contains(&"x265_preset"));
        assert!(names.contains(&"width"));
        assert!(names.contains(&"height"));
        assert!(!names.contains(&"fps"));

        let required: Vec<&str> = ports
            .iter()
            .filter(|p| p.required)
            .map(|p| p.name.as_str())
            .collect();
        assert!(required.contains(&"source_path"));
        assert!(required.contains(&"output_path"));
        assert!(!required.contains(&"width"));
        assert!(!required.contains(&"height"));
        assert!(!required.contains(&"codec"));
        assert!(!required.contains(&"crf"));
        assert!(!required.contains(&"pixel_format"));
        assert!(!required.contains(&"cq_value"));
        assert!(!required.contains(&"nvenc_preset"));
        assert!(!required.contains(&"x265_preset"));
    }

    #[test]
    fn test_node_output_ports() {
        let node = VideoOutputNode::new();
        let ports = node.output_ports();
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].name, "output_path");
        assert_eq!(ports[0].port_type, PortType::Path);
    }

    #[test]
    fn test_node_execute_missing_source_path() {
        let mut node = VideoOutputNode::new();
        let ctx = ExecutionContext::default();
        let inputs = HashMap::new();
        let result = node.execute(&inputs, &ctx);
        assert!(result.is_err());
        let msg = result.err().expect("should be Err").to_string();
        assert!(msg.contains("source_path"), "error: {msg}");
    }

    #[test]
    fn test_node_execute_accepts_missing_dimensions() {
        let source = tempfile::NamedTempFile::with_suffix(".mkv").unwrap();
        let mut node = VideoOutputNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert(
            "source_path".to_string(),
            PortData::Path(source.path().to_path_buf()),
        );
        inputs.insert(
            "output_path".to_string(),
            PortData::Path(test_output_path()),
        );
        let outputs = node
            .execute(&inputs, &ctx)
            .expect("width, height and fps are not required");
        assert!(matches!(
            outputs.get("output_path"),
            Some(PortData::Path(path)) if *path == test_output_path()
        ));
    }

    #[test]
    fn test_node_execute_nonexistent_source() {
        let mut node = VideoOutputNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert(
            "source_path".to_string(),
            PortData::Path(PathBuf::from("/nonexistent/video.mkv")),
        );
        inputs.insert(
            "output_path".to_string(),
            PortData::Path(test_output_path()),
        );
        inputs.insert("width".to_string(), PortData::Int(1920));
        inputs.insert("height".to_string(), PortData::Int(1080));
        let result = node.execute(&inputs, &ctx);
        assert!(result.is_err());
        let msg = result.err().expect("should be Err").to_string();
        assert!(msg.contains("does not exist"), "error: {msg}");
    }

    #[test]
    fn test_node_execute_negative_width() {
        let mut node = VideoOutputNode::new();
        let ctx = ExecutionContext::default();
        let mut inputs = HashMap::new();
        inputs.insert(
            "source_path".to_string(),
            PortData::Path(test_source_path()),
        );
        inputs.insert(
            "output_path".to_string(),
            PortData::Path(test_output_path()),
        );
        inputs.insert("width".to_string(), PortData::Int(-1));
        inputs.insert("height".to_string(), PortData::Int(1080));
        let result = node.execute(&inputs, &ctx);
        assert!(result.is_err());
        let msg = result.err().expect("should be Err").to_string();
        assert!(msg.contains("positive"), "error: {msg}");
    }

    #[test]
    fn test_ffmpeg_args_nvenc_basic() {
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        config.cq_value = Some(20);
        config.nvenc_preset = Some("p4".to_string());
        let args = config.build_ffmpeg_args();

        assert!(args.contains(&"hevc_nvenc".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "-rc" && w[1] == "vbr"));
        assert!(args.windows(2).any(|w| w[0] == "-cq" && w[1] == "20"));
        assert!(args.windows(2).any(|w| w[0] == "-preset" && w[1] == "p4"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-profile:v" && w[1] == "main10"));
        assert!(args.windows(2).any(|w| w[0] == "-b:v" && w[1] == "0"));
    }

    #[test]
    fn test_ffmpeg_args_h264_nvenc_uses_high_profile() {
        let mut config = default_config();
        config.codec = "h264_nvenc".to_string();
        config.pixel_format = "yuv420p".to_string();
        let args = config.build_ffmpeg_args();

        assert!(args
            .windows(2)
            .any(|window| window[0] == "-profile:v" && window[1] == "high"));
        assert!(!args.contains(&"main10".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn nvenc_unavailable_reports_requested_codec_and_ffmpeg_cause() {
        // Given: an FFmpeg probe process that reports unsupported NVENC hardware.
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        config.pixel_format = "p010le".to_string();
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            "printf 'OpenEncodeSessionEx failed: unsupported device (2)\\nNo capable devices found\\n' >&2; exit 7",
        ]);

        // When: the actual probe execution returns a non-zero status.
        let error = config
            .run_nvenc_probe(command)
            .expect_err("unsupported NVENC hardware should fail encoder creation");
        let message = error.to_string();

        // Then: the requested codec, exit status, and original FFmpeg cause remain visible.
        assert!(message.contains("hevc_nvenc"));
        assert!(message.contains("exit status: 7"));
        assert!(message.contains("unsupported device (2)"));
        assert!(message.contains("No capable devices found"));
        assert!(message.contains("software fallback was not applied"));
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_ffmpeg_failure_remains_visible() {
        // Given: an FFmpeg probe process that rejects an invalid encoder option.
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            "printf \"Undefined constant or missing '(' in 'invalid-preset'\\n\" >&2; exit 8",
        ]);

        // When: the actual probe execution returns a non-zero status.
        let error = config
            .run_nvenc_probe(command)
            .expect_err("invalid encoder options should fail encoder creation");
        let message = error.to_string();

        // Then: configuration errors remain visible instead of being hidden.
        assert!(message.contains("exit status: 8"));
        assert!(message.contains("invalid-preset"));
        assert!(message.contains("software fallback was not applied"));
    }

    #[test]
    fn nvenc_probe_execution_failure_reports_requested_codec() {
        // Given: the selected FFmpeg probe executable does not exist.
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        let temp = tempfile::tempdir().expect("temporary directory should be created");
        let command = std::process::Command::new(temp.path().join("missing-ffmpeg"));

        // When: the operating system cannot start the probe process.
        let error = config
            .run_nvenc_probe(command)
            .expect_err("missing FFmpeg should fail encoder creation");
        let message = error.to_string();

        // Then: the execution error follows the same explicit no-fallback contract.
        assert!(message.contains("hevc_nvenc"));
        assert!(message.contains("failed to execute FFmpeg probe"));
        assert!(message.contains("software fallback was not applied"));
    }

    /// Writes an `ffmpeg` stand-in running `body` as a shell script and
    /// returns a command invoking it. The script runs through `sh` so a fork
    /// in a concurrent test cannot make exec fail with "text file busy".
    #[cfg(unix)]
    fn fake_ffmpeg(dir: &Path, name: &str, body: &str) -> impl Fn() -> std::process::Command {
        let path = dir.join(name);
        std::fs::write(&path, format!("{body}\n")).unwrap();
        move || {
            let mut command = std::process::Command::new("sh");
            command.arg(&path);
            command
        }
    }

    #[cfg(unix)]
    #[test]
    fn nvenc_probe_encodes_a_frame_large_enough_for_nvenc() {
        // Given: an FFmpeg stand-in that records the probe arguments.
        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("args");
        let ffmpeg = fake_ffmpeg(
            dir.path(),
            "ffmpeg",
            &format!("printf '%s\\n' \"$@\" > '{}'", args_file.display()),
        );
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        config.pixel_format = "p010le".to_string();

        // When: the probe runs.
        config.run_nvenc_probe(ffmpeg()).unwrap();

        // Then: the test frame is above NVENC's minimum size (an A40 rejects
        // frames smaller than 144x144) and the encoder settings match the job.
        let args: Vec<String> = std::fs::read_to_string(&args_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            args.contains(&format!("color=size={NVENC_PROBE_SIZE}:rate=1:color=black")),
            "{args:?}"
        );
        assert_eq!(NVENC_PROBE_SIZE, "256x256");
        for pair in [
            ["-c:v", "hevc_nvenc"],
            ["-pix_fmt", "p010le"],
            ["-profile:v", "main10"],
            ["-preset", "p4"],
            ["-cq", "20"],
            ["-frames:v", "1"],
            ["-f", "null"],
        ] {
            assert!(
                args.windows(2).any(|window| window == pair),
                "{pair:?} missing from {args:?}"
            );
        }
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[cfg(unix)]
    #[test]
    fn nvenc_probe_is_killed_after_its_deadline() {
        // Given: an FFmpeg probe that never finishes.
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf 'still starting\\n' >&2; exec sleep 30"]);
        let start = std::time::Instant::now();

        // When: the deadline passes.
        let error = config
            .run_nvenc_probe_with_timeout(command, Duration::from_millis(200))
            .expect_err("a hung probe should fail encoder creation");

        // Then: the probe is killed and the failure names the deadline and codec.
        assert!(start.elapsed() < Duration::from_secs(10));
        let message = error.to_string();
        assert!(message.contains("hevc_nvenc"), "{message}");
        assert!(message.contains("did not finish within"), "{message}");
        assert!(message.contains("still starting"), "{message}");
        assert!(message.contains("software fallback was not applied"));
    }

    #[cfg(unix)]
    #[test]
    fn successful_nvenc_probe_runs_once_per_configuration() {
        // Given: an FFmpeg stand-in counting its invocations, and a pixel
        // format no other test shares so the process-wide memo is isolated.
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("count");
        let ffmpeg = fake_ffmpeg(
            dir.path(),
            "ffmpeg",
            &format!("printf 'run\\n' >> '{}'", count_file.display()),
        );
        let runs = || {
            std::fs::read_to_string(&count_file)
                .map(|text| text.lines().count())
                .unwrap_or(0)
        };
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        config.pixel_format = format!("memo-{}", uuid::Uuid::new_v4());

        // When: the same configuration is probed twice, then a variant.
        config.probe_nvenc_with(&ffmpeg).unwrap();
        config.probe_nvenc_with(&ffmpeg).unwrap();
        assert_eq!(runs(), 1, "a successful probe is reused");

        config.nvenc_preset = Some("p7".to_string());
        config.probe_nvenc_with(&ffmpeg).unwrap();
        assert_eq!(runs(), 2, "another preset is probed on its own");

        // Then: a failing probe is reported every time rather than memoised.
        let failing = fake_ffmpeg(
            dir.path(),
            "ffmpeg-failing",
            &format!(
                "printf 'run\\n' >> '{}'; printf 'No capable devices found\\n' >&2; exit 1",
                count_file.display()
            ),
        );
        config.nvenc_preset = Some("p1".to_string());
        for _ in 0..2 {
            let error = config.probe_nvenc_with(&failing).unwrap_err();
            assert!(error.to_string().contains("No capable devices found"));
        }
        assert_eq!(runs(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn encoder_exit_failure_quotes_ffmpeg_stderr() {
        // Given: an encoder process that fails after printing its diagnosis.
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            "printf 'x265 [error]: unsupported pixel format\\n' >&2; exit 3",
        ]);
        let mut encoder = VideoEncoder::spawn_with(
            &default_config(),
            command,
            MuxPlan::direct(&default_config()).unwrap(),
        )
        .unwrap();

        // When: the job finishes the encode.
        let message = encoder.finish().unwrap_err().to_string();

        // Then: the job error carries the exit status and FFmpeg's message.
        assert!(message.contains("exit status: 3"), "{message}");
        assert!(message.contains("unsupported pixel format"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn encoder_write_failure_quotes_ffmpeg_stderr() {
        // Given: an encoder process that dies without reading any frame.
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf 'Conversion failed!\\n' >&2; exit 1"]);
        let config = default_config();
        let mut encoder =
            VideoEncoder::spawn_with(&config, command, MuxPlan::direct(&config).unwrap()).unwrap();

        // When: a frame larger than the pipe buffer is written.
        let frame = vec![0_u8; config.frame_size()];
        let message = encoder.write_frame(&frame).unwrap_err().to_string();

        // Then: the broken pipe is explained by FFmpeg's own output.
        assert!(message.contains("failed to write frame"), "{message}");
        assert!(message.contains("exit status: 1"), "{message}");
        assert!(message.contains("Conversion failed!"), "{message}");
    }

    #[test]
    fn video_only_args_encode_just_the_piped_frames() {
        // Given: an MKV output that mkvmerge will assemble.
        let config = default_config();

        // When: the first-stage FFmpeg arguments are built.
        let video_only = std::env::temp_dir().join(".output.x.videnoa-video.mkv");
        let args = config.build_video_only_ffmpeg_args(&video_only);

        // Then: FFmpeg reads only the pipe, so no copied source stream can
        // make its scheduler read ahead, and it writes the hidden temp file.
        let inputs: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "-i")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(inputs, ["pipe:0"]);
        assert!(args.windows(2).any(|w| w[0] == "-map" && w[1] == "0:v:0"));
        for absent in ["-map_metadata", "-map_chapters", "-c:a", "-c:s", "-c:t"] {
            assert!(!args.iter().any(|a| a == absent), "{absent} in {args:?}");
        }
        assert!(args.windows(2).any(|w| w[0] == "-c:v" && w[1] == "libx265"));
        assert_eq!(video_filter(&config), {
            let vf = args.iter().position(|a| a == "-vf").unwrap();
            args[vf + 1].clone()
        });
        assert_eq!(args.last().unwrap(), &video_only.to_string_lossy());
    }

    #[test]
    fn temp_files_are_hidden_beside_the_output_and_never_shared() {
        // Given: two outputs whose names differ only by extension.
        let dir = tempfile::tempdir().unwrap();
        let mut mkv = default_config();
        mkv.output_path = dir.path().join("Episode 01 - AI.mkv");
        let mut mka = mkv.clone();
        mka.output_path = dir.path().join("Episode 01 - AI.mka");

        // When: each reserves its video-only file.
        let first = mkv.reserve_temp_beside_output("video", "mkv").unwrap();
        let second = mka.reserve_temp_beside_output("video", "mkv").unwrap();

        // Then: both are hidden files beside the output, and they differ.
        assert_ne!(first.to_path_buf(), second.to_path_buf());
        for temp in [&first, &second] {
            assert_eq!(temp.parent(), Some(dir.path()));
            let name = temp.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(".Episode 01 - AI."), "{name}");
            assert!(name.ends_with(".videnoa-video.mkv"), "{name}");
            assert!(temp.exists(), "{name} must be reserved on disk");
        }
    }

    #[test]
    fn staged_names_of_long_outputs_stay_within_the_file_name_limit() {
        // Given: a valid 244-byte output name and a job id as staging owner.
        let dir = tempfile::tempdir().unwrap();
        let mut config = default_config();
        config.output_path = dir.path().join(format!("{}.mkv", "あ".repeat(80)));
        config.staging_owner = Some("0b6f1a52-3c1d-4f4e-9a57-2f9c1e7d8b10".to_string());

        for role in ["direct", "video", "mux"] {
            // When: it reserves each staged role.
            let temp = config.reserve_temp_beside_output(role, "mkv").unwrap();

            // Then: the name fits in 255 bytes and keeps a shortened stem.
            let name = temp.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.len() <= 255, "{} bytes: {name}", name.len());
            assert!(name.starts_with(".ああ"), "{name}");
            assert!(name.ends_with(&format!(".videnoa-{role}.mkv")), "{name}");
        }
    }

    #[test]
    fn staged_names_carry_the_owning_job_and_a_kept_encode_leaves_the_staged_roles() {
        // Given: an encoder writing for job "job-7".
        let dir = tempfile::tempdir().unwrap();
        let mut config = default_config();
        config.output_path = dir.path().join("Episode 01.mkv");
        config.staging_owner = Some("job-7".to_string());

        // When: it reserves its video-only file and then keeps it after a
        // failed mux.
        let video_only = config.reserve_temp_beside_output("video", "mkv").unwrap();
        let name = video_only
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let message = keep_encoded_video(video_only);

        // Then: the staged name names the job, and the kept encode is renamed
        // to the "kept" role, which the restart sweep never removes.
        assert!(name.starts_with(".Episode 01.job-7."), "{name}");
        let kept_name = name.replace(".videnoa-video.", ".videnoa-kept.");
        let kept = dir.path().join(&kept_name);
        assert!(kept.is_file(), "{} must exist", kept.display());
        assert!(!dir.path().join(&name).exists(), "{name} must be renamed");
        assert_eq!(message, format!("is kept at {}", kept.display()));
    }

    #[test]
    fn a_kept_direct_encode_leaves_the_staged_roles() {
        // Given: a Direct encode staged for job "job-7" whose publish failed.
        let dir = tempfile::tempdir().unwrap();
        let mut config = default_config();
        config.output_path = dir.path().join("Episode 01.mp4");
        config.staging_owner = Some("job-7".to_string());
        let direct = config.reserve_temp_beside_output("direct", "mp4").unwrap();
        let name = direct.file_name().unwrap().to_string_lossy().into_owned();

        // When: the encode is kept.
        let message = keep_encoded_video(direct);

        // Then: it is renamed to the "kept" role, which the restart sweep
        // never removes.
        let kept_name = name.replace(".videnoa-direct.", ".videnoa-kept.");
        assert_ne!(kept_name, name);
        let kept = dir.path().join(&kept_name);
        assert!(kept.is_file(), "{} must exist", kept.display());
        assert!(!dir.path().join(&name).exists(), "{name} must be renamed");
        assert_eq!(message, format!("is kept at {}", kept.display()));
    }

    #[test]
    fn mkvmerge_args_put_the_encoded_video_first_and_drop_the_source_video() {
        let config = default_config();
        let video_only = std::env::temp_dir().join(".output.x.videnoa-video.mkv");
        let merged = std::env::temp_dir().join(".output.y.videnoa-mux.mkv");

        let args = config.build_mkvmerge_args(&video_only, &merged);

        let output = merged.to_string_lossy().into_owned();
        let video = video_only.to_string_lossy().into_owned();
        let source = test_source_path().to_string_lossy().into_owned();
        assert_eq!(
            args,
            [
                "--quiet",
                "--output",
                &output,
                "--no-global-tags",
                "--default-track-flag",
                "0:yes",
                &video,
                "--no-video",
                &source,
            ]
        );
    }

    #[test]
    fn mkvmerge_args_include_sync_for_nonzero_source_start_time() {
        let video_only = std::env::temp_dir().join(".output.x.videnoa-video.mkv");
        let merged = std::env::temp_dir().join(".output.y.videnoa-mux.mkv");
        let output = merged.to_string_lossy().into_owned();
        let video = video_only.to_string_lossy().into_owned();
        let source = test_source_path().to_string_lossy().into_owned();

        // Positive offset: shift re-encoded video forward to match source tracks.
        let mut positive = default_config();
        positive.source_start_time = Some(5.0);
        assert_eq!(
            positive.build_mkvmerge_args(&video_only, &merged),
            [
                "--quiet",
                "--output",
                &output,
                "--no-global-tags",
                "--default-track-flag",
                "0:yes",
                "--sync",
                "0:5000",
                &video,
                "--no-video",
                &source,
            ]
        );

        // Negative offset: shift copied source tracks forward rather than dropping video frames.
        let mut negative = default_config();
        negative.source_start_time = Some(-0.025);
        assert_eq!(
            negative.build_mkvmerge_args(&video_only, &merged),
            [
                "--quiet",
                "--output",
                &output,
                "--no-global-tags",
                "--default-track-flag",
                "0:yes",
                &video,
                "--no-video",
                "--sync",
                "-1:25",
                &source,
            ]
        );

        // Zero, sub-millisecond, or non-finite offsets omit --sync.
        for start in [Some(0.0), Some(0.0004), Some(f64::NAN), Some(f64::INFINITY)] {
            let mut config = default_config();
            config.source_start_time = start;
            let args = config.build_mkvmerge_args(&video_only, &merged);
            assert!(!args.contains(&"--sync".to_string()), "{start:?}: {args:?}");
        }
    }

    #[test]
    fn mkvmerge_sync_applies_to_matroska_and_skips_normalized_containers() {
        let mkv = parse_mkvmerge_identification(
            br#"{
                "container": {"recognized": true, "supported": true, "type": "Matroska"},
                "tracks": [
                    {"id": 0, "type": "video", "properties": {"minimum_timestamp": 5500000000}},
                    {"id": 1, "type": "audio", "properties": {"minimum_timestamp": 5000000000}}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(resolve_mkvmerge_sync_ms(Some(5.0), &mkv), 5000);
        // Direct callers without format.start_time fall back to minimum_timestamp.
        assert_eq!(resolve_mkvmerge_sync_ms(None, &mkv), 5000);

        // Containers whose timestamps mkvmerge resets to 0 must not receive --sync.
        for container_type in ["MP4/QuickTime", "MPEG transport stream", "Flash Video"] {
            let json = format!(
                r#"{{"container": {{"recognized": true, "supported": true, "type": "{container_type}"}}}}"#
            );
            let parsed = parse_mkvmerge_identification(json.as_bytes()).unwrap();
            assert_eq!(
                resolve_mkvmerge_sync_ms(Some(6.377), &parsed),
                0,
                "{container_type}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_plan_passes_resolved_sync_offset_to_mkvmerge_subprocess() {
        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("args");
        let mkvmerge = fake_ffmpeg(
            dir.path(),
            "mkvmerge-sync",
            &format!(
                r#"if [ "$1" = --identify ]; then
  printf '{{"container": {{"recognized": true, "supported": true, "type": "Matroska"}}}}'
  exit 0
fi
printf '%s\n' "$@" > '{args}'
while [ $# -gt 0 ]; do [ "$1" = --output ] && out="$2"; shift; done
printf merged > "$out""#,
                args = args_file.display(),
            ),
        );
        let ffmpeg = fake_ffmpeg(
            dir.path(),
            "ffmpeg",
            r#"for arg in "$@"; do out="$arg"; done; cat > "$out""#,
        );

        let mut config = default_config();
        config.output_path = dir.path().join("Episode - AI.mkv");
        config.width = 4;
        config.height = 2;
        config.source_start_time = Some(5.0);

        let plan = MuxPlan::for_config_with(&config, &mkvmerge).unwrap();
        let mut encoder = VideoEncoder::spawn_with(&config, ffmpeg(), plan).unwrap();
        encoder
            .write_frame(&vec![7_u8; config.frame_size()])
            .unwrap();
        encoder.finish().unwrap();

        let args: Vec<String> = std::fs::read_to_string(&args_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            args.windows(2)
                .any(|window| window[0] == "--sync" && window[1] == "0:5000"),
            "expected --sync 0:5000 in mkvmerge args: {args:?}"
        );
    }

    #[test]
    fn tool_arguments_keep_option_like_relative_paths_as_paths() {
        // Given: an operator-typed source and an output folder whose names
        // start like options.
        let mut config = default_config();
        config.source_path = PathBuf::from("@episode.mkv");
        let video_only = Path::new("-out/.episode.x.videnoa-video.mkv");
        let merged = Path::new("-out/.episode.y.videnoa-mux.mkv");

        // When: the mkvmerge and FFmpeg arguments are built.
        let mkvmerge = config.build_mkvmerge_args(video_only, merged);
        let ffmpeg = config.build_staged_ffmpeg_args(video_only);

        // Then: every positional path is anchored at the working directory
        // (joined with the platform separator, so `.\` on Windows).
        let anchored = |path: &str| Path::new(".").join(path).to_string_lossy().into_owned();
        assert!(mkvmerge.contains(&anchored("@episode.mkv")), "{mkvmerge:?}");
        assert!(
            mkvmerge.contains(&anchored("-out/.episode.x.videnoa-video.mkv")),
            "{mkvmerge:?}"
        );
        assert_eq!(
            ffmpeg.last(),
            Some(&anchored("-out/.episode.x.videnoa-video.mkv"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_identifies_an_option_like_source_by_its_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let mkvmerge = fake_ffmpeg(
            dir.path(),
            "mkvmerge-path-check",
            r#"case "$4" in
                 ./@*) printf '{"container": {"recognized": true, "supported": true}}' ;;
                 *) echo "unexpected source argument $4" >&2; exit 2 ;;
               esac"#,
        );
        let mut config = default_config();
        config.source_path = PathBuf::from("@episode.mkv");
        config.output_path = dir.path().join("out.mkv");

        let plan = MuxPlan::for_config_with(&config, &mkvmerge).unwrap();

        assert!(matches!(plan, MuxPlan::Mkvmerge { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn a_cancel_stops_a_running_mkvmerge() {
        // Given: an mkvmerge that would take 30 s, and a job cancelled
        // shortly after the mux starts.
        let dir = tempfile::tempdir().unwrap();
        let mkvmerge = fake_ffmpeg(dir.path(), "mkvmerge-slow", "exec sleep 30");
        let mut config = default_config();
        config.output_path = dir.path().join("out.mkv");
        let video_only = config.reserve_temp_beside_output("video", "mkv").unwrap();
        let video_only_path = video_only.to_path_buf();
        let started = std::time::Instant::now();
        let cancelled = || started.elapsed() > Duration::from_millis(200);

        // When: the mux runs.
        let outcome = mux_with_mkvmerge(mkvmerge(), &config, video_only, 0, &cancelled).unwrap();

        // Then: mkvmerge is stopped promptly and nothing is published.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the mux ran for {:?}",
            started.elapsed()
        );
        assert_eq!(outcome, SinkFinish::Discarded);
        assert!(!config.output_path.exists());
        assert!(!video_only_path.exists(), "the discarded encode is removed");
    }

    #[test]
    fn mkvmerge_identification_reports_whether_it_can_read_the_source() {
        let readable =
            br#"{"container": {"recognized": true, "supported": true, "type": "Matroska"}}"#;
        let unknown = br#"{"container": {"recognized": false, "supported": false}}"#;
        let unsupported = br#"{"container": {"recognized": true, "supported": false}}"#;

        assert!(mkvmerge_can_read(readable).unwrap());
        assert!(!mkvmerge_can_read(unknown).unwrap());
        assert!(!mkvmerge_can_read(unsupported).unwrap());
        assert!(mkvmerge_can_read(b"not json").is_err());
    }

    #[test]
    fn non_matroska_outputs_keep_the_direct_ffmpeg_mux() {
        let mut config = default_config();
        config.output_path = std::env::temp_dir().join("output.mp4");

        let plan = MuxPlan::for_config_with(&config, || {
            panic!("mkvmerge must not be consulted for MP4 outputs")
        })
        .unwrap();

        assert!(matches!(plan, MuxPlan::Direct { .. }));
    }

    #[test]
    fn missing_mkvmerge_fails_before_any_frame_is_processed() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-mkvmerge");

        let error =
            MuxPlan::for_config_with(&default_config(), || std::process::Command::new(&missing))
                .err()
                .expect("a missing mkvmerge must fail")
                .to_string();

        assert!(error.contains("mkvmerge"), "{error}");
        assert!(error.contains("setup_dev_media_tools"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_plan_depends_on_whether_it_recognises_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let readable = fake_ffmpeg(
            dir.path(),
            "mkvmerge-readable",
            r#"printf '{"container": {"recognized": true, "supported": true}}'"#,
        );
        let unknown = fake_ffmpeg(
            dir.path(),
            "mkvmerge-unknown",
            r#"printf '{"container": {"recognized": false, "supported": false}}'"#,
        );

        let plan = MuxPlan::for_config_with(&default_config(), &readable).unwrap();
        assert!(matches!(plan, MuxPlan::Mkvmerge { .. }));

        // A source mkvmerge cannot read still gets its streams through FFmpeg.
        let plan = MuxPlan::for_config_with(&default_config(), &unknown).unwrap();
        assert!(matches!(plan, MuxPlan::Direct { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_identification_failure_quotes_its_stdout() {
        // Given: mkvmerge rejects the source, reporting on stdout as it does.
        let dir = tempfile::tempdir().unwrap();
        let failing = fake_ffmpeg(
            dir.path(),
            "mkvmerge-failing",
            "printf 'Error: the file is truncated\\n'; exit 2",
        );

        // When: the encoder checks the source before processing.
        let error = MuxPlan::for_config_with(&default_config(), &failing)
            .err()
            .expect("a rejected source must fail");

        // Then: the job error carries mkvmerge's own message.
        let message = format!("{error:#}");
        assert!(message.contains("the file is truncated"), "{message}");
        assert!(message.contains("exit status: 2"), "{message}");
    }

    /// Names of the mkvmerge temp files in `dir`.
    fn temp_files_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".videnoa-"))
            .collect()
    }

    /// An encoder whose FFmpeg copies stdin into its last argument (the
    /// video-only file) and whose mkvmerge writes the output, prints `report`
    /// and exits with `status`. Also returns the video-only path.
    #[cfg(unix)]
    fn mkvmerge_encoder(
        dir: &Path,
        report: &str,
        status: i32,
    ) -> (EncoderConfig, VideoEncoder, PathBuf) {
        let mut config = default_config();
        config.output_path = dir.join("Episode - AI.mkv");
        config.width = 4;
        config.height = 2;
        let ffmpeg = fake_ffmpeg(
            dir,
            "ffmpeg",
            r#"for arg in "$@"; do out="$arg"; done; cat > "$out""#,
        );
        let mkvmerge = fake_ffmpeg(
            dir,
            "mkvmerge",
            &format!(
                r#"printf '%s\n' "$@" > '{args}'
while [ $# -gt 0 ]; do [ "$1" = --output ] && out="$2"; shift; done
printf merged > "$out"; printf '{report}\n'; exit {status}"#,
                args = dir.join("mkvmerge-args").display(),
            ),
        );
        let video_only = config.reserve_temp_beside_output("video", "mkv").unwrap();
        let video_only_path = video_only.to_path_buf();
        let plan = MuxPlan::Mkvmerge {
            video_only,
            command: Box::new(mkvmerge()),
            sync_offset_ms: 0,
        };
        let encoder = VideoEncoder::spawn_with(&config, ffmpeg(), plan).unwrap();
        (config, encoder, video_only_path)
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_assembles_the_output_and_removes_the_video_only_file() {
        // Given: an MKV encode muxed by mkvmerge.
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder, video_only) = mkvmerge_encoder(dir.path(), "", 0);

        // When: frames are written and the encode finishes.
        let frame = vec![7_u8; config.frame_size()];
        encoder.write_frame(&frame).unwrap();
        encoder.finish().unwrap();

        // Then: mkvmerge read the encoded video into a temp file that became
        // the output, and no temp file is left.
        let args = std::fs::read_to_string(dir.path().join("mkvmerge-args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        let merged = Path::new(args[2]);
        assert_eq!(merged.parent(), Some(dir.path()));
        assert_ne!(merged, config.output_path);
        assert_eq!(args, config.build_mkvmerge_args(&video_only, merged));
        assert_eq!(std::fs::read(&config.output_path).unwrap(), b"merged");
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());

        // And: the output gets the same permissions as any new file, not the
        // owner-only mode of a temp file, so a media server can read it.
        use std::os::unix::fs::PermissionsExt;
        let reference = dir.path().join("reference");
        std::fs::write(&reference, b"").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&config.output_path), mode(&reference));
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_warnings_do_not_fail_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder, _) = mkvmerge_encoder(dir.path(), "Warning: odd timestamps", 1);

        encoder.finish().unwrap();

        assert!(config.output_path.exists());
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_failure_keeps_the_encoded_video_and_quotes_mkvmerge() {
        // Given: mkvmerge fails after the expensive encode succeeded, and a
        // file from an earlier run already sits at the output path.
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder, video_only) = mkvmerge_encoder(dir.path(), "Error: disk full", 2);
        std::fs::write(&config.output_path, b"earlier output").unwrap();
        encoder
            .write_frame(&vec![0_u8; config.frame_size()])
            .unwrap();

        // When: the encode finishes and the encoder is dropped.
        let message = encoder.finish().unwrap_err().to_string();
        drop(encoder);

        // Then: the existing output is untouched, mkvmerge's partial file is
        // gone, and the error carries mkvmerge's message and names the kept
        // file, which still holds the encoded video for a manual mux.
        assert_eq!(
            std::fs::read(&config.output_path).unwrap(),
            b"earlier output"
        );
        let kept = kept_path(&video_only);
        let kept_name = kept.file_name().unwrap().to_string_lossy();
        assert_eq!(temp_files_in(dir.path()), [kept_name.as_ref()]);
        assert!(message.contains("Error: disk full"), "{message}");
        assert!(message.contains("exit status: 2"), "{message}");
        assert!(message.contains(&*kept.to_string_lossy()), "{message}");
        assert_eq!(std::fs::read(&kept).unwrap().len(), config.frame_size());
    }

    #[cfg(unix)]
    #[test]
    fn mkvmerge_launch_failure_keeps_the_encoded_video() {
        // Given: an encode whose mkvmerge disappeared after the source check.
        let dir = tempfile::tempdir().unwrap();
        let mut config = default_config();
        config.output_path = dir.path().join("Episode - AI.mkv");
        config.width = 4;
        config.height = 2;
        let video_only = config.reserve_temp_beside_output("video", "mkv").unwrap();
        let video_only_path = video_only.to_path_buf();
        let plan = MuxPlan::Mkvmerge {
            video_only,
            command: Box::new(std::process::Command::new(dir.path().join("missing"))),
            sync_offset_ms: 0,
        };
        let ffmpeg = fake_ffmpeg(
            dir.path(),
            "ffmpeg",
            r#"for arg in "$@"; do out="$arg"; done; cat > "$out""#,
        );
        let mut encoder = VideoEncoder::spawn_with(&config, ffmpeg(), plan).unwrap();
        encoder
            .write_frame(&vec![0_u8; config.frame_size()])
            .unwrap();

        // When: the encode finishes.
        let message = format!("{:#}", encoder.finish().unwrap_err());
        drop(encoder);

        // Then: the encoded video survives and the error says where it is.
        let kept = kept_path(&video_only_path);
        assert!(message.contains("failed to run mkvmerge"), "{message}");
        assert!(message.contains(&*kept.to_string_lossy()), "{message}");
        assert_eq!(std::fs::read(&kept).unwrap().len(), config.frame_size());
    }

    #[test]
    fn output_that_is_the_source_is_rejected_before_encoding() {
        // Given: an output path that names the source, directly or through a
        // different spelling of the same path.
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("Episode.mkv");
        std::fs::write(&source, b"original").unwrap();
        let mut config = default_config();
        config.source_path = source.clone();
        let aliases = [source.clone(), dir.path().join(".").join("Episode.mkv")];

        for alias in aliases {
            config.output_path = alias.clone();

            // When / Then: the encoder refuses before touching anything.
            let error = config
                .ensure_output_is_not_source()
                .expect_err("writing over the source must be rejected")
                .to_string();
            assert!(error.contains("source"), "{error}");
        }
        assert_eq!(std::fs::read(&source).unwrap(), b"original");

        // A distinct or not-yet-existing output is fine.
        config.output_path = dir.path().join("Episode - AI.mkv");
        config.ensure_output_is_not_source().unwrap();
    }

    /// An encoder for `output` whose FFmpeg copies stdin into its last
    /// argument, finishing through the direct (FFmpeg-only) plan.
    #[cfg(unix)]
    fn direct_encoder(dir: &Path, output: &str) -> (EncoderConfig, VideoEncoder) {
        let mut config = default_config();
        config.output_path = dir.join(output);
        config.width = 4;
        config.height = 2;
        let ffmpeg = fake_ffmpeg(
            dir,
            "ffmpeg",
            r#"for arg in "$@"; do out="$arg"; done; cat > "$out""#,
        );
        let plan = MuxPlan::direct(&config).unwrap();
        let encoder = VideoEncoder::spawn_with(&config, ffmpeg(), plan).unwrap();
        (config, encoder)
    }

    #[cfg(unix)]
    #[test]
    fn direct_output_replaces_an_existing_file_only_when_finished() {
        // Given: an MP4 encode over a file from an earlier run.
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder) = direct_encoder(dir.path(), "Episode - AI.mp4");
        std::fs::write(&config.output_path, b"earlier output").unwrap();
        let frame = vec![9_u8; config.frame_size()];
        encoder.write_frame(&frame).unwrap();

        // While encoding, the earlier file is untouched.
        assert_eq!(
            std::fs::read(&config.output_path).unwrap(),
            b"earlier output"
        );

        // When: the encode finishes.
        encoder.finish().unwrap();

        // Then: the new output replaced it, with a new file's permissions,
        // and no temp file is left.
        assert_eq!(std::fs::read(&config.output_path).unwrap(), frame);
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
        use std::os::unix::fs::PermissionsExt;
        let reference = dir.path().join("reference");
        std::fs::write(&reference, b"").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&config.output_path), mode(&reference));
    }

    #[cfg(unix)]
    #[test]
    fn abandoned_direct_encode_keeps_an_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder) = direct_encoder(dir.path(), "Episode - AI.mp4");
        std::fs::write(&config.output_path, b"earlier output").unwrap();
        encoder
            .write_frame(&vec![9_u8; config.frame_size()])
            .unwrap();

        drop(encoder);

        assert_eq!(
            std::fs::read(&config.output_path).unwrap(),
            b"earlier output"
        );
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn encode_cancelled_while_finishing_is_not_published() {
        let cancelled = AtomicBool::new(true);

        // Given: a direct and an mkvmerge encode, each over an earlier file.
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder) = direct_encoder(dir.path(), "Episode - AI.mp4");
        std::fs::write(&config.output_path, b"earlier output").unwrap();
        encoder
            .write_frame(&vec![9_u8; config.frame_size()])
            .unwrap();

        // When: the job is cancelled by the time the encode finishes.
        encoder.finish_unless_cancelled(&cancelled).unwrap();

        // Then: nothing is published and nothing is left behind.
        assert_eq!(
            std::fs::read(&config.output_path).unwrap(),
            b"earlier output"
        );
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());

        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder, _) = mkvmerge_encoder(dir.path(), "", 0);
        std::fs::write(&config.output_path, b"earlier output").unwrap();
        encoder
            .write_frame(&vec![9_u8; config.frame_size()])
            .unwrap();

        encoder.finish_unless_cancelled(&cancelled).unwrap();
        drop(encoder);

        assert!(!dir.path().join("mkvmerge-args").exists(), "mkvmerge ran");
        assert_eq!(
            std::fs::read(&config.output_path).unwrap(),
            b"earlier output"
        );
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn direct_mkv_cancelled_before_finish_skips_mkvpropedit_and_discards() {
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder) = direct_encoder(dir.path(), "Episode - AI.mkv");
        encoder
            .write_frame(&vec![9_u8; config.frame_size()])
            .unwrap();

        let marker = dir.path().join("mkvpropedit-ran");
        let mkvpropedit = fake_ffmpeg(
            dir.path(),
            "mkvpropedit",
            &format!("touch '{}'", marker.display()),
        );
        let cancelled = AtomicBool::new(true);

        let outcome = encoder
            .finish_unless_cancelled_with(&cancelled, mkvpropedit)
            .unwrap();

        assert_eq!(outcome, SinkFinish::Discarded);
        assert!(!marker.exists(), "mkvpropedit must not run when cancelled");
        assert!(!config.output_path.exists());
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn cancel_during_ffmpeg_finalize_stops_child_without_waiting_for_exit() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = default_config();
        config.output_path = dir.path().join("Episode - AI.mp4");
        config.width = 4;
        config.height = 2;
        let ffmpeg = fake_ffmpeg(
            dir.path(),
            "ffmpeg",
            r#"for arg in "$@"; do out="$arg"; done; cat > "$out"; exec sleep 5"#,
        );
        let plan = MuxPlan::direct(&config).unwrap();
        let mut encoder = VideoEncoder::spawn_with(&config, ffmpeg(), plan).unwrap();
        encoder
            .write_frame(&vec![9_u8; config.frame_size()])
            .unwrap();

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancelled);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cancel_trigger.store(true, Ordering::SeqCst);
        });

        let started = std::time::Instant::now();
        let outcome = encoder.finish_unless_cancelled(&cancelled).unwrap();
        let elapsed = started.elapsed();
        trigger.join().unwrap();

        assert_eq!(outcome, SinkFinish::Discarded);
        assert!(
            elapsed < Duration::from_secs(2),
            "finish_unless_cancelled waited {elapsed:?} instead of stopping FFmpeg on cancel"
        );
        assert!(!config.output_path.exists());
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn abandoned_encode_removes_the_partial_video_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let (config, mut encoder, _) = mkvmerge_encoder(dir.path(), "", 0);
        encoder
            .write_frame(&vec![0_u8; config.frame_size()])
            .unwrap();

        drop(encoder);

        assert!(!dir.path().join("mkvmerge-args").exists(), "mkvmerge ran");
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
        assert!(!config.output_path.exists());
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and an FFmpeg with NVENC"]
    fn nvenc_probe_passes_on_real_hardware() {
        for (codec, pixel_format) in [("hevc_nvenc", "p010le"), ("h264_nvenc", "yuv420p")] {
            let mut config = default_config();
            config.codec = codec.to_string();
            config.pixel_format = pixel_format.to_string();
            config
                .run_nvenc_probe(crate::runtime::command_for("ffmpeg"))
                .unwrap_or_else(|error| panic!("{codec}/{pixel_format}: {error}"));
        }
    }

    #[test]
    fn default_pixel_format_matches_selected_codec() {
        assert_eq!(default_pixel_format_for_codec("libx265"), "yuv420p10le");
        assert_eq!(default_pixel_format_for_codec("libx264"), "yuv420p");
        assert_eq!(default_pixel_format_for_codec("hevc_nvenc"), "p010le");
        assert_eq!(default_pixel_format_for_codec("h264_nvenc"), "yuv420p");
    }

    #[test]
    fn test_ffmpeg_args_nvenc_no_crf() {
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        let args = config.build_ffmpeg_args();

        assert!(
            !args.contains(&"-crf".to_string()),
            "NVENC args must not contain -crf, got: {:?}",
            args
        );
    }

    #[test]
    fn test_ffmpeg_args_nvenc_uses_the_same_bt709_conversion() {
        let mut config = default_config();
        config.codec = "hevc_nvenc".to_string();
        assert_eq!(video_filter(&config), video_filter(&default_config()));
    }

    #[test]
    fn test_ffmpeg_args_x265_preset() {
        let mut config = default_config();
        config.x265_preset = Some("slow".to_string());
        let args = config.build_ffmpeg_args();

        assert!(args.windows(2).any(|w| w[0] == "-preset" && w[1] == "slow"));
        assert!(args.contains(&"-crf".to_string()));
    }

    #[test]
    fn test_ffmpeg_args_no_preset_by_default() {
        let config = default_config();
        let args = config.build_ffmpeg_args();

        assert!(
            !args.contains(&"-preset".to_string()),
            "default config should not include -preset, got: {:?}",
            args
        );
    }

    #[test]
    fn test_frame_sink_write_frame_cpu_rgb() {
        let cmd_name = if cfg!(windows) { "cmd" } else { "cat" };
        let mut command = std::process::Command::new(cmd_name);
        if cfg!(windows) {
            command.args(["/C", "more"]);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = spawn_child(command).expect("failed to spawn mock encoder process");

        let stdin = child.stdin.take().expect("mock child stdin must be piped");
        let frame_size = 6usize;
        let mut encoder = VideoEncoder {
            child,
            stdin: Some(stdin),
            stderr: StderrTail::none(),
            frame_size,
            bit_depth: 8,
            config: EncoderConfig {
                output_path: null_path(),
                ..default_config()
            },
            mux: MuxPlan::Done,
            pool: FramePool::shared(),
        };

        let frame = Frame::CpuRgb {
            data: vec![0, 1, 2, 3, 4, 5],
            width: 1,
            height: 2,
            bit_depth: 8,
        };

        FrameSink::write_frame(&mut encoder, &frame).expect("FrameSink write should accept CpuRgb");
        FrameSink::finish(&mut encoder).expect("mock encoder should finish successfully");
    }

    #[cfg(unix)]
    #[test]
    fn released_frames_return_to_the_encoder_pool() {
        let mut command = std::process::Command::new("true");
        command.stdin(Stdio::null()).stdout(Stdio::null());
        let mut child = spawn_child(command).expect("failed to spawn mock encoder process");
        let _ = child.wait();
        let pool = FramePool::shared();
        let mut encoder = VideoEncoder {
            child,
            stdin: None,
            stderr: StderrTail::none(),
            frame_size: 6,
            bit_depth: 8,
            config: EncoderConfig {
                output_path: null_path(),
                ..default_config()
            },
            mux: MuxPlan::Done,
            pool: Arc::clone(&pool),
        };
        let data = pool.copy_u8(&[0, 1, 2, 3, 4, 5]);
        let pointer = data.as_ptr();

        FrameSink::release_frame(
            &mut encoder,
            Frame::CpuRgb {
                data,
                width: 1,
                height: 2,
                bit_depth: 8,
            },
        );

        let reused = pool.take_u8(6);
        assert_eq!(reused.as_ptr(), pointer);
    }

    fn capture_sink_bytes(bit_depth: u8, frame: &Frame) -> Vec<u8> {
        use std::io::Read;

        let mut command = std::process::Command::new("cat");
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = spawn_child(command).expect("failed to spawn mock encoder process");
        let stdin = child.stdin.take().expect("mock child stdin must be piped");
        let mut stdout = child
            .stdout
            .take()
            .expect("mock child stdout must be piped");
        let mut encoder = VideoEncoder {
            child,
            stdin: Some(stdin),
            stderr: StderrTail::none(),
            frame_size: if bit_depth > 8 { 6 } else { 3 },
            bit_depth,
            config: EncoderConfig {
                output_path: null_path(),
                ..default_config()
            },
            mux: MuxPlan::Done,
            pool: FramePool::shared(),
        };

        FrameSink::write_frame(&mut encoder, frame).expect("FrameSink write should succeed");
        FrameSink::finish(&mut encoder).expect("mock encoder should finish successfully");
        let mut written = Vec::new();
        stdout.read_to_end(&mut written).unwrap();
        written
    }

    #[cfg(unix)]
    #[test]
    fn frame_sink_narrows_16bit_frames_for_8bit_pipe() {
        let rgb48: Vec<u8> = [0u16, 0x8080, 0xFFFF]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        let frame = Frame::CpuRgb {
            data: rgb48,
            width: 1,
            height: 1,
            bit_depth: 16,
        };
        assert_eq!(capture_sink_bytes(8, &frame), vec![0, 128, 255]);
    }

    #[cfg(unix)]
    #[test]
    fn frame_sink_widens_8bit_frames_for_16bit_pipe() {
        let frame = Frame::CpuRgb {
            data: vec![0, 128, 255],
            width: 1,
            height: 1,
            bit_depth: 8,
        };
        let expected: Vec<u8> = [0u16, 0x8080, 0xFFFF]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        assert_eq!(capture_sink_bytes(16, &frame), expected);
    }

    #[test]
    #[ignore]
    fn test_encode_decode_roundtrip() {
        use crate::nodes::video_input::{extract_metadata, run_ffprobe, VideoDecoder};

        let source_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../1.mkv");
        assert!(
            source_path.exists(),
            "1.mkv not found at {}",
            source_path.display()
        );

        let probe = run_ffprobe(&source_path).unwrap();
        let (info, _metadata) = extract_metadata(&probe, &source_path).unwrap();

        let decoder = VideoDecoder::new(&source_path, &info, None).unwrap();
        let frames: Vec<_> = decoder
            .take(5)
            .collect::<Result<Vec<_>, _>>()
            .expect("should decode 5 frames");
        assert_eq!(frames.len(), 5);

        let tmp_dir = tempfile::tempdir().unwrap();
        let output_path = tmp_dir.path().join("test_output.mkv");

        let config = EncoderConfig {
            source_path: source_path.clone(),
            output_path: output_path.clone(),
            codec: "libx265".to_string(),
            crf: 28,
            pixel_format: "yuv420p10le".to_string(),
            width: info.width,
            height: info.height,
            fps: format!("{}/{}", (info.fps * 1001.0).round() as u64, 1001),
            bit_depth: info.bit_depth,
            cq_value: None,
            nvenc_preset: None,
            x265_preset: None,
            output_scales: Vec::new(),
            staging_owner: None,
            staged_output_hook: None,
            source_start_time: info.format_start_time,
        };

        let mut encoder = VideoEncoder::new(&config).unwrap();
        for frame in &frames {
            match frame {
                Frame::CpuRgb { data, .. } => {
                    encoder.write_frame(data).unwrap();
                }
                _ => panic!("expected CpuRgb frame"),
            }
        }
        encoder.finish().unwrap();

        assert!(output_path.exists(), "output file should exist");

        let out_probe = run_ffprobe(&output_path).unwrap();
        let (out_info, out_meta) = extract_metadata(&out_probe, &output_path).unwrap();

        assert_eq!(out_info.width, info.width);
        assert_eq!(out_info.height, info.height);

        println!(
            "output audio streams: {}, subtitle streams: {}, attachments: {}",
            out_meta.audio_streams.len(),
            out_meta.subtitle_streams.len(),
            out_meta.attachment_streams.len()
        );

        assert!(
            !out_meta.audio_streams.is_empty(),
            "audio streams should be preserved from source"
        );

        verify_output(&output_path, info.width, info.height).unwrap();
    }

    #[test]
    #[ignore = "requires ffmpeg with libx264 and libx265"]
    fn encoded_output_decodes_back_to_the_source_colors() {
        use crate::nodes::video_input::tests::{
            assert_quadrant_colors, quadrant_frame, rgb8_samples,
        };
        use crate::nodes::video_input::{extract_metadata, run_ffprobe, VideoDecoder};

        let (width, height) = (1280_u32, 720_u32);
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("source.mkv");
        let status = crate::runtime::command_for("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=size=1280x720:rate=1",
            ])
            .args(["-frames:v", "1"])
            .arg(&source_path)
            .status()
            .unwrap();
        assert!(status.success(), "failed to create the mux source");

        for (codec, pixel_format) in [("libx265", "yuv420p10le"), ("libx264", "yuv420p")] {
            let output_path = dir.path().join(format!("{codec}.mkv"));
            let config = EncoderConfig {
                source_path: source_path.clone(),
                output_path: output_path.clone(),
                codec: codec.to_string(),
                crf: 0,
                pixel_format: pixel_format.to_string(),
                width,
                height,
                fps: "24/1".to_string(),
                bit_depth: 8,
                cq_value: None,
                nvenc_preset: None,
                x265_preset: None,
                output_scales: Vec::new(),
                staging_owner: None,
                staged_output_hook: None,
                source_start_time: None,
            };
            let mut encoder = VideoEncoder::new(&config).unwrap();
            let rgb = quadrant_frame(width as usize, height as usize);
            for _ in 0..3 {
                encoder.write_frame(&rgb).unwrap();
            }
            encoder.finish().unwrap();

            let probe = run_ffprobe(&output_path).unwrap();
            let (info, _) = extract_metadata(&probe, &output_path).unwrap();
            assert_eq!(info.color_space.as_deref(), Some("bt709"), "{codec}");
            let frame = VideoDecoder::new(&output_path, &info, None)
                .unwrap()
                .next()
                .expect("one frame")
                .unwrap();
            assert_quadrant_colors(&rgb8_samples(frame), width as usize, height as usize, codec);
        }
    }

    /// Runs `ffprobe` with `args` on `path` and returns its parsed JSON.
    fn probe_json(path: &Path, args: &[&str]) -> serde_json::Value {
        let output = crate::runtime::command_for("ffprobe")
            .args(["-v", "error", "-of", "json"])
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "ffprobe failed for {path:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    #[test]
    #[ignore = "requires ffmpeg, ffprobe and mkvmerge; run with the repository bin/ on PATH"]
    fn mkv_output_keeps_copied_streams_interleaved_with_slow_video() {
        // Given: a source whose streams make FFmpeg's scheduler read ahead: a
        // font attachment (never has packets), a subtitle track with a single
        // line, and a second audio track that ends after one second.
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("source.mkv");
        let subtitles = dir.path().join("line.srt");
        let font = dir.path().join("font.ttf");
        let chapters = dir.path().join("chapters.txt");
        std::fs::write(&subtitles, "1\n00:00:00,500 --> 00:00:01,500\nonly line\n").unwrap();
        // Only the attachment's presence matters to the muxers, not its bytes.
        std::fs::write(&font, vec![0x5a_u8; 4096]).unwrap();
        std::fs::write(
            &chapters,
            ";FFMETADATA1\ntitle=Source Title\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=10000\n\
             title=OP\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=10000\nEND=20000\ntitle=Main\n",
        )
        .unwrap();
        let status = crate::runtime::command_for("ffmpeg")
            .args(["-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=24:duration=20",
            ])
            .args(["-f", "lavfi", "-i", "sine=f=440:duration=20"])
            .args(["-f", "lavfi", "-i", "sine=f=880:duration=1"])
            .arg("-i")
            .arg(&subtitles)
            .arg("-i")
            .arg(&chapters)
            .args(["-map", "0", "-map", "1", "-map", "2", "-map", "3"])
            .args(["-map_metadata", "4", "-map_chapters", "4"])
            .args(["-c:v", "libx264", "-c:a", "aac", "-c:s", "ass"])
            .arg("-attach")
            .arg(&font)
            .args(["-metadata:s:t", "mimetype=font/ttf"])
            .arg(&source_path)
            .status()
            .unwrap();
        assert!(status.success(), "failed to create the mux source");

        // When: the processed video arrives only after a warm-up pause, as it
        // does while an AI model loads.
        let output_path = dir.path().join("Episode - AI.mkv");
        let config = EncoderConfig {
            source_path: source_path.clone(),
            output_path: output_path.clone(),
            codec: "libx264".to_string(),
            crf: 30,
            pixel_format: "yuv420p".to_string(),
            width: 320,
            height: 240,
            fps: "24/1".to_string(),
            bit_depth: 8,
            cq_value: None,
            nvenc_preset: None,
            x265_preset: Some("ultrafast".to_string()),
            output_scales: Vec::new(),
            staging_owner: None,
            staged_output_hook: None,
            source_start_time: None,
        };
        let mut encoder = VideoEncoder::new(&config).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        let frame = vec![128_u8; config.frame_size()];
        for _ in 0..20 * 24 {
            encoder.write_frame(&frame).unwrap();
        }
        encoder.finish().unwrap();

        // Then: in file order, no audio packet is more than a second ahead of
        // the video written before it.
        let packets = probe_json(
            &output_path,
            &["-show_entries", "packet=stream_index,pts_time,pos"],
        );
        let mut packets: Vec<(u64, u64, f64)> = packets["packets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|packet| {
                Some((
                    packet["pos"].as_str()?.parse().ok()?,
                    packet["stream_index"].as_u64()?,
                    packet["pts_time"].as_str()?.parse().ok()?,
                ))
            })
            .collect();
        packets.sort_by_key(|&(pos, ..)| pos);
        let streams = probe_json(
            &output_path,
            &["-show_streams", "-show_chapters", "-show_format"],
        );
        let stream_types: Vec<&str> = streams["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stream| stream["codec_type"].as_str().unwrap())
            .collect();
        let audio_indices: Vec<u64> = (0..stream_types.len() as u64)
            .filter(|&index| stream_types[index as usize] == "audio")
            .collect();
        let mut last_video = None;
        let mut worst_lead = 0.0_f64;
        for (_, stream, pts) in &packets {
            if *stream == 0 {
                last_video = Some(*pts);
            } else if audio_indices.contains(stream) {
                worst_lead = worst_lead.max(pts - last_video.unwrap_or(0.0));
            }
        }
        assert!(
            worst_lead < 1.0,
            "audio leads the video by {worst_lead:.1}s"
        );

        // And: every copied stream, the chapters and the title survive, and
        // the video-only file is gone.
        assert_eq!(
            stream_types,
            ["video", "audio", "audio", "subtitle", "attachment"]
        );
        let chapter_titles: Vec<&str> = streams["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|chapter| chapter["tags"]["title"].as_str().unwrap())
            .collect();
        assert_eq!(chapter_titles, ["OP", "Main"]);
        assert_eq!(
            streams["format"]["tags"]["title"].as_str(),
            Some("Source Title")
        );
        assert_eq!(streams["streams"][0]["disposition"]["default"], 1);
        assert_eq!(temp_files_in(dir.path()), Vec::<String>::new());
    }

    #[test]
    #[ignore = "requires ffmpeg, ffprobe and mkvmerge; run with the repository bin/ on PATH"]
    fn mkv_output_preserves_source_start_offset_alignment() {
        use crate::nodes::video_input::{extract_metadata, run_ffprobe, VideoDecoder};

        let dir = tempfile::tempdir().unwrap();

        // 1. Matroska source whose video and audio start at 5.0 s.
        let mkv_source = dir.path().join("offset_5s.mkv");
        let status = crate::runtime::command_for("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=24:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:duration=2",
                "-vf",
                "setpts=PTS+5/TB",
                "-af",
                "asetpts=PTS+5/TB",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-copyts",
            ])
            .arg(&mkv_source)
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "failed to create 5s-offset MKV source");

        // 2. MPEG-TS source whose start offset is normalized by mkvmerge itself.
        let ts_source = dir.path().join("offset_5s.ts");
        let status = crate::runtime::command_for("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=24:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:duration=2",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-output_ts_offset",
                "5.0",
            ])
            .arg(&ts_source)
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "failed to create 5s-offset TS source");

        for (label, source_path, pass_start_time) in [
            ("mkv-with-format-start-time", &mkv_source, true),
            ("mkv-from-identify-fallback", &mkv_source, false),
            ("ts-with-format-start-time", &ts_source, true),
        ] {
            let probe = run_ffprobe(source_path).unwrap();
            let (info, _) = extract_metadata(&probe, source_path).unwrap();
            let output_path = dir.path().join(format!("out_{label}.mkv"));
            let config = EncoderConfig {
                source_path: source_path.clone(),
                output_path: output_path.clone(),
                codec: "libx264".to_string(),
                crf: 30,
                pixel_format: "yuv420p".to_string(),
                width: info.width,
                height: info.height,
                fps: "24/1".to_string(),
                bit_depth: info.bit_depth,
                cq_value: None,
                nvenc_preset: None,
                x265_preset: Some("ultrafast".to_string()),
                output_scales: Vec::new(),
                staging_owner: None,
                staged_output_hook: None,
                source_start_time: pass_start_time.then_some(info.format_start_time).flatten(),
            };
            let decoder = VideoDecoder::new(source_path, &info, None).unwrap();
            let mut encoder = VideoEncoder::new(&config).unwrap();
            for frame in decoder {
                let Frame::CpuRgb { data, .. } = frame.unwrap() else {
                    panic!("expected CpuRgb frame");
                };
                encoder.write_frame(&data).unwrap();
            }
            encoder.finish().unwrap();

            let probed = probe_json(
                &output_path,
                &[
                    "-count_packets",
                    "-show_entries",
                    "stream=codec_type,start_time,nb_read_packets",
                ],
            );
            let streams = probed["streams"].as_array().unwrap();
            let video = streams
                .iter()
                .find(|s| s["codec_type"].as_str() == Some("video"))
                .unwrap();
            let audio = streams
                .iter()
                .find(|s| s["codec_type"].as_str() == Some("audio"))
                .unwrap();
            let video_start: f64 = video["start_time"].as_str().unwrap().parse().unwrap();
            let audio_start: f64 = audio["start_time"].as_str().unwrap().parse().unwrap();
            let audio_packets: u64 = audio["nb_read_packets"].as_str().unwrap().parse().unwrap();

            assert!(
                audio_packets > 50,
                "{label}: expected copied audio packets, got {audio_packets}"
            );
            assert!(
                (audio_start - video_start).abs() < 0.05,
                "{label}: video starts at {video_start:.3}s while audio starts at {audio_start:.3}s"
            );
        }
    }

    #[test]
    fn test_add_mkv_statistics_tags_skips_non_mkv() {
        let tmp = tempfile::NamedTempFile::with_suffix(".mp4").unwrap();
        add_mkv_statistics_tags(tmp.path());
    }

    #[test]
    fn test_add_mkv_statistics_tags_handles_missing_tool() {
        let tmp = tempfile::NamedTempFile::with_suffix(".mkv").unwrap();
        add_mkv_statistics_tags(tmp.path());
    }

    #[test]
    fn staged_output_hook_records_target_and_temp_file_paths() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mkv");
        std::fs::write(&source, b"synthetic source").unwrap();
        let output = dir.path().join("computed").join("Episode 01.mkv");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();

        let recorded: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&recorded);
        let hook = StagedOutputHook::new(move |path| {
            seen.lock().unwrap().push(path.to_path_buf());
            Ok(())
        });

        let mut node = VideoOutputNode::new();
        let ctx = ExecutionContext {
            staged_output_hook: Some(hook.clone()),
            ..ExecutionContext::default()
        };
        let inputs = HashMap::from([
            ("source_path".to_string(), PortData::Path(source.clone())),
            ("output_path".to_string(), PortData::Path(output.clone())),
        ]);
        node.execute(&inputs, &ctx).unwrap();
        assert_eq!(
            recorded.lock().unwrap().as_slice(),
            std::slice::from_ref(&output)
        );

        recorded.lock().unwrap().clear();
        let mut config = default_config();
        config.source_path = source;
        config.output_path = output.clone();
        config.staging_owner = Some("job-42".to_string());
        config.staged_output_hook = Some(hook);

        let staged = config.reserve_temp_beside_output("video", "mkv").unwrap();
        let paths = recorded.lock().unwrap().clone();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], output);
        assert_eq!(paths[1], staged.to_path_buf());
        assert!(staged.exists());
    }

    fn test_source_path() -> PathBuf {
        std::env::temp_dir().join("source.mkv")
    }

    fn test_output_path() -> PathBuf {
        std::env::temp_dir().join("output.mkv")
    }

    fn null_path() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from("NUL")
        } else {
            PathBuf::from("/dev").join("null")
        }
    }
}
