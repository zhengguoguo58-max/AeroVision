//! Local Python Brain child-process manager backed by a Win32 Job Object.
//!
//! When nothing listens on the local brain port, spawns `freefall serve` with
//! API keys injected ONLY via the child process's environment (read from
//! Windows Credential Manager) and attaches the child to a Job Object with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. If the Windows client exits or crashes,
//! the Windows kernel terminates the Brain automatically so no process holding
//! keys is ever left behind.

use std::net::{SocketAddr, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
};

/// Handle to a local Brain: either an already-running external server or a child
/// owned by this process inside a kill-on-close Win32 Job Object.
pub enum BrainHandle {
    External,
    Owned { child: Child, job: HANDLE },
}

impl BrainHandle {
    pub fn is_owned(&self) -> bool {
        matches!(self, BrainHandle::Owned { .. })
    }
}

impl Drop for BrainHandle {
    fn drop(&mut self) {
        if let BrainHandle::Owned { child, job } = self {
            let _ = child.kill();
            let _ = child.wait();
            if !job.is_invalid() {
                // SAFETY: job was created by CreateJobObjectW and owned solely by this struct.
                unsafe {
                    let _ = CloseHandle(*job);
                }
            }
        }
    }
}

/// True when something accepts TCP connections on `host:port`.
pub fn listening(host: &str, port: u16) -> bool {
    let ip = if host == "localhost" { "127.0.0.1" } else { host };
    let Ok(addr) = format!("{ip}:{port}").parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

/// Parse `ws://127.0.0.1:8765/v1/session` into `("127.0.0.1", 8765)`.
pub fn parse_local_endpoint(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("ws://")?;
    let host_port = rest.split('/').next()?;
    let (host, port_str) = host_port.rsplit_once(':')?;
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    Some((host.to_string(), port))
}

/// Locate the Python executable for `freefall.cli`:
/// 1. `FREEFALL_PYTHON` env var
/// 2. `<exe_dir>\..\brain\python\python.exe` (MSI layout)
/// 3. `<cwd>\.venv\Scripts\python.exe` (dev checkout)
pub fn find_python() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FREEFALL_PYTHON") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for rel in [
            "../brain/python/python.exe",
            "brain/python/python.exe",
            "../../../.venv/Scripts/python.exe",
        ] {
            let cand = dir.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let venv = cwd.join(".venv").join("Scripts").join("python.exe");
        if venv.is_file() {
            return Some(venv);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in ["python.exe", "python3.exe"] {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn create_kill_on_close_job() -> Result<HANDLE, String> {
    // SAFETY: CreateJobObjectW and SetInformationJobObject with valid POD struct.
    unsafe {
        let job = CreateJobObjectW(None, None).map_err(|e| format!("CreateJobObjectW: {e}"))?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Err(e) = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            let _ = CloseHandle(job);
            return Err(format!("SetInformationJobObject: {e}"));
        }
        Ok(job)
    }
}

/// Ensure a local Brain answers at `brain_url`. Starts one inside a kill-on-close
/// Job Object if nothing is listening yet; passes `env_keys` ONLY to a child we spawn.
pub fn ensure(
    brain_url: &str,
    provider: Option<&str>,
    extra_args: &[&str],
    env_keys: &[(String, String)],
) -> Result<BrainHandle, String> {
    let Some((host, port)) = parse_local_endpoint(brain_url) else {
        return Ok(BrainHandle::External);
    };
    if listening(&host, port) {
        // Re-check briefly so we never attach to a dying Brain from a recent stop/restart.
        std::thread::sleep(Duration::from_millis(250));
        if listening(&host, port) {
            return Ok(BrainHandle::External);
        }
    }
    let py = find_python().ok_or("cannot find Python for the local brain (set FREEFALL_PYTHON or run from repo root)")?;
    let job = create_kill_on_close_job()?;

    let mut cmd = Command::new(&py);
    cmd.args(["-B", "-m", "freefall.cli", "serve", "--host", &host, "--port", &port.to_string()]);
    if let Some(p) = provider {
        cmd.args(["--provider", p]);
    }
    cmd.args(extra_args);
    for (k, v) in env_keys {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(format!("failed to spawn brain ({}): {e}", py.display()));
        }
    };

    // SAFETY: child.as_raw_handle() is a valid process handle owned by `child`.
    let assign = unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())) };
    if let Err(e) = assign {
        let _ = child.kill();
        let _ = child.wait();
        unsafe {
            let _ = CloseHandle(job);
        }
        return Err(format!("AssignProcessToJobObject: {e}"));
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if listening(&host, port) {
            std::thread::sleep(Duration::from_millis(200));
            return Ok(BrainHandle::Owned { child, job });
        }
        if let Ok(Some(status)) = child.try_wait() {
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(format!("local brain exited early ({status})"));
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    let _ = child.kill();
    let _ = child.wait();
    unsafe {
        let _ = CloseHandle(job);
    }
    Err(format!("local brain did not listen on {host}:{port} within 15s"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_ws_endpoints_only() {
        assert_eq!(
            parse_local_endpoint("ws://127.0.0.1:8765/v1/session"),
            Some(("127.0.0.1".into(), 8765))
        );
        assert_eq!(parse_local_endpoint("ws://example.com:8765/v1/session"), None);
        assert_eq!(parse_local_endpoint("wss://127.0.0.1:8765/v1/session"), None);
    }

    #[test]
    fn creates_kill_on_close_job_object() {
        let job = create_kill_on_close_job().unwrap();
        assert!(!job.is_invalid());
        unsafe {
            let _ = CloseHandle(job);
        }
    }
}
