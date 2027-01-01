pub fn map_technical_error(error: &str, _input_path: &str, target_format: &str) -> String {
    let err_lower = error.to_lowercase();

    // FFmpeg specific errors
    if err_lower.contains("output file does not contain any stream") {
        return format!("This file seems to have no tracks that can be converted to {}. For example, you cannot extract audio from a silent video.", target_format.to_uppercase());
    }
    if err_lower.contains("invalid data found when processing input") {
        return "The input file appears to be corrupted or in an unsupported format.".to_string();
    }
    if err_lower.contains("permission denied") {
        return "Permission denied. Please check if the application has access to the input and output directories.".to_string();
    }
    if err_lower.contains("no space left on device") {
        return "Insufficient disk space. Please free up some space and try again.".to_string();
    }
    if err_lower.contains("codec not found") || err_lower.contains("unknown encoder") {
        return format!("Your version of FFmpeg doesn't support the {} encoder. Try updating or choosing a different format.", target_format.to_uppercase());
    }
    if err_lower.contains("moov atom not found") {
        return "The video file is incomplete or corrupted (missing metadata index).".to_string();
    }

    // Pandoc specific errors
    if err_lower.contains("pdflatex not found") {
        return "PDF generation requires a LaTeX installation (like MiKTeX or TeX Live)."
            .to_string();
    }
    if err_lower.contains("unknown input format") {
        return "The installed Pandoc is too old to read this format. Please install Pandoc 3 or newer."
            .to_string();
    }
    if err_lower.contains("could not find data file") {
        return "Pandoc could not find a required resource file for this conversion.".to_string();
    }

    // ImageMagick specific errors
    if err_lower.contains("rsvg-convert") {
        return "ImageMagick has no SVG support on this computer. On Debian or Ubuntu, install its \"libmagickcore-…-extra\" package."
            .to_string();
    }
    if let Some((_, rest)) = error.split_once("not allowed by the security policy `") {
        // Ubuntu 22.04 and Debian 12 ship such a rule for PDF. It is the administrator's call.
        let format = rest.split('\'').next().unwrap_or_default();
        return format!("ImageMagick's security policy on this computer does not allow {format} files. An administrator can change it in ImageMagick's policy.xml.");
    }
    if err_lower.contains("no decode delegate") {
        return "ImageMagick is missing the required delegate (decoder) for this format."
            .to_string();
    }
    if err_lower.contains("cache resources exhausted") {
        return "The image is too large for the current ImageMagick resource limits.".to_string();
    }
    if err_lower.contains("failed to read") && err_lower.contains("svg") {
        return "Failed to parse SVG. It might be malformed or use unsupported features."
            .to_string();
    }

    // PDF/Poppler specific
    if (err_lower.contains("command not found") || err_lower.contains("not found"))
        && (err_lower.contains("pdftohtml") || err_lower.contains("pdftotext"))
    {
        return "Poppler utilities (pdftohtml/pdftotext) are missing from your system.".to_string();
    }

    // Generic fallbacks
    if err_lower.contains("failed to create") && err_lower.contains("sidecar") {
        let utility = if err_lower.contains("ffmpeg") {
            "FFmpeg"
        } else if err_lower.contains("magick") {
            "ImageMagick"
        } else if err_lower.contains("pandoc") {
            "Pandoc"
        } else if err_lower.contains("pdftotext") || err_lower.contains("pdftohtml") {
            "Poppler"
        } else {
            "a required utility"
        };
        return format!("{} is missing or could not be started. Please ensure it is correctly bundled or installed.", utility);
    }

    shorten(error, 400)
}

/// Engine output can run to megabytes. The first lines name the cause; the rest repeats it.
pub fn shorten(error: &str, limit: usize) -> String {
    let error = error.trim();
    match error.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", error[..end].trim_end()),
        None => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_engine_errors_keep_their_cause() {
        let error = format!("Unsupported channel layout ş\n{}", "detail ".repeat(200));
        let message = map_technical_error(&error, "in.wav", "ogg");
        assert!(message.starts_with("Unsupported channel layout ş\ndetail"));
        assert!(message.ends_with('…') && message.chars().count() <= 401);
        assert_eq!(map_technical_error("short", "a", "b"), "short");
    }

    #[test]
    fn limited_imagemagick_builds_are_explained() {
        let policy = "convert-im6.q16: attempt to perform an operation not allowed by the security policy `PDF' @ error/constitute.c/IsCoderAuthorized/426.";
        assert!(map_technical_error(policy, "a.png", "pdf").contains("does not allow PDF files"));
        let svg = "convert-im6.q16: delegate failed `'rsvg-convert' -o '%o' '%i'' @ error/delegate.c/InvokeDelegate/1966.";
        assert!(map_technical_error(svg, "a.svg", "png").contains("no SVG support"));
    }
}
