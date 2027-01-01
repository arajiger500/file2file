//! Job orchestration: validate a request, run the engine for its route and publish the result.
use crate::errors::map_technical_error;
use crate::registry::{canonical_extension, ConversionEngine, Registry};
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tauri::Manager;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CollisionPolicy {
    Overwrite,
    AutoRename,
    Skip,
    Ask,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversionRequest {
    pub job_id: Option<String>,
    pub input_path: String,
    pub output_dir: Option<String>,
    pub target_format: String,
    pub crf: Option<u32>,
    pub resolution: Option<String>,
    pub hardware_accel: bool,
    pub selected_encoder: Option<String>,
    pub strip_metadata: bool,
    pub audio_bitrate: Option<String>,
    pub collision_policy: Option<CollisionPolicy>,
}

impl ConversionRequest {
    pub fn new(input_path: impl Into<String>, target_format: impl Into<String>) -> Self {
        Self {
            job_id: None,
            input_path: input_path.into(),
            output_dir: None,
            target_format: target_format.into(),
            crf: None,
            resolution: None,
            hardware_accel: false,
            selected_encoder: None,
            strip_metadata: false,
            audio_bitrate: None,
            collision_policy: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversionResult {
    pub job_id: String,
    pub input_path: String,
    pub output_path: String,
    pub success: bool,
    pub original_size_bytes: u64,
    pub converted_size_bytes: u64,
    pub elapsed_ms: u64,
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileProbeResult {
    pub has_video: bool,
    pub has_audio: bool,
    pub has_subtitle: bool,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub format_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationResult {
    pub is_valid: bool,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub file_info: Option<FileProbeResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchValidationItem {
    pub input_path: String,
    pub result: ValidationResult,
}

pub async fn probe_file_info<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    path: &str,
) -> Result<FileProbeResult, String> {
    let info = crate::media::probe(app, Path::new(path), None).await?;
    Ok(info.summary())
}

/// The format a path holds according to its name, as the registry spells it.
fn input_extension(path: &Path) -> String {
    if path.is_dir() {
        return "folder".to_string();
    }
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    canonical_extension(extension)
}

pub async fn validate_conversion<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    input_path_str: &str,
    target_format: &str,
) -> ValidationResult {
    validate_conversion_cancellable(app, input_path_str, target_format, None).await
}

async fn validate_conversion_cancellable<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    input_path_str: &str,
    target_format: &str,
    cancellation: Option<tokio::sync::watch::Receiver<bool>>,
) -> ValidationResult {
    let path = Path::new(input_path_str);
    let mut validation = ValidationResult {
        is_valid: false,
        warnings: vec![],
        error: None,
        file_info: None,
    };
    if !path.exists() {
        validation.error = Some("Input file does not exist.".to_string());
        return validation;
    }
    let ext = input_extension(path);
    let Some(route) = Registry::find(&ext, target_format) else {
        validation.error = Some(format!(
            "Conversion from .{ext} to .{target_format} is not supported."
        ));
        return validation;
    };
    validation.warnings = fidelity_warnings(&route.from_ext, &route.to_ext);
    if route.engine == ConversionEngine::FFmpeg {
        match crate::media::probe(app, path, cancellation).await {
            Ok(info) => {
                validation.error = info.blocker(&route.to_ext);
                validation.file_info = Some(info.summary());
            }
            Err(e) => validation.error = Some(format!("Media validation failed: {e}")),
        }
    }
    validation.is_valid = validation.error.is_none();
    validation
}

pub async fn validate_batch<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    job_id: &str,
    input_paths: Vec<String>,
    target_format: &str,
) -> Result<Vec<BatchValidationItem>, String> {
    validate_batch_request(&input_paths, target_format)?;
    if app.try_state::<crate::AppState>().is_none() {
        app.manage(crate::AppState::default());
    }
    let state_holder = app.state::<crate::AppState>();
    let state = state_holder.inner();
    let _job = state.register(job_id)?;
    let cancellation = state.subscribe(job_id)?;
    let target_format = target_format.to_lowercase();
    let app = app.clone();
    let mut results = stream::iter(input_paths.into_iter().enumerate())
        .map(|(index, input_path)| {
            let app = app.clone();
            let target_format = target_format.clone();
            let cancellation = cancellation.clone();
            async move {
                let result = validate_conversion_cancellable(
                    &app,
                    &input_path,
                    &target_format,
                    Some(cancellation),
                )
                .await;
                (index, BatchValidationItem { input_path, result })
            }
        })
        .buffer_unordered(num_cpus::get().clamp(1, 4))
        .collect::<Vec<_>>()
        .await;
    state.check(job_id)?;
    results.sort_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, item)| item).collect())
}

fn validate_batch_request(input_paths: &[String], target_format: &str) -> Result<(), String> {
    if input_paths.is_empty() {
        return Err("A batch must contain at least one input".to_string());
    }
    if input_paths.len() > 256 {
        return Err("Batch exceeds the 256-input safety limit".to_string());
    }
    if target_format.is_empty()
        || target_format.len() > 16
        || !target_format
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return Err("Invalid target format".to_string());
    }
    Ok(())
}

fn fidelity_warnings(input_ext: &str, target_ext: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    if input_ext == "xlsx" {
        warnings.push("Only the first XLSX worksheet is converted.".to_string());
    }
    if input_ext == "pdf" && target_ext != "txt" {
        warnings.push(
            "PDF export reconstructs editable content; complex layout, forms, and fonts may change."
                .to_string(),
        );
    }
    if target_ext == "csv" {
        warnings.push(
            "CSV cannot preserve nested values or native types; formula-like cells are escaped for safety."
                .to_string(),
        );
    }
    warnings
}

pub async fn convert_single_file<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    req: ConversionRequest,
) -> Result<ConversionResult, String> {
    let input_path = Path::new(&req.input_path);
    if !input_path.exists() {
        return Err(format!("Input file does not exist: {}", req.input_path));
    }
    let input_path = dunce::canonicalize(input_path)
        .map_err(|e| format!("Input path resolution error: {}", e))?;

    let is_dir = input_path.is_dir();
    if !input_path.is_file() && !is_dir {
        return Err("Input must be a regular file or directory".to_string());
    }

    let input_ext = input_extension(&input_path);
    let route = Registry::find(&input_ext, &req.target_format).ok_or_else(|| {
        format!(
            "Unsupported conversion path: .{input_ext} to .{}",
            req.target_format
        )
    })?;
    let target_ext = route.to_ext;
    validate_request_parameters(&req)?;

    let job_id = req
        .job_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    if app.try_state::<crate::AppState>().is_none() {
        app.manage(crate::AppState::default());
    }
    let state_holder = app.state::<crate::AppState>();
    let state = state_holder.inner();
    let _job = state.register(&job_id)?;
    let mut cancellation = state.subscribe(&job_id)?;
    let _permit = tokio::select! {
        biased;
        _ = crate::process::cancelled(&mut cancellation) => return Err("Conversion cancelled".into()),
        permit = state.conversion_semaphore.acquire() => permit.map_err(|e| e.to_string())?,
    };
    state.check(&job_id)?;

    let stem = if is_dir {
        input_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archive")
            .to_string()
    } else {
        input_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output")
            .to_string()
    };

    let safe_stem = stem
        .chars()
        .take(60)
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let safe_stem = if safe_stem.is_empty() {
        "output".to_string()
    } else {
        safe_stem
    };

    let out_dir = match &req.output_dir {
        Some(d) => {
            let p = PathBuf::from(d);
            if !p.exists() {
                std::fs::create_dir_all(&p)
                    .map_err(|e| format!("Failed to create output directory: {}", e))?;
            }
            dunce::canonicalize(&p).map_err(|e| format!("Output path error: {}", e))?
        }
        None => input_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
    };

    if !out_dir.is_dir() {
        return Err("Output root is not a directory".into());
    }
    if is_dir && out_dir.starts_with(&input_path) {
        return Err("Archive output must be outside the input folder".into());
    }
    let policy = req
        .collision_policy
        .clone()
        .unwrap_or(CollisionPolicy::AutoRename);
    let original_size = if is_dir {
        0
    } else {
        std::fs::metadata(&input_path).map(|m| m.len()).unwrap_or(0)
    };
    let preserved = || "Existing output preserved; conversion skipped.".to_string();
    // Publication decides collisions atomically. This check only avoids pointless work.
    match crate::output::existing_output(&out_dir, &safe_stem, &target_ext) {
        Some(existing) if policy == CollisionPolicy::Skip => {
            return Ok(ConversionResult {
                job_id,
                input_path: req.input_path.clone(),
                converted_size_bytes: file_size(&existing),
                output_path: existing.to_string_lossy().to_string(),
                success: true,
                original_size_bytes: original_size,
                elapsed_ms: 0,
                error: None,
                warnings: vec![preserved()],
            })
        }
        Some(_) if policy == CollisionPolicy::Ask => {
            return Err(crate::output::ALREADY_EXISTS.into())
        }
        _ => (),
    }
    let temp_dir = tempfile::Builder::new()
        .prefix(".file2file-")
        .tempdir_in(&out_dir)
        .map_err(|e| format!("Failed to create output workspace: {e}"))?;
    let temp_output = if target_ext == "folder" {
        temp_dir.path().join("extracted_out")
    } else {
        temp_dir.path().join(format!("work.{}", target_ext))
    };

    let start_time = Instant::now();
    let mut warnings = fidelity_warnings(&input_ext, &target_ext);
    let execution_result = match route.engine {
        ConversionEngine::FFmpeg => {
            crate::media::convert(&app, state, &job_id, &req, &input_path, &temp_output).await
        }
        ConversionEngine::ImageMagick => {
            crate::image::convert(
                &app,
                state,
                &job_id,
                &input_path,
                &input_ext,
                &temp_output,
                req.strip_metadata,
            )
            .await
        }
        ConversionEngine::Pandoc | ConversionEngine::Poppler => {
            crate::documents::convert(&app, state, &job_id, &input_path, &input_ext, &temp_output)
                .await
        }
        ConversionEngine::RustNative => {
            let (input, output, from, to) = (
                input_path.clone(),
                temp_output.clone(),
                input_ext.clone(),
                target_ext.clone(),
            );
            let is_archive = route.category == crate::formats::FileCategory::Archive;
            let cancellation = state.subscribe(&job_id)?;
            tokio::task::spawn_blocking(move || {
                if is_archive {
                    crate::archive::convert(&input, &output, &from, &to, Some(cancellation))
                        .map(|()| vec![])
                } else {
                    crate::data::convert(&input, &output, &from, &to, Some(&cancellation))
                }
            })
            .await
            .map_err(|e| e.to_string())?
        }
    };

    state.check(&job_id)?;
    let elapsed = start_time.elapsed().as_millis() as u64;

    match execution_result {
        Ok(engine_warnings) => {
            warnings.extend(engine_warnings);
            let (output_path, skipped) = state.publish(&job_id, || {
                crate::output::publish(&temp_output, &out_dir, &safe_stem, &target_ext, &policy)
            })?;
            if skipped {
                warnings.push(preserved());
            }
            Ok(ConversionResult {
                job_id,
                input_path: req.input_path.clone(),
                output_path: output_path.to_string_lossy().to_string(),
                success: true,
                original_size_bytes: original_size,
                converted_size_bytes: file_size(&output_path),
                elapsed_ms: elapsed,
                error: None,
                warnings,
            })
        }
        Err(err) => {
            let friendly_err = map_technical_error(&err, &req.input_path, &req.target_format);
            Ok(ConversionResult {
                job_id,
                input_path: req.input_path.clone(),
                output_path: String::new(),
                success: false,
                original_size_bytes: original_size,
                converted_size_bytes: 0,
                elapsed_ms: elapsed,
                error: Some(friendly_err),
                warnings: vec![],
            })
        }
    }
}

/// Size shown to the user. Extracted folders have no single size.
fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| if m.is_file() { m.len() } else { 0 })
}

fn validate_request_parameters(req: &ConversionRequest) -> Result<(), String> {
    if let Some(encoder) = req.selected_encoder.as_deref() {
        if ![
            "auto",
            "libx264",
            "libx265",
            "h264_nvenc",
            "hevc_nvenc",
            "h264_qsv",
            "h264_amf",
            "h264_videotoolbox",
        ]
        .contains(&encoder)
        {
            return Err("Unsupported video encoder".into());
        }
    }
    if let Some(crf) = req.crf {
        if crf > 51 {
            return Err("CRF value out of range (0-51)".to_string());
        }
    }
    if let Some(res) = &req.resolution {
        if res != "original" && !res.is_empty() {
            let re = regex::Regex::new(r"^\d+x\d+$").map_err(|_| "Regex err")?;
            if !re.is_match(res)
                || res
                    .split('x')
                    .any(|n| n.parse::<u32>().map_or(true, |v| v == 0 || v > 8192))
            {
                return Err("Invalid resolution format. Expected 'WxH' or 'original'.".to_string());
            }
        }
    }
    if let Some(br) = &req.audio_bitrate {
        let re = regex::Regex::new(r"^\d+k$").map_err(|_| "Regex err")?;
        if !re.is_match(br)
            || br
                .trim_end_matches('k')
                .parse::<u32>()
                .map_or(true, |v| v == 0 || v > 1536)
        {
            return Err("Invalid audio bitrate format. Expected 'Nk' (e.g. 192k).".to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fidelity_warnings_cover_known_lossy_structural_routes() {
        assert!(fidelity_warnings("xlsx", "json")[0].contains("first XLSX worksheet"));
        assert!(fidelity_warnings("pdf", "docx")[0].contains("complex layout"));
        assert!(fidelity_warnings("json", "csv")[0].contains("formula-like"));
    }

    #[test]
    fn batch_validation_rejects_empty_oversized_and_malformed_requests() {
        assert!(validate_batch_request(&[], "json").is_err());
        assert!(validate_batch_request(&vec!["x".to_string(); 257], "json").is_err());
        assert!(validate_batch_request(&["x".to_string()], "../json").is_err());
        assert!(validate_batch_request(&["x".to_string()], "json").is_ok());
    }
}
