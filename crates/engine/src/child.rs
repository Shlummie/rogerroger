//! Child processes that can't get away: started windowless and suspended, put in a job object
//! that kills them when closed, then let run, so everything they start is in the job too and
//! stops with it. Used for git ([`crate::project`]) and hidden commands ([`crate::commands`]).

use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::sync::mpsc;

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PRIORITY_CLASS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};

/// Parent environment variables a child must not see: they tie a process to a Tern pane, an omp
/// session or profile, or the app's own sessions folder.
pub fn hidden_var(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ["TERN_", "PI_SESSION_", "__PI_", "ROGERROGER_"].iter().any(|p| n.starts_with(p))
        || ["OMPCODE", "OMP_PROFILE", "PI_PROFILE", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "WT_SESSION", "WT_PROFILE_ID"]
            .contains(&n.as_str())
}

/// Starts `cmd` suspended and windowless, puts it in `job`, then lets it run (`resume`, given its
/// process id; [`resume_threads`] outside tests), so nothing it starts can escape the job. If a
/// step fails the suspended process is killed: none is ever left behind.
pub fn start_in_job(cmd: &mut Command, job: &Job, resume: impl FnOnce(u32) -> Result<()>) -> Result<Child> {
    use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW.0 | CREATE_SUSPENDED.0)
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    if let Err(e) = job.assign(&child).and_then(|()| resume(child.id())) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(child)
}

/// Resumes every thread of process `pid` (a process started suspended has one).
pub fn resume_threads(pid: u32) -> Result<()> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    // SAFETY: plain Win32 calls; every handle opened here is closed here, and `entry` is a
    // properly sized THREADENTRY32 the snapshot functions fill in.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).context("listing a new process's threads")?;
        let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut resumed = 0;
        let mut more = Thread32First(snapshot, &mut entry).is_ok();
        while more {
            if entry.th32OwnerProcessID == pid
                && let Ok(thread) = OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID)
            {
                if ResumeThread(thread) != u32::MAX {
                    resumed += 1;
                }
                let _ = CloseHandle(thread);
            }
            more = Thread32Next(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        ensure!(resumed > 0, "couldn't start process {pid}");
    }
    Ok(())
}

/// The CPU priority of everything in a [`Job`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Whatever the process would get anyway.
    Normal,
    /// Below normal: background work that must not slow the listener or a game.
    BelowNormal,
}

/// A job object that kills its processes when closed. A program in it that crashes ends at once
/// instead of showing crash-report UI.
pub struct Job(HANDLE);

// SAFETY: a job object handle may be used and closed from any thread.
unsafe impl Send for Job {}
// SAFETY: as above; every method only passes the handle to thread-safe Win32 calls.
unsafe impl Sync for Job {}

impl Job {
    pub fn new(priority: Priority) -> Result<Job> {
        use windows::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS;

        // SAFETY: plain Win32 calls; the handle is owned by the returned `Job`, and `info` is a
        // properly sized JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
        unsafe {
            let job = Job(CreateJobObjectW(None, windows::core::PCWSTR::null()).context("creating a job object")?);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            if priority == Priority::BelowNormal {
                info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
                info.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS.0;
            }
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .context("setting up a job object")?;
            Ok(job)
        }
    }

    pub fn assign(&self, child: &Child) -> Result<()> {
        // SAFETY: both handles are alive: the job's for `self`'s life, the child's for `child`'s.
        unsafe { AssignProcessToJobObject(self.0, HANDLE(child.as_raw_handle())) }.context("putting a process in its job object")
    }

    /// Stops every process in the job.
    pub fn kill(&self) {
        // SAFETY: the handle is alive for `self`'s life.
        let _ = unsafe { TerminateJobObject(self.0, 1) };
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by `self` and closed once; closing kills what is left in it.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Reads `pipe` to its end on its own thread, keeping the first `cap` bytes; sends them and
/// whether there was more.
pub fn read_capped(mut pipe: impl Read + Send + 'static, cap: usize) -> mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut kept, mut more) = (Vec::new(), false);
        let mut chunk = vec![0; 64 << 10];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap - kept.len();
                    more |= n > room;
                    kept.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
        let _ = tx.send((kept, more));
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn a_failed_start_leaves_no_suspended_process() {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

        let job = Job::new(Priority::Normal).unwrap();
        let mut cmd = Command::new("git");
        cmd.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let pid = std::cell::Cell::new(0);
        let err = start_in_job(&mut cmd, &job, |p| {
            pid.set(p);
            anyhow::bail!("resume refused")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "resume refused");
        assert_ne!(pid.get(), 0);
        // SAFETY: plain Win32 calls on a handle opened and closed here.
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid.get()) {
                assert_eq!(WaitForSingleObject(h, 0), WAIT_OBJECT_0, "the suspended process is still there");
                let _ = CloseHandle(h);
            }
        }
    }

    #[test]
    fn hides_variables_that_tie_a_child_to_a_pane_or_session() {
        for name in [
            "TERN_WINDOW_KEY",
            "tern_pane",
            "TERN_DAEMON_SOCKET",
            "PI_SESSION_FILE",
            "__PI_X",
            "OMPCODE",
            "OMP_PROFILE",
            "PI_PROFILE",
            "ROGERROGER_SESSIONS_DIR",
            "TERM_PROGRAM",
            "WT_SESSION",
            "WT_PROFILE_ID",
        ] {
            assert!(hidden_var(name), "{name}");
        }
        for name in ["PATH", "USERPROFILE", "ANTHROPIC_API_KEY", "OMP_HOME", "TERMINAL"] {
            assert!(!hidden_var(name), "{name}");
        }
    }

    #[test]
    fn read_capped_keeps_the_first_bytes_and_says_there_was_more() {
        let rx = read_capped(std::io::Cursor::new(b"hello world".to_vec()), 5);
        assert_eq!(rx.recv().unwrap(), (b"hello".to_vec(), true));
        let rx = read_capped(std::io::Cursor::new(b"hi".to_vec()), 5);
        assert_eq!(rx.recv().unwrap(), (b"hi".to_vec(), false));
    }
}
