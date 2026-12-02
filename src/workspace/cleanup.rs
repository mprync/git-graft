//! `prune`: delete the expired grafts that hold nothing unique, slim the
//! rest down to their work, expire retired grafts, and delete what all of
//! that set aside. Also the cleanup Graft starts on its own, in a detached
//! process, after `add`, `merge` and `remove`.
use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, PoisonError},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{
    hook, links,
    registry::{self, PruneHost, Record},
    with_damaged,
};
use crate::{
    api,
    config::Config,
    engine,
    registry::{Held, Project, atomic, now},
};

/// A background cleanup runs a full prune at most this often per project.
/// In between it only deletes what commands set aside.
pub(crate) const THROTTLE_SECS: u64 = 3600;
/// When the last full background prune started, in Unix seconds.
const CLEANUP_AT: &str = "cleanup-at";
/// What the last background cleanup did.
const CLEANUP_LOG: &str = "cleanup.log";
/// The most times a background cleanup goes back for trees set aside while
/// it held the cleanup lock.
const ROUNDS: usize = 10;

/// The cleanup a command made due: the project's primary and state
/// directory, and whether it set a tree aside.
struct Due {
    repo: PathBuf,
    state: PathBuf,
    set_aside: bool,
}

static DUE: Mutex<Option<Due>> = Mutex::new(None);

/// Note that a command changed project `p` so that cleanup may be due, and
/// whether it set a tree aside for deletion. [`start`] acts on it.
pub(crate) fn note(p: &Project, set_aside: bool) {
    let mut due = DUE.lock().unwrap_or_else(PoisonError::into_inner);
    // Calls an MCP session answers together may both note before either
    // starts cleanup; a tree either set aside is still waiting.
    let set_aside = set_aside
        || due
            .as_ref()
            .is_some_and(|due| due.state == p.state && due.set_aside);
    *due = Some(Due {
        repo: p.repo.clone(),
        state: p.state.clone(),
        set_aside,
    });
}

/// Whether a full background prune is due at `now`: the last started at
/// least [`THROTTLE_SECS`] ago, or its time is missing or unreadable, or
/// later than now.
fn due(state: &Path, now: u64) -> bool {
    let Ok(text) = fs::read_to_string(state.join(CLEANUP_AT)) else {
        return true;
    };
    match text.trim().parse::<u64>() {
        Ok(at) => at > now || now - at >= THROTTLE_SECS,
        Err(_) => true,
    }
}

/// Start the cleanup the last command noted, in a detached process that
/// outlives this one, once the command has replied. It starts when the
/// command set a tree aside, or a full prune is due, unless
/// `GIT_GRAFT_NO_CLEANUP` is set. `policy` is the caller's: a caller that
/// may not run hooks starts a cleanup that runs none. Nothing is reported:
/// a cleanup that does not start is left to the next command.
pub(crate) fn start(policy: hook::Policy) {
    let Some(noted) = DUE.lock().unwrap_or_else(PoisonError::into_inner).take() else {
        return;
    };
    // A test binary is not git-graft.
    if cfg!(test)
        || std::env::var_os("GIT_GRAFT_NO_CLEANUP").is_some_and(|value| !value.is_empty())
        || (!noted.set_aside && !due(&noted.state, now()))
    {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command
        .arg("--repo")
        .arg(&noted.repo)
        .args(["--json", "prune", "--apply", "--background"]);
    if policy == hook::Policy::Skip {
        command.arg("--skip-hooks");
    }
    command
        .current_dir(&noted.state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own process group, so a terminal's Ctrl-C to the command, or the
    // end of an MCP host's session, does not stop it. On Windows it keeps a
    // console no one sees, so the Git and hook processes it starts open no
    // window.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    if let Ok(mut child) = command.spawn() {
        // A long-lived MCP host reaps it; a command exits first and leaves
        // that to the system.
        let _ = std::thread::Builder::new()
            .name("cleanup".into())
            .spawn(move || child.wait());
    }
}

/// Prune's host: runs the `pre-archive` hooks through the command's hook
/// runner and, when `pause` is set, lets other commands through between
/// grafts.
struct Host<'a, 'b> {
    p: &'a Project,
    hooks: &'a mut hook::Runner<'b>,
    pause: bool,
}

impl PruneHost for Host<'_, '_> {
    fn pre_archive(&mut self, r: &Record) -> Result<Vec<Value>> {
        self.hooks.before_prune(self.p, r)
    }

    fn between(&mut self) -> Result<bool> {
        if !self.pause {
            return Ok(false);
        }
        self.hooks.pause(self.p)?;
        Ok(true)
    }
}

/// Take the project's cleanup lock without waiting: None while another
/// cleanup holds it.
pub(crate) fn try_lock(p: &Project) -> Result<Option<Held>> {
    try_lock_in(&p.state)
}

/// [`try_lock`] for the project whose state directory is `state`.
fn try_lock_in(state: &Path) -> Result<Option<Held>> {
    let file = crate::registry::open_lock(&state.join("cleanup.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Held(file))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

/// The report of a deletion of the trees set aside, a failure included.
fn deletion(deleted: Result<Value>) -> Value {
    deleted.unwrap_or_else(|error| {
        json!({"directories": 0, "failed": [{"path": null, "error": format!("{error:#}")}]})
    })
}

/// Delete the trees set aside, without the project lock and under the
/// cleanup lock. While another cleanup holds that lock, it deletes them.
fn delete_set_aside(p: &Project) -> Value {
    deletion(try_lock(p).and_then(|held| match held {
        Some(_cleanup) => registry::delete_set_aside(p),
        None => Ok(json!({"directories": 0, "failed": []})),
    }))
}

/// The `prune` command, holding the project `lock` and the build lock
/// `builds`. A preview changes nothing and names what `apply` would do.
/// With `apply` it starts the recovery period of grafts an earlier version
/// retired, deletes the archives merges made before Graft deleted merged
/// grafts (once per project), expires retired grafts older than `--purge-archives` or the project's
/// `recovery_days`, prunes the expired grafts, then releases the locks and
/// deletes what was set aside. An applied prune restarts the hour before
/// the next background one. `--background` runs [`background`] instead,
/// before the project is opened.
pub(crate) fn prune(
    p: &Project,
    a: &api::Gc,
    lock: &File,
    builds: Option<Held>,
    policy: hook::Policy,
) -> Result<Value> {
    let policy = if a.skip_hooks {
        hook::Policy::Skip
    } else {
        policy
    };
    let started = now();
    let pruned = prune_all(p, a, lock, builds, policy, false, delete_set_aside);
    // A prune that ran stands in for the next hourly one, so the command
    // that follows starts no other. One refused before it began does not.
    // The reply matters more than the time, so failing to write it is not
    // reported.
    let ran = match &pruned {
        Ok(_) => true,
        Err(error) => api::error_json(error)["code"] == "purge_failed",
    };
    if a.apply && ran {
        let _ = atomic(&p.state.join(CLEANUP_AT), started.to_string().as_bytes());
    }
    pruned
}

/// The cleanup Graft starts on its own, `prune --background`, for the
/// project at `paths`. One runs at a time: it takes the cleanup lock before
/// the project lock, and while another cleanup holds it leaves at once,
/// replying `{"background": "running"}`. A full prune, under the project and
/// build locks, runs at most every [`THROTTLE_SECS`]; in between it only
/// deletes the trees set aside, without either lock. Each run writes what it
/// did to `cleanup.log` in the state directory, and replies with that.
pub(crate) fn background(
    paths: crate::registry::Paths,
    a: &api::Gc,
    policy: hook::Policy,
) -> Result<Value> {
    let Some(held) = try_lock_in(&paths.2)? else {
        return Ok(json!({"background": "running"}));
    };
    let policy = if a.skip_hooks {
        hook::Policy::Skip
    } else {
        policy
    };
    let started = now();
    let full = due(&paths.2, started);
    let (p, lock) = Project::open_at(paths, false)?;
    let p = &p;
    p.require_private_state()?;
    p.require_private_workspaces()?;
    let deleting = |p: &Project| deletion(registry::delete_set_aside(p));
    let outcome = if full {
        atomic(&p.state.join(CLEANUP_AT), started.to_string().as_bytes())
            .and_then(|()| p.lock_builds(false))
            .and_then(|builds| prune_all(p, a, &lock, Some(builds), policy, true, deleting))
    } else {
        Ok(Value::Null)
    };
    // Nothing below needs the project lock, whether the prune released it
    // or failed first.
    drop(lock);
    let mut deleted = match &outcome {
        Ok(result) if full => result["deleted"].clone(),
        // A failed purge of archives deleted the trees before it failed.
        Err(error) if api::error_json(error)["details"]["deleted"].is_object() => {
            api::error_json(error)["details"]["deleted"].clone()
        }
        _ => deleting(p),
    };
    drop(held);
    // A cleanup started while this one held the lock left at once, so the
    // trees set aside meanwhile are this one's to delete. Those that failed
    // already are left to the next cleanup.
    let mut failed = HashSet::new();
    for _ in 0..ROUNDS {
        failed.extend(
            deleted["failed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry["path"].as_str().map(PathBuf::from)),
        );
        let pending = registry::set_aside_pending(p).unwrap_or_default();
        if pending.iter().all(|path| failed.contains(path)) {
            break;
        }
        let Ok(Some(_held)) = try_lock(p) else {
            break;
        };
        let more = deleting(p);
        deleted["directories"] = json!(
            deleted["directories"].as_u64().unwrap_or(0)
                + more["directories"].as_u64().unwrap_or(0)
        );
        if let (Some(all), Some(new)) =
            (deleted["failed"].as_array_mut(), more["failed"].as_array())
        {
            all.extend(new.iter().cloned());
        }
    }
    let mut log = json!({"started_at": started, "finished_at": now(), "full": full});
    match outcome {
        Ok(Value::Null) => log["result"] = json!({"deleted": deleted}),
        Ok(mut result) => {
            result["deleted"] = deleted;
            log["result"] = result;
        }
        Err(error) => {
            log["error"] = api::error_json(&error);
            log["deleted"] = deleted;
        }
    }
    atomic(&p.state.join(CLEANUP_LOG), log.to_string().as_bytes())?;
    Ok(log)
}

/// [`prune`]'s body. `background` lets other commands through between
/// grafts and, when the `pre-archive` hooks need trust they do not have,
/// prunes no graft and reports that as `grafts_skipped` instead of
/// refusing; the upgrade pass and expiry still run. `delete` deletes the
/// trees set aside, once the locks are released.
fn prune_all(
    p: &Project,
    a: &api::Gc,
    lock: &File,
    builds: Option<Held>,
    policy: hook::Policy,
    background: bool,
    delete: impl FnOnce(&Project) -> Value,
) -> Result<Value> {
    let mut hooks = hook::Runner::new(policy, lock, builds);
    // Refuse before deleting anything when the pre-archive hooks need trust
    // they do not have.
    let mut untrusted = None;
    if a.apply
        && let Err(error) = hooks.hooks(p, hook::Event::PreArchive)
    {
        let refused = api::error_json(&error);
        if !background || refused["code"] != "hooks_untrusted" {
            return Err(error);
        }
        untrusted = Some(refused);
    }
    let days = match a.purge_archives {
        Some(days) => days,
        None => Config::read(&p.repo)?.recovery_days(),
    };
    if a.apply {
        registry::start_expiry(p)?;
    }
    let merged = registry::delete_merged_archives(p, a.apply)?;
    // The grafts to expire are found before prune deletes anything, so it
    // never expires a graft it has just deleted.
    let purge = registry::archives_to_purge(p, days)?;
    let retained = match untrusted {
        Some(_) => Vec::new(),
        None => registry::prune_with(
            p,
            a.apply,
            &mut Host {
                p,
                hooks: &mut hooks,
                pause: background,
            },
        )?,
    };
    let gone: Vec<PathBuf> = retained
        .iter()
        .filter(|r| matches!(r.reason, Some("archived" | "deleted")))
        .map(|r| r.path.clone())
        .collect();
    let cache = if !a.purge_cache {
        json!({"requested":false,"purged":false})
    } else {
        engine::gc::purge_caches(p, a.apply)?
    };
    let mut archives = json!({
        "requested": a.purge_archives.is_some(),
        "older_than_days": purge.days(),
        "purged": purge.report(),
    });
    let mut failed = None;
    if a.apply {
        let mut purged = Vec::new();
        failed = registry::purge_archives(p, &purge, &mut purged).err();
        archives["purged"] = json!(purged);
    }
    let mut pruned = json!({"applied":a.apply,"retained":retained,"cache":cache,
        "archives":archives,"merged_archives":merged,
        "deleted":{"directories": 0, "failed": []}});
    if let Some(refused) = untrusted {
        pruned["grafts_skipped"] = refused;
    }
    with_damaged(p, &mut pruned)?;
    // Links are pointed back under the lock of the project that keeps the
    // turn, so this one's locks are released first.
    drop(hooks);
    lock.unlock().context("release the project lock")?;
    links::point_back(&p.repo, gone.iter());
    // What was deleted or expired was only set aside under the lock; the
    // trees are deleted now, without it.
    if a.apply {
        pruned["deleted"] = delete(p);
    }
    // Prune has deleted grafts by now, so a purge that fails carries the
    // whole reply, with the archives it did delete.
    if let Some(error) = failed {
        return Err(api::fault(
            "purge_failed",
            format!(
                "The purge of archives did not complete: {error:#}. details has the prune reply, and details.archives.purged lists the archives deleted before the failure"
            ),
            pruned,
        ));
    }
    Ok(pruned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::registry::tests::Fixture;

    fn background() -> api::Gc {
        api::Gc {
            apply: true,
            purge_cache: false,
            purge_archives: None,
            background: true,
            skip_hooks: false,
        }
    }

    /// `prune --background` for `p`, as the command line runs it.
    fn run(p: &Project, a: &api::Gc) -> Result<Value> {
        super::background(Project::paths(&p.repo)?, a, hook::Policy::Run)
    }

    #[test]
    fn throttle_is_due_when_missing_garbled_or_an_hour_old() -> Result<()> {
        let f = Fixture::new()?;
        let state = &f.project.state;
        let now = crate::registry::now();
        assert!(due(state, now), "no cleanup-at yet");
        for (written, expected) in [
            (String::new(), true),
            ("x".to_owned(), true),
            ((now - 3599).to_string(), false),
            ((now - 3600).to_string(), true),
        ] {
            fs::write(state.join(CLEANUP_AT), &written)?;
            assert_eq!(due(state, now), expected, "cleanup-at {written:?}");
        }
        Ok(())
    }

    #[test]
    fn a_manual_apply_restarts_the_hourly_timer_and_a_preview_does_not() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        f.workspace("agent")?;
        let command = |apply: bool| api::Gc {
            apply,
            background: false,
            ..background()
        };
        prune(p, &command(false), f.lock(), None, hook::Policy::Run)?;
        assert!(!p.state.join(CLEANUP_AT).exists());
        f.lock().lock()?;
        let started = crate::registry::now();
        prune(p, &command(true), f.lock(), None, hook::Policy::Run)?;
        let at: u64 = fs::read_to_string(p.state.join(CLEANUP_AT))?.parse()?;
        assert!(at >= started, "{at} < {started}");
        assert!(!due(&p.state, crate::registry::now()));
        Ok(())
    }

    #[test]
    fn a_second_background_run_leaves_while_one_holds_the_lock() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let held = try_lock(p)?.context("the cleanup lock is free")?;
        // It leaves without waiting for the project lock the fixture holds.
        let reply = run(p, &background())?;
        assert_eq!(reply, json!({"background": "running"}));
        assert!(!p.state.join(CLEANUP_LOG).exists());
        assert!(!p.state.join(CLEANUP_AT).exists());
        drop(held);
        Ok(())
    }

    #[test]
    fn a_background_run_is_full_at_most_hourly_and_logs_each_run() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        // Background cleanup starts after an add.
        f.workspace("agent")?;
        let log = || -> Result<Value> {
            Ok(serde_json::from_slice(&fs::read(
                p.state.join(CLEANUP_LOG),
            )?)?)
        };
        f.lock().unlock()?;
        run(p, &background())?;
        let first = log()?;
        assert_eq!(first["full"], true, "{first}");
        assert!(first["result"]["retained"].is_array(), "{first}");
        assert!(first["started_at"].as_u64() <= first["finished_at"].as_u64());
        let at: u64 = fs::read_to_string(p.state.join(CLEANUP_AT))?.parse()?;
        assert_eq!(Some(at), first["started_at"].as_u64());
        run(p, &background())?;
        let second = log()?;
        assert_eq!(second["full"], false, "{second}");
        assert_eq!(second["result"]["deleted"]["directories"], 0, "{second}");
        Ok(())
    }

    #[test]
    fn a_background_run_prunes_no_graft_while_hooks_need_trust_or_may_not_run() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let idle = f.expired_at_base("idle")?;
        fs::write(
            p.repo.join(".graftconfig"),
            r#"{"hooks":{"teardown":{"event":"pre-archive","argv":["teardown"]}}}"#,
        )?;
        let command = api::Gc {
            background: false,
            ..background()
        };
        let refused = prune(p, &command, f.lock(), None, hook::Policy::Run)
            .expect_err("a command refuses hooks that need trust");
        assert_eq!(api::error_json(&refused)["code"], "hooks_untrusted");
        // The background run records the refusal and prunes no graft.
        f.lock().unlock()?;
        let log = run(p, &background())?;
        assert_eq!(log["full"], true, "{log}");
        assert_eq!(
            log["result"]["grafts_skipped"]["code"], "hooks_untrusted",
            "{log}"
        );
        assert_eq!(log["result"]["retained"], json!([]), "{log}");
        assert!(idle.path.join(".git").exists());
        // A caller that may not run hooks keeps the graft untouched.
        fs::remove_file(p.state.join(CLEANUP_AT))?;
        let skipped = api::Gc {
            skip_hooks: true,
            ..background()
        };
        let log = run(p, &skipped)?;
        assert_eq!(log["result"]["retained"][0]["name"], "idle", "{log}");
        assert_eq!(
            log["result"]["retained"][0]["reason"], "hooks_not_run",
            "{log}"
        );
        assert!(log["result"].get("grafts_skipped").is_none(), "{log}");
        assert!(idle.path.join(".git").exists());
        Ok(())
    }

    #[test]
    fn a_failed_full_run_still_deletes_what_was_set_aside_and_logs_the_error() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        f.workspace("agent")?;
        let shed = registry::archives_dir(p, true)?.join(format!("{}shed", registry::IGNORED));
        fs::create_dir_all(shed.join("target"))?;
        fs::write(shed.join("target").join("out"), "x")?;
        // A configuration Graft cannot read fails the prune.
        fs::write(p.repo.join(".graftconfig"), "{")?;
        f.lock().unlock()?;
        let log = run(p, &background())?;
        assert_eq!(log["full"], true, "{log}");
        assert!(log["error"].is_object(), "{log}");
        assert_eq!(log["deleted"]["directories"], 1, "{log}");
        assert!(!shed.exists());
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(p.state.join(CLEANUP_LOG))?)?,
            log
        );
        Ok(())
    }
}
