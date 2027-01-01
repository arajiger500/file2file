//! Bounded, cancellable process execution. No shell parsing or inherited stdin.
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

#[cfg(windows)]
// Store the owned Win32 handle as an integer so this guard can move with the
// async task. Kernel handles are process-wide and CloseHandle is thread-safe.
struct WindowsJob(isize);

#[cfg(windows)]
impl WindowsJob {
    fn assign(child: &tokio::process::Child) -> Result<Self, String> {
        use std::{ffi::c_void, mem::size_of};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(format!(
                "Could not create process job: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        let handle = child.raw_handle().ok_or("Missing child process handle")?;
        let assigned = if configured != 0 {
            unsafe { AssignProcessToJobObject(job, handle.cast()) }
        } else {
            0
        };
        if assigned == 0 {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
            return Err(format!(
                "Could not contain child process: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self(job as isize))
    }
}

#[cfg(windows)]
impl Drop for WindowsJob {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(
                self.0 as windows_sys::Win32::Foundation::HANDLE,
            )
        };
    }
}

#[derive(Debug)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    pub fn error_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }
}

/// When a running engine is considered stuck.
#[derive(Debug, Clone, Copy)]
pub enum Deadline {
    /// Limit for the whole run.
    Total(Duration),
    /// Limit since the engine last wrote anything. Long encodes report progress, so they
    /// may legitimately run for hours.
    Idle(Duration),
}

pub type LineHandler = Box<dyn FnMut(&str) + Send>;

struct Activity(std::sync::Mutex<tokio::time::Instant>);

impl Activity {
    fn new() -> Self {
        Self(std::sync::Mutex::new(tokio::time::Instant::now()))
    }
    fn touch(&self) {
        *self.0.lock().unwrap() = tokio::time::Instant::now();
    }
    async fn expired(&self, deadline: Deadline) {
        let started = tokio::time::Instant::now();
        loop {
            let at = match deadline {
                Deadline::Total(limit) => started + limit,
                Deadline::Idle(limit) => *self.0.lock().unwrap() + limit,
            };
            if tokio::time::Instant::now() >= at {
                return;
            }
            tokio::time::sleep_until(at).await;
        }
    }
}

async fn read_bounded(
    mut pipe: impl AsyncRead + Unpin,
    limit: usize,
    activity: &Activity,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = pipe.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(bytes);
        }
        activity.touch();
        if bytes.len() + n > limit {
            return Err("Engine output exceeded capture limit".into());
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}

/// Diagnostics must never abort a healthy conversion: keep only the most recent output.
async fn read_tail(
    mut pipe: impl AsyncRead + Unpin,
    limit: usize,
    activity: &Activity,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = pipe.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(bytes);
        }
        activity.touch();
        bytes.extend_from_slice(&chunk[..n]);
        if bytes.len() > limit {
            bytes.drain(..bytes.len() - limit / 2);
        }
    }
}

async fn read_lines(
    pipe: impl AsyncRead + Unpin,
    activity: &Activity,
    mut handler: LineHandler,
) -> Result<Vec<u8>, String> {
    let mut lines = BufReader::new(pipe).lines();
    while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
        activity.touch();
        handler(&line);
    }
    Ok(Vec::new())
}

pub async fn cancelled(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow_and_update() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(unix)]
struct ProcessGroup(u32);
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // This group was created for this child, never the application's group.
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

pub async fn run(
    command: Command,
    timeout: Duration,
    limit: usize,
    cancellation: Option<watch::Receiver<bool>>,
) -> Result<CommandOutput, String> {
    run_with(command, Deadline::Total(timeout), limit, cancellation, None).await
}

/// Like [`run`], but optionally hands each stdout line to `on_line` instead of capturing it.
pub async fn run_with(
    mut command: Command,
    deadline: Deadline,
    limit: usize,
    mut cancellation: Option<watch::Receiver<bool>>,
    on_line: Option<LineHandler>,
) -> Result<CommandOutput, String> {
    if cancellation.as_ref().is_some_and(|r| *r.borrow()) {
        return Err("Conversion cancelled".into());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = command
        .spawn()
        .map_err(|e| format!("Engine could not start: {e}"))?;
    #[cfg(unix)]
    let group = ProcessGroup(child.id().ok_or("Missing child PID")?);
    #[cfg(windows)]
    let job = WindowsJob::assign(&child)?;
    let stdout = child.stdout.take().ok_or("Missing stdout pipe")?;
    let stderr = child.stderr.take().ok_or("Missing stderr pipe")?;
    let cancel = async {
        match cancellation.as_mut() {
            Some(receiver) => cancelled(receiver).await,
            None => std::future::pending::<()>().await,
        }
    };
    let activity = Activity::new();
    let result = tokio::select! {
        biased;
        _ = cancel => Err("Conversion cancelled".into()),
        _ = activity.expired(deadline) => Err("Engine timed out".into()),
        output = async {
            let (stdout, stderr, status) = tokio::try_join!(
                async {
                    match on_line {
                        Some(handler) => read_lines(stdout, &activity, handler).await,
                        None => read_bounded(stdout, limit, &activity).await,
                    }
                },
                read_tail(stderr, limit, &activity),
                async { child.wait().await.map_err(|e| e.to_string()) },
            )?;
            Ok(CommandOutput { success: status.success(), stdout, stderr })
        } => output,
    };
    #[cfg(unix)]
    drop(group);
    #[cfg(windows)]
    drop(job);
    if result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bounded_reader_rejects_excess_output() {
        let activity = Activity::new();
        assert!(read_bounded(&b"12345"[..], 4, &activity).await.is_err());
        assert_eq!(
            read_bounded(&b"1234"[..], 4, &activity).await.unwrap(),
            b"1234"
        );
    }
    #[tokio::test]
    async fn noisy_diagnostics_keep_the_latest_output() {
        let noise = format!("{}final error", "x".repeat(100_000));
        let tail = read_tail(noise.as_bytes(), 1024, &Activity::new())
            .await
            .unwrap();
        assert!(tail.len() <= 1024);
        assert!(tail.ends_with(b"final error"));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn idle_deadline_allows_long_runs_that_report_progress() {
        let script = |body: &str| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", body]);
            command
        };
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let idle = Deadline::Idle(Duration::from_millis(600));
        let output = run_with(
            script("for i in 1 2 3 4 5 6 7 8; do echo $i; sleep 0.1; done"),
            idle,
            1024,
            None,
            Some(Box::new(move |line| {
                sink.lock().unwrap().push(line.to_string())
            })),
        )
        .await
        .unwrap();
        assert!(output.success);
        assert_eq!(seen.lock().unwrap().len(), 8);
        let error = run_with(script("echo start; sleep 30"), idle, 1024, None, None)
            .await
            .unwrap_err();
        assert!(error.contains("timed out"));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_cancel_reap_real_children() {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        assert!(run(command, Duration::from_millis(30), 1024, None)
            .await
            .unwrap_err()
            .contains("timed out"));
        let (tx, rx) = watch::channel(false);
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let task = tokio::spawn(run(command, Duration::from_secs(10), 1024, Some(rx)));
        tokio::task::yield_now().await;
        tx.send_replace(true);
        assert!(task.await.unwrap().unwrap_err().contains("cancelled"));
    }
}
