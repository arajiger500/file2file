//! Decoding for user-supplied text. Spreadsheets and editors still write legacy code pages.
use encoding_rs::{Encoding, UTF_8, WINDOWS_1254};

/// Decode text as UTF-8, honouring byte-order marks and declared charsets.
///
/// Undeclared legacy text falls back to Windows-1254, which matches Windows-1252 except
/// for six letters. The guess is returned as a warning so it is never silent.
pub fn decode(bytes: &[u8]) -> (String, Option<String>) {
    if let Some((encoding, bom)) = Encoding::for_bom(bytes) {
        let (text, _) = encoding.decode_without_bom_handling(&bytes[bom..]);
        return (text.into_owned(), None);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return (text.to_owned(), None);
    }
    let declared = declared_encoding(bytes).filter(|encoding| *encoding != UTF_8);
    let encoding = declared.unwrap_or(WINDOWS_1254);
    let (text, _) = encoding.decode_without_bom_handling(bytes);
    let warning = declared.is_none().then(|| {
        format!(
            "Input is not UTF-8; it was read as {}. Check accented characters.",
            encoding.name()
        )
    });
    (text.into_owned(), warning)
}

/// Find `encoding="..."` (XML) or `charset=...` (HTML) near the start of a document.
fn declared_encoding(bytes: &[u8]) -> Option<&'static Encoding> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).to_ascii_lowercase();
    ["charset=", "encoding="].iter().find_map(|marker| {
        let rest = &head[head.find(marker)? + marker.len()..];
        let label: String = rest
            .trim_start_matches(['"', '\''])
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        Encoding::for_label(label.as_bytes())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_boms_declared_and_legacy_text() {
        assert_eq!(decode(b"\xEF\xBB\xBFa,b"), ("a,b".into(), None));
        assert_eq!(decode(b"\xFF\xFEa\0b\0"), ("ab".into(), None));
        assert_eq!(decode("şehir".as_bytes()), ("şehir".into(), None));

        let (text, warning) = decode(b"\xFEehir;il\xE7e");
        assert_eq!(text, "şehir;ilçe");
        assert!(warning.unwrap().contains("windows-1254"));

        let (text, warning) = decode(b"<?xml version=\"1.0\" encoding=\"ISO-8859-5\"?><a>\xB4</a>");
        assert!(text.contains('Д'), "{text}");
        assert!(warning.is_none());
    }
}
