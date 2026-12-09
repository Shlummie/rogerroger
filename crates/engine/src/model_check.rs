//! The check a local custom model folder passes before this process ever loads it:
//! sherpa-onnx ends the whole process (exit −1) on some valid ONNX files that lack their
//! family's metadata, so [`custom_models::validate`] and the first load run in a hidden child
//! process instead: the app's own exe with a check argument (`rogerroger.exe --check-model
//! <folder>`, `roger models check <folder>`), windowless, below normal priority, in a job object,
//! with a timeout. Its one JSON line on stdout is the [`Report`]. A folder that passed is
//! recorded with a fingerprint of its files (names, sizes, change times); only folders whose
//! record still matches are loaded ([`passed`]), and a folder that changed is checked again.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::child::{self, Job, Priority, read_capped, resume_threads, start_in_job};
use crate::custom_models::{self, Family, Slot, Validation};
use crate::{paths, util};

/// How long a check may take (loading a big model and running it once, below normal priority).
pub const TIMEOUT: Duration = Duration::from_secs(180);
/// Files the fingerprint looks at, at most (a model folder has a handful).
const MAX_FILES: usize = 2000;
/// How deep the fingerprint looks into subfolders.
const MAX_DEPTH: usize = 4;
/// Most bytes of the child's output read.
const OUT_CAP: usize = 64 << 10;

/// What a check found: the child's JSON line, and what is recorded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<Slot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<Family>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<Validation>,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Report {
    fn failed(error: String) -> Report {
        Report { ok: false, slot: None, family: None, validation: None, error: Some(error) }
    }
}

/// One folder's last check.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub fingerprint: String,
    pub report: Report,
}

/// The program (and its first arguments) that checks a folder; the folder is appended.
static CHECKER: Mutex<Option<(PathBuf, Vec<OsString>)>> = Mutex::new(None);

/// How the hidden check is started: `exe` with `args`, then the folder. The app: its own exe
/// with `--check-model`; `roger`: itself with `models check`.
pub fn set_checker(exe: PathBuf, args: Vec<OsString>) {
    *CHECKER.lock().unwrap_or_else(|e| e.into_inner()) = Some((exe, args));
}

fn checker() -> Result<(PathBuf, Vec<OsString>)> {
    CHECKER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .context("no model checker is set up in this program")
}

/// The child's side: inspects `folder`, loads its model and runs it once, here, and prints the
/// [`Report`] as one JSON line. Returns the exit code (0 when it passed).
pub fn check_child_main(folder: &Path) -> i32 {
    IN_CHECK.store(true, std::sync::atomic::Ordering::Relaxed);
    let report = check_here(folder);
    let line = serde_json::to_string(&report).unwrap_or_else(|_| r#"{"ok":false,"error":"no report"}"#.into());
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
    if report.ok { 0 } else { 1 }
}

/// [`custom_models::inspect`] and [`custom_models::validate`] in this process: only ever in the
/// check's child.
fn check_here(folder: &Path) -> Report {
    let model = match custom_models::inspect(folder) {
        Ok(m) => m,
        Err(e) => return Report::failed(format!("{e:#}")),
    };
    let (slot, family) = (Some(model.slot), Some(model.family));
    match custom_models::validate(&model) {
        Ok(v) => Report { ok: true, slot, family, validation: Some(v), error: None },
        Err(e) => Report { ok: false, slot, family, validation: None, error: Some(format!("{e:#}")) },
    }
}

/// Where the records are: `%LOCALAPPDATA%\rogerroger\custom-model-checks.json` (engine
/// tests: a file of their own under %TEMP%).
pub fn records_file() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("rogerroger-test-checks.json");
    }
    paths::data_dir().join("custom-model-checks.json")
}

/// Records are keyed by the folder's full path, lower-case (Windows paths ignore case).
fn key(folder: &Path) -> String {
    let full = std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf());
    full.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
}

fn read_records(file: &Path) -> BTreeMap<String, Record> {
    fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// One writer at a time (the records are read, changed and written whole).
static WRITING: Mutex<()> = Mutex::new(());

fn write_record(file: &Path, folder: &Path, record: Option<Record>) -> Result<()> {
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_records(file);
    match record {
        Some(r) => all.insert(key(folder), r),
        None => all.remove(&key(folder)),
    };
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = file.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&all)?).with_context(|| format!("writing {}", tmp.display()))?;
    util::rename_retrying(&tmp, file).with_context(|| format!("replacing {}", file.display()))
}

/// The fingerprint of the files in `folder` (and its subfolders, a few levels down): their
/// relative paths, sizes and change times. A file added, removed, replaced or edited changes it.
/// A link inside (symbolic link or junction; `folder` itself may be one) is an error: the files
/// behind it could change without the fingerprint seeing it.
pub fn fingerprint(folder: &Path) -> Result<String> {
    let mut files = Vec::new();
    let mut dirs = vec![(folder.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = dirs.pop() {
        for e in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let e = e?;
            // Not followed: a link's own metadata.
            let meta = e.metadata()?;
            let path = e.path();
            if meta.file_type().is_symlink() {
                bail!("{} is a link (symbolic link or junction): copy the model's files into its folder", path.display());
            }
            if meta.is_dir() {
                if depth < MAX_DEPTH {
                    dirs.push((path, depth + 1));
                }
                continue;
            }
            if files.len() >= MAX_FILES {
                bail!("{} has more than {MAX_FILES} files: not a model folder", folder.display());
            }
            let rel = path.strip_prefix(folder).unwrap_or(&path).to_string_lossy().to_lowercase();
            let changed = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            files.push(format!("{rel}\t{}\t{changed}", meta.len()));
        }
    }
    files.sort();
    let mut hash = Sha256::new();
    for f in &files {
        hash.update(f.as_bytes());
        hash.update(b"\n");
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// The last check of `folder` when its files haven't changed since; `None` when it was never
/// checked or changed since.
pub fn current(folder: &Path) -> Option<Record> {
    current_in(&records_file(), folder)
}

fn current_in(file: &Path, folder: &Path) -> Option<Record> {
    let record = read_records(file).remove(&key(folder))?;
    let now = fingerprint(folder).ok()?;
    (record.fingerprint == now).then_some(record)
}

/// Whether `folder` passed its check and hasn't changed since: only then may it be loaded here.
pub fn passed(folder: &Path) -> bool {
    current(folder).is_some_and(|r| r.report.ok)
}

/// Forgets `folder`'s check (its model was removed).
pub fn forget(folder: &Path) -> Result<()> {
    write_record(&records_file(), folder, None)
}

/// Checks `folder` in the hidden child ([`set_checker`]) and records the result with the
/// folder's fingerprint. A child that crashes, prints no report or takes longer than
/// [`TIMEOUT`] is a failed check. An error only when the check couldn't run at all.
pub fn check(folder: &Path) -> Result<Report> {
    let (exe, args) = checker()?;
    check_with(&records_file(), &exe, &args, folder, TIMEOUT)
}

fn check_with(file: &Path, exe: &Path, args: &[OsString], folder: &Path, timeout: Duration) -> Result<Report> {
    let before = fingerprint(folder)?;
    let report = run_child(exe, args, folder, timeout)?;
    // A folder that changed during its check is checked again next time.
    if fingerprint(folder).ok().as_deref() == Some(before.as_str()) {
        write_record(file, folder, Some(Record { fingerprint: before, report: report.clone() }))?;
    }
    Ok(report)
}

/// Runs the checker on `folder` windowless, below normal priority, in a job object, and reads
/// its report.
fn run_child(exe: &Path, args: &[OsString], folder: &Path, timeout: Duration) -> Result<Report> {
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::WaitForSingleObject;

    let mut cmd = Command::new(exe);
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(child::hidden_var) && name.to_str() != Some(crate::secrets::TEST_KEYS_ENV) {
            cmd.env_remove(&name);
        }
    }
    cmd.args(args).arg(folder).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    let job = Job::new(Priority::BelowNormal)?;
    let mut child = start_in_job(&mut cmd, &job, resume_threads).with_context(|| format!("starting the model check ({})", exe.display()))?;
    let stdout = child.stdout.take().map(|p| read_capped(p, OUT_CAP));
    let stderr = child.stderr.take().map(|p| read_capped(p, OUT_CAP));
    let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1).min(u32::MAX - 1);
    // SAFETY: the handle belongs to `child`, which is alive for the whole call.
    let waited = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms) };
    if waited != WAIT_OBJECT_0 {
        job.kill();
        let _ = child.wait();
        return Ok(Report::failed(format!("the check didn't finish within {} s", timeout.as_secs())));
    }
    let status = child.wait().context("waiting for the model check")?;
    let take = |rx: Option<std::sync::mpsc::Receiver<(Vec<u8>, bool)>>| {
        rx.and_then(|rx| rx.recv_timeout(Duration::from_secs(2)).ok()).map(|(b, _)| b).unwrap_or_default()
    };
    let out = String::from_utf8_lossy(&take(stdout)).into_owned();
    let err = String::from_utf8_lossy(&take(stderr)).into_owned();
    let report = out.lines().rev().find_map(|l| serde_json::from_str::<Report>(l.trim()).ok());
    Ok(match report {
        Some(r) if status.success() || !r.ok => r,
        // A pass that then crashed on the way out is no pass.
        _ => {
            let code = status.code().map_or_else(|| "none".to_string(), |c| c.to_string());
            let said = err
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| format!(": {}", l.chars().take(200).collect::<String>()))
                .unwrap_or_default();
            Report::failed(format!("the model crashed its check (exit code {code}){said}"))
        }
    })
}

/// The error for a folder that isn't (or no longer) known to pass.
pub fn not_checked(folder: &Path) -> anyhow::Error {
    anyhow!("{} hasn't passed its check yet (or changed since): it isn't loaded", folder.display())
}

/// Set in the check's child: only it loads folders that haven't passed yet.
static IN_CHECK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Every in-process load of a custom model folder asks this first: allowed in the check's
/// child, else only for a folder that passed its check and hasn't changed since. Engine tests
/// that load the dev models in-process are allowed too.
pub fn may_load(folder: &Path) -> Result<()> {
    if cfg!(test) {
        return Ok(());
    }
    may_load_in(&records_file(), folder, IN_CHECK.load(std::sync::atomic::Ordering::Relaxed))
}

/// `folder` may be where [`custom_models::inspect`] stepped into (a lone subfolder, up to two
/// levels down) of the folder that was checked: the nearest current record (of it, else of one
/// of its two parents: a parent's fingerprint covers its subfolders) decides, so a subfolder
/// whose load the app died in stays refused even when its parent passed.
fn may_load_in(file: &Path, folder: &Path, in_check: bool) -> Result<()> {
    if in_check || nearest_in(file, folder).is_some_and(|(_, r)| r.report.ok) {
        Ok(())
    } else {
        Err(not_checked(folder))
    }
}

/// The nearest current record of `folder` or of one of its two parents, and whose it is.
fn nearest_in(file: &Path, folder: &Path) -> Option<(PathBuf, Record)> {
    folder.ancestors().take(3).find_map(|f| current_in(file, f).map(|r| (f.to_path_buf(), r)))
}

/// `custom-model-loading\`: one breadcrumb file per custom model folder being loaded in this
/// process ([`Loading`]); engine tests: a folder of their own under %TEMP%.
fn breadcrumbs_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("rogerroger-test-loading");
    }
    paths::data_dir().join("custom-model-loading")
}

/// A breadcrumb left while a custom model loads in the app: if the app dies during the load,
/// the next start finds it ([`recover_crashed`]) and never loads that folder again until it
/// changes. Removed when dropped (the load ended either way).
pub struct Loading(Option<PathBuf>);

impl Drop for Loading {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            let _ = fs::remove_file(f);
        }
    }
}

/// Leaves the breadcrumb for loading `folder` (none in the check's child or in tests).
pub fn loading(folder: &Path) -> Loading {
    if cfg!(test) || IN_CHECK.load(std::sync::atomic::Ordering::Relaxed) {
        return Loading(None);
    }
    Loading(leave_breadcrumb(&breadcrumbs_dir(), folder))
}

fn leave_breadcrumb(dir: &Path, folder: &Path) -> Option<PathBuf> {
    let name = format!("{:x}", Sha256::digest(key(folder).as_bytes()));
    let file = dir.join(&name[..16]);
    fs::create_dir_all(dir).ok()?;
    fs::write(&file, folder.to_string_lossy().as_bytes()).ok()?;
    Some(file)
}

/// At start: every custom model folder whose load was under way when the app last ended
/// (its breadcrumb is still there) is recorded as a failed check, and so is the passing record
/// that allowed that load (the checked parent of a subfolder [`custom_models::inspect`] stepped
/// into), so it isn't loaded again until its files change. Returns those folders (for the log).
pub fn recover_crashed() -> Vec<PathBuf> {
    recover_in(&breadcrumbs_dir(), &records_file())
}

fn recover_in(dir: &Path, file: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let crumb = e.path();
        if let Ok(text) = fs::read_to_string(&crumb) {
            let folder = PathBuf::from(text.trim());
            let allowed = nearest_in(file, &folder).filter(|(_, r)| r.report.ok).map(|(f, _)| f);
            for f in std::iter::once(folder.clone()).chain(allowed) {
                if let Ok(fingerprint) = fingerprint(&f) {
                    let report = Report::failed("the app ended while loading it; change its files to try again".into());
                    let _ = write_record(file, &f, Some(Record { fingerprint, report }));
                }
            }
            found.push(folder);
        }
        let _ = fs::remove_file(&crumb);
    }
    found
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
            let dir = std::env::temp_dir().join(format!("roger-check-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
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

    fn cmd() -> PathBuf {
        PathBuf::from(std::env::var_os("ComSpec").unwrap_or_else(|| "C:\\Windows\\System32\\cmd.exe".into()))
    }

    /// `cmd /d /c <batch file>` running `s` (written next to the model folder, never in it; the
    /// folder the check appends is the batch file's %1, unused).
    fn script(folder: &Path, s: &str) -> Vec<OsString> {
        static N: AtomicU32 = AtomicU32::new(0);
        let file = folder.with_file_name(format!("check-{}.cmd", N.fetch_add(1, Ordering::Relaxed)));
        fs::write(&file, format!("@echo off\r\n{s}\r\n")).unwrap();
        vec!["/d".into(), "/c".into(), file.into_os_string()]
    }

    fn setup() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new();
        let folder = tmp.0.join("model");
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::write(folder.join("tokens.txt"), "a 0\n").unwrap();
        fs::write(folder.join("sub").join("model.onnx"), "x").unwrap();
        let records = tmp.0.join("checks.json");
        (tmp, folder, records)
    }

    #[test]
    fn a_crashing_checker_fails_the_check_and_nothing_passes() {
        let (_tmp, folder, records) = setup();
        // Exit -1 with no report, as sherpa-onnx's exit does.
        let report = check_with(&records, &cmd(), &script(&folder, "exit -1"), &folder, Duration::from_secs(20)).unwrap();
        assert!(!report.ok);
        let why = report.error.unwrap();
        assert!(why.contains("crashed its check (exit code -1)"), "{why}");
        let record = current_in(&records, &folder).unwrap();
        assert!(!record.report.ok);
        // A report that says ok but then crashes is no pass either.
        let lied = script(&folder, r#"echo {"ok":true} & exit 3"#);
        let report = check_with(&records, &cmd(), &lied, &folder, Duration::from_secs(20)).unwrap();
        assert!(!report.ok, "{report:?}");
    }

    #[test]
    fn a_passing_check_is_recorded_until_the_folder_changes() {
        let (_tmp, folder, records) = setup();
        let ok = script(&folder, r#"echo noise & echo {"ok":true,"slot":"stt","family":"transducer"}"#);
        let report = check_with(&records, &cmd(), &ok, &folder, Duration::from_secs(20)).unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(report.family, Some(Family::Transducer));
        assert!(current_in(&records, &folder).is_some_and(|r| r.report.ok));
        // The same folder by another spelling.
        let other = PathBuf::from(folder.to_string_lossy().to_uppercase() + "\\");
        assert!(current_in(&records, &other).is_some_and(|r| r.report.ok));
        // A file replaced, added or removed: checked again before it is loaded.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(folder.join("sub").join("model.onnx"), "longer").unwrap();
        assert!(current_in(&records, &folder).is_none());
        check_with(&records, &cmd(), &ok, &folder, Duration::from_secs(20)).unwrap();
        assert!(current_in(&records, &folder).is_some());
        fs::write(folder.join("extra.onnx"), "y").unwrap();
        assert!(current_in(&records, &folder).is_none());
        check_with(&records, &cmd(), &ok, &folder, Duration::from_secs(20)).unwrap();
        fs::remove_file(folder.join("extra.onnx")).unwrap();
        assert!(current_in(&records, &folder).is_none());
        // Forgotten.
        check_with(&records, &cmd(), &ok, &folder, Duration::from_secs(20)).unwrap();
        write_record(&records, &folder, None).unwrap();
        assert!(current_in(&records, &folder).is_none());
    }

    #[test]
    fn a_checker_that_hangs_is_stopped_at_the_timeout() {
        let (_tmp, folder, records) = setup();
        let started = std::time::Instant::now();
        let report = check_with(&records, &cmd(), &script(&folder, "ping -n 30 127.0.0.1 >nul"), &folder, Duration::from_millis(800)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!report.ok);
        assert!(report.error.unwrap().contains("didn't finish"));
    }

    #[test]
    fn a_failed_check_reports_why_and_the_child_side_prints_one_line() {
        let (_tmp, folder, records) = setup();
        let failed = script(&folder, r#"echo {"ok":false,"error":"no tokens"} & exit 1"#);
        let report = check_with(&records, &cmd(), &failed, &folder, Duration::from_secs(20)).unwrap();
        assert_eq!(report.error.as_deref(), Some("no tokens"));
        // The child side on a folder with no model: a failed report, nothing loaded.
        let report = check_here(&folder);
        assert!(!report.ok);
        assert!(report.error.is_some());
        let line = serde_json::to_string(&report).unwrap();
        assert_eq!(serde_json::from_str::<Report>(&line).unwrap(), report);
    }

    #[test]
    fn no_checker_set_is_an_error_and_a_missing_exe_too() {
        let (_tmp, folder, records) = setup();
        let missing = PathBuf::from("C:\\no\\such\\checker.exe");
        assert!(check_with(&records, &missing, &[], &folder, Duration::from_secs(5)).is_err());
        assert!(current_in(&records, &folder).is_none());
    }

    #[test]
    fn only_a_folder_that_passed_and_didnt_change_may_be_loaded() {
        let (_tmp, folder, records) = setup();
        // Never checked: refused here, allowed in the check's own child.
        assert!(may_load_in(&records, &folder, false).is_err());
        assert!(may_load_in(&records, &folder, true).is_ok());
        check_with(&records, &cmd(), &script(&folder, "exit -1"), &folder, Duration::from_secs(20)).unwrap();
        assert!(may_load_in(&records, &folder, false).is_err());
        let ok = script(&folder, r#"echo {"ok":true}"#);
        check_with(&records, &cmd(), &ok, &folder, Duration::from_secs(20)).unwrap();
        assert!(may_load_in(&records, &folder, false).is_ok());
        fs::write(folder.join("tokens.txt"), "a 0\nb 1\n").unwrap();
        assert!(may_load_in(&records, &folder, false).is_err());
    }

    #[test]
    fn a_load_the_app_died_in_is_never_tried_again_until_the_folder_changes() {
        let (tmp, folder, records) = setup();
        let crumbs = tmp.0.join("loading");
        let ok = script(&folder, r#"echo {"ok":true}"#);
        check_with(&records, &cmd(), &ok, &folder, Duration::from_secs(20)).unwrap();
        // A load that ends removes its breadcrumb.
        drop(Loading(leave_breadcrumb(&crumbs, &folder)));
        assert!(recover_in(&crumbs, &records).is_empty());
        assert!(may_load_in(&records, &folder, false).is_ok());
        // One the app died in leaves it: the next start marks the folder failed.
        std::mem::forget(Loading(leave_breadcrumb(&crumbs, &folder)));
        assert_eq!(recover_in(&crumbs, &records), std::slice::from_ref(&folder));
        let record = current_in(&records, &folder).unwrap();
        assert!(!record.report.ok);
        assert!(record.report.error.unwrap().contains("ended while loading"));
        assert!(may_load_in(&records, &folder, false).is_err());
        assert!(recover_in(&crumbs, &records).is_empty());
    }

    /// A fresh folder under the temp dir, left for the test to remove (it holds junctions).
    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("roger-check-more-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Records `folder` as checked with `ok` (no child: the record as a check writes it).
    fn record(file: &Path, folder: &Path, ok: bool) {
        let report = if ok { Report { ok: true, slot: None, family: None, validation: None, error: None } } else { Report::failed("no".into()) };
        write_record(file, folder, Some(Record { fingerprint: fingerprint(folder).unwrap(), report })).unwrap();
    }

    #[test]
    fn a_crash_in_a_downloaded_models_subfolder_stops_its_load_at_the_next_start() {
        // As a download lays it out: custom\<id>\<the archive's top folder>\…
        let tmp = temp("crash");
        let checked = tmp.join("custom").join("dolphin");
        let loaded = checked.join("sherpa-onnx-dolphin-x");
        fs::create_dir_all(&loaded).unwrap();
        fs::write(loaded.join("model.int8.onnx"), "x").unwrap();
        fs::write(loaded.join("tokens.txt"), "a 0\n").unwrap();
        fs::write(checked.join(custom_models::SOURCE_FILE), "{}").unwrap();
        let records = tmp.join("checks.json");
        let crumbs = tmp.join("loading");
        // The configured folder passed its check: its subfolder may load.
        record(&records, &checked, true);
        assert!(may_load_in(&records, &loaded, false).is_ok());
        // The app dies while loading the subfolder.
        std::mem::forget(Loading(leave_breadcrumb(&crumbs, &loaded)));
        assert_eq!(recover_in(&crumbs, &records), std::slice::from_ref(&loaded));
        // Neither loads at the next start: the subfolder's record is the nearest, and the
        // passing one that allowed the load is failed too.
        assert!(may_load_in(&records, &loaded, false).is_err());
        assert!(current_in(&records, &checked).is_some_and(|r| !r.report.ok));
        assert!(may_load_in(&records, &checked, false).is_err());
        // A nearer failing record decides over a parent's pass.
        record(&records, &checked, true);
        record(&records, &loaded, false);
        assert!(may_load_in(&records, &loaded, false).is_err());
        assert!(may_load_in(&records, &checked, false).is_ok());
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_link_inside_a_model_folder_is_refused_the_folder_itself_may_be_one() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let tmp = temp("link");
        let outside = tmp.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("model.onnx"), "x").unwrap();
        let folder = tmp.join("model");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("tokens.txt"), "a 0\n").unwrap();
        assert!(fingerprint(&folder).is_ok());
        // A junction (needs no privilege) inside the folder, and one that is the folder.
        let junction = |link: &Path, target: &Path| {
            let made = Command::new(cmd())
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(made.success());
        };
        junction(&folder.join("data"), &outside);
        let err = format!("{:#}", fingerprint(&folder).unwrap_err());
        assert!(err.contains("is a link"), "{err}");
        assert!(format!("{:#}", custom_models::inspect(&folder).unwrap_err()).contains("is a link"));
        let chosen = tmp.join("chosen");
        junction(&chosen, &outside);
        assert!(fingerprint(&chosen).is_ok());
        // Junctions are removed as folders, never what they point to.
        fs::remove_dir(folder.join("data")).unwrap();
        fs::remove_dir(&chosen).unwrap();
        assert!(outside.join("model.onnx").exists());
        fs::remove_dir_all(&tmp).unwrap();
    }
}
