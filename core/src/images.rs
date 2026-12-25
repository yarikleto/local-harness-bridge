//! Image attachments: which files a run may attach. Providers decide how each image reaches the model.
use serde_json::Value;
use std::time::Duration;
use tokio::time::timeout;

/// Most images one run may attach; keeps argv and model input bounded.
pub const MAX_IMAGES: usize = 10;
/// Largest attachable file, in bytes (20 MiB); larger photos should be downscaled by the caller.
pub const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Formats both providers read as images. Compared case-insensitively (`IMG_1.JPG` is common).
const EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];
/// Bounds each metadata probe so an unresponsive mount cannot stall the run, matching the cwd check.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Reads the `images` value without touching the filesystem: an array of at most
/// [`MAX_IMAGES`] strings, each naming a supported image format.
pub(crate) fn decode(value: &Value) -> Result<Vec<String>, String> {
    let items = value
        .as_array()
        .ok_or("images must be an array of strings")?;
    if items.len() > MAX_IMAGES {
        return Err(format!(
            "images has {} entries; at most {MAX_IMAGES} are allowed",
            items.len()
        ));
    }
    items.iter().map(decode_path).collect()
}

fn decode_path(item: &Value) -> Result<String, String> {
    let path = item.as_str().ok_or("images must be an array of strings")?;
    if path.contains('\0') {
        return Err("arguments and env values cannot contain NUL bytes".into());
    }
    if !has_supported_extension(path) {
        return Err(format!(
            "image {path}: expected a .png, .jpg, .jpeg or .webp file"
        ));
    }
    Ok(path.to_owned())
}

fn has_supported_extension(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
}

/// Validates attached files at launch, after paths were made absolute: each must be an existing
/// regular file (symlinks are followed) of at most [`MAX_IMAGE_BYTES`].
pub async fn validate_files(paths: &[String]) -> Result<(), String> {
    for path in paths {
        let info = match timeout(PROBE_TIMEOUT, tokio::fs::metadata(path)).await {
            Ok(Ok(info)) => info,
            Ok(Err(problem)) => return Err(format!("image {path}: {problem}")),
            Err(_) => return Err(format!("image {path}: could not be read in time")),
        };
        if !info.is_file() {
            return Err(format!("image {path}: not a regular file"));
        }
        if info.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "image {path}: {} bytes; at most {MAX_IMAGE_BYTES} are allowed",
                info.len()
            ));
        }
    }
    Ok(())
}
