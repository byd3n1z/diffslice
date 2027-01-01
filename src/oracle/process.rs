//! Process lifetime and bounded diagnostics for every external verifier.
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{DiffSliceError, Result};
use crate::git::worktree::check_interrupted;

const MAX_BYTES: u64 = 8 * 1024 * 1024;

fn capture(stream: impl Read) -> Result<String> {
    let mut data = Vec::new();
    stream.take(MAX_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_BYTES {
        return Err(DiffSliceError::Oracle(
            "oracle output exceeded 8 MiB; refusing incomplete diagnostics".into(),
        ));
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

#[cfg(unix)]
struct ProcessGroup(libc::pid_t);

#[cfg(unix)]
impl ProcessGroup {
    fn attach(child: &Child) -> std::io::Result<Self> {
        Ok(Self(child.id() as libc::pid_t))
    }
}
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // SAFETY: each command starts a new process group with its own PID as PGID.
        unsafe {
            libc::killpg(self.0, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
struct ProcessGroup {
    _job: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl ProcessGroup {
    fn attach(child: &Child) -> std::io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::*;
        // SAFETY: CreateJobObjectW returns a new owning handle on success.
        // The handle stays alive through both calls; the config is a typed stack
        // variable and the process handle is borrowed from the live Child.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let owner = OwnedHandle::from_raw_handle(job);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(job, child.as_raw_handle()) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            resume_initial_thread(child.id())?;
            Ok(Self { _job: owner })
        }
    }
}

/// std::process does not expose the primary thread handle. A newly created
/// suspended process has a single thread, find it by owner PID before resuming.
#[cfg(windows)]
fn resume_initial_thread(pid: u32) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::{
        GetProcessIdOfThread, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
        THREAD_SUSPEND_RESUME,
    };

    // SAFETY: handles are checked for their respective failure sentinels before
    // ownership is transferred. The snapshot and typed entry outlive enumeration.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut ok = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while ok != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    entry.th32ThreadID,
                );
                if thread.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let thread = OwnedHandle::from_raw_handle(thread);
                if GetProcessIdOfThread(thread.as_raw_handle()) != pid {
                    return Err(std::io::Error::other(
                        "new process thread changed ownership",
                    ));
                }
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(std::io::Error::last_os_error());
                }
                return Ok(());
            }
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            ok = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        Err(std::io::Error::other("could not find new process thread"))
    }
}

pub fn run_command_with_timeout(
    mut cmd: Command,
    timeout_secs: u64,
    label: &str,
) -> Result<(i32, String, String, u128)> {
    check_interrupted()?;
    let start = Instant::now();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        // The command must not run (or spawn descendants) before job assignment.
        cmd.creation_flags(CREATE_SUSPENDED);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DiffSliceError::Oracle(format!("could not launch {label}: {e}")))?;
    let group = ProcessGroup::attach(&child).map_err(|err| {
        let _ = child.kill();
        let _ = child.wait();
        DiffSliceError::Oracle(format!("could not isolate {label}: {err}"))
    })?;
    let stdout = child.stdout.take().expect("requested stdout");
    let stderr = child.stderr.take().expect("requested stderr");
    let out = thread::spawn(move || capture(stdout));
    let err = thread::spawn(move || capture(stderr));
    let status = loop {
        let interrupted = check_interrupted();
        if interrupted.is_err() || (timeout_secs != 0 && start.elapsed().as_secs() >= timeout_secs)
        {
            drop(group);
            let _ = child.kill();
            let _ = child.wait();
            interrupted?;
            return Err(DiffSliceError::Oracle(format!(
                "{label} timed out after {timeout_secs}s"
            )));
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        thread::sleep(Duration::from_millis(15));
    };
    // End any leftover children before joining readers. Never wait forever
    // for a process outside the group which inherited a pipe.
    drop(group);
    let drain = Instant::now();
    while !out.is_finished() || !err.is_finished() {
        if drain.elapsed() > Duration::from_secs(1) {
            return Err(DiffSliceError::Oracle(
                "oracle output streams did not close".into(),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    let failed = |_| DiffSliceError::Oracle("oracle reader failed".into());
    let stdout = out.join().map_err(failed)??;
    let stderr = err.join().map_err(failed)??;
    Ok((
        status.code().unwrap_or(1),
        stdout,
        stderr,
        start.elapsed().as_millis(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_truncated_oracle_output() {
        assert!(capture(std::io::repeat(b'x')).is_err());
    }
    #[test]
    fn child_with_grandchild_obeys_timeout() {
        let mut cmd = Command::new("node");
        cmd.args(["-e", "require('node:child_process').spawn(process.execPath,['-e','setTimeout(()=>{}, 12000)'],{stdio:'inherit'})"]);
        let start = Instant::now();
        let error = run_command_with_timeout(cmd, 2, "timeout-test").unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
