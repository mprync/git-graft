//! Whether a process is still the one a caller named. A process is
//! identified by its ID and its start time, so a later process that reuses
//! the ID is not mistaken for it.

/// The start time of process `pid` as an opaque token, or `None` when there
/// is no such process or it cannot be inspected. Two calls for the same
/// running process give the same token.
#[cfg(target_os = "linux")]
pub(crate) fn start_time(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name, the second field, is in parentheses and may hold
    // spaces or parentheses itself; the fields after the last `)` are plain.
    let after = &stat[stat.rfind(')')? + 1..];
    let mut fields = after.split_ascii_whitespace();
    // `state` is field 3; the start time is field 22.
    let state = fields.next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    fields.nth(18).map(str::to_owned)
}

#[cfg(target_os = "macos")]
pub(crate) fn start_time(pid: u32) -> Option<String> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let pid = libc::c_int::try_from(pid).ok()?;
    // SAFETY: `info` is a writable buffer of `size` bytes for the call.
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if written <= 0 {
        // Another user's process cannot be inspected, but it is running:
        // as elsewhere, only whether the ID is in use can be told.
        let denied = std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        return denied.then(String::new);
    }
    if written != size || info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(format!(
        "{}.{:06}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

#[cfg(windows)]
pub(crate) fn start_time(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked before use and closed once.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let empty = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (empty, empty, empty, empty);
        let mut code = 0u32;
        let running = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE as u32;
        let timed = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        (running && timed).then(|| {
            (u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime)).to_string()
        })
    }
}

/// Elsewhere only whether the ID is in use can be told.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn start_time(pid: u32) -> Option<String> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: signal 0 only checks that the process exists.
    let exists = unsafe { libc::kill(pid, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    exists.then(String::new)
}

/// A process whose working directory is `dir` or inside it, if one is
/// found. Processes of other users cannot be inspected and are not found;
/// a graft's directory is private to its owner. On Windows none is
/// found: Windows refuses to move a directory a process works in, so the
/// move that would retire the graft fails instead.
#[cfg(target_os = "macos")]
pub(crate) fn working_in(dir: &std::path::Path) -> anyhow::Result<Option<u32>> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::fs::canonicalize(dir)?;
    let mut pids: Vec<libc::pid_t> = vec![0; 4096];
    loop {
        let bytes = libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::pid_t>())?;
        // SAFETY: `pids` is a writable buffer of `bytes` bytes.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        anyhow::ensure!(
            count >= 0,
            "list processes: {}",
            std::io::Error::last_os_error()
        );
        let count = usize::try_from(count)?;
        if count < pids.len() {
            pids.truncate(count);
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    for pid in pids.into_iter().filter(|pid| *pid > 0) {
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a writable buffer of `size` bytes for the call.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        // Gone meanwhile, or another user's.
        if written != size {
            continue;
        }
        // SAFETY: the kernel wrote a NUL-terminated path into the buffer.
        let cwd = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
        if std::path::Path::new(std::ffi::OsStr::from_bytes(cwd.to_bytes())).starts_with(&dir) {
            return Ok(u32::try_from(pid).ok());
        }
    }
    Ok(None)
}

#[cfg(target_os = "linux")]
pub(crate) fn working_in(dir: &std::path::Path) -> anyhow::Result<Option<u32>> {
    let dir = std::fs::canonicalize(dir)?;
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // Gone meanwhile, or another user's.
        if std::fs::read_link(entry.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(&dir)) {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

#[cfg(windows)]
pub(crate) fn working_in(_dir: &std::path::Path) -> anyhow::Result<Option<u32>> {
    Ok(None)
}

/// Elsewhere it cannot be told, which counts as in use.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn working_in(_dir: &std::path::Path) -> anyhow::Result<Option<u32>> {
    anyhow::bail!("finding the processes working in a directory is unsupported on this platform")
}

/// Whether process `pid` is running and started at `start`.
pub(crate) fn alive(pid: u32, start: &str) -> bool {
    start_time(pid).is_some_and(|now| now == start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_alive_and_a_finished_one_is_not() {
        let me = std::process::id();
        let start = start_time(me).expect("this process can be inspected");
        assert_eq!(start_time(me).as_deref(), Some(start.as_str()));
        assert!(alive(me, &start));
        assert!(!alive(me, "not the start time"));

        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
            .args(if cfg!(windows) {
                &["/C", "exit"][..]
            } else {
                &[][..]
            })
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // Reaped, so the ID names no process unless the system reused it.
        if let Some(start) = start_time(pid) {
            assert!(!alive(pid, &format!("{start}-earlier")));
        }
        assert_eq!(start_time(u32::MAX), None);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn finds_a_process_working_in_a_directory() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let inside = dir.path().join("inside");
        std::fs::create_dir(&inside)?;
        assert_eq!(working_in(dir.path())?, None);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&inside)
            .spawn()?;
        let found = working_in(dir.path());
        child.kill()?;
        child.wait()?;
        assert_eq!(found?, Some(child.id()));
        assert_eq!(working_in(dir.path())?, None);
        Ok(())
    }

    /// Process 1, the system's first process, runs as the superuser. When
    /// the tests do not, it is another user's process, which may not be
    /// inspectable but is still running.
    #[cfg(target_os = "macos")]
    #[test]
    fn another_user_s_process_is_alive() {
        let start = start_time(1).expect("process 1 is running");
        assert!(alive(1, &start));
    }
}
