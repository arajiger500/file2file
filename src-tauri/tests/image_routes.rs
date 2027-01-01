//! ImageMagick routes for multi-frame, rotated, vector and oddly named sources.
mod common;
use common::Lab;
use std::path::Path;

const INFO: &str = "%wx%h %[fx:u.p{0,0}.a] %n\n";

async fn info(lab: &Lab, file: &str, format: &str) -> String {
    lab.engine("magick", &[file, "-format", format, "info:"])
        .await
}

#[tokio::test]
#[ignore = "requires ImageMagick"]
async fn multi_frame_images_produce_one_image() {
    let lab = Lab::new();
    lab.engine(
        "magick",
        &[
            "-size",
            "40x30",
            "xc:red",
            "xc:blue",
            "xc:green",
            "pages.tiff",
        ],
    )
    .await;
    lab.engine(
        "magick",
        &[
            "-size", "64x64", "xc:red", "(", "xc:blue", "-resize", "16x16", ")", "-reverse",
            "app.ico",
        ],
    )
    .await;
    lab.engine(
        "magick",
        &[
            "-size",
            "40x30",
            "xc:red",
            "xc:blue",
            "xc:green",
            "layers.psd",
        ],
    )
    .await;
    for source in ["pages.tiff", "app.ico", "layers.psd"] {
        for target in ["png", "jpg", "webp", "bmp"] {
            let output = lab.converted(source, target, |_| ()).await;
            assert!(
                info(&lab, &output, "%n\n").await.starts_with('1'),
                "{source}"
            );
        }
    }
    let icon = lab.path("app_converted.png");
    assert_eq!(info(&lab, icon.to_str().unwrap(), "%wx%h").await, "64x64");

    // Formats with pages keep them all.
    let pdf = lab.converted("pages.tiff", "pdf", |_| ()).await;
    let pages = std::fs::read(pdf).unwrap();
    let count = String::from_utf8_lossy(&pages)
        .matches("/Type /Page\n")
        .count();
    assert_eq!(count, 3);
}

#[tokio::test]
#[ignore = "requires ImageMagick"]
async fn rotated_photos_stay_upright_without_metadata() {
    let lab = Lab::new();
    // ImageMagick cannot create EXIF data, so insert a minimal block: orientation 6.
    lab.engine("magick", &["-size", "40x20", "xc:red", "flat.jpg"])
        .await;
    let jpeg = std::fs::read(lab.path("flat.jpg")).unwrap();
    let exif = b"\xFF\xE1\x00\x22Exif\0\0MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    let photo = [&jpeg[..2], exif, &jpeg[2..]].concat();
    std::fs::write(lab.path("photo.jpg"), photo).unwrap();
    assert_eq!(
        info(&lab, "photo.jpg", "%[orientation] %wx%h").await,
        "RightTop 40x20"
    );
    for strip in [true, false] {
        let output = lab
            .converted("photo.jpg", "webp", |r| r.strip_metadata = strip)
            .await;
        assert_eq!(
            info(&lab, &output, "%wx%h").await,
            "20x40",
            "strip: {strip}"
        );
    }
}

#[tokio::test]
#[ignore = "requires ImageMagick"]
async fn vectors_and_icons_keep_transparency_and_shape() {
    let lab = Lab::new();
    std::fs::write(
        lab.path("logo.svg"),
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="30"><circle cx="30" cy="15" r="10" fill="red"/></svg>"#,
    )
    .unwrap();
    let png = lab.converted("logo.svg", "png", |_| ()).await;
    let details = info(&lab, &png, INFO).await;
    assert!(details.ends_with(" 0 1"), "{details}");

    lab.engine("magick", &["-size", "200x100", "xc:red", "wide.png"])
        .await;
    let icon = lab.converted("wide.png", "ico", |_| ()).await;
    let sizes = info(&lab, &icon, INFO).await;
    assert!(sizes.lines().all(|line| line.contains(" 0 ")), "{sizes}");
    assert!(
        sizes.contains("256x256") && sizes.contains("16x16"),
        "{sizes}"
    );
}

#[tokio::test]
#[ignore = "requires ImageMagick"]
async fn names_with_pattern_characters_are_literal() {
    let lab = Lab::new();
    lab.engine("magick", &["-size", "8x8", "xc:red", "plain.png"])
        .await;
    let names: &[&str] = if cfg!(windows) {
        &["50%d.png", "shot[1].png", "tatil fotoğrafı.png"]
    } else {
        &[
            "50%d.png",
            "shot[1].png",
            "a:b.png",
            "@list.png",
            "-size.png",
            "tatil fotoğrafı.png",
        ]
    };
    for name in names {
        std::fs::copy(lab.path("plain.png"), lab.path(name)).unwrap();
        let output = lab.converted(name, "jpg", |_| ()).await;
        assert!(Path::new(&output).is_file(), "{name}");
    }
}
