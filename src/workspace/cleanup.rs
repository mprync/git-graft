//! `prune`: delete the expired grafts that hold nothing unique, slim the
//! rest down to their work, expire retired grafts, and delete what all of
//! that set aside.
use std::{
    fs::{self, File},
    io,
    path::PathBuf,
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
    registry::{Held, Project},
};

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
    let file = crate::registry::open_lock(&p.state.join("cleanup.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Held(file))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

/// Delete the trees set aside, without the project lock and under the
/// cleanup lock. While another cleanup holds that lock, it deletes them.
fn delete_set_aside(p: &Project) -> Value {
    let deleted = try_lock(p).and_then(|held| match held {
        Some(_cleanup) => registry::delete_set_aside(p),
        None => Ok(json!({"directories": 0, "failed": []})),
    });
    deleted.unwrap_or_else(|error| {
        json!({"directories": 0, "failed": [{"path": null, "error": format!("{error:#}")}]})
    })
}

/// The `prune` command, holding the project `lock` and the build lock
/// `builds`. A preview changes nothing. With `apply` it deletes the archives
/// merges made before Graft deleted merged grafts (once per project),
/// expires retired grafts older than `--purge-archives` or the project's
/// `recovery_days`, prunes the expired grafts, then releases the locks and
/// deletes what was set aside.
pub(crate) fn prune(
    p: &Project,
    a: &api::Gc,
    lock: &File,
    builds: Option<Held>,
    policy: hook::Policy,
) -> Result<Value> {
    let mut hooks = hook::Runner::new(policy, lock, builds);
    // Refuse before deleting anything when the pre-archive hooks need trust
    // they do not have.
    if a.apply {
        hooks.hooks(p, hook::Event::PreArchive)?;
    }
    let days = match a.purge_archives {
        Some(days) => days,
        None => Config::read(&p.repo)?.recovery_days(),
    };
    let merged = if a.apply {
        registry::delete_merged_archives(p)?
    } else {
        Vec::new()
    };
    // The grafts to expire are found before prune deletes anything, so it
    // never expires a graft it has just deleted.
    let purge = registry::archives_to_purge(p, days)?;
    let retained = registry::prune_with(
        p,
        a.apply,
        &mut Host {
            p,
            hooks: &mut hooks,
            pause: false,
        },
    )?;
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
    with_damaged(p, &mut pruned)?;
    // Links are pointed back under the lock of the project that keeps the
    // turn, so this one's locks are released first.
    drop(hooks);
    lock.unlock().context("release the project lock")?;
    links::point_back(&p.repo, gone.iter());
    // What was deleted or expired was only set aside under the lock; the
    // trees are deleted now, without it.
    if a.apply {
        pruned["deleted"] = delete_set_aside(p);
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
