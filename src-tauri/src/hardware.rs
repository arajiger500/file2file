use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderProfile {
    pub id: String,
    pub name: String,
    pub codec: String,
    pub is_hardware: bool,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareInfo {
    pub gpu_vendor: Option<String>,
    pub hardware_acceleration_supported: bool,
    pub recommended_encoder: String,
    pub cpu_cores: usize,
    pub available_encoders: Vec<EncoderProfile>,
    pub detected_gpus: Vec<String>,
}

use crate::sidecar::get_binary_command;
use std::time::Duration;

/// Hardware encoders the app can drive, best first.
const HARDWARE_ENCODERS: &[(&str, &str, &str, &str)] = &[
    ("h264_nvenc", "NVIDIA NVENC H.264", "h264", "NVIDIA"),
    ("hevc_nvenc", "NVIDIA NVENC HEVC/H.265", "hevc", "NVIDIA"),
    ("h264_qsv", "Intel QuickSync H.264", "h264", "Intel"),
    ("h264_amf", "AMD AMF H.264", "h264", "AMD"),
    (
        "h264_videotoolbox",
        "Apple VideoToolbox H.264",
        "h264",
        "Apple",
    ),
];

pub async fn detect_hardware_capabilities<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> HardwareInfo {
    let cpu_cores = num_cpus::get();
    let listed = list_encoders(app).await;
    let probes = HARDWARE_ENCODERS.iter().map(|encoder| {
        let is_listed = listed.contains(encoder.0);
        async move { (is_listed && can_encode(app, encoder.0).await).then_some(encoder) }
    });
    let usable: Vec<_> = futures::future::join_all(probes)
        .await
        .into_iter()
        .flatten()
        .collect();

    let mut available_encoders: Vec<EncoderProfile> = usable
        .iter()
        .map(|(id, name, codec, vendor)| EncoderProfile {
            id: id.to_string(),
            name: name.to_string(),
            codec: codec.to_string(),
            is_hardware: true,
            description: format!("Fast encoding on the {vendor} graphics processor"),
        })
        .collect();
    // Software encoding is always offered as the fallback.
    available_encoders.push(EncoderProfile {
        id: "libx264".to_string(),
        name: format!("Multi-Threaded CPU (libx264 - {cpu_cores} cores)"),
        codec: "h264".to_string(),
        is_hardware: false,
        description: "Universal CPU software encoder. High compatibility and quality.".to_string(),
    });
    available_encoders.push(EncoderProfile {
        id: "libx265".to_string(),
        name: format!("Multi-Threaded CPU (libx265 - {cpu_cores} cores)"),
        codec: "hevc".to_string(),
        is_hardware: false,
        description: "High-efficiency CPU software encoder for modern devices.".to_string(),
    });

    let mut detected_gpus: Vec<String> = Vec::new();
    for (_, _, _, vendor) in &usable {
        let name = format!("{vendor} video encoder");
        if !detected_gpus.contains(&name) {
            detected_gpus.push(name);
        }
    }
    HardwareInfo {
        gpu_vendor: usable.first().map(|(_, _, _, vendor)| vendor.to_string()),
        hardware_acceleration_supported: !usable.is_empty(),
        recommended_encoder: available_encoders[0].id.clone(),
        cpu_cores,
        available_encoders,
        detected_gpus,
    }
}

async fn list_encoders<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> String {
    let Ok(mut command) = get_binary_command(app, "ffmpeg").await else {
        return String::new();
    };
    command.args(["-hide_banner", "-encoders"]);
    let output = crate::process::run(command, Duration::from_secs(5), 1024 * 1024, None).await;
    match output {
        Ok(output) if output.success => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => String::new(),
    }
}

/// FFmpeg lists every encoder it was built with, whether or not the machine has the chip or
/// driver for it. Encoding a few frames is the only reliable check.
async fn can_encode<R: tauri::Runtime>(app: &tauri::AppHandle<R>, encoder: &str) -> bool {
    let Ok(mut command) = get_binary_command(app, "ffmpeg").await else {
        return false;
    };
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=black:s=256x256:r=10:d=0.5",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ]);
    crate::process::run(command, Duration::from_secs(10), 1024 * 1024, None)
        .await
        .is_ok_and(|output| output.success)
}
