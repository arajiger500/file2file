use crate::formats::FileCategory;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversionCapability {
    pub from_ext: String,
    pub to_ext: String,
    pub category: FileCategory,
    pub engine: ConversionEngine,
    pub sidecar_requirement: Option<String>,
    pub subcategory: String,
    pub is_lossless: bool,
    pub recommended_for: Vec<String>,
    pub fidelity_note: Option<String>,
    pub limitations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConversionEngine {
    FFmpeg,
    ImageMagick,
    Pandoc,
    Poppler, // pdftotext, pdftohtml
    RustNative,
}

impl std::fmt::Display for ConversionEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ConversionEngine::FFmpeg => "FFmpeg",
            ConversionEngine::ImageMagick => "ImageMagick",
            ConversionEngine::Pandoc => "Pandoc",
            ConversionEngine::Poppler => "Poppler (Poppler-utils)",
            ConversionEngine::RustNative => "Rust-Native",
        };
        write!(f, "{}", s)
    }
}

/// Map spellings of the same format to the one the registry uses.
pub fn canonical_extension(extension: &str) -> String {
    let extension = extension.to_lowercase();
    match extension.as_str() {
        "jpeg" | "jpe" | "jfif" => "jpg",
        "tif" => "tiff",
        "htm" | "xhtml" => "html",
        "markdown" | "mdown" | "mkd" => "md",
        "text" => "txt",
        "yml" => "yaml",
        "aif" | "aifc" => "aiff",
        "oga" => "ogg",
        "m4b" => "m4a",
        "mpe" | "mpg" => "mpeg",
        "m2ts" | "mts" => "ts",
        "sqlite3" | "db3" => "sqlite",
        "ical" => "ics",
        "directory" => "folder",
        other => other,
    }
    .to_string()
}

pub struct Registry;

impl Registry {
    fn all() -> &'static [ConversionCapability] {
        static ALL: OnceLock<Vec<ConversionCapability>> = OnceLock::new();
        ALL.get_or_init(Self::get_all_capabilities)
    }

    pub fn get_all_capabilities() -> Vec<ConversionCapability> {
        let mut caps = Vec::new();

        // --- VIDEO ---
        let video_exts = [
            "mp4", "webm", "mkv", "mov", "avi", "flv", "wmv", "m4v", "ts", "3gp", "ogv", "vob",
            "mpeg", "gif",
        ];
        let video_targets = [
            "mp4", "webm", "mkv", "mov", "avi", "gif", "mp3", "wav", "flac", "srt",
        ];
        for &from in &video_exts {
            for &to in &video_targets {
                if from == to {
                    continue;
                }
                // Animated images carry neither sound nor subtitles.
                if from == "gif" && ["mp3", "wav", "flac", "srt"].contains(&to) {
                    continue;
                }
                let is_audio = ["mp3", "wav", "flac"].contains(&to);
                let is_gif = to == "gif";
                let is_subtitle = to == "srt";
                caps.push(ConversionCapability {
                    from_ext: from.to_string(),
                    to_ext: to.to_string(),
                    category: FileCategory::Video,
                    engine: ConversionEngine::FFmpeg,
                    sidecar_requirement: Some("ffmpeg".to_string()),
                    subcategory: if is_audio {
                        "Audio Extract".to_string()
                    } else if is_gif {
                        "Animation".to_string()
                    } else if is_subtitle {
                        "Subtitle Extract".to_string()
                    } else {
                        "Video Transcode".to_string()
                    },
                    is_lossless: false,
                    recommended_for: if is_audio {
                        vec!["Audio Track Extraction".to_string()]
                    } else if is_gif {
                        vec!["Social Media Clip".to_string()]
                    } else if is_subtitle {
                        vec!["Transcription / CC".to_string()]
                    } else {
                        vec!["Playback".to_string()]
                    },
                    fidelity_note: if is_gif {
                        Some("High-quality palette optimization applied".to_string())
                    } else if is_subtitle {
                        Some("Extracts the first subtitle track (if present)".to_string())
                    } else {
                        None
                    },
                    limitations: if is_gif {
                        vec!["No audio in GIF".to_string()]
                    } else if is_subtitle {
                        vec!["Fails if input has no internal subtitle tracks".to_string()]
                    } else {
                        vec!["Lossy compression".to_string()]
                    },
                });
            }
        }

        // --- AUDIO ---
        let audio_exts = [
            "mp3", "wav", "flac", "aac", "ogg", "m4a", "opus", "wma", "aiff",
        ];
        let audio_targets = ["mp3", "wav", "flac", "aac", "ogg", "m4a", "opus"];
        for &from in &audio_exts {
            for &to in &audio_targets {
                if from == to {
                    continue;
                }
                let target_is_lossless = ["flac", "wav"].contains(&to);
                let lossless = ["flac", "wav"].contains(&from) && target_is_lossless;
                caps.push(ConversionCapability {
                    from_ext: from.to_string(),
                    to_ext: to.to_string(),
                    category: FileCategory::Audio,
                    engine: ConversionEngine::FFmpeg,
                    sidecar_requirement: Some("ffmpeg".to_string()),
                    subcategory: if target_is_lossless {
                        "Lossless Audio".to_string()
                    } else {
                        "Compressed Audio".to_string()
                    },
                    is_lossless: lossless,
                    recommended_for: if lossless {
                        vec!["Archival".to_string(), "Master Quality".to_string()]
                    } else if target_is_lossless {
                        vec!["Editing".to_string(), "Compatibility".to_string()]
                    } else {
                        vec!["Everyday Listening".to_string(), "Portability".to_string()]
                    },
                    fidelity_note: if target_is_lossless && !lossless {
                        Some(
                            "Lossless encoding cannot restore detail already lost in the source"
                                .to_string(),
                        )
                    } else {
                        None
                    },
                    limitations: if target_is_lossless && !lossless {
                        vec!["The output is larger but source quality is unchanged".to_string()]
                    } else {
                        vec![]
                    },
                });
            }
        }

        // --- IMAGE / VECTOR ---
        let image_exts = [
            "png", "jpg", "webp", "bmp", "tiff", "ico", "tga", "psd", "svg", "gif",
        ];
        let image_targets = ["webp", "png", "jpg", "ico", "bmp", "tiff", "tga", "pdf"];
        for &from in &image_exts {
            for &to in &image_targets {
                if from == to {
                    continue;
                }
                let is_gif = from == "gif";
                if is_gif && !["webp", "png", "jpg"].contains(&to) {
                    continue;
                }

                let engine = ConversionEngine::ImageMagick;
                let sidecar = "magick";

                let lossless =
                    ["png", "bmp", "tiff"].contains(&from) && ["png", "bmp", "tiff"].contains(&to);
                let is_vector = from == "svg";
                caps.push(ConversionCapability {
                    from_ext: from.to_string(),
                    to_ext: to.to_string(),
                    category: if is_vector {
                        FileCategory::Vector
                    } else if is_gif {
                        FileCategory::Video
                    } else {
                        FileCategory::Image
                    },
                    engine,
                    sidecar_requirement: Some(sidecar.to_string()),
                    subcategory: if is_vector {
                        "Vector Rasterization".to_string()
                    } else {
                        "Image Processing".to_string()
                    },
                    is_lossless: lossless,
                    recommended_for: if to == "webp" {
                        vec!["Web Optimization".to_string()]
                    } else if to == "ico" {
                        vec!["Application Icons".to_string()]
                    } else if to == "pdf" {
                        vec!["Print / Sharing".to_string()]
                    } else {
                        vec!["General Use".to_string()]
                    },
                    fidelity_note: if to == "ico" {
                        Some("Generates multi-resolution icon (16px to 256px)".to_string())
                    } else if to == "jpg" {
                        Some("Transparency is flattened to white background".to_string())
                    } else {
                        None
                    },
                    limitations: vec![],
                });
            }
        }

        // --- DOCUMENTS ---
        let doc_exts = ["pdf", "docx", "md", "html", "txt", "epub", "rtf", "odt"];
        // Target format does NOT include pdf for Pandoc conversions because pandoc requires LaTeX/typst.
        let doc_targets = ["docx", "md", "html", "txt", "rtf", "epub", "odt"];
        for &from in &doc_exts {
            for &to in &doc_targets {
                if from == to {
                    continue;
                }
                let engine = if from == "pdf" {
                    ConversionEngine::Poppler
                } else {
                    ConversionEngine::Pandoc
                };
                let sidecar = if from == "pdf" {
                    if to == "txt" {
                        "pdftotext"
                    } else {
                        "pdftohtml"
                    }
                } else {
                    "pandoc"
                };

                caps.push(ConversionCapability {
                    from_ext: from.to_string(),
                    to_ext: to.to_string(),
                    category: FileCategory::Document,
                    engine,
                    sidecar_requirement: Some(sidecar.to_string()),
                    subcategory: if from == "pdf" {
                        "PDF Extraction".to_string()
                    } else {
                        "Document Interchange".to_string()
                    },
                    is_lossless: false,
                    recommended_for: vec!["Editing".to_string(), "Publishing".to_string()],
                    fidelity_note: if from == "pdf" {
                        Some("Heuristic extraction; layout and typography may shift".to_string())
                    } else {
                        None
                    },
                    limitations: if from == "pdf" {
                        vec!["Complex multi-column layouts may require manual adjustment"
                            .to_string()]
                    } else {
                        vec![]
                    },
                });
            }
        }

        // --- DATA ---
        let data_exts = [
            "csv", "tsv", "json", "xlsx", "yaml", "xml", "toml", "sqlite", "db", "bib", "ics",
            "log",
        ];
        let data_targets = ["json", "csv", "yaml", "toml", "xml", "xlsx", "sql"];
        for &from in &data_exts {
            for &to in &data_targets {
                if from == to {
                    continue;
                }
                // Restricted data paths: these only export to json
                if ["log", "bib", "ics", "sqlite", "db"].contains(&from) && to != "json" {
                    continue;
                }
                if to == "sql" && !["csv", "tsv"].contains(&from) {
                    continue;
                }

                caps.push(ConversionCapability {
                    from_ext: from.to_string(),
                    to_ext: to.to_string(),
                    category: FileCategory::Data,
                    engine: ConversionEngine::RustNative,
                    sidecar_requirement: None,
                    subcategory: "Data Transformation".to_string(),
                    is_lossless: false,
                    recommended_for: vec!["Analysis".to_string(), "Interoperability".to_string()],
                    fidelity_note: None,
                    limitations: vec![],
                });
            }
        }

        // --- ARCHIVE ---
        // Extraction: zip to folder
        caps.push(ConversionCapability {
            from_ext: "zip".to_string(),
            to_ext: "folder".to_string(),
            category: FileCategory::Archive,
            engine: ConversionEngine::RustNative,
            sidecar_requirement: None,
            subcategory: "Archive Unpack".to_string(),
            is_lossless: true,
            recommended_for: vec!["Extraction".to_string()],
            fidelity_note: None,
            limitations: vec![],
        });

        // Compression: tar, gz, tgz and folders to zip
        let archivable = ["tar", "gz", "tgz", "folder"];
        for from in archivable {
            caps.push(ConversionCapability {
                from_ext: from.to_string(),
                to_ext: "zip".to_string(),
                category: FileCategory::Archive,
                engine: ConversionEngine::RustNative,
                sidecar_requirement: None,
                subcategory: "Archive Packaging".to_string(),
                is_lossless: true,
                recommended_for: vec!["Portability".to_string(), "Storage".to_string()],
                fidelity_note: None,
                limitations: vec![],
            });
        }

        caps
    }

    pub fn get_compatible_targets(input_ext: &str) -> Vec<ConversionCapability> {
        let from = canonical_extension(input_ext);
        let routes = Self::all().iter().filter(|c| c.from_ext == from);
        routes.cloned().collect()
    }

    /// The route for a pair of formats, or none when it is unsupported.
    pub fn find(input_ext: &str, target_ext: &str) -> Option<ConversionCapability> {
        let (from, to) = (canonical_extension(input_ext), target_ext.to_lowercase());
        Self::all()
            .iter()
            .find(|c| c.from_ext == from && c.to_ext == to)
            .cloned()
    }

    pub fn is_supported(input_ext: &str, target_ext: &str) -> bool {
        Self::find(input_ext, target_ext).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_spellings_reach_the_same_routes() {
        for (alias, target) in [
            ("JPEG", "png"),
            ("tif", "jpg"),
            ("htm", "docx"),
            ("yml", "json"),
            ("mpg", "mp4"),
            ("sqlite3", "json"),
            ("directory", "zip"),
        ] {
            assert!(Registry::is_supported(alias, target), "{alias} to {target}");
        }
        assert!(!Registry::is_supported("jpeg", "jpg"));
    }

    #[test]
    fn every_pair_of_formats_has_one_route() {
        let mut seen = std::collections::HashSet::new();
        for route in Registry::all() {
            assert!(
                seen.insert((&route.from_ext, &route.to_ext)),
                "{} to {} is listed twice",
                route.from_ext,
                route.to_ext
            );
        }
    }
}
