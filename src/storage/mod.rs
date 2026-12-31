pub mod exporter;
pub mod notebook;
pub mod paths;
pub mod sidecar;

pub use exporter::{
    export_shareable_pdf, export_shareable_pdf_full, export_shareable_pdf_with_options,
    merge_pdf_files, parse_export_page_range, split_pdf_pages, ExportError, ExportOptions,
};
pub use notebook::{create_blank_notebook_pdf, default_notebook_path, NotebookPageSize};
pub use paths::{
    ensure_original_backup, sha256_bytes, sha256_file, verify_external_edit, DocumentPaths,
    ExternalEditStatus,
};
pub use sidecar::{load_sidecar, save_sidecar, SidecarData, SidecarError};
