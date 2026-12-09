//! Installs the omp bridge extension into omp profiles: the file goes into
//! `<agent dir>\extensions\`, where omp discovers `.ts` extensions when a session starts.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::util;

/// The extension's file name inside `<agent dir>\extensions\`.
pub const BRIDGE_FILE: &str = "rogerroger-bridge.ts";
/// The bridge source this build installs.
pub const BRIDGE_SOURCE: &str = include_str!("../../../bridge/omp/rogerroger-bridge.ts");

/// One omp profile: `default` is `~\.omp\agent`, others are `~\.omp\profiles\<name>\agent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub agent_dir: PathBuf,
}

impl Profile {
    fn bridge_path(&self) -> PathBuf {
        self.agent_dir.join("extensions").join(BRIDGE_FILE)
    }
}

/// The omp profiles under `%USERPROFILE%`; empty when omp has never run.
pub fn detect_profiles() -> Vec<Profile> {
    match std::env::var_os("USERPROFILE") {
        Some(home) if !home.is_empty() => profiles_in(Path::new(&home)),
        _ => Vec::new(),
    }
}

/// `default` whenever `<home>\.omp` exists (its agent folder may not exist yet), then every
/// `<home>\.omp\profiles\<name>\agent` folder that exists, sorted by name.
fn profiles_in(home: &Path) -> Vec<Profile> {
    let omp = home.join(".omp");
    if !omp.is_dir() {
        return Vec::new();
    }
    let mut named: Vec<Profile> = fs::read_dir(omp.join("profiles"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let agent_dir = entry.path().join("agent");
            let name = entry.file_name().into_string().ok()?;
            agent_dir.is_dir().then_some(Profile { name, agent_dir })
        })
        .collect();
    named.sort_by(|a, b| a.name.cmp(&b.name));
    let mut profiles = vec![Profile {
        name: "default".to_owned(),
        agent_dir: omp.join("agent"),
    }];
    profiles.extend(named);
    profiles
}

/// Writes the bridge into the profile's `extensions` folder (temp file + rename) and returns
/// its path. omp loads it when a session starts, so running sessions need a restart.
pub fn install(p: &Profile) -> Result<PathBuf> {
    let dest = p.bridge_path();
    let dir = dest.parent().expect("bridge path has a parent");
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Not `*.ts`, so omp never loads a half-written temp file.
    let tmp = dir.join(format!("{BRIDGE_FILE}.{}.tmp", std::process::id()));
    let written = write_synced(&tmp, BRIDGE_SOURCE.as_bytes())
        .and_then(|()| util::rename_retrying(&tmp, &dest));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", dest.display()));
    }
    Ok(dest)
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Removes the bridge from the profile; `Ok(false)` when it wasn't installed.
pub fn uninstall(p: &Profile) -> Result<bool> {
    let path = p.bridge_path();
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// `None` when the bridge isn't installed in the profile; otherwise whether the installed file
/// is exactly this build's bridge (a file that can't be read counts as not current).
pub fn is_current(p: &Profile) -> Option<bool> {
    match fs::read(p.bridge_path()) {
        Ok(bytes) => Some(bytes == BRIDGE_SOURCE.as_bytes()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh folder under the temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "roger-install-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(profiles: &[Profile]) -> Vec<&str> {
        profiles.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn no_omp_folder_means_no_profiles() {
        let home = TempDir::new();
        assert!(profiles_in(&home.0).is_empty());
    }

    #[test]
    fn default_profile_even_without_agent_folder() {
        let home = TempDir::new();
        fs::create_dir(home.0.join(".omp")).unwrap();
        let profiles = profiles_in(&home.0);
        assert_eq!(
            profiles,
            vec![Profile {
                name: "default".into(),
                agent_dir: home.0.join(".omp").join("agent"),
            }]
        );
    }

    #[test]
    fn named_profiles_need_an_agent_folder() {
        let home = TempDir::new();
        let omp = home.0.join(".omp");
        fs::create_dir_all(omp.join("agent")).unwrap();
        fs::create_dir_all(omp.join("profiles").join("work").join("agent")).unwrap();
        fs::create_dir_all(omp.join("profiles").join("gpt").join("agent")).unwrap();
        fs::create_dir_all(omp.join("profiles").join("empty")).unwrap();
        fs::write(omp.join("profiles").join("stray.txt"), "x").unwrap();
        let profiles = profiles_in(&home.0);
        assert_eq!(names(&profiles), ["default", "gpt", "work"]);
        assert_eq!(profiles[1].agent_dir, omp.join("profiles").join("gpt").join("agent"));
    }

    #[test]
    fn install_check_uninstall() {
        let home = TempDir::new();
        let p = Profile {
            name: "default".into(),
            agent_dir: home.0.join(".omp").join("agent"),
        };
        assert_eq!(is_current(&p), None);
        assert!(!uninstall(&p).unwrap());

        let path = install(&p).unwrap();
        assert_eq!(path, p.agent_dir.join("extensions").join(BRIDGE_FILE));
        assert_eq!(fs::read_to_string(&path).unwrap(), BRIDGE_SOURCE);
        assert_eq!(is_current(&p), Some(true));
        // Only the bridge is left behind: no temp file.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);

        fs::write(&path, "// hand-edited").unwrap();
        assert_eq!(is_current(&p), Some(false));
        install(&p).unwrap();
        assert_eq!(is_current(&p), Some(true));

        assert!(uninstall(&p).unwrap());
        assert!(!path.exists());
        assert_eq!(is_current(&p), None);
        assert!(!uninstall(&p).unwrap());
    }

    #[test]
    fn bridge_source_is_the_extension() {
        assert!(BRIDGE_SOURCE.contains("export default function"));
        assert!(BRIDGE_SOURCE.contains("BRIDGE_VERSION"));
    }
}
