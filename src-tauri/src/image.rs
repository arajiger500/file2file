//! ImageMagick routes. The engine runs inside the private workspace with plain file
//! names, because it treats `[0]`, `%d`, `*` and `name:` in paths as syntax.
use crate::sidecar::{run_engine, EngineRun};
use std::path::Path;

/// Formats whose files can hold several pages, frames or sizes.
const MULTI_IMAGE_SOURCES: &[&str] = &["tiff", "webp", "gif", "ico", "psd"];

pub async fn convert<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    job_id: &str,
    input: &Path,
    input_ext: &str,
    output: &Path,
    strip_metadata: bool,
) -> Result<Vec<String>, String> {
    let work_dir = output.parent().ok_or("Missing image workspace")?;
    let output_ext = output
        .extension()
        .and_then(|e| e.to_str())
        .ok_or("Missing image format")?;
    let name = crate::output::stage_input(input, work_dir, input_ext)?;
    let mut warnings = Vec::new();

    let frame = if MULTI_IMAGE_SOURCES.contains(&input_ext) {
        let sizes = image_sizes(app, state, job_id, work_dir, &name).await?;
        select_frame(input_ext, output_ext, &sizes, &mut warnings)
    } else {
        None
    };
    let source = match frame {
        Some(index) => format!("{name}[{index}]"),
        None => name.clone(),
    };
    let output_name = format!("work.{output_ext}");
    let args = build_args(&source, input_ext, &output_name, output_ext, strip_metadata);
    let run = || EngineRun::new("magick").current_dir(work_dir);
    let result = run_engine(app, state, job_id, run().args(args)).await?;
    if result.success {
        return Ok(warnings);
    }
    if input_ext == "svg" {
        // External SVG delegates are disabled by policy, and not every build links a real
        // renderer. MSVG is always compiled in, runs nothing, but supports less of SVG.
        let args = build_args(
            &format!("msvg:{name}"),
            input_ext,
            &output_name,
            output_ext,
            strip_metadata,
        );
        let fallback = run_engine(app, state, job_id, run().args(args)).await?;
        if fallback.success {
            warnings.push(
                "Rendered with ImageMagick's basic SVG engine; text, CSS and filters may differ."
                    .into(),
            );
            return Ok(warnings);
        }
    }
    Err(result.error_text())
}

async fn image_sizes<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    job_id: &str,
    work_dir: &Path,
    name: &str,
) -> Result<Vec<u64>, String> {
    let result = run_engine(
        app,
        state,
        job_id,
        EngineRun::new("magick")
            .current_dir(work_dir)
            .args(["-ping", name, "-format", "%w %h\n", "info:"]),
    )
    .await?;
    if !result.success {
        return Err(result.error_text());
    }
    Ok(String::from_utf8_lossy(&result.stdout)
        .lines()
        .filter_map(|line| {
            let (width, height) = line.trim().split_once(' ')?;
            Some(width.parse::<u64>().ok()? * height.parse::<u64>().ok()?)
        })
        .collect())
}

/// ImageMagick writes `work-0.png`, `work-1.png`... when a target cannot hold every image,
/// so pick exactly one unless the target keeps the sequence.
fn select_frame(
    input_ext: &str,
    output_ext: &str,
    sizes: &[u64],
    warnings: &mut Vec<String>,
) -> Option<usize> {
    if sizes.len() < 2 {
        return None;
    }
    match (input_ext, output_ext) {
        // Entries are the same icon at different sizes: keep the most detailed one.
        ("ico", _) => sizes
            .iter()
            .enumerate()
            .max_by_key(|(index, size)| (**size, std::cmp::Reverse(*index)))
            .map(|(index, _)| index),
        // The first PSD image is the merged composite; the rest are its layers.
        ("psd", _) => Some(0),
        ("tiff", "pdf") | ("gif", "webp") => None,
        _ => {
            warnings.push(format!(
                "Only the first of {} {} was converted; {} holds a single image.",
                sizes.len(),
                if input_ext == "tiff" {
                    "pages"
                } else {
                    "frames"
                },
                output_ext.to_uppercase()
            ));
            Some(0)
        }
    }
}

fn build_args(
    source: &str,
    input_ext: &str,
    output_name: &str,
    output_ext: &str,
    strip_metadata: bool,
) -> Vec<String> {
    let mut args: Vec<&str> = Vec::new();
    if input_ext == "svg" {
        // Settings must precede the source: they control how it is rasterized.
        args.extend(["-background", "none", "-density", "300"]);
    }
    args.push(source);
    if matches!(input_ext, "gif" | "webp") {
        args.push("-coalesce");
    }
    // Cameras store rotation as EXIF. Apply it before that metadata is removed or ignored.
    args.push("-auto-orient");
    match output_ext {
        "jpg" => args.extend(["-background", "white", "-flatten"]),
        // Icons are square; pad instead of stretching.
        "ico" => args.extend([
            "-resize",
            "256x256",
            "-background",
            "none",
            "-gravity",
            "center",
            "-extent",
            "256x256",
            "-define",
            "icon:auto-resize=256,128,64,48,32,16",
        ]),
        _ => (),
    }
    if strip_metadata {
        // Unlike -strip, keep the ICC profile: without it wide-gamut photos change color.
        args.extend([
            "+profile",
            "!icc,icm,*",
            "+set",
            "comment",
            "-define",
            "png:exclude-chunks=date,time,tEXt,zTXt,iTXt,eXIf",
        ]);
    }
    args.push(output_name);
    args.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_image_targets_select_one_frame() {
        let mut warnings = Vec::new();
        assert_eq!(select_frame("tiff", "png", &[4], &mut warnings), None);
        assert_eq!(select_frame("tiff", "pdf", &[4, 4], &mut warnings), None);
        assert_eq!(
            select_frame("ico", "png", &[16, 64, 64, 32], &mut warnings),
            Some(1)
        );
        assert_eq!(select_frame("psd", "jpg", &[4, 9], &mut warnings), Some(0));
        assert!(warnings.is_empty());
        assert_eq!(select_frame("tiff", "png", &[4, 4], &mut warnings), Some(0));
        assert!(warnings[0].contains("first of 2 pages"));
    }
}
