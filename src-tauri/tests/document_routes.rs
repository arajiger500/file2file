//! Pandoc and Poppler routes, including embedded pictures and files the engines must not read.
mod common;
use common::Lab;
use std::io::Read;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\0\0\0\rIDATx\x9cc\xf8\xcf\xc0\xf0\x1f\0\x05\0\x01\xff\x89\x99=\x1d\0\0\0\0IEND\xaeB`\x82";
const TARGETS: &[&str] = &["docx", "md", "html", "txt", "rtf", "epub", "odt"];

fn archive_text(path: &str, suffixes: &[&str]) -> (Vec<String>, String) {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let (mut names, mut text) = (Vec::new(), String::new());
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        names.push(entry.name().to_string());
        if suffixes.iter().any(|suffix| entry.name().ends_with(suffix)) {
            entry.read_to_string(&mut text).unwrap();
        }
    }
    (names, text)
}

fn has_picture(names: &[String]) -> bool {
    names
        .iter()
        .any(|name| name.ends_with(".png") && !name.starts_with("Thumbnails"))
}

#[tokio::test]
#[ignore = "requires Pandoc"]
async fn every_document_route_keeps_text_and_pictures() {
    let lab = Lab::new();
    std::fs::create_dir(lab.path("pictures")).unwrap();
    std::fs::write(lab.path("pictures/dot 1.png"), PNG).unwrap();
    std::fs::write(
        lab.path("source.md"),
        "# Başlık\n\nÇalışma **metni**.\n\n![dot](<pictures/dot 1.png>)\n\n| A | B |\n|---|---|\n| bir | iki |\n",
    )
    .unwrap();
    for target in TARGETS.iter().filter(|target| **target != "md") {
        lab.converted("source.md", target, |_| ()).await;
    }
    let readable = lab.engine("pandoc", &["--list-input-formats"]).await;
    for source in ["docx", "odt", "epub", "html", "rtf"] {
        if source == "rtf" && !readable.contains("rtf") {
            continue; // Pandoc before 2.14 writes RTF but cannot read it.
        }
        let input = format!("source_converted.{source}");
        for target in TARGETS.iter().filter(|target| **target != source) {
            let output = lab.converted(&input, target, |_| ()).await;
            let (names, text) = match *target {
                "docx" => archive_text(&output, &["document.xml"]),
                "odt" => archive_text(&output, &["content.xml"]),
                "epub" => archive_text(&output, &[".xhtml"]),
                _ => (vec![], std::fs::read_to_string(&output).unwrap()),
            };
            let word = if *target == "rtf" { "alma" } else { "metni" };
            assert!(text.contains("iki"), "{source} to {target}: {text}");
            assert!(
                text.contains(word) || *target == "rtf",
                "{source} to {target}"
            );
            match *target {
                "docx" | "odt" | "epub" => {
                    assert!(has_picture(&names), "{source} to {target}: {names:?}")
                }
                "html" => assert!(text.contains("data:image/png;base64,"), "{source}"),
                "rtf" => {
                    assert!(text.starts_with("{\\rtf1"), "{source}");
                    assert!(text.contains("\\pngblip"), "{source}");
                }
                _ => (),
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires Pandoc"]
async fn documents_cannot_pull_in_other_files() {
    let lab = Lab::new();
    std::fs::create_dir(lab.path("inbox")).unwrap();
    std::fs::write(lab.path("private.png"), PNG).unwrap();
    std::fs::write(
        lab.path("inbox/mail.html"),
        "<p>Hello</p><img src='../private.png'><img src='http://192.0.2.1/pixel.png'>\
         <iframe src='../private.png'></iframe>",
    )
    .unwrap();
    for target in TARGETS.iter().filter(|target| **target != "html") {
        let result = lab.convert("inbox/mail.html", target, |_| ()).await;
        assert!(result.success, "{target}: {:?}", result.error);
        if ["docx", "odt", "epub"].contains(target) {
            let (names, _) = archive_text(&result.output_path, &[]);
            assert!(!has_picture(&names), "{target}: {names:?}");
            assert!(!result.warnings.is_empty(), "{target}");
        }
    }
}

#[tokio::test]
#[ignore = "requires Pandoc"]
async fn plain_text_is_not_treated_as_markup() {
    let lab = Lab::new();
    std::fs::write(
        lab.path("notes.txt"),
        "first line\nsecond *line*\n\n# not a heading\n    indented <b>\n",
    )
    .unwrap();
    for target in TARGETS.iter().filter(|target| **target != "txt") {
        lab.converted("notes.txt", target, |_| ()).await;
    }
    let html = std::fs::read_to_string(lab.path("notes_converted.html")).unwrap();
    for literal in ["second *line*", "# not a heading", "indented &lt;b&gt;"] {
        assert!(html.contains(literal), "{html}");
    }
    assert!(html.contains("<br"), "{html}");
}

#[tokio::test]
#[ignore = "requires ImageMagick, Poppler and Pandoc"]
async fn pdfs_become_documents_and_scans_are_reported() {
    let lab = Lab::new();
    // A hand-written page avoids depending on a PDF typesetter.
    let content = "BT /F1 24 Tf 72 700 Td (Hello printed page) Tj ET";
    let objects = [
        "<</Type/Catalog/Pages 2 0 R>>".to_string(),
        "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_string(),
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>".to_string(),
        format!("<</Length {}>>\nstream\n{content}\nendstream", content.len()),
        "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_string(),
    ];
    let (mut pdf, mut offsets) = (String::from("%PDF-1.4\n"), Vec::new());
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf += &format!("{} 0 obj\n{object}\nendobj\n", index + 1);
    }
    let xref = pdf.len();
    pdf += "xref\n0 6\n0000000000 65535 f \n";
    for offset in offsets {
        pdf += &format!("{offset:010} 00000 n \n");
    }
    pdf += &format!("trailer\n<</Size 6/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF\n");
    std::fs::write(lab.path("report.pdf"), pdf).unwrap();
    for target in TARGETS {
        let output = lab.converted("report.pdf", target, |_| ()).await;
        if ["md", "txt", "html"].contains(target) {
            let text = std::fs::read_to_string(&output)
                .unwrap()
                .replace('\u{a0}', " ");
            assert!(text.contains("Hello printed page"), "{target}: {text}");
        }
    }

    lab.engine("magick", &["-size", "50x50", "xc:blue", "scan.pdf"])
        .await;
    let result = lab.convert("scan.pdf", "txt", |_| ()).await;
    assert!(!result.success);
    assert!(result.error.unwrap().contains("scan"));
}
