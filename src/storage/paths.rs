use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct DocumentPaths {
    pub live_pdf: PathBuf,
    pub covalence_dir: PathBuf,
    pub orig_backup: PathBuf,
    pub sidecar: PathBuf,
}

impl DocumentPaths {
    /// Computes sibling `.covalence/` paths next to `document.pdf`:
    /// - Original Backup: `.covalence/<filename>.orig.pdf`
    /// - Sidecar Overlay: `.covalence/<filename>.cov`
    pub fn for_pdf(pdf_path: impl AsRef<Path>) -> io::Result<Self> {
        let live_pdf = pdf_path.as_ref().to_path_buf();
        let parent = live_pdf
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = live_pdf
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid PDF file name"))?;

        let covalence_dir = parent.join(".covalence");
        let orig_backup = covalence_dir.join(format!("{}.orig.pdf", file_name));
        let sidecar = covalence_dir.join(format!("{}.cov", file_name));

        Ok(Self {
            live_pdf,
            covalence_dir,
            orig_backup,
            sidecar,
        })
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

pub fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let out = hasher.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    Ok(arr)
}

/// Ensures `.covalence/<filename>.orig.pdf` exists by copying `live_pdf` on first open.
/// Never overwrites an existing Original Backup. Returns the SHA-256 of the Original Backup.
pub fn ensure_original_backup(paths: &DocumentPaths) -> io::Result<[u8; 32]> {
    if !paths.covalence_dir.exists() {
        fs::create_dir_all(&paths.covalence_dir)?;
    }
    if !paths.orig_backup.exists() {
        let mut src = fs::File::open(&paths.live_pdf)?;
        let mut dst = fs::File::create(&paths.orig_backup)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 65536];
        let copy_res: io::Result<()> = (|| {
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])?;
                hasher.update(&buf[..n]);
            }
            Ok(())
        })();
        if let Err(e) = copy_res {
            drop(dst);
            let _ = fs::remove_file(&paths.orig_backup);
            return Err(e);
        }
        let out = hasher.finalize();
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&out);
        return Ok(arr);
    }
    sha256_file(&paths.orig_backup)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalEditStatus {
    Clean,
    LivePdfModifiedExternally,
    OriginalBackupMismatch,
}

/// Verifies SHA-256 integrity on reopen to prevent silently overwriting external edits (Spec §4).
pub fn verify_external_edit(
    paths: &DocumentPaths,
    expected_orig_sha: [u8; 32],
    expected_last_export_sha: Option<[u8; 32]>,
) -> io::Result<ExternalEditStatus> {
    if paths.orig_backup.exists() {
        let actual_orig = sha256_file(&paths.orig_backup)?;
        if actual_orig != expected_orig_sha {
            return Ok(ExternalEditStatus::OriginalBackupMismatch);
        }
    }
    if paths.live_pdf.exists() {
        let actual_live = sha256_file(&paths.live_pdf)?;
        let expected_live = expected_last_export_sha.unwrap_or(expected_orig_sha);
        if actual_live != expected_live {
            return Ok(ExternalEditStatus::LivePdfModifiedExternally);
        }
    }
    Ok(ExternalEditStatus::Clean)
}
