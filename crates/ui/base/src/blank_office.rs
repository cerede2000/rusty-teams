//! Small, macro-free Open Packaging Convention templates for new blank Office files.
//! No caller data, external relationships, custom properties or document content.
//! The caller must still create an exact new file with conflicts set to fail.
use std::io::{Cursor, Write};

use zip::{CompressionMethod, ZipWriter, result::ZipError, write::SimpleFileOptions};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlankOfficeKind {
    Word,
    Excel,
}

impl BlankOfficeKind {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Word => "docx",
            Self::Excel => "xlsx",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Word => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Self::Excel => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        }
    }

    fn parts(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Word => WORD_PARTS,
            Self::Excel => EXCEL_PARTS,
        }
    }
}

const DECLARATION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;

// ECMA-376 package and document parts. See the minimum WordprocessingML
// and SpreadsheetML structures documented by Microsoft Open XML:
// https://learn.microsoft.com/en-us/office/open-xml/word/structure-of-a-wordprocessingml-document
// https://learn.microsoft.com/en-us/office/open-xml/spreadsheet/structure-of-a-spreadsheetml-document
const WORD_PARTS: &[(&str, &str)] = &[
    (
        "[Content_Types].xml",
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#,
    ),
    (
        "_rels/.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#,
    ),
    (
        "word/document.xml",
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p/></w:body></w:document>"#,
    ),
];

const EXCEL_PARTS: &[(&str, &str)] = &[
    (
        "[Content_Types].xml",
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#,
    ),
    (
        "_rels/.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
    ),
    (
        "xl/workbook.xml",
        r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
    ),
    (
        "xl/_rels/workbook.xml.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
    ),
    (
        "xl/worksheets/sheet1.xml",
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#,
    ),
];

/// Generate nonempty local bytes for a Word or Excel blank document. No
/// filesystem, service call, user-provided XML, or runtime dependency.
pub fn blank_office_document(kind: BlankOfficeKind) -> Result<Vec<u8>, ZipError> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for &(path, xml) in kind.parts() {
        zip.start_file(path, options)?;
        zip.write_all(DECLARATION.as_bytes())?;
        zip.write_all(xml.as_bytes())?;
    }
    Ok(zip.finish()?.into_inner())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, io::Read};

    use super::*;

    #[test]
    fn blank_office_packages_have_only_internal_macro_free_parts() {
        for kind in [BlankOfficeKind::Word, BlankOfficeKind::Excel] {
            let bytes = blank_office_document(kind).unwrap();
            assert!(bytes.starts_with(b"PK") && bytes.len() < 4096);
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
            let paths: BTreeSet<_> = (0..archive.len())
                .map(|index| archive.by_index(index).unwrap().name().to_owned())
                .collect();
            let expected: BTreeSet<_> = kind
                .parts()
                .iter()
                .map(|(path, _)| path.to_string())
                .collect();
            assert_eq!(paths, expected);
            assert_eq!(archive.len(), expected.len());
            for &(path, xml) in kind.parts() {
                let mut content = String::new();
                archive
                    .by_name(path)
                    .unwrap()
                    .read_to_string(&mut content)
                    .unwrap();
                assert_eq!(content, format!("{DECLARATION}{xml}"));
                assert!(!content.contains("TargetMode=\"External\""));
                assert!(!content.contains("macroEnabled"));
            }
            assert!(kind.mime_type().contains("openxmlformats-officedocument"));
        }
        assert_eq!(BlankOfficeKind::Word.extension(), "docx");
        assert_eq!(BlankOfficeKind::Excel.extension(), "xlsx");
    }
}
