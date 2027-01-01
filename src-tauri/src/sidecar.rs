use crate::process::{run, run_with, CommandOutput, Deadline, LineHandler};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri::Manager;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryStatus {
    pub name: String,
    pub available: bool,
    pub version: Option<String>,
    pub path_or_sidecar: String,
    pub absolute_path: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryStatus {
    pub category: String,
    pub ready: bool,
    pub engine: String,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarHealthReport {
    pub binaries: Vec<BinaryStatus>,
    pub categories: Vec<CategoryStatus>,
    pub all_ready: bool,
    pub ffmpeg: BinaryStatus,
    pub ffprobe: BinaryStatus,
    pub pandoc: BinaryStatus,
    pub magick: BinaryStatus,
    pub imagemagick: BinaryStatus,
    pub pdftotext: BinaryStatus,
    pub pdftohtml: BinaryStatus,
}

fn parse_version(output: &str, cmd: &str) -> String {
    let first_line = output.lines().next().unwrap_or("Available");
    let version = match cmd {
        "ffmpeg" | "ffprobe" => first_line
            .split("version ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or(first_line)
            .to_string(),
        "magick" => first_line
            .split("ImageMagick ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or(first_line)
            .to_string(),
        "pandoc" => first_line
            .split_whitespace()
            .nth(1)
            .unwrap_or(first_line)
            .to_string(),
        "pdftotext" | "pdftohtml" => first_line
            .split("version ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or(first_line)
            .to_string(),
        _ => first_line.to_string(),
    };
    version
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '-')
        .to_string()
}

const ENGINES: &[&str] = &[
    "ffmpeg",
    "ffprobe",
    "pandoc",
    "magick",
    "pdftotext",
    "pdftohtml",
];

fn executable_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.into()
    }
}

fn candidates<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    name: &str,
) -> Vec<(PathBuf, &'static str)> {
    let mut paths = Vec::new();
    let executable = executable_name(name);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            paths.push((parent.join(&executable), "app_local"));
        }
    }
    if let Ok(data) = app.path().app_data_dir() {
        paths.push((data.join("bin").join(&executable), "app_data"));
    }
    let system = system_directories();
    for dir in &system {
        paths.push((dir.join(&executable), "system_path"));
    }
    // ImageMagick 6 on Linux is named convert. Never use Windows' unrelated convert.exe.
    #[cfg(not(windows))]
    if name == "magick" {
        for dir in &system {
            paths.push((dir.join("convert"), "system_path"));
        }
    }
    paths
}

/// macOS starts Finder-launched apps with only /usr/bin:/bin:/usr/sbin:/sbin on PATH, so
/// package-manager installs are invisible unless their directories are searched explicitly.
#[cfg(target_os = "macos")]
const PACKAGE_MANAGER_DIRECTORIES: &[&str] =
    &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"];
#[cfg(not(target_os = "macos"))]
const PACKAGE_MANAGER_DIRECTORIES: &[&str] = &[];

fn system_directories() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut directories: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .chain(PACKAGE_MANAGER_DIRECTORIES.iter().map(PathBuf::from))
    {
        if !directories.contains(&dir) {
            directories.push(dir);
        }
    }
    directories
}

fn identity_matches(name: &str, output: &str) -> bool {
    match name {
        "ffmpeg" => output.starts_with("ffmpeg version "),
        "ffprobe" => output.starts_with("ffprobe version "),
        "pandoc" => output.starts_with("pandoc "),
        "magick" => output.contains("ImageMagick "),
        "pdftotext" => output.starts_with("pdftotext version "),
        "pdftohtml" => output.starts_with("pdftohtml version "),
        _ => false,
    }
}

/// Run the version command and confirm the executable is the engine it claims to be.
async fn probe_executable(path: &Path, name: &str, flag: &str) -> Result<String, String> {
    let mut command = Command::new(path);
    command.arg(flag);
    let output = run(command, Duration::from_secs(5), 64 * 1024, None).await?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.success && identity_matches(name, combined.trim()) {
        Ok(parse_version(combined.trim(), name))
    } else {
        Err("version probe failed or executable identity does not match.".into())
    }
}

pub async fn probe_sidecar<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    name: &str,
    flag: &str,
) -> BinaryStatus {
    let mut status = BinaryStatus {
        name: name.into(),
        available: false,
        version: None,
        path_or_sidecar: "not_found".into(),
        absolute_path: None,
        error: Some(format!(
            "Install {name}, then restart File2File or refresh engines."
        )),
    };
    if !ENGINES.contains(&name) {
        return status;
    }
    for (path, source) in candidates(app, name) {
        if !path.is_file() {
            continue;
        }
        // Run the path as found. Resolving symlinks changes argv[0], which breaks launchers
        // that dispatch on it (snap, version-manager shims, multi-call binaries).
        status.path_or_sidecar = source.into();
        status.absolute_path = Some(path.to_string_lossy().into());
        match probe_executable(&path, name, flag).await {
            Ok(version) => {
                status.available = true;
                status.version = Some(version);
                status.error = None;
            }
            Err(error) => status.error = Some(format!("Found but unusable: {error}")),
        }
        // Respect precedence. A broken app-local install must be visible, not silently bypassed.
        return status;
    }
    status
}

struct Engine {
    path: PathBuf,
    version: String,
}

async fn resolve_engine<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    name: &str,
) -> Result<Engine, String> {
    if !ENGINES.contains(&name) {
        return Err("Unknown engine".into());
    }
    let flag = match name {
        "pandoc" | "magick" => "--version",
        "pdftotext" | "pdftohtml" => "-v",
        _ => "-version",
    };
    let status = probe_sidecar(app, name, flag).await;
    if !status.available {
        return Err(format!("{name}: {}", status.error.unwrap_or_default()));
    }
    Ok(Engine {
        path: status.absolute_path.ok_or("Engine path missing")?.into(),
        version: status.version.unwrap_or_default(),
    })
}

pub async fn get_binary_command<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    name: &str,
) -> Result<Command, String> {
    Ok(Command::new(resolve_engine(app, name).await?.path))
}

/// Major and minor version of an installed engine, for choosing supported options.
pub async fn engine_version<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    name: &str,
) -> Result<(u32, u32), String> {
    Ok(major_minor(&resolve_engine(app, name).await?.version))
}

fn major_minor(version: &str) -> (u32, u32) {
    let mut parts = version.split(|c: char| !c.is_ascii_digit());
    let mut next = || parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    (next(), next())
}

pub struct EngineRun {
    name: &'static str,
    args: Vec<String>,
    current_dir: Option<PathBuf>,
    deadline: Deadline,
    on_line: Option<LineHandler>,
}

impl EngineRun {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            args: Vec::new(),
            current_dir: None,
            deadline: Deadline::Total(Duration::from_secs(3600)),
            on_line: None,
        }
    }
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }
    pub fn current_dir(mut self, directory: &Path) -> Self {
        self.current_dir = Some(directory.to_path_buf());
        self
    }
    pub fn deadline(mut self, deadline: Deadline) -> Self {
        self.deadline = deadline;
        self
    }
    pub fn on_line(mut self, handler: LineHandler) -> Self {
        self.on_line = Some(handler);
        self
    }
}

const IMAGE_POLICY: &str = r#"<policymap>
  <policy domain="resource" name="memory" value="512MiB"/>
  <policy domain="resource" name="map" value="1GiB"/>
  <policy domain="resource" name="disk" value="2GiB"/>
  <policy domain="resource" name="width" value="32KP"/>
  <policy domain="resource" name="height" value="32KP"/>
  <policy domain="resource" name="area" value="128MP"/>
  <policy domain="resource" name="thread" value="4"/>
  <policy domain="resource" name="time" value="1800"/>
  <policy domain="delegate" rights="none" pattern="*"/>
  <policy domain="coder" rights="none" pattern="HTTP"/>
  <policy domain="coder" rights="none" pattern="HTTPS"/>
  <policy domain="coder" rights="none" pattern="URL"/>
  <policy domain="path" rights="none" pattern="@*"/>
</policymap>"#;

pub async fn run_engine<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    job_id: &str,
    engine: EngineRun,
) -> Result<CommandOutput, String> {
    state.check(job_id)?;
    let mut command = get_binary_command(app, engine.name).await?;
    state.check(job_id)?;
    let image_policy = if engine.name == "magick" {
        let directory = tempfile::Builder::new()
            .prefix("file2file-magick-policy-")
            .tempdir()
            .map_err(|e| format!("Cannot create ImageMagick policy directory: {e}"))?;
        std::fs::write(directory.path().join("policy.xml"), IMAGE_POLICY)
            .map_err(|e| format!("Cannot write ImageMagick policy: {e}"))?;
        command.env("MAGICK_CONFIGURE_PATH", directory.path());
        command.env("MAGICK_TEMPORARY_PATH", directory.path());
        Some(directory)
    } else {
        None
    };
    if engine.name == "pandoc" {
        // Conversion is local. Point Pandoc's HTTP client at a closed port so that a
        // document can never make it contact a server.
        for variable in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            command.env(variable, "http://127.0.0.1:9");
        }
        command.env_remove("no_proxy").env_remove("NO_PROXY");
    }
    if let Some(directory) = engine.current_dir {
        command.current_dir(directory);
    }
    command.args(engine.args);
    let result = run_with(
        command,
        engine.deadline,
        4 * 1024 * 1024,
        Some(state.subscribe(job_id)?),
        engine.on_line,
    )
    .await;
    drop(image_policy);
    result
}

pub async fn check_sidecar_health<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> SidecarHealthReport {
    let (ffmpeg, ffprobe, pandoc, imagemagick, pdftotext, pdftohtml) = tokio::join!(
        probe_sidecar(app, "ffmpeg", "-version"),
        probe_sidecar(app, "ffprobe", "-version"),
        probe_sidecar(app, "pandoc", "--version"),
        probe_sidecar(app, "magick", "--version"),
        probe_sidecar(app, "pdftotext", "-v"),
        probe_sidecar(app, "pdftohtml", "-v"),
    );

    let binaries = vec![
        ffmpeg.clone(),
        ffprobe.clone(),
        pandoc.clone(),
        imagemagick.clone(),
        pdftotext.clone(),
        pdftohtml.clone(),
    ];

    let missing = |statuses: &[&BinaryStatus]| {
        let names: Vec<_> = statuses
            .iter()
            .filter(|status| !status.available)
            .map(|status| status.name.as_str())
            .collect();
        (!names.is_empty()).then(|| format!("Missing or unusable: {}", names.join(", ")))
    };

    let categories = vec![
        CategoryStatus {
            category: "Video".to_string(),
            ready: ffmpeg.available && ffprobe.available,
            engine: "FFmpeg".to_string(),
            message: missing(&[&ffmpeg, &ffprobe]),
        },
        CategoryStatus {
            category: "Audio".to_string(),
            ready: ffmpeg.available && ffprobe.available,
            engine: "FFmpeg".to_string(),
            message: missing(&[&ffmpeg, &ffprobe]),
        },
        CategoryStatus {
            category: "Images".to_string(),
            ready: imagemagick.available,
            engine: "ImageMagick".to_string(),
            message: missing(&[&imagemagick]),
        },
        CategoryStatus {
            category: "Documents".to_string(),
            ready: pandoc.available && pdftotext.available && pdftohtml.available,
            engine: "Pandoc + Poppler".to_string(),
            message: missing(&[&pandoc, &pdftotext, &pdftohtml]),
        },
        CategoryStatus {
            category: "Data".to_string(),
            ready: true,
            engine: "Rust-Native".to_string(),
            message: None,
        },
        CategoryStatus {
            category: "Archives".to_string(),
            ready: true,
            engine: "Rust-Native".to_string(),
            message: None,
        },
    ];

    let all_ready = binaries.iter().all(|b| b.available);

    SidecarHealthReport {
        binaries,
        categories,
        all_ready,
        ffmpeg,
        ffprobe,
        pandoc,
        magick: imagemagick.clone(),
        imagemagick,
        pdftotext,
        pdftohtml,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_version_parsing() {
        assert_eq!(
            parse_version("ffmpeg version 6.0 Copyright...", "ffmpeg"),
            "6.0"
        );
        assert_eq!(parse_version("pandoc 3.1.2", "pandoc"), "3.1.2");
        assert_eq!(
            parse_version("pdftotext version 23.05.0", "pdftotext"),
            "23.05.0"
        );
        assert_eq!(
            parse_version("ImageMagick 7.1.1-15 Q16-HDRI...", "magick"),
            "7.1.1-15"
        );
        assert_eq!(major_minor("2.9.2.1"), (2, 9));
        assert_eq!(major_minor("3.5"), (3, 5));
        assert_eq!(major_minor("unknown"), (0, 0));
    }

    /// Launchers such as snap resolve every command to one binary and dispatch on its name.
    #[cfg(unix)]
    #[tokio::test]
    async fn engines_installed_as_dispatching_symlinks_are_usable() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let dispatcher = bin.path().join("dispatcher");
        let script = "#!/bin/sh\necho \"$(basename \"$0\") version 1.2.3\"\n";
        std::fs::write(&dispatcher, script).unwrap();
        std::fs::set_permissions(&dispatcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = bin.path().join("pdftohtml");
        std::os::unix::fs::symlink(&dispatcher, &link).unwrap();
        assert_eq!(
            probe_executable(&link, "pdftohtml", "-v").await.unwrap(),
            "1.2.3"
        );
        assert!(probe_executable(&dispatcher, "pdftohtml", "-v")
            .await
            .is_err());
    }
}
