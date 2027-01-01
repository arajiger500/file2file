//! FFmpeg routes with the awkward but common inputs that break naive command lines.
mod common;
use common::Lab;

async fn streams(lab: &Lab, file: &str, entries: &str) -> String {
    let args = [
        "-v",
        "error",
        "-show_entries",
        entries,
        "-of",
        "compact=p=0:nk=1",
        file,
    ];
    lab.engine("ffprobe", &args).await
}

#[tokio::test]
#[ignore = "requires FFmpeg and FFprobe"]
async fn videos_with_odd_sizes_and_subtitles_reach_every_target() {
    let lab = Lab::new();
    std::fs::write(
        lab.path("cues.srt"),
        "1\n00:00:00,000 --> 00:00:00,800\nMerhaba dünya\n",
    )
    .unwrap();
    lab.engine(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=321x241:r=10:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=r=48000:d=1",
            "-i",
            "cues.srt",
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "2",
            "-af",
            "aformat=channel_layouts=5.1(side)",
            "-c:v",
            "ffv1",
            "-c:a",
            "flac",
            "-c:s",
            "srt",
            "source.mkv",
        ],
    )
    .await;
    for target in [
        "mp4", "webm", "mov", "avi", "gif", "mp3", "wav", "flac", "srt",
    ] {
        lab.converted("source.mkv", target, |_| ()).await;
    }
    let mp4 = lab.path("source_converted.mp4");
    let mp4 = mp4.to_str().unwrap();
    let video = streams(&lab, mp4, "stream=width,height,pix_fmt").await;
    assert!(video.contains("320|240|yuv420p"), "{video}");
    let codecs = streams(&lab, mp4, "stream=codec_name").await;
    assert_eq!(codecs, "h264\naac\nmov_text");
    let srt = std::fs::read_to_string(lab.path("source_converted.srt")).unwrap();
    assert!(srt.contains("Merhaba dünya"));

    // MP4 subtitles cannot be copied into Matroska; GIF has no sound to map.
    lab.converted(mp4, "mkv", |_| ()).await;
    for target in ["mp4", "webm", "png", "webp"] {
        lab.converted("source_converted.gif", target, |_| ()).await;
    }
}

#[tokio::test]
#[ignore = "requires FFmpeg and FFprobe"]
async fn portrait_video_keeps_its_shape_when_scaled() {
    let lab = Lab::new();
    lab.engine(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=540x960:r=5:d=1",
            "phone.mp4",
        ],
    )
    .await;
    let output = lab
        .converted("phone.mp4", "webm", |r| {
            r.resolution = Some("1280x720".into())
        })
        .await;
    let size = streams(&lab, &output, "stream=width,height").await;
    let (width, height) = size.split_once('|').unwrap();
    let (width, height): (f64, f64) = (width.parse().unwrap(), height.parse().unwrap());
    assert!((width / height - 540.0 / 960.0).abs() < 0.01, "{size}");
    assert!(height <= 1280.0, "{size}");
}

#[tokio::test]
#[ignore = "requires FFmpeg and FFprobe"]
async fn quality_setting_affects_every_video_target() {
    let lab = Lab::new();
    lab.engine(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x240:r=10:d=1",
            "-c:v",
            "ffv1",
            "s.mkv",
        ],
    )
    .await;
    for target in ["mp4", "webm", "avi", "mov"] {
        let mut sizes = Vec::new();
        for crf in [10, 45] {
            let output = lab.converted("s.mkv", target, |r| r.crf = Some(crf)).await;
            sizes.push(std::fs::metadata(output).unwrap().len());
        }
        assert!(sizes[0] > sizes[1], "{target}: {sizes:?}");
    }
}

#[tokio::test]
#[ignore = "requires FFmpeg and FFprobe"]
async fn audio_layouts_and_rates_reach_every_target() {
    let lab = Lab::new();
    for (name, rate, channels, sample) in [
        ("voice.wav", "8000", "1", "pcm_s16le"),
        ("studio.wav", "96000", "2", "pcm_s24le"),
        ("surround.wav", "44100", "6", "pcm_s16le"),
        ("cinema.wav", "48000", "8", "pcm_s16le"),
    ] {
        let source = format!("sine=r={rate}:d=0.5");
        lab.engine(
            "ffmpeg",
            &[
                "-v", "error", "-f", "lavfi", "-i", &source, "-ac", channels, "-c:a", sample, name,
            ],
        )
        .await;
        for target in ["mp3", "flac", "aac", "ogg", "m4a", "opus"] {
            for bitrate in ["64k", "320k"] {
                lab.converted(name, target, |r| r.audio_bitrate = Some(bitrate.into()))
                    .await;
            }
        }
    }
    // A lossless route must keep all 24 bits, and a lossy source gains nothing from them.
    let flac = lab.path("studio_converted.flac");
    let wav = lab.converted(flac.to_str().unwrap(), "wav", |_| ()).await;
    assert_eq!(
        streams(&lab, &wav, "stream=codec_name,sample_rate").await,
        "pcm_s24le|96000"
    );
    let mp3 = lab.path("voice_converted.mp3");
    let flac = lab.converted(mp3.to_str().unwrap(), "flac", |_| ()).await;
    assert_eq!(streams(&lab, &flac, "stream=sample_fmt").await, "s16");
}

#[tokio::test]
#[ignore = "requires FFmpeg and FFprobe"]
async fn cover_art_is_not_mistaken_for_video() {
    let lab = Lab::new();
    lab.engine(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=d=0.5",
            "-f",
            "lavfi",
            "-i",
            "color=red:s=64x64:d=0.04",
            "-map",
            "0",
            "-map",
            "1",
            "-c:v",
            "png",
            "-disposition:v",
            "attached_pic",
            "-metadata",
            "title=Song",
            "song.mp3",
        ],
    )
    .await;
    for target in ["wav", "flac", "m4a", "ogg", "opus", "aac"] {
        lab.converted("song.mp3", target, |_| ()).await;
    }
    let m4a = lab.path("song_converted.m4a");
    let kept = streams(&lab, m4a.to_str().unwrap(), "format_tags=title").await;
    assert_eq!(kept, "Song");
    let private = lab
        .converted("song.mp3", "m4a", |r| r.strip_metadata = true)
        .await;
    assert_eq!(streams(&lab, &private, "format_tags=title").await, "");
}

#[tokio::test]
#[ignore = "requires FFmpeg and FFprobe"]
async fn offered_hardware_encoders_work_and_missing_ones_fall_back() {
    let lab = Lab::new();
    let info = file2file_lib::hardware::detect_hardware_capabilities(lab.app()).await;
    assert!(info.available_encoders.iter().any(|e| e.id == "libx264"));
    lab.engine(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=320x240:r=10:d=1",
            "s.mkv",
        ],
    )
    .await;
    for encoder in ["h264_nvenc", "hevc_nvenc", "h264_qsv", "h264_amf"] {
        let offered = info.available_encoders.iter().any(|e| e.id == encoder);
        let result = lab
            .convert("s.mkv", "mp4", |r| {
                r.hardware_accel = true;
                r.selected_encoder = Some(encoder.into());
            })
            .await;
        assert!(result.success, "{encoder}: {:?}", result.error);
        assert_eq!(offered, result.warnings.is_empty(), "{encoder}");
    }
}
