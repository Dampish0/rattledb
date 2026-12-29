//! The Unix socket, for clients on the same machine. As in PostgreSQL it is
//! `.s.PGSQL.PORT` in a directory, with a lock file beside it that says which
//! server it belongs to. A server that was killed leaves both behind, and the
//! next one takes them away if the process in the lock file is gone.

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;

/// The longest path that a socket's address has room for.
const LONGEST: usize = 107;

/// The socket's file and its lock, for as long as the server runs.
pub struct Local { path: String }

fn lock_of(path: &str) -> String { format!("{}.lock", path) }

/// Whether the process may be a server that uses the socket: it runs, and
/// belongs to us. With another owner it is some other program that got the
/// number of a server that is gone. The superuser can't tell by that.
fn runs(pid: u32) -> bool {
    let owner = |of: &str| fs::metadata(format!("/proc/{}", of)).map(|m| m.uid());
    match (owner(&pid.to_string()), owner("self")) {
        (Ok(theirs), Ok(ours)) => ours == 0 || ours == theirs,
        (Err(e), _) => e.kind() != io::ErrorKind::NotFound,
        (Ok(_), Err(_)) => true,
    }
}

/// The process that started this one, or 0.
fn parent() -> u32 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    status.lines().find_map(|line| line.strip_prefix("PPid:")?.trim().parse().ok()).unwrap_or(0)
}

/// Which server holds the lock file with this text, if that can still be so.
/// It isn't this process or the one that started it, which can have the same
/// number again in a container.
fn holder(path: &str, text: &str, own: &[u32], runs: impl Fn(u32) -> bool) -> Result<Option<u32>, String> {
    if text.is_empty() {
        return Err(format!("lock file \"{}\" is empty\nHINT:  Either another server is starting, or the lock file is the remnant of a previous server startup crash.", path));
    }
    let first = text.lines().next().unwrap_or("").trim();
    // PostgreSQL writes a minus before the number of a single-user server.
    match first.strip_prefix('-').unwrap_or(first).parse::<u32>() {
        Ok(pid) if pid != 0 => Ok(Some(pid).filter(|pid| !own.contains(pid) && runs(*pid))),
        _ => Err(format!("bogus data in lock file \"{}\": \"{}\"", path, first.chars().take(100).collect::<String>())),
    }
}

/// Make the lock file, and take away one whose server is gone.
fn lock(path: &str, text: &str) -> Result<(), String> {
    let lock = lock_of(path);
    let own = [std::process::id(), parent()];
    // Others may do the same right now.
    for _ in 0..100 {
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&lock) {
            Ok(mut file) => {
                return file.write_all(text.as_bytes()).and_then(|_| file.sync_all()).map_err(|e| {
                    let _ = fs::remove_file(&lock);
                    format!("could not write lock file \"{}\": {}", lock, e)
                });
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied) => {}
            Err(e) => return Err(format!("could not create lock file \"{}\": {}", lock, e)),
        }
        let mut held = String::new();
        match fs::File::open(&lock) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // It is gone again, or the directory lets nobody write.
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            Err(e) => return Err(format!("could not open lock file \"{}\": {}", lock, e)),
            Ok(file) => file.take(8192).read_to_string(&mut held).map_err(|e| format!("could not read lock file \"{}\": {}", lock, e))?,
        };
        if let Some(pid) = holder(&lock, &held, &own, runs)? {
            return Err(format!("lock file \"{}\" already exists\nHINT:  Is another server (PID {}) using socket file \"{}\"?", lock, pid, path));
        }
        fs::remove_file(&lock).map_err(|e| format!("could not remove old lock file \"{}\": {}\n\
            HINT:  The file seems accidentally left over, but it could not be removed. Please remove the file by hand and try again.", lock, e))?;
    }
    Err(format!("could not create lock file \"{}\"", lock))
}

impl Local {
    /// Listen in the directory `dir`, for the server on `port` with its data
    /// in `data`. Everybody on the machine may connect: the access rules say
    /// who may log in.
    pub fn open(dir: &str, port: u16, data: &str) -> Result<(Local, UnixListener), String> {
        let path = format!("{}/.s.PGSQL.{}", dir.trim_end_matches('/'), port);
        if path.len() > LONGEST {
            return Err(format!("Unix-domain socket path \"{}\" is too long (maximum {} bytes)", path, LONGEST));
        }
        let data = fs::canonicalize(data).ok().and_then(|p| p.to_str().map(str::to_string)).unwrap_or_else(|| data.to_string());
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        lock(&path, &format!("{}\n{}\n{}\n{}\n{}\n", std::process::id(), data, started, port, dir))?;
        let local = Local { path };
        let listener = local.bind().map_err(|e| {
            local.close();
            format!("could not bind Unix address \"{}\": {}", local.path, e)
        })?;
        Ok((local, listener))
    }

    /// Whoever holds the lock may replace the socket.
    fn bind(&self) -> io::Result<UnixListener> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = UnixListener::bind(&self.path)?;
        fs::set_permissions(&self.path, Permissions::from_mode(0o777))?;
        Ok(listener)
    }

    /// Remove both files, the lock last.
    pub fn close(&self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(lock_of(&self.path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_file_holds_only_while_its_server_runs() {
        let held = |text: &str, live: bool| holder("l", text, &[7, 8], |_| live);
        assert!(held("12\n/data\n", true) == Ok(Some(12)));
        assert!(held("-12\n", true) == Ok(Some(12)));
        assert!(held("12\n/data\n", false) == Ok(None));
        // A container gives the same numbers again.
        assert!(held("7\n", true) == Ok(None) && held("8\n", true) == Ok(None));
        assert!(held("", false).is_err_and(|e| e.contains("is empty")));
        for bad in ["\n", "x\n", "0\n", "99999999999\n"] { assert!(held(bad, false).is_err_and(|e| e.starts_with("bogus data"))); }
    }
}
