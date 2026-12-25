use std::fmt::Debug;
use std::path::Path;
use std::{process::Output, time};

/// Status of a file preview: still being generated, failed, or ready to display.
#[derive(Clone)]
pub enum PreviewFileState {
    Loading,
    Error(String),
    Success(FilePreview),
}

impl Debug for PreviewFileState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Loading => f.debug_tuple("Loading").finish(),
            Self::Error(message) => f.debug_tuple("Error").field(message).finish(),
            Self::Success(_) => f.debug_tuple("Success").finish(),
        }
    }
}

/// The rendered output of a successfully-generated file preview.
#[derive(Clone, Debug)]
pub struct FilePreview {
    pub status: std::process::ExitStatus,
    pub output: String,
    pub index: usize,
    /// Mtime of the previewed file when its preview was generated.
    pub modified: time::SystemTime,
}

/// Returns the previewed file's mtime, or the epoch if it cannot be read.
pub fn source_modified(path: &Path) -> time::SystemTime {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(time::SystemTime::UNIX_EPOCH)
}

impl FilePreview {
    pub(crate) fn from_output(output: Output, modified: time::SystemTime) -> Self {
        let s = String::from_utf8_lossy(&output.stdout).to_string();
        let s2 = s.replace('\t', "        ");
        let status = output.status;
        Self {
            status,
            output: s2,
            modified,
            index: 0,
        }
    }
}
