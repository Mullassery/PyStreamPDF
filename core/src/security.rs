use serde::{Deserialize, Serialize};
use crate::Result;
use pdfium_render::prelude::{Pdfium, PdfiumError, PdfiumInternalError};

/// PDF encryption status indicator
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum EncryptionStatus {
    /// PDF is not encrypted
    NotEncrypted,
    /// PDF is encrypted with specified algorithm
    Encrypted { algorithm: String },
}

/// PDF access permissions
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdfPermissions {
    /// User can copy text from PDF
    pub can_copy: bool,
    /// User can print PDF
    pub can_print: bool,
    /// User can modify PDF content
    pub can_modify: bool,
    /// User can add annotations to PDF
    pub can_annotate: bool,
}

impl Default for PdfPermissions {
    fn default() -> Self {
        Self {
            can_copy: true,
            can_print: true,
            can_modify: false,
            can_annotate: true,
        }
    }
}

impl PdfPermissions {
    /// Check if all permissions are granted
    pub fn all_allowed(&self) -> bool {
        self.can_copy && self.can_print && self.can_modify && self.can_annotate
    }

    /// Check if any permission is restricted
    pub fn any_restricted(&self) -> bool {
        !self.all_allowed()
    }
}

// User access permission bits of the standard security handler (ISO 32000-2,
// table 22). Bit 5 governs copying in every revision; bit 10 only covers
// extraction for accessibility.
const PERM_PRINT: u32 = 1 << 2; // bit 3
const PERM_MODIFY: u32 = 1 << 3; // bit 4
const PERM_COPY: u32 = 1 << 4; // bit 5
const PERM_ANNOTATE: u32 = 1 << 5; // bit 6

impl PdfPermissions {
    /// Decode the document's permission bitfield.
    fn from_bits(bits: u32) -> Self {
        Self {
            can_copy: bits & PERM_COPY != 0,
            can_print: bits & PERM_PRINT != 0,
            can_modify: bits & PERM_MODIFY != 0,
            can_annotate: bits & PERM_ANNOTATE != 0,
        }
    }
}

/// Human-readable label for a PDF standard security handler revision.
fn describe_security_handler(revision: i32) -> String {
    let cipher = match revision {
        2 => "RC4-40",
        3 => "RC4-128",
        4 => "RC4/AES-128",
        5 | 6 => "AES-256",
        _ => "Unknown cipher",
    };
    format!("{cipher} (Standard Security Handler, Revision {revision})")
}

/// Security handler revision and raw permission bits, read from PDFium without
/// a password. `None` means the document is not encrypted.
///
/// This calls PDFium directly because pdfium-render's `PdfPermissions` reads
/// the accessibility bit as the copy bit for revision 3 and later, and does not
/// know revisions 5 and 6 (AES-256) at all.
fn read_security(
    pdfium: &Pdfium,
    path: &str,
) -> std::result::Result<Option<(i32, u32)>, PdfiumError> {
    let bindings = pdfium.bindings();
    let document = bindings.FPDF_LoadDocument(path, None);
    if document.is_null() {
        // Reopen through pdfium-render for its typed error (password, format...).
        return match pdfium.load_pdf_from_file(path, None) {
            Err(e) => Err(e),
            Ok(_) => Err(PdfiumError::PdfiumLibraryInternalError(
                PdfiumInternalError::Unknown,
            )),
        };
    }
    let revision = bindings.FPDF_GetSecurityHandlerRevision(document);
    // The bits are the low 32 of a C `unsigned long`, whose width varies.
    let bits = bindings.FPDF_GetDocPermissions(document) as u32;
    bindings.FPDF_CloseDocument(document);
    // PDFium reports revision -1 for documents without a security handler.
    Ok((revision >= 0).then_some((revision, bits)))
}

/// Check if a PDF file is encrypted, using PDFium's real document/security handler
/// metadata. This opens the document without a password: if PDFium reports that a
/// password is required, the file is reported as encrypted with an unknown algorithm
/// (we can't inspect the security handler without decrypting first). If the document
/// opens without a password but PDFium reports a security handler revision other than
/// `Unprotected`, the file is still encrypted (e.g. owner-password-only protection).
pub fn check_encryption(path: &str) -> Result<EncryptionStatus> {
    let pdfium = crate::pdf_parser::init_pdfium()?;
    match read_security(&pdfium, path) {
        Ok(None) => Ok(EncryptionStatus::NotEncrypted),
        Ok(Some((revision, _))) => Ok(EncryptionStatus::Encrypted {
            algorithm: describe_security_handler(revision),
        }),
        Err(PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError)) => {
            Ok(EncryptionStatus::Encrypted {
                algorithm: "Unknown (password required to open document)".to_string(),
            })
        }
        Err(e) => Err(crate::pdf_parser::map_pdfium_open_error(path, e)),
    }
}

/// Extract real permission flags from a PDF document using PDFium's permission bitflags
/// (`FPDF_GetDocPermissions`). If the document requires a password we don't have, this
/// fails closed with `Error::EncryptedPdf` rather than returning default/all-permissive
/// values. An unencrypted document has no restrictions.
pub fn extract_permissions(path: &str) -> Result<PdfPermissions> {
    let pdfium = crate::pdf_parser::init_pdfium()?;
    let security =
        read_security(&pdfium, path).map_err(|e| crate::pdf_parser::map_pdfium_open_error(path, e))?;
    Ok(PdfPermissions::from_bits(
        security.map_or(u32::MAX, |(_, bits)| bits),
    ))
}

/// Try to open a (possibly encrypted) PDF with a password. This fails closed: if the
/// password is wrong (or the document is encrypted and no password was supplied), the
/// underlying PDFium `PasswordError` is surfaced as `Error::EncryptedPdf` — it never
/// silently falls back to an unauthenticated parse.
pub fn open_with_password(path: &str, password: &str) -> Result<crate::pdf_parser::ParsedDocument> {
    crate::pdf_parser::parse_document_open_with_password(path, Some(password))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_permission_uses_bit_5_not_the_accessibility_bit() {
        // reportlab's "nothing allowed": bits 7 and up are set, 1-6 are not.
        let denied = PdfPermissions::from_bits(-64i32 as u32);
        assert!(!denied.can_copy && !denied.can_print);
        assert!(!denied.can_modify && !denied.can_annotate);

        let copy_only = PdfPermissions::from_bits(1 << 4);
        assert!(copy_only.can_copy && !copy_only.can_print);
        assert!(PdfPermissions::from_bits(u32::MAX).all_allowed());
    }

    #[test]
    fn test_encryption_status_not_encrypted() {
        let status = EncryptionStatus::NotEncrypted;
        assert_eq!(status, EncryptionStatus::NotEncrypted);
    }

    #[test]
    fn test_encryption_status_encrypted() {
        let status = EncryptionStatus::Encrypted {
            algorithm: "AES-256".to_string(),
        };
        assert!(matches!(status, EncryptionStatus::Encrypted { .. }));
    }

    #[test]
    fn test_pdf_permissions_default() {
        let perms = PdfPermissions::default();
        assert!(perms.can_copy);
        assert!(perms.can_print);
        assert!(!perms.can_modify);
        assert!(perms.can_annotate);
    }

    #[test]
    fn test_pdf_permissions_all_allowed() {
        let perms = PdfPermissions {
            can_copy: true,
            can_print: true,
            can_modify: true,
            can_annotate: true,
        };
        assert!(perms.all_allowed());
    }

    #[test]
    fn test_pdf_permissions_any_restricted() {
        let perms = PdfPermissions {
            can_copy: false,
            can_print: true,
            can_modify: true,
            can_annotate: true,
        };
        assert!(perms.any_restricted());
    }

    #[test]
    fn test_pdf_permissions_serialization() {
        let perms = PdfPermissions::default();
        let json = serde_json::to_string(&perms).unwrap();
        let deserialized: PdfPermissions = serde_json::from_str(&json).unwrap();
        assert_eq!(perms.can_copy, deserialized.can_copy);
    }

    #[test]
    fn test_check_encryption_nonexistent_file_is_error() {
        let result = check_encryption("/nonexistent/path/does-not-exist.pdf");
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_permissions_nonexistent_file_is_error() {
        let result = extract_permissions("/nonexistent/path/does-not-exist.pdf");
        assert!(result.is_err());
    }
}
