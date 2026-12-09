//! ONNX Runtime provider string with thread spinning off.
//! sherpa-onnx accepts `cpu:<file>` and passes each `SessionConfig.` line of the file to
//! `AddConfigEntry`. sherpa calls `exit(-1)` if the file can't be opened, so it is written and
//! checked before any model is created.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

use crate::paths;

const CONFIG: &str = "SessionConfig.session.intra_op.allow_spinning=0\n\
                      SessionConfig.session.inter_op.allow_spinning=0\n";

/// Writes `cache\ort-nospin.config` if needed and returns `cpu:<path>` for every model config.
pub fn provider() -> Result<String> {
    let path: PathBuf = paths::cache_dir().join("ort-nospin.config");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(CONFIG) {
        std::fs::create_dir_all(paths::cache_dir())
            .with_context(|| format!("creating {}", paths::cache_dir().display()))?;
        std::fs::write(&path, CONFIG).with_context(|| format!("writing {}", path.display()))?;
    }
    ensure!(path.is_file(), "{} is missing", path.display());
    Ok(format!("cpu:{}", path.display()))
}
