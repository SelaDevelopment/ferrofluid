use crate::error::{Error, Result};
use crate::gate::lock;
use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::result;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

const START: Duration = Duration::from_secs(30);

/// An H2 server in a process of its own, which ends with this value and with this process.
pub(crate) struct Java {
    process: Arc<Mutex<Option<Child>>>,
    said: Arc<Mutex<String>>,
    port: u16,
    stop: Option<Sender<()>>,
    keeper: Option<JoinHandle<()>>,
}

impl Java {
    /// Runs a command and waits until the server in it listens.
    pub(crate) fn start(mut command: Command) -> Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let process = Arc::new(Mutex::new(None));
        let said = Arc::new(Mutex::new(String::new()));
        let (tell, told) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();
        let (kept, hears) = (process.clone(), said.clone());
        let keeper = Builder::new()
            .name("ferrofluid-h2".into())
            .spawn(move || keep(command, &kept, &hears, &tell, &stopped))
            .map_err(|e| Error::Refused(e.to_string()))?;
        let mut java = Self {
            process,
            said,
            port: 0,
            stop: Some(stop),
            keeper: Some(keeper),
        };
        java.port = told
            .recv_timeout(START)
            .map_err(|_| Error::Refused("H2 does not start".into()))?
            .map_err(|text| Error::Refused(format!("H2 does not start, {text}")))?;
        Ok(java)
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn runs(&self) -> bool {
        let mut process = lock(&self.process);
        process
            .as_mut()
            .is_some_and(|p| matches!(p.try_wait(), Ok(None)))
    }

    /// The last thing the process complained about.
    pub(crate) fn said(&self) -> String {
        lock(&self.said).clone()
    }
}

impl Drop for Java {
    fn drop(&mut self) {
        if let Some(process) = &mut *lock(&self.process) {
            let _ = process.kill();
        }
        self.stop = None;
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
    }
}

// Linux ends the process together with the thread that started it, so this thread has to stay.
fn keep(
    mut command: Command,
    process: &Mutex<Option<Child>>,
    said: &Arc<Mutex<String>>,
    tell: &Sender<result::Result<u16, String>>,
    stopped: &Receiver<()>,
) {
    guard::prepare(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let program = command.get_program().display();
            let _ = tell.send(Err(format!("{program}, {e}")));
            return;
        }
    };
    let job = guard::tie(&child);
    let (out, err) = (child.stdout.take(), child.stderr.take());
    *lock(process) = Some(child);
    let hears = said.clone();
    let listener = Builder::new()
        .name("ferrofluid-h2-errors".into())
        .spawn(move || listen(err, &hears));
    let ready = match (&job, out) {
        (Ok(_), Some(out)) => find_port(out).ok_or_else(|| {
            // The other thread hears the reason until the process is gone.
            let _ = listener.map(JoinHandle::join);
            lock(said).clone()
        }),
        (Err(e), _) => Err(e.to_string()),
        (_, None) => Err("it has no output".into()),
    };
    let _ = tell.send(ready);
    let _ = stopped.recv();
    // The process lives only as long as this.
    drop(job);
    if let Some(process) = &mut *lock(process) {
        let _ = process.kill();
        let _ = process.wait();
    }
}

// The server prints one line with its address once it listens.
fn find_port(out: ChildStdout) -> Option<u16> {
    let mut lines = BufReader::new(out).lines();
    lines.find_map(|line| {
        let line = line.ok()?;
        let (_, address) = line.split_once("running at pg://")?;
        let (address, _) = address.split_once(' ')?;
        address.rsplit(':').next()?.parse().ok()
    })
}

// Keeps the last message and leaves out the details below it.
fn listen(err: Option<ChildStderr>, said: &Mutex<String>) {
    let Some(err) = err else {
        return;
    };
    let mut err = BufReader::new(err);
    let mut line = Vec::new();
    while matches!(err.by_ref().take(64 * 1024).read_until(b'\n', &mut line), Ok(n) if n > 0) {
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        let detail = text.starts_with(char::is_whitespace) || text.starts_with("Caused by");
        if !text.is_empty() && !detail {
            *lock(said) = text.chars().take(300).collect();
        }
        line.clear();
    }
}

#[cfg(windows)]
mod guard {
    use super::{Child, Command, io};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::ptr;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    // Without a shared console Ctrl and C reach only the game server, which still has to save.
    pub(super) fn prepare(command: &mut Command) {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    // The system ends the process when the last handle of the job closes.
    pub(super) fn tie(child: &Child) -> io::Result<OwnedHandle> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        // SAFETY Both arguments may be null and the new handle has no other owner.
        let job = unsafe {
            let job = CreateJobObjectW(ptr::null(), ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(job)
        };
        // SAFETY Both handles are open and the limits live for the whole call.
        let done = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size,
            ) != 0
                && AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) != 0
        };
        if done {
            Ok(job)
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(unix)]
mod guard {
    use super::{Child, Command, io};
    use std::os::unix::process::CommandExt;

    pub(super) fn prepare(command: &mut Command) {
        // Signals of the terminal reach only the game server, which still has to save.
        command.process_group(0);
        #[cfg(target_os = "linux")]
        // SAFETY The closure only makes system calls that are allowed after a fork.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub(super) fn tie(_: &Child) -> io::Result<()> {
        Ok(())
    }
}
