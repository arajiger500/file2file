//! FFmpeg/FFprobe routes. Argument construction is pure so that it can be tested directly.
use crate::converter::{ConversionRequest, FileProbeResult};
use crate::process::Deadline;
use crate::sidecar::{get_binary_command, run_engine, EngineRun};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};
use tauri::Emitter;

/// Progress arrives about twice a second, so this much silence means FFmpeg is stuck.
const STALL_LIMIT: Duration = Duration::from_secs(15 * 60);
pub const PROGRESS_EVENT: &str = "conversion-progress";

#[derive(Debug, Clone, Serialize)]
struct Progress {
    job_id: String,
    fraction: f64,
}

#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    duration: f64,
    format_name: String,
    /// Dimensions of the first real video stream; embedded cover art does not count.
    video: Option<(u32, u32)>,
    audio: Option<AudioStream>,
    subtitles: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct AudioStream {
    codec: String,
    channels: u32,
    sample_rate: u32,
    sample_format: String,
    bits: u32,
}

impl AudioStream {
    fn is_lossless(&self) -> bool {
        self.codec.starts_with("pcm_")
            || matches!(
                self.codec.as_str(),
                "flac" | "alac" | "wavpack" | "ape" | "tta" | "truehd" | "mlp"
            )
    }
}

fn is_bitmap_subtitle(codec: &str) -> bool {
    matches!(
        codec,
        "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub" | "dvb_teletext"
    )
}

impl MediaInfo {
    fn from_ffprobe(json: &Value) -> Result<Self, String> {
        let streams = json["streams"]
            .as_array()
            .ok_or("No streams found in file")?;
        // FFprobe reports numbers as strings in some fields and as numbers in others.
        let number = |value: &Value| {
            value
                .as_f64()
                .or_else(|| value.as_str()?.parse().ok())
                .unwrap_or(0.0)
        };
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        let of_type = |kind: &'static str| {
            streams
                .iter()
                .filter(move |stream| stream["codec_type"] == kind)
        };
        Ok(Self {
            duration: number(&json["format"]["duration"]),
            format_name: json["format"]["format_name"]
                .as_str()
                .unwrap_or("unknown")
                .to_string(),
            video: of_type("video")
                .find(|stream| stream["disposition"]["attached_pic"] != 1)
                .map(|stream| {
                    (
                        number(&stream["width"]) as u32,
                        number(&stream["height"]) as u32,
                    )
                }),
            audio: of_type("audio").next().map(|stream| AudioStream {
                codec: text(&stream["codec_name"]),
                channels: number(&stream["channels"]) as u32,
                sample_rate: number(&stream["sample_rate"]) as u32,
                sample_format: text(&stream["sample_fmt"]),
                bits: number(&stream["bits_per_raw_sample"]).max(number(&stream["bits_per_sample"]))
                    as u32,
            }),
            subtitles: of_type("subtitle")
                .map(|stream| text(&stream["codec_name"]))
                .collect(),
        })
    }

    pub fn summary(&self) -> FileProbeResult {
        let (width, height) = self.video.unwrap_or_default();
        FileProbeResult {
            has_video: self.video.is_some(),
            has_audio: self.audio.is_some(),
            has_subtitle: !self.subtitles.is_empty(),
            duration: self.duration,
            width,
            height,
            format_name: self.format_name.clone(),
        }
    }

    /// Why this input cannot produce `target`, if it cannot.
    pub fn blocker(&self, target: &str) -> Option<String> {
        match target {
            "srt" if self.subtitles.is_empty() => {
                Some("The input contains no embedded subtitle stream to extract.".into())
            }
            "srt" if self.first_text_subtitle().is_none() => Some(
                "The embedded subtitles are images, which cannot be converted to SRT text.".into(),
            ),
            "srt" => None,
            _ if is_audio_target(target) => self.audio.is_none().then(|| {
                format!(
                    "This file contains no audio track, so it cannot be converted to {}.",
                    target.to_uppercase()
                )
            }),
            _ => self
                .video
                .is_none()
                .then(|| "The input contains no video stream.".into()),
        }
    }

    fn first_text_subtitle(&self) -> Option<usize> {
        self.subtitles
            .iter()
            .position(|codec| !is_bitmap_subtitle(codec))
    }
}

pub async fn probe<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    path: &Path,
    cancellation: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<MediaInfo, String> {
    let path = dunce::canonicalize(path).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err("Input must be a regular file".into());
    }
    let mut command = get_binary_command(app, "ffprobe").await?;
    command.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-i",
    ]);
    command.arg(path);
    let output = crate::process::run(
        command,
        Duration::from_secs(15),
        4 * 1024 * 1024,
        cancellation,
    )
    .await?;
    if !output.success {
        return Err(output.error_text());
    }
    let json: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Failed to parse ffprobe output: {e}"))?;
    MediaInfo::from_ffprobe(&json)
}

fn is_audio_target(target: &str) -> bool {
    matches!(
        target,
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "opus"
    )
}

pub async fn convert<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    job_id: &str,
    req: &ConversionRequest,
    input: &Path,
    output: &Path,
) -> Result<Vec<String>, String> {
    let info = probe(app, input, Some(state.subscribe(job_id)?)).await?;
    let target = output
        .extension()
        .and_then(|e| e.to_str())
        .ok_or("Missing media format")?;
    if let Some(reason) = info.blocker(target) {
        return Err(reason);
    }
    let encode = Encode {
        app,
        state,
        job_id,
        input,
        duration: info.duration,
    };

    let mut warnings = Vec::new();
    let channels = info.audio.as_ref().map_or(0, |audio| audio.channels);
    if channels > 6 && matches!(target, "aac" | "m4a" | "mp4" | "mov" | "mkv") {
        warnings.push(format!("{channels}-channel audio was mixed down to 5.1."));
    }

    if is_audio_target(target) {
        let args = audio_args(target, req, info.audio.as_ref().ok_or("No audio track")?);
        encode.run(args, req, output).await?;
        return Ok(warnings);
    }
    if target == "srt" {
        let index = info.first_text_subtitle().ok_or("No text subtitles")?;
        let map = format!("0:s:{index}");
        encode
            .run(strings(["-map", &map, "-c:s", "srt"]), req, output)
            .await?;
        return Ok(Vec::new());
    }
    if target == "gif" {
        // Two runs: building the palette inside one filter graph buffers every decoded frame.
        let frames = format!("fps=12,{}", fit_filter(req, false));
        let palette = output.with_file_name("palette.png");
        let generate = format!("{frames},palettegen=max_colors=128");
        encode
            .run(
                strings(["-map", "0:V:0", "-vf", &generate, "-update", "1"]),
                req,
                &palette,
            )
            .await?;
        let palette = palette.to_str().ok_or("Workspace path is not Unicode")?;
        let apply = format!("[0:V:0]{frames}[frames];[frames][1:v]paletteuse");
        encode
            .run(
                strings(["-i", palette, "-filter_complex", &apply]),
                req,
                output,
            )
            .await?;
        return Ok(Vec::new());
    }

    if let Some(encoder) = hardware_encoder(req, target) {
        let software_warnings = warnings.clone();
        let args = video_args(target, req, &info, encoder, &mut warnings);
        match encode.run(args, req, output).await {
            Ok(()) => return Ok(warnings),
            Err(error) => {
                state.check(job_id)?;
                let reason = crate::errors::shorten(error.lines().next().unwrap_or(""), 160);
                warnings = software_warnings;
                warnings.push(format!(
                    "Hardware encoder {encoder} failed, so software encoding was used: {reason}"
                ));
            }
        }
    }
    let encoder = software_encoder(req, target);
    let args = video_args(target, req, &info, encoder, &mut warnings);
    encode.run(args, req, output).await?;
    Ok(warnings)
}

struct Encode<'a, R: tauri::Runtime> {
    app: &'a tauri::AppHandle<R>,
    state: &'a crate::AppState,
    job_id: &'a str,
    input: &'a Path,
    duration: f64,
}

impl<R: tauri::Runtime> Encode<'_, R> {
    async fn run(
        &self,
        codec_args: Vec<String>,
        req: &ConversionRequest,
        output: &Path,
    ) -> Result<(), String> {
        let input = self.input.to_str().ok_or("Input path is not Unicode")?;
        let output = output.to_str().ok_or("Output path is not Unicode")?;
        let mut args = strings([
            "-nostdin",
            "-v",
            "error",
            "-nostats",
            "-progress",
            "pipe:1",
            "-y",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
            input,
        ]);
        args.extend(codec_args);
        let source = if req.strip_metadata { "-1" } else { "0" };
        args.extend(strings(["-map_metadata", source]));
        if req.strip_metadata {
            args.extend(strings(["-map_chapters", "-1"]));
        }
        args.push(output.to_string());

        let (app, job_id, duration) = (self.app.clone(), self.job_id.to_string(), self.duration);
        let mut last_emit = Instant::now();
        let on_line = move |line: &str| {
            let Some(fraction) = progress_fraction(line, duration) else {
                return;
            };
            if last_emit.elapsed() < Duration::from_millis(250) {
                return;
            }
            last_emit = Instant::now();
            let job_id = job_id.clone();
            let _ = app.emit(PROGRESS_EVENT, Progress { job_id, fraction });
        };
        let result = run_engine(
            self.app,
            self.state,
            self.job_id,
            EngineRun::new("ffmpeg")
                .args(args)
                .deadline(Deadline::Idle(STALL_LIMIT))
                .on_line(Box::new(on_line)),
        )
        .await?;
        if result.success {
            Ok(())
        } else {
            Err(result.error_text())
        }
    }
}

fn progress_fraction(line: &str, duration: f64) -> Option<f64> {
    let microseconds: f64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    (duration > 0.0).then(|| (microseconds / 1_000_000.0 / duration).clamp(0.0, 1.0))
}

fn strings<const N: usize>(args: [&str; N]) -> Vec<String> {
    args.map(str::to_owned).to_vec()
}

fn bitrate_kbps(req: &ConversionRequest) -> u32 {
    req.audio_bitrate
        .as_deref()
        .and_then(|rate| rate.trim_end_matches('k').parse().ok())
        .unwrap_or(192)
}

fn audio_args(target: &str, req: &ConversionRequest, source: &AudioStream) -> Vec<String> {
    let mut args = strings(["-map", "0:a:0"]);
    let bitrate = bitrate_kbps(req);
    let channels = source.channels.max(1);
    let codec: Vec<String> = match target {
        "wav" => strings([
            "-c:a",
            // Keep the precision of lossless sources; lossy ones have none to keep.
            match (source.is_lossless(), source.sample_format.as_str()) {
                (true, "flt" | "fltp" | "dbl" | "dblp") => "pcm_f32le",
                (true, _) if source.bits > 24 => "pcm_s32le",
                (true, _) if source.bits > 16 => "pcm_s24le",
                _ => "pcm_s16le",
            },
            "-rf64",
            "auto",
        ]),
        "flac" if source.is_lossless() => strings(["-c:a", "flac"]),
        // Decoded lossy audio is floating point, which FLAC would pad to 24 bits.
        "flac" => strings(["-c:a", "flac", "-sample_fmt", "s16"]),
        "mp3" => strings(["-c:a", "libmp3lame", "-b:a", &format!("{bitrate}k")]),
        "ogg" => {
            // Vorbis only accepts bitrates inside a per-channel, per-rate window.
            let rate = bitrate.clamp(32 * channels, 240 * channels);
            let mut args = strings(["-c:a", "libvorbis", "-b:a", &format!("{rate}k")]);
            if !matches!(source.sample_rate, 44_100 | 48_000) {
                args.extend(strings(["-ar", "48000"]));
            }
            args
        }
        "opus" => opus_args(bitrate, channels),
        _ => aac_args(bitrate),
    };
    args.extend(codec);
    if target == "m4a" {
        args.extend(strings(["-movflags", "+faststart"]));
    }
    args
}

/// Layouts outside this list either fail to encode or play back with swapped speakers.
fn aac_args(bitrate: u32) -> Vec<String> {
    strings([
        "-c:a",
        "aac",
        "-b:a",
        &format!("{bitrate}k"),
        "-af",
        "aformat=channel_layouts=5.1|5.0|4.0|3.0|stereo|mono",
    ])
}

fn opus_args(bitrate: u32, channels: u32) -> Vec<String> {
    strings([
        "-c:a",
        "libopus",
        "-b:a",
        &format!("{}k", bitrate.min(256 * channels)),
        // libopus rejects layouts such as 5.1(side), which is what AC-3 tracks use.
        "-af",
        "aformat=channel_layouts=7.1|6.1|5.1|5.0|quad|3.0|stereo|mono",
    ])
}

/// Fit inside the requested box without distortion. Portrait sources get a portrait box, and
/// dimensions stay even because 4:2:0 encoders reject odd ones.
fn fit_filter(req: &ConversionRequest, even: bool) -> String {
    let requested = req
        .resolution
        .as_deref()
        .and_then(|resolution| resolution.split_once('x'));
    match (requested, even) {
        (Some((w, h)), _) => format!(
            "scale=w='if(gte(iw,ih),{w},{h})':h='if(gte(iw,ih),{h},{w})':\
             force_original_aspect_ratio=decrease:force_divisible_by=2:flags=lanczos"
        ),
        (None, true) => "scale=w='max(2,trunc(iw/2)*2)':h='max(2,trunc(ih/2)*2)'".into(),
        (None, false) => "scale=iw:ih:flags=lanczos".into(),
    }
}

fn hardware_encoder<'a>(req: &'a ConversionRequest, target: &str) -> Option<&'a str> {
    let encoder = req.selected_encoder.as_deref()?;
    let is_hardware = ["_nvenc", "_qsv", "_amf", "_videotoolbox"]
        .iter()
        .any(|suffix| encoder.ends_with(suffix));
    (req.hardware_accel && is_hardware && matches!(target, "mp4" | "mov" | "mkv"))
        .then_some(encoder)
}

fn software_encoder(req: &ConversionRequest, target: &str) -> &'static str {
    match target {
        "webm" => "libvpx-vp9",
        "avi" => "mpeg4",
        // Also covers a failed HEVC hardware encoder: keep the codec the user asked for.
        _ => match req.selected_encoder.as_deref() {
            Some("libx265") => "libx265",
            Some("hevc_nvenc") if req.hardware_accel => "libx265",
            _ => "libx264",
        },
    }
}

/// Translate the CRF slider (0 best, 51 smallest) to each encoder's own quality scale.
fn quality_args(encoder: &str, crf: u32) -> Vec<String> {
    let value = crf.to_string();
    match encoder {
        "libx264" | "libx265" => strings(["-crf", &value]),
        // VP9 counts to 63, and needs a zero bitrate for pure constant quality.
        "libvpx-vp9" => strings([
            "-crf",
            &(crf as f64 * 63.0 / 51.0).round().to_string(),
            "-b:v",
            "0",
        ]),
        // MPEG-4 has no CRF. Doubling its quantizer matches about six CRF steps.
        "mpeg4" => {
            let quantizer = 2f64.powf((crf as f64 - 12.0) / 6.0).round();
            strings(["-q:v", &quantizer.clamp(2.0, 31.0).to_string()])
        }
        // VideoToolbox runs the other way: 100 is best.
        _ if encoder.ends_with("_videotoolbox") => {
            strings(["-q:v", &(100 - crf * 3 / 2).to_string()])
        }
        _ if encoder.ends_with("_nvenc") => strings(["-rc", "vbr", "-cq", &value, "-b:v", "0"]),
        _ if encoder.ends_with("_amf") => strings(["-rc", "cqp", "-qp_i", &value, "-qp_p", &value]),
        _ => strings(["-global_quality", &value]),
    }
}

fn video_args(
    target: &str,
    req: &ConversionRequest,
    info: &MediaInfo,
    encoder: &str,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let mut args = strings(["-map", "0:V:0", "-map", "0:a?"]);

    let (text_codec, copies_bitmaps) = match target {
        "mkv" => ("srt", true),
        "mp4" | "mov" => ("mov_text", false),
        "webm" => ("webvtt", false),
        _ => ("", false),
    };
    let mut subtitle_args = Vec::new();
    let mut kept = 0;
    for (index, codec) in info.subtitles.iter().enumerate() {
        let output_codec = if is_bitmap_subtitle(codec) {
            if !copies_bitmaps {
                continue;
            }
            "copy"
        } else if text_codec.is_empty() {
            continue;
        } else if target == "mkv" && matches!(codec.as_str(), "ass" | "ssa" | "subrip") {
            "copy"
        } else {
            text_codec
        };
        args.extend(strings(["-map", &format!("0:s:{index}")]));
        subtitle_args.extend(strings([&format!("-c:s:{kept}"), output_codec]));
        kept += 1;
    }
    if kept < info.subtitles.len() {
        warnings.push(format!(
            "{} of {} subtitle tracks were dropped because {} cannot store them.",
            info.subtitles.len() - kept,
            info.subtitles.len(),
            target.to_uppercase()
        ));
    }

    args.extend(strings(["-c:v", encoder]));
    if encoder != "libvpx-vp9" {
        args.extend(strings(["-pix_fmt", "yuv420p"]));
    }
    match encoder {
        "libx264" | "libx265" => args.extend(strings(["-preset", "medium"])),
        "libvpx-vp9" => args.extend(strings([
            "-deadline",
            "good",
            "-cpu-used",
            "3",
            "-row-mt",
            "1",
        ])),
        _ => (),
    }
    args.extend(quality_args(encoder, req.crf.unwrap_or(23)));
    args.extend(strings(["-vf", &fit_filter(req, true)]));

    let bitrate = bitrate_kbps(req);
    let channels = info.audio.as_ref().map_or(2, |audio| audio.channels.max(1));
    args.extend(match target {
        "webm" => opus_args(bitrate, channels),
        "avi" => strings(["-c:a", "libmp3lame", "-b:a", &format!("{bitrate}k")]),
        _ => aac_args(bitrate),
    });
    args.extend(subtitle_args);
    if matches!(target, "mp4" | "mov") {
        args.extend(strings(["-movflags", "+faststart"]));
        if encoder == "libx265" || encoder.starts_with("hevc") {
            // Apple players only accept HEVC under this tag.
            args.extend(strings(["-tag:v", "hvc1"]));
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(target: &str) -> ConversionRequest {
        ConversionRequest::new("input.mkv", target)
    }

    fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let index = args.iter().position(|arg| arg == flag)?;
        args.get(index + 1).map(String::as_str)
    }

    #[test]
    fn quality_slider_points_the_same_way_for_every_encoder() {
        let number = |encoder: &str, crf: u32, flag: &str| -> f64 {
            value_after(&quality_args(encoder, crf), flag)
                .unwrap()
                .parse()
                .unwrap()
        };
        for (encoder, flag) in [
            ("libx264", "-crf"),
            ("libvpx-vp9", "-crf"),
            ("mpeg4", "-q:v"),
            ("h264_nvenc", "-cq"),
            ("h264_amf", "-qp_i"),
            ("h264_qsv", "-global_quality"),
        ] {
            assert!(
                number(encoder, 40, flag) > number(encoder, 18, flag),
                "{encoder}"
            );
        }
        let encoder = "h264_videotoolbox";
        assert!(number(encoder, 18, "-q:v") > number(encoder, 40, "-q:v"));
        assert!(number(encoder, 51, "-q:v") >= 1.0);
    }

    #[test]
    fn software_codec_choice_does_not_require_hardware_acceleration() {
        let mut req = request("mp4");
        req.selected_encoder = Some("libx265".into());
        assert_eq!(software_encoder(&req, "mp4"), "libx265");
        assert_eq!(software_encoder(&req, "webm"), "libvpx-vp9");
        req.hardware_accel = true;
        assert_eq!(hardware_encoder(&req, "mp4"), None);
        req.selected_encoder = Some("h264_nvenc".into());
        assert_eq!(hardware_encoder(&req, "mp4"), Some("h264_nvenc"));
        assert_eq!(hardware_encoder(&req, "webm"), None);
        req.hardware_accel = false;
        assert_eq!(hardware_encoder(&req, "mp4"), None);
        assert_eq!(software_encoder(&req, "mp4"), "libx264");
    }

    #[test]
    fn bitrates_stay_inside_codec_limits() {
        let mut req = request("ogg");
        req.audio_bitrate = Some("320k".into());
        let mono = AudioStream {
            codec: "pcm_s16le".into(),
            channels: 1,
            sample_rate: 8_000,
            ..Default::default()
        };
        let ogg = audio_args("ogg", &req, &mono);
        assert_eq!(value_after(&ogg, "-b:a"), Some("240k"));
        assert_eq!(value_after(&ogg, "-ar"), Some("48000"));
        let opus = audio_args("opus", &req, &mono);
        assert_eq!(value_after(&opus, "-b:a"), Some("256k"));
        let cinema = AudioStream {
            channels: 8,
            ..mono
        };
        req.audio_bitrate = Some("64k".into());
        let ogg = audio_args("ogg", &req, &cinema);
        assert_eq!(value_after(&ogg, "-b:a"), Some("256k"));
    }

    #[test]
    fn probe_ignores_cover_art_and_reports_unusable_subtitles() {
        let info = MediaInfo::from_ffprobe(&json!({
            "streams": [
                {"codec_type": "audio", "codec_name": "flac", "channels": 2,
                 "sample_rate": "96000", "sample_fmt": "s32", "bits_per_raw_sample": "24"},
                {"codec_type": "video", "codec_name": "mjpeg", "width": 500, "height": 500,
                 "disposition": {"attached_pic": 1}},
                {"codec_type": "subtitle", "codec_name": "hdmv_pgs_subtitle"}
            ],
            "format": {"duration": "12.5", "format_name": "flac"}
        }))
        .unwrap();
        let summary = info.summary();
        assert!(summary.has_audio && !summary.has_video && summary.has_subtitle);
        assert_eq!(summary.duration, 12.5);
        assert!(info.blocker("mp4").is_some());
        assert!(info.blocker("srt").unwrap().contains("images"));
        assert!(info.blocker("wav").is_none());
        let audio = info.audio.unwrap();
        let wav = audio_args("wav", &request("wav"), &audio);
        assert_eq!(value_after(&wav, "-c:a"), Some("pcm_s24le"));
    }

    #[test]
    fn progress_lines_become_bounded_fractions() {
        assert_eq!(progress_fraction("out_time_us=5000000", 10.0), Some(0.5));
        assert_eq!(progress_fraction("out_time_us=99000000", 10.0), Some(1.0));
        assert_eq!(progress_fraction("out_time_us=N/A", 10.0), None);
        assert_eq!(progress_fraction("out_time_us=5000000", 0.0), None);
        assert_eq!(progress_fraction("progress=continue", 10.0), None);
    }
}
