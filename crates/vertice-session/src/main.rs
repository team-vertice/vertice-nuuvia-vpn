//! Owns a Windows Job Object for the Vértice desktop app.
//!
//! Electron spawns this tiny process before any helper. It creates a job with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, then every PID the app writes to its
//! stdin (one per line) is assigned to that job. When this process exits — or
//! is force-killed by an installer together with the app tree — Windows closes
//! the job handle and terminates everything inside it. That is what keeps the
//! VPN agent and the system-audio helper from becoming orphans.
//!
//! The process also watches the parent PID: when the app is gone, it exits even
//! if the stdin pipe stayed open for some reason.

#[cfg(not(windows))]
fn main() {
    eprintln!("vertice-session only runs on Windows.");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// `SYNCHRONIZE` as a process access right (0x00100000). windows-sys 0.52
    /// only exposes the file-access flavour of this constant.
    const SYNCHRONIZE: u32 = 0x0010_0000;

    let parent = std::env::args().skip(1).find_map(|arg| {
        arg.strip_prefix("--parent=")
            .and_then(|v| v.parse::<u32>().ok())
    });

    let job: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job == 0 {
        eprintln!("vertice-session: could not create the job object");
        std::process::exit(1);
    }

    unsafe {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const _,
            size,
        ) == 0
        {
            eprintln!("vertice-session: could not enable kill-on-close");
            std::process::exit(1);
        }
    }

    let parent_handle: Option<HANDLE> = parent.and_then(|pid| {
        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        (handle != 0).then_some(handle)
    });

    // WaitForSingleObject needs the raw handle; raw pointers are not Send, so
    // the reader thread only receives its numeric address.
    let job_address = job as usize;
    let stdin_eof = Arc::new(AtomicBool::new(false));
    {
        let stdin_eof = Arc::clone(&stdin_eof);
        std::thread::spawn(move || {
            let job = job_address as HANDLE;
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                for token in line.split_whitespace() {
                    let Ok(pid) = token.parse::<u32>() else {
                        continue;
                    };
                    unsafe {
                        let process = OpenProcess(
                            PROCESS_SET_QUOTA | PROCESS_TERMINATE | SYNCHRONIZE,
                            0,
                            pid,
                        );
                        if process == 0 {
                            println!("pid {pid}: access denied");
                            let _ = std::io::stdout().flush();
                            continue;
                        }
                        let assigned = AssignProcessToJobObject(job, process);
                        CloseHandle(process);
                        if assigned == 0 {
                            println!("pid {pid}: assign failed ({})", GetLastError());
                        } else {
                            println!("pid {pid}: tracking");
                        }
                        let _ = std::io::stdout().flush();
                    }
                }
            }
            stdin_eof.store(true, Ordering::SeqCst);
        });
    }

    loop {
        if stdin_eof.load(Ordering::SeqCst) {
            break;
        }
        match parent_handle {
            Some(handle) => {
                if unsafe { WaitForSingleObject(handle, 500) } == WAIT_OBJECT_0 {
                    break;
                }
            }
            None => std::thread::sleep(Duration::from_millis(500)),
        }
    }

    // Closing the last handle destroys the job and `KILL_ON_JOB_CLOSE` stops
    // every helper that is still running.
    unsafe {
        CloseHandle(job);
        if let Some(handle) = parent_handle {
            CloseHandle(handle);
        }
    }
}
