//! Pandoc and Poppler routes.
//!
//! Documents convert in two stages. The first parses untrusted input into Pandoc's JSON tree.
//! File2File then resolves every image itself, and the second stage writes the output from
//! that tree. Splitting the work matters because `--sandbox` also hides Pandoc's own template
//! files in distribution packages (Debian, Ubuntu), which breaks DOCX, ODT and EPUB output;
//! after the images are resolved, the writer has nothing untrusted left to open.
use crate::sidecar::{engine_version, run_engine, EngineRun};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IMAGES: usize = 2_000;
const TREE: &str = "document.json";
/// Layout wrappers carry no meaning here, and web pages nest them dozens of levels deep.
const HTML_READER: &str = "html-native_divs";

pub async fn convert<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    job_id: &str,
    input: &Path,
    input_ext: &str,
    output: &Path,
) -> Result<Vec<String>, String> {
    let work_dir = output.parent().ok_or("Missing document workspace")?;
    let target = output
        .extension()
        .and_then(|e| e.to_str())
        .ok_or("Missing document format")?;
    let title = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Document");

    if input_ext == "pdf" {
        let name = crate::output::stage_input(input, work_dir, "pdf")?;
        if target == "txt" {
            extract_pdf_text(app, state, job_id, work_dir, &name, output).await?;
            return Ok(Vec::new());
        }
        let result = run_engine(
            app,
            state,
            job_id,
            EngineRun::new("pdftohtml").current_dir(work_dir).args([
                "-q",
                "-noframes",
                "-enc",
                "UTF-8",
                &name,
                "pages",
            ]),
        )
        .await?;
        if !result.success {
            return Err(result.error_text());
        }
        let html = "pages.html";
        if !work_dir.join(html).is_file() {
            return Err("pdftohtml completed but generated HTML was not found.".into());
        }
        let source = Source {
            name: html.into(),
            reader: HTML_READER,
            images: work_dir.to_path_buf(),
            is_container: true,
        };
        let job = Job {
            app,
            state,
            job_id,
            work_dir,
            target,
            title,
        };
        return job.run(source, true).await;
    }

    let mut warnings = Vec::new();
    let folder = input.parent().unwrap_or(work_dir).to_path_buf();
    let source = match input_ext {
        "md" | "html" | "txt" => {
            let bytes = fs::read(input).map_err(|e| format!("Failed to read input file: {e}"))?;
            let (text, warning) = crate::text::decode(&bytes);
            warnings.extend(warning);
            let (name, reader, text) = match input_ext {
                "md" => ("input.md", "markdown", text),
                "html" => ("input.html", HTML_READER, text),
                _ => (
                    "input.html",
                    HTML_READER,
                    plain_text_html(&text, target != "md"),
                ),
            };
            fs::write(work_dir.join(name), text).map_err(|e| e.to_string())?;
            Source {
                name: name.into(),
                reader,
                images: folder,
                is_container: false,
            }
        }
        "docx" | "odt" | "epub" | "rtf" => Source {
            name: crate::output::stage_input(input, work_dir, input_ext)?,
            reader: match input_ext {
                "docx" => "docx",
                "odt" => "odt",
                "epub" => "epub",
                _ => "rtf",
            },
            images: work_dir.to_path_buf(),
            is_container: true,
        },
        _ => return Err(format!("Unsupported document input: .{input_ext}")),
    };
    let job = Job {
        app,
        state,
        job_id,
        work_dir,
        target,
        title,
    };
    warnings.extend(job.run(source, false).await?);
    Ok(warnings)
}

async fn extract_pdf_text<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    job_id: &str,
    work_dir: &Path,
    name: &str,
    output: &Path,
) -> Result<(), String> {
    let result = run_engine(
        app,
        state,
        job_id,
        EngineRun::new("pdftotext")
            .current_dir(work_dir)
            .args(["-layout", "-enc", "UTF-8", name, "work.txt"]),
    )
    .await?;
    if !result.success {
        return Err(result.error_text());
    }
    // A scanned PDF yields only page breaks, which would look like a successful empty file.
    let text = fs::read(output).map_err(|e| format!("Could not read extracted text: {e}"))?;
    if text.iter().all(u8::is_ascii_whitespace) {
        return Err(NO_PDF_TEXT.into());
    }
    Ok(())
}

const NO_PDF_TEXT: &str =
    "This PDF contains no selectable text. It is probably a scan, which needs OCR first.";

struct Source {
    name: String,
    reader: &'static str,
    /// Images may only be read from this folder.
    images: PathBuf,
    /// The images came out of the document itself rather than from files beside it.
    is_container: bool,
}

struct Job<'a, R: tauri::Runtime> {
    app: &'a tauri::AppHandle<R>,
    state: &'a crate::AppState,
    job_id: &'a str,
    work_dir: &'a Path,
    target: &'a str,
    title: &'a str,
}

impl<R: tauri::Runtime> Job<'_, R> {
    async fn pandoc(&self, args: Vec<&str>) -> Result<(), String> {
        let result = run_engine(
            self.app,
            self.state,
            self.job_id,
            EngineRun::new("pandoc")
                .current_dir(self.work_dir)
                .args(args),
        )
        .await?;
        if result.success {
            Ok(())
        } else {
            Err(result.error_text())
        }
    }

    async fn run(&self, source: Source, from_pdf: bool) -> Result<Vec<String>, String> {
        let can_sandbox = engine_version(self.app, "pandoc").await? >= (2, 15);
        let mut args = vec![&source.name, "-f", source.reader, "-t", "json", "-o", TREE];
        if can_sandbox {
            args.push("--sandbox");
        }
        if source.is_container && source.reader != HTML_READER {
            args.push("--extract-media=extracted");
        }
        self.pandoc(args).await?;

        let path = self.work_dir.join(TREE);
        let tree = fs::read(&path).map_err(|e| format!("Could not read parsed document: {e}"))?;
        let mut tree: Value = serde_json::from_slice(&tree)
            .map_err(|e| format!("The document is damaged or nested too deeply: {e}"))?;
        let mut warnings = Vec::new();
        if from_pdf {
            // pdftohtml fills the header from PDF properties, which are not page text. Keep
            // only a real title, and only where it is metadata rather than a visible heading.
            let title = plain_string(&tree["meta"]["title"]);
            tree["meta"] = json!({});
            if !title.is_empty() && title != "pages" {
                match self.target {
                    "epub" => tree["meta"]["title"] = json!({"t": "MetaString", "c": title}),
                    "html" => tree["meta"]["pagetitle"] = json!({"t": "MetaString", "c": title}),
                    _ => (),
                }
            }
            if !has_node(&tree["blocks"], "Str") {
                if !has_node(&tree["blocks"], "Image") {
                    return Err(NO_PDF_TEXT.into());
                }
                warnings.push(format!("{NO_PDF_TEXT} Only page images were exported."));
            }
        }
        Images::new(&source, self.work_dir, self.target).resolve(&mut tree, &mut warnings)?;
        self.set_default_title(&mut tree);
        if self.target == "epub" {
            remove_raw_resources(&mut tree["blocks"]);
        }
        fs::write(&path, tree.to_string()).map_err(|e| e.to_string())?;
        self.state.check(self.job_id)?;

        let output = format!("work.{}", self.target);
        let writer = match self.target {
            "txt" => "plain",
            // Two trailing spaces survive in more Markdown tools than a trailing backslash.
            "md" => "markdown-escaped_line_breaks",
            other => other,
        };
        let mut args = vec![TREE, "-f", "json", "-t", writer, "-o", &output];
        match self.target {
            // Without a header, an RTF file is not recognized by word processors.
            "html" | "rtf" => args.push("--standalone"),
            "txt" | "md" => args.push("--wrap=none"),
            _ => (),
        }
        if can_sandbox && matches!(self.target, "html" | "txt" | "md") {
            args.push("--sandbox");
        }
        self.pandoc(args).await?;
        Ok(warnings)
    }

    /// Pandoc would otherwise name HTML and EPUB files after the intermediate tree.
    fn set_default_title(&self, tree: &mut Value) {
        let key = match self.target {
            "html" => "pagetitle",
            "epub" => "title",
            _ => return,
        };
        if let Some(meta) = tree["meta"].as_object_mut() {
            if !meta.contains_key("title") && !meta.contains_key(key) {
                meta.insert(key.into(), json!({"t": "MetaString", "c": self.title}));
            }
        }
    }
}

/// Represent plain text literally: every line break and indent is content, and characters
/// that Markdown would interpret are not markup.
fn plain_text_html(text: &str, keep_spacing: bool) -> String {
    let mut html = String::from("<body>");
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = text.split('\n').peekable();
    while lines.peek().is_some() {
        let paragraph: Vec<String> = lines
            .by_ref()
            .skip_while(|line| line.trim().is_empty())
            .take_while(|line| !line.trim().is_empty())
            .map(|line| text_line_html(line.trim_end(), keep_spacing))
            .collect();
        if !paragraph.is_empty() {
            html.push_str(&format!("<p>{}</p>\n", paragraph.join("<br>\n")));
        }
    }
    html.push_str("</body>");
    html
}

fn text_line_html(line: &str, keep_spacing: bool) -> String {
    let mut html = String::new();
    let mut previous_space = true;
    for c in line.chars() {
        match c {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '\t' if keep_spacing => html.push_str(&"\u{a0}".repeat(4)),
            ' ' if keep_spacing && previous_space => html.push('\u{a0}'),
            // Word separators and form feeds from text exports are layout, not content.
            c if c.is_control() && c != '\t' => (),
            c => html.push(c),
        }
        previous_space = matches!(c, ' ' | '\t');
    }
    html
}

fn walk(value: &mut Value, visit: &mut impl FnMut(&mut Value)) {
    visit(value);
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| walk(item, visit)),
        Value::Object(map) => map.values_mut().for_each(|item| walk(item, visit)),
        _ => (),
    }
}

fn has_node(value: &Value, kind: &str) -> bool {
    match value {
        Value::Array(items) => items.iter().any(|item| has_node(item, kind)),
        Value::Object(map) => {
            map.get("t").is_some_and(|t| t == kind)
                || map.get("c").is_some_and(|content| has_node(content, kind))
        }
        _ => false,
    }
}

/// The text of an inline sequence, without formatting.
fn plain_string(value: &Value) -> String {
    match value {
        Value::Array(items) => items.iter().map(plain_string).collect(),
        Value::Object(map) => match (map.get("t").and_then(Value::as_str), map.get("c")) {
            (Some("Str" | "MetaString"), Some(Value::String(text))) => text.clone(),
            (Some("Space" | "SoftBreak" | "LineBreak"), _) => " ".into(),
            (_, Some(content)) => plain_string(content),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// The EPUB writer opens files and URLs named by raw HTML tags. Drop those tags.
fn remove_raw_resources(blocks: &mut Value) {
    walk(blocks, &mut |node| {
        if !matches!(node["t"].as_str(), Some("RawInline" | "RawBlock")) {
            return;
        }
        let html = node["c"][1].as_str().unwrap_or_default();
        let html = html.to_ascii_lowercase();
        if ["src", "href", "poster", "data="]
            .iter()
            .any(|attribute| html.contains(attribute))
        {
            node["c"][1] = Value::String(String::new());
        }
    });
}

struct Images<'a> {
    source: &'a Source,
    work_dir: &'a Path,
    target: &'a str,
    embedded: usize,
    missing: usize,
    text_only: usize,
}

impl<'a> Images<'a> {
    fn new(source: &'a Source, work_dir: &'a Path, target: &'a str) -> Self {
        Self {
            source,
            work_dir,
            target,
            embedded: 0,
            missing: 0,
            text_only: 0,
        }
    }

    fn resolve(mut self, tree: &mut Value, warnings: &mut Vec<String>) -> Result<(), String> {
        let root = dunce::canonicalize(&self.source.images)
            .map_err(|e| format!("Image folder error: {e}"))?;
        fs::create_dir_all(self.work_dir.join("media")).map_err(|e| e.to_string())?;
        walk(&mut tree["blocks"], &mut |node| {
            if node["t"] == "Image" {
                self.resolve_node(node, &root);
            }
        });
        if self.missing > 0 {
            warnings.push(format!(
                "{} linked image(s) could not be embedded: only image files in the document's own folder are read, and nothing is downloaded.",
                self.missing
            ));
        }
        if self.text_only > 0 {
            warnings.push(format!(
                "{} embedded image(s) were left out because {} files hold text only.",
                self.text_only,
                self.target.to_uppercase()
            ));
        }
        Ok(())
    }

    fn resolve_node(&mut self, node: &mut Value, root: &Path) {
        let url = node["c"][2][0].as_str().unwrap_or_default().to_string();
        if matches!(self.target, "txt" | "md") {
            // Links that pointed beside the source or to the web still mean the same thing.
            if self.source.is_container {
                self.text_only += 1;
                replace_with_description(node);
            }
            return;
        }
        let image = (self.embedded < MAX_IMAGES)
            .then(|| load_image(&url, root))
            .flatten();
        let Some((bytes, extension)) = image else {
            self.missing += 1;
            // HTML can still show a linked image; the other formats need the data itself.
            if self.target != "html" {
                replace_with_description(node);
            }
            return;
        };
        self.embedded += 1;
        node["c"][2][0] = Value::String(if self.target == "html" {
            format!(
                "data:{};base64,{}",
                mime_type(&extension),
                base64::encode(bytes)
            )
        } else {
            let name = format!("media/image{}.{extension}", self.embedded);
            if fs::write(self.work_dir.join(&name), bytes).is_err() {
                self.missing += 1;
                replace_with_description(node);
                return;
            }
            name
        });
    }
}

fn replace_with_description(image: &mut Value) {
    let description = image["c"][1].take();
    *image = json!({"t": "Span", "c": [["", [], []], description]});
}

const IMAGE_TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("emf", "image/x-emf"),
    ("wmf", "image/x-wmf"),
];

fn mime_type(extension: &str) -> &'static str {
    IMAGE_TYPES
        .iter()
        .find(|(known, _)| *known == extension)
        .map_or("application/octet-stream", |(_, mime)| mime)
}

fn load_image(url: &str, root: &Path) -> Option<(Vec<u8>, String)> {
    if let Some(data) = url.strip_prefix("data:") {
        let (header, body) = data.split_once(',')?;
        let mime = header.strip_suffix(";base64")?.split(';').next()?;
        let (extension, _) = IMAGE_TYPES.iter().find(|(_, known)| *known == mime)?;
        let body: String = body.split_ascii_whitespace().collect();
        return Some((base64::decode(body).ok()?, extension.to_string()));
    }
    let path = local_image_path(url, root)?;
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if !IMAGE_TYPES.iter().any(|(known, _)| *known == extension) {
        return None;
    }
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_IMAGE_BYTES {
        return None;
    }
    Some((fs::read(path).ok()?, extension))
}

/// Resolve a document-relative reference, refusing anything that leads outside `root`.
fn local_image_path(url: &str, root: &Path) -> Option<PathBuf> {
    let url = url.split(['#', '?']).next()?;
    let decoded = percent_decode(url)?;
    let relative = Path::new(decoded.as_ref());
    let is_relative = relative
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    if url.is_empty() || !is_relative || decoded.contains([':', '\\']) {
        return None;
    }
    let path = dunce::canonicalize(root.join(relative)).ok()?;
    path.starts_with(root).then_some(path)
}

fn percent_decode(text: &str) -> Option<Cow<'_, str>> {
    if !text.contains('%') {
        return Some(Cow::Borrowed(text));
    }
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        decoded.push(escaped.unwrap_or(bytes[index]));
        index += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8(decoded).ok().map(Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_not_interpreted_as_markup() {
        let html = plain_text_html("one\r\ntwo\n  # <b>x</b>\n\n\n1. next\n", true);
        assert_eq!(
            html,
            "<body><p>one<br>\ntwo<br>\n\u{a0}\u{a0}# &lt;b&gt;x&lt;/b&gt;</p>\n<p>1. next</p>\n</body>"
        );
    }

    #[test]
    fn images_are_only_read_from_the_document_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let folder = root.join("docs");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("my pic.png"), "png").unwrap();
        fs::write(folder.join("notes.txt"), "text").unwrap();
        fs::write(root.join("secret.png"), "secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("secret.png"), folder.join("link.png")).unwrap();

        assert!(load_image("my%20pic.png", &folder).is_some());
        assert!(load_image("./my pic.png?v=1", &folder).is_some());
        let absolute = root.join("secret.png");
        for url in [
            "../secret.png",
            "%2e%2e/secret.png",
            "link.png",
            "notes.txt",
            "https://example.invalid/a.png",
            "file:///secret.png",
            "",
            absolute.to_str().unwrap(),
        ] {
            assert!(load_image(url, &folder).is_none(), "{url}");
        }
    }

    #[test]
    fn unresolved_images_keep_their_description() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source {
            name: "input.md".into(),
            reader: "markdown",
            images: dir.path().to_path_buf(),
            is_container: false,
        };
        let mut tree = json!({"meta": {}, "blocks": [{"t": "Para", "c": [
            {"t": "Image", "c": [["", [], []], [{"t": "Str", "c": "logo"}], ["https://x.invalid/a.png", ""]]}
        ]}]});
        let mut warnings = Vec::new();
        Images::new(&source, dir.path(), "docx")
            .resolve(&mut tree, &mut warnings)
            .unwrap();
        assert!(!has_node(&tree["blocks"], "Image"));
        assert!(has_node(&tree["blocks"], "Str"));
        assert!(warnings[0].contains("1 linked image"));
    }
}
