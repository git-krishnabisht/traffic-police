//! The spill file: body bytes past the memory budget, appended to one file in a private per-run
//! directory, `<temp>/traffic-police-<pid>-<suffix>/` (mode 0700 on Unix); a temporary session
//! recording has one too. The directory goes away with what made it ([`PrivateDir`]), when the
//! process ends (also after a panic in the UI, or SIGTERM/SIGHUP: [`remove_all`]), and at the
//! next start if this process died without either ([`remove_stale`]).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bytes::{Bytes, BytesMut};

const PREFIX: &str = "traffic-police-";

/// Spill directories this process created and has not removed yet.
static DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Where spill directories go (`[storage] spill_dir`); the temp directory when unset.
static PARENT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Puts spill directories (and temporary session recordings) under `dir` from now on.
pub fn set_parent(dir: PathBuf) {
    *PARENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

/// Where spill directories go.
pub fn parent() -> PathBuf {
    PARENT.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(std::env::temp_dir)
}

#[derive(Debug)]
pub(crate) struct SpillFile {
    /// The file and its length (the offset of the next append).
    file: Mutex<(File, u64)>,
    /// Last, so that the file in it is closed by then.
    _dir: PrivateDir,
}

impl SpillFile {
    pub(crate) fn create() -> io::Result<SpillFile> {
        Self::create_in(&parent())
    }

    pub(crate) fn create_in(parent: &Path) -> io::Result<SpillFile> {
        let dir = PrivateDir::create_in(parent)?;
        let path = dir.path().join("bodies.bin");
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        tracing::info!("spilling bodies to {}", dir.path().display());
        Ok(SpillFile { file: Mutex::new((file, 0)), _dir: dir })
    }

    /// Appends the chunks back to back; returns where they start and how long they are.
    pub(crate) fn append(&self, chunks: &[&Bytes]) -> io::Result<(u64, u64)> {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let (file, len) = &mut *guard;
        let start = *len;
        file.seek(SeekFrom::Start(start))?;
        let mut written = 0u64;
        for c in chunks {
            file.write_all(c)?;
            written += c.len() as u64;
        }
        *len += written;
        Ok((start, written))
    }

    pub(crate) fn read(&self, offset: u64, len: u64, out: &mut BytesMut) -> io::Result<()> {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let (file, _) = &mut *guard;
        file.seek(SeekFrom::Start(offset))?;
        let start = out.len();
        out.resize(start + len as usize, 0);
        file.read_exact(&mut out[start..])
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> &Path {
        self._dir.path()
    }
}

/// A private directory of this run (`<temp>/traffic-police-<pid>-<suffix>/`, mode 0700 on Unix),
/// removed with what is in it when this is dropped; before that by [`remove_all`], or by
/// [`remove_stale`] if this process dies. (Until 0.5.3 only a spill file's went before the
/// process ended: a recording's stayed.)
#[derive(Debug)]
pub struct PrivateDir(PathBuf);

impl PrivateDir {
    pub fn create() -> io::Result<PrivateDir> {
        Self::create_in(&parent())
    }

    fn create_in(parent: &Path) -> io::Result<PrivateDir> {
        static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = parent.join(format!("{PREFIX}{}-{:x}{n:x}", std::process::id(), nanos & 0xffff_ffff_ffff));
        #[cfg_attr(not(unix), allow(unused_mut))] // only Unix sets a mode
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir)?;
        DIRS.lock().unwrap_or_else(|e| e.into_inner()).push(dir.clone());
        Ok(PrivateDir(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        DIRS.lock().unwrap_or_else(|e| e.into_inner()).retain(|d| d != &self.0);
    }
}

/// A new file that only the user may read (what an app sent and received is in it), in the place
/// of one that is there.
pub(crate) fn create_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Removes every spill directory of this process, when it ends. Stores that are still alive lose
/// their spilled bytes, so call this only on the way out: not from a panic that the process
/// survives (one on a worker thread, which tokio catches).
pub fn remove_all() {
    let dirs = std::mem::take(&mut *DIRS.lock().unwrap_or_else(|e| e.into_inner()));
    for d in dirs {
        let _ = fs::remove_dir_all(d);
    }
}

/// Removes spill directories left in the temp directory by traffic-police processes that no
/// longer run (killed, or lost power). On Unix and Windows (up to 0.3.1 Unix only: Windows kept
/// them until the OS cleaned its temp directory).
pub fn remove_stale() {
    remove_stale_in(&parent());
}

pub(crate) fn remove_stale_in(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix(PREFIX))
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        // (a recording's file was `stream.bin` until 2026-12-29)
        let ours = fs::read_dir(e.path()).is_ok_and(|files| {
            files.flatten().any(|f| {
                let name = f.file_name();
                name == "bodies.bin" || name.to_str().is_some_and(|n| n.starts_with("stream") && n.ends_with(".bin"))
            })
        });
        if pid != std::process::id() && !alive(pid) && ours {
            tracing::info!("removing a spill directory left by pid {pid}: {}", e.path().display());
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return true };
    // SAFETY: kill with signal 0 only checks for existence and permission; it sends nothing.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    type Handle = *mut std::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    // SAFETY: OpenProcess only asks for the right to read the process's exit code; the handle is
    // used for that and closed.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            // no such process, unless it is one we may not look at
            return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
        }
        let mut code = 0u32;
        let read = GetExitCodeProcess(process, &mut code) != 0;
        CloseHandle(process);
        !read || code == STILL_ACTIVE
    }
}

#[cfg(not(any(unix, windows)))]
fn alive(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tp-spill-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn appends_reads_and_cleans_up() {
        let parent = scratch("rw");
        let f = SpillFile::create_in(&parent).unwrap();
        let dir = f.dir().to_path_buf();
        assert_eq!(f.append(&[&Bytes::from_static(b"hello "), &Bytes::from_static(b"world")]).unwrap(), (0, 11));
        assert_eq!(f.append(&[&Bytes::from_static(b"!")]).unwrap(), (11, 1));
        let mut out = BytesMut::new();
        f.read(6, 5, &mut out).unwrap();
        f.read(11, 1, &mut out).unwrap();
        assert_eq!(&out[..], b"world!");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(f);
        assert!(!dir.exists());
        let _ = fs::remove_dir_all(parent);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn removes_directories_of_dead_processes_only() {
        let parent = scratch("stale");
        // a pid far above any real one is dead; our own pid is alive
        let dead = parent.join(format!("{PREFIX}{}-abc", 999_999_999u32));
        let ours = parent.join(format!("{PREFIX}{}-def", std::process::id()));
        let unrelated = parent.join("traffic-police-notes");
        for d in [&dead, &ours, &unrelated] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("bodies.bin"), b"x").unwrap();
        }
        remove_stale_in(&parent);
        assert!(!dead.exists());
        assert!(ours.exists());
        assert!(unrelated.exists());
        let _ = fs::remove_dir_all(parent);
    }
}
