//! Shared path policy for the launcher and the Hobotnica draft bridge.

use gitcomet_core::path_utils::strip_windows_verbatim_prefix;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub fn configured_state_dir(
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<PathBuf>, String> {
    if let Some(path) = env("HOBOTNICA_STATE_DIR") {
        if path.is_empty() {
            return Err("HOBOTNICA_STATE_DIR is empty.".into());
        }
        return Ok(Some(path.into()));
    }
    if let Some(path) = env("HOBOTNICA_HOME") {
        if path.is_empty() {
            return Err("HOBOTNICA_HOME is empty.".into());
        }
        return Ok(Some(PathBuf::from(path).join("userdata")));
    }
    Ok(None)
}

pub fn resolve_path(path: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    let stock = home.map(|home| home.join(".t3"));
    let stock_error = || "The Hobotnica bridge cannot use the .t3 directory.".to_owned();
    if stock.as_ref().is_some_and(|stock| path.starts_with(stock)) {
        return Err(stock_error());
    }
    let resolved = path
        .canonicalize()
        .map(strip_windows_verbatim_prefix)
        .map_err(|error| format!("Could not locate {}: {error}", path.display()))?;
    if let Some(stock) = stock
        && (resolved.starts_with(&stock)
            || stock
                .canonicalize()
                .map(strip_windows_verbatim_prefix)
                .is_ok_and(|stock| resolved.starts_with(stock)))
    {
        return Err(stock_error());
    }
    Ok(resolved)
}
